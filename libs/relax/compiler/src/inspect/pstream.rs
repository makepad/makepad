//! The `prof` service: the live profiler stream a viewer (an app, `makepad inspect <app> pf ...`)
//! opens on the app's makepad-remote endpoint. Layout and record kinds: the makepad-prof-stream
//! crate (libs/prof_stream).
//!
//! While a viewer is attached, the timeline's markers (UI phases, owner service, waits, wakes,
//! compile jobs) also go to per-thread stream rings: fixed size, overwritten when full, written
//! only by their own thread and never blocking it. Each viewer has a thread that wakes every
//! 16 ms, reads every ring from its own cursor, and sends one message of records: new strings,
//! new lanes, a SPANS batch per lane, the JIT events (code installs with their tier) and the GPU
//! pass spans the platform reported. A viewer that falls behind by more than a ring loses the
//! oldest records of that lane, and the next message says how many (DROP).

use makepad_prof_stream as ps;
use relax_session::sync::Mutex;
use std::cell::{Cell, UnsafeCell};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

/// Viewers attached (the JIT install log with sources and the GPU spans record while > 0).
pub static VIEWERS: AtomicUsize = AtomicUsize::new(0);

/// The stream rings record: always while the flight recorder is on (inspect/flightrec.rs, the
/// default), else while a viewer is attached.
#[inline]
pub fn on() -> bool {
    super::flightrec::on() || VIEWERS.load(Relaxed) > 0
}

/// A viewer is attached (live-only extras: install sources, GPU pass spans).
#[inline]
pub fn viewing() -> bool {
    VIEWERS.load(Relaxed) > 0
}

/// One marker record, 32 bytes: `tk` = time (clock::wall_ns, < 2^60) | kind << 60; `label` = a
/// static string's pointer (48 bits) | its length (15 bits) << 48; `a`, `b` per kind (a wait's
/// detail string packed like `label`; an owner service's request site: a `Location` pointer | SITE).
#[derive(Clone, Copy)]
pub struct Rec {
    pub tk: u64,
    pub label: u64,
    pub a: u64,
    pub b: u64,
}

/// `b` of an owner service begin: a `&'static Location` (the request's call site)
pub const SITE: u64 = 1 << 63;

impl Rec {
    pub fn t(&self) -> u64 {
        self.tk & ((1 << 60) - 1)
    }
    pub fn kind(&self) -> u8 {
        (self.tk >> 60) as u8
    }
}

pub fn pack_str(s: &'static str) -> u64 {
    super::activity::pack_with_limit(s, 0x7fff)
}

pub fn unpack_str(w: u64) -> &'static str {
    super::activity::unpack_with_mask(w, 0x7fff)
}

/// Ring sizes (records of 32 bytes): every thread starts small; one that wraps its ring within
/// GROW_NS gets a medium one; the main and owner threads get a big one (the lanes a hitch is
/// read from: 8 MB each, minutes of frames).
const RING_LEN: [usize; 3] = [1 << 11, 1 << 14, 1 << 18];
const GROW_NS: u64 = 60_000_000_000;
/// ring memory at most (a thread past it records nothing; threads that exit give their ring back)
pub const RINGS_MAX_BYTES: usize = 48 << 20;
/// a span shorter than this with nothing recorded inside it is dropped at its end (most of a
/// frame's widget draws: the rings keep minutes instead of seconds); 0: keep all
static ELIDE_NS: AtomicU64 = AtomicU64::new(250_000);

pub struct Ring {
    pub recs: Box<[UnsafeCell<Rec>]>,
    /// records written so far (the slot of record n is n % len); stored after the write
    pub head: AtomicU64,
    /// the thread writing it now
    pub handle: AtomicU64,
    /// the threads that wrote it: (first record, os id, handle); a ring is reused by the next
    /// thread when one exits
    pub occ: Mutex<Vec<(u64, u64, u64)>>,
    pub tier: u8,
    /// when it last wrapped (or was taken): a ring that wraps faster than GROW_NS grows
    pub wrap_t: AtomicU64,
    /// short spans dropped (ELIDE_NS)
    pub elided: AtomicU64,
    /// the head when the last run ended: the records before it are not read (their labels may be
    /// that run's, whose memory is gone)
    pub floor: AtomicU64,
}

// written by its own thread only; readers check `head` before and after reading a slot
unsafe impl Sync for Ring {}

impl Ring {
    fn new(tier: u8, os_id: u64, handle: u64, now: u64) -> Self {
        // Request zeroed storage so untouched history can stay on demand-zero pages.
        // SAFETY: UnsafeCell wraps four integers. All zero is an empty marker.
        let recs = unsafe { Box::<[UnsafeCell<Rec>]>::new_zeroed_slice(RING_LEN[tier as usize]).assume_init() };
        Self { recs, head: AtomicU64::new(0), handle: AtomicU64::new(handle),
            occ: Mutex::new(vec![(0, os_id, handle)]), tier, wrap_t: AtomicU64::new(now),
            elided: AtomicU64::new(0), floor: AtomicU64::new(0) }
    }

    pub fn len(&self) -> usize {
        self.recs.len()
    }
    fn write(&self, r: Rec) {
        let n = self.head.load(Relaxed);
        unsafe {
            *self.recs[(n as usize) & (self.len() - 1)].get() = r;
        }
        self.head.store(n + 1, Release);
    }
}

/// Whether records' labels can be read: not from when a run's end begins until its records are cut
/// (a label or a `Location` may live in the run's memory). The readers hold it across their reads.
pub static LABELS: std::sync::RwLock<bool> = std::sync::RwLock::new(true);

static RINGS: Mutex<Vec<&'static Ring>> = Mutex::new(Vec::new());
/// rings of threads that exited, for the next threads
static FREE: Mutex<Vec<&'static Ring>> = Mutex::new(Vec::new());
static RING_BYTES: AtomicUsize = AtomicUsize::new(0);
/// threads that found no ring (the memory cap)
pub static NO_RING: AtomicU64 = AtomicU64::new(0);
/// the threads that recorded: (os id, handle, name), for lanes of threads gone
static NAMES: Mutex<Vec<(u64, u64, String)>> = Mutex::new(Vec::new());

struct Mine(Cell<*const Ring>, Cell<bool>);

impl Drop for Mine {
    // the thread exits: its ring (and its records) goes to the next thread
    fn drop(&mut self) {
        let p = self.0.get();
        if !p.is_null() {
            let r: &'static Ring = unsafe { &*p };
            let _k = crate::zone_alloc::kept();
            FREE.lock().unwrap_or_else(|e| e.into_inner()).push(r);
        }
    }
}

thread_local! {
    /// this thread's ring, and whether it should grow
    static MY: Mine = const { Mine(Cell::new(std::ptr::null()), Cell::new(false)) };
}

fn wants_big(handle: u64) -> bool {
    handle != 0 && (handle == crate::jit::MAIN_TID.load(Relaxed) || handle == crate::owner::owner_tid())
}

pub fn ring() -> Option<&'static Ring> {
    let (p, grow) = MY.try_with(|m| (m.0.get(), m.1.get())).ok()?;
    if !p.is_null() {
        let r: &'static Ring = unsafe { &*p };
        // the main thread / owner recorded before they were known as such: a big ring now
        if !grow && (r.tier == 2 || !wants_big(r.handle.load(Relaxed))) {
            return Some(r);
        }
        let want = if wants_big(r.handle.load(Relaxed)) { 2 } else { r.tier + 1 };
        let _ = MY.try_with(|m| m.1.set(false));
        return claim(p, want.min(2));
    }
    claim(p, if wants_big(crate::waits::me()) { 2 } else { 0 })
}

#[cold]
fn claim(old: *const Ring, tier: u8) -> Option<&'static Ring> {
    let _k = crate::zone_alloc::kept();
    let os_id = super::threads::self_os_id();
    let handle = crate::waits::me();
    let name = crate::os::thread::name(crate::os::thread::current());
    {
        let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        match names.iter_mut().find(|n| n.0 == os_id) {
            Some(n) => *n = (os_id, handle, name),
            None => names.push((os_id, handle, name)),
        }
    }
    let reused = {
        let mut free = FREE.lock().unwrap_or_else(|e| e.into_inner());
        free.iter().position(|r| r.tier == tier).map(|i| free.swap_remove(i))
    };
    let now = crate::clock::wall_ns();
    let r: &'static Ring = match reused {
        Some(r) => {
            r.handle.store(handle, Relaxed);
            r.wrap_t.store(now, Relaxed);
            let mut occ = r.occ.lock().unwrap_or_else(|e| e.into_inner());
            let at = r.head.load(Relaxed);
            // occupants whose records were all overwritten are forgotten
            let len = r.len() as u64;
            while occ.len() > 1 && occ[1].0 + len <= at {
                occ.remove(0);
            }
            occ.push((at, os_id, handle));
            drop(occ);
            r
        }
        None => {
            let n = RING_LEN[tier as usize];
            let bytes = n * std::mem::size_of::<Rec>();
            if RING_BYTES.fetch_add(bytes, Relaxed) + bytes > RINGS_MAX_BYTES {
                RING_BYTES.fetch_sub(bytes, Relaxed);
                NO_RING.fetch_add(1, Relaxed);
                // a thread that wanted a bigger ring keeps the one it has
                if !old.is_null() {
                    return Some(unsafe { &*old });
                }
                return None;
            }
            let r: &'static Ring = Box::leak(Box::new(Ring::new(tier, os_id, handle, now)));
            RINGS.lock().unwrap_or_else(|e| e.into_inner()).push(r);
            r
        }
    };
    // a ring the thread outgrew keeps its records (read by os id) and goes to the next thread
    if !old.is_null() {
        FREE.lock().unwrap_or_else(|e| e.into_inner()).push(unsafe { &*old });
    }
    let _ = MY.try_with(|m| m.0.set(r));
    Some(r)
}

/// A marker record (timeline::push forwards here while the rings record). `label` and a wait's
/// detail (packed in `b`) are static strings.
#[inline]
pub fn push(kind: u8, label: &'static str, a: u64, b: u64) {
    let Some(r) = ring() else { return };
    let t = crate::clock::wall_ns();
    let n = r.head.load(Relaxed);
    let mask = r.len() - 1;
    // a short span with nothing inside it: its begin (the last record) is taken back
    if kind == 2 && n > 0 {
        let last = unsafe { *r.recs[(n as usize - 1) & mask].get() };
        if last.kind() == 1 && last.label == pack_str(label) && t.saturating_sub(last.t()) < ELIDE_NS.load(Relaxed) && !viewing() {
            r.head.store(n - 1, Release);
            r.elided.store(r.elided.load(Relaxed) + 1, Relaxed);
            return;
        }
    }
    r.write(Rec { tk: t | ((kind as u64) << 60), label: pack_str(label), a, b });
    // a ring that wraps within GROW_NS grows (once per tier)
    if (n as usize + 1) & mask == 0 && r.tier == 0 {
        if t.saturating_sub(r.wrap_t.swap(t, Relaxed)) < GROW_NS {
            let _ = MY.try_with(|m| m.1.set(true));
        }
    }
}

/// RELAX_FLIGHTREC_ELIDE_US: the short-span threshold (0: keep every span).
pub fn set_elide_us(us: u64) {
    ELIDE_NS.store(us * 1000, Relaxed);
}

pub fn elide_us() -> u64 {
    ELIDE_NS.load(Relaxed) / 1000
}

/// Every ring: (ring, head now).
pub fn rings() -> Vec<&'static Ring> {
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Ring memory in use and the rings (flight recorder status).
pub fn ring_stats() -> (usize, usize) {
    (RING_BYTES.load(Relaxed), RINGS.lock().unwrap_or_else(|e| e.into_inner()).len())
}

/// A thread's name as it was when it recorded, by os id or by handle ("" unknown).
pub fn name_of(os_id: u64, handle: u64) -> String {
    NAMES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|n| (os_id != 0 && n.0 == os_id) || (handle != 0 && n.1 == handle)).map(|n| n.2.clone()).unwrap_or_default()
}

/// Reads ring `r`'s records `from..` its head (at most its length back), each with the thread
/// that wrote it: `f(os_id, handle, rec)`. Returns (the head read up to, records lost: overwritten
/// before or while they were read).
pub fn read_ring(r: &Ring, from: u64, f: &mut dyn FnMut(u64, u64, &Rec)) -> (u64, u64) {
    let len = r.len() as u64;
    let head = r.head.load(Acquire);
    let mut lost = 0;
    let mut from = from.min(head).max(r.floor.load(Acquire));
    if head - from > len {
        lost += head - from - len;
        from = head - len;
    }
    let mut recs: Vec<Rec> = Vec::with_capacity((head - from) as usize);
    for n in from..head {
        recs.push(unsafe { *r.recs[(n as usize) & (len as usize - 1)].get() });
    }
    // records overwritten while they were read are not trusted
    let after = r.head.load(Acquire);
    let mut skip = 0usize;
    if after > from + len {
        skip = ((after - from - len) as usize).min(recs.len());
        lost += skip as u64;
    }
    let occ = r.occ.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (i, x) in recs.iter().enumerate() {
        let n = from + i as u64;
        if i < skip || x.kind() == 0 {
            continue;
        }
        let k = occ.partition_point(|o| o.0 <= n);
        if k == 0 {
            continue;
        }
        f(occ[k - 1].1, occ[k - 1].2, x);
    }
    (head, lost)
}

#[test]
fn stream_ring_preserves_history_across_wrap_reuse_and_cut() {
    let ring = Ring::new(0, 3, 5, 0);
    let len = ring.len() as u64;
    assert_eq!(read_ring(&ring, 0, &mut |_, _, _| panic!("empty ring")), (0, 0));
    for n in 0..len + 2 {
        if n == len { ring.occ.lock().unwrap().push((n, 7, 9)); }
        ring.write(Rec { tk: (1 << 60) | n, label: 0, a: n, b: n + 1 });
    }
    let mut seen = Vec::new();
    let cursor = read_ring(&ring, 0, &mut |os, handle, x| seen.push((os, handle, x.t(), x.a, x.b)));
    assert_eq!(cursor, (len + 2, 2));
    assert_eq!(seen.len(), len as usize);
    assert_eq!(seen[0], (3, 5, 2, 2, 3));
    assert_eq!(seen[len as usize - 2], (7, 9, len, len, len + 1));
    ring.floor.store(cursor.0, Release);
    assert_eq!(read_ring(&ring, 0, &mut |_, _, _| panic!("old label")), (len + 2, 0));
}

// ------------------------------------------------------------------ JIT and GPU events

/// Shared event logs with absolute sequence numbers (viewers keep cursors into them).
pub struct Log<T> {
    pub base: u64,
    pub v: std::collections::VecDeque<T>,
}

const LOG_MAX: usize = 1 << 15;

impl<T: Clone> Log<T> {
    pub const fn new() -> Self {
        Log { base: 0, v: std::collections::VecDeque::new() }
    }
    pub fn push(&mut self, x: T) {
        if self.v.len() >= LOG_MAX {
            self.v.pop_front();
            self.base += 1;
        }
        self.v.push_back(x);
    }
    /// Entries from `cursor` on (and how many were lost before them); advances the cursor.
    pub fn read(&self, cursor: &mut u64) -> (Vec<T>, u64) {
        let lost = self.base.saturating_sub(*cursor);
        let from = (*cursor).max(self.base);
        let out: Vec<T> = self.v.iter().skip((from - self.base) as usize).cloned().collect();
        *cursor = self.base + self.v.len() as u64;
        (out, lost)
    }
    pub fn end(&self) -> u64 {
        self.base + self.v.len() as u64
    }
}

#[derive(Clone)]
pub struct JitE {
    pub src: String,
    pub t: u64,
    pub os_id: u64,
    pub ev: u8,
    pub name: String,
    pub tier: u8,
    pub origin: u8,
    pub a: u64,
    pub b: u64,
}

pub static JIT: Mutex<Log<JitE>> = Mutex::new(Log::new());
/// GPU pass spans in the raw monotonic clock: (begin, end, name)
pub static GPU: Mutex<Log<(u64, u64, &'static str)>> = Mutex::new(Log::new());

/// A code body was installed (jit index_code): slot `id` named `name`, `len` bytes, at `tier`
/// from `origin`.
pub fn jit_install(name: &str, src: String, id: u32, len: u32, tier: u8, origin: u8) {
    let _k = crate::zone_alloc::kept();
    let e = JitE { src, t: crate::clock::wall_ns(), os_id: super::threads::self_os_id(), ev: ps::jit::INSTALL, name: name.to_string(), tier, origin, a: len as u64, b: id as u64 };
    JIT.lock().unwrap_or_else(|e| e.into_inner()).push(e);
}

/// The platform's GPU pass span (timeline::relax_gpu_span forwards here while a viewer is
/// attached), raw monotonic ns.
pub fn gpu_span(name: &'static str, begin: u64, end: u64) {
    let _k = crate::zone_alloc::kept();
    GPU.lock().unwrap_or_else(|e| e.into_inner()).push((begin, end, name));
}

// ------------------------------------------------------------------ the service

/// A run's end began: nothing reads a label until `reset_statics` cut the run's records.
pub fn run_ends() {
    *LABELS.write().unwrap_or_else(|e| e.into_inner()) = false;
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&GPU, Mutex::new(Log::new()));
    // the rings stay, with the threads that stay on them; the records so far are cut, as their
    // labels may be gone
    for r in RINGS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        r.floor.store(r.head.load(Acquire), Release);
    }
    *LABELS.write().unwrap_or_else(|e| e.into_inner()) = true;
}
