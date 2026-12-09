//! Domain-local statics.
//!
//! Several apps ("domains") may run in one process on the same compiled code, so each needs its
//! own copy of every static. A domain symbol (`SymClass::Domain`: a static, a writable block
//! lowering placed) therefore has an OFFSET in the domain static block, not an address, and
//! code computes `domain base + offset`: the base is slot 0 of the running thread's
//! thread-local block (jit.rs `tls_alloc`), read by the back ends' `dom_addr` next to the block
//! pointer itself.
//!
//! - The compile domain (domain 0) is the unit's own writable region: statics are laid out in
//!   it as they are first named, initializers and constant evaluation run in it, and a
//!   thread that is in no other domain uses it. Nothing about a single-domain run differs from
//!   absolute addresses but the base load.
//! - Another domain's block is a same-sized range of its own, reserved once and never moved.
//!   Its bytes are the INITIAL images (`Syms::initial_data`, the snapshot taken right after the
//!   initializer, never the running state) at the same offsets as in domain 0; the pointer words
//!   in them that point into the block (statics naming statics, cycles, promoted writable
//!   data) are rebased, words that point into shared read-only data stay. The attribution of
//!   words and the image bytes are the sandbox's (`sandbox::provenance_words`, `initial_bytes`):
//!   the same "one data image, pointers relocated per copy" machinery, a second client.
//! - A late static is copied into the live blocks that use its unit's layout (`materialize`).
//! - Threads: a thread JIT code starts inherits its parent's base (std's thread start calls
//!   `relax_domain_base` / `relax_domain_enter`); `call_jit` runs in the unit's domain 0; a
//!   thread that native code starts gets the runtime unit's compile domain from `rt_tls_block`,
//!   and its calls into the program (`jit::app_call`) run in the run's app domain (`RUN_SCOPE`)
//!   unless a scope put it in a domain (`foreign_enter`).
//!
//! A constant's value is shared read-only data, but one that points at a static (`const C:
//! &AtomicU32 = &S`), or at other per-domain data, directly or through data it points to, would
//! hand every domain the compile domain's copy. `rehome_const` moves such a value (and each data
//! object on the way that reaches the block) into a writable per-domain object: every domain then
//! has its own copy with its pointers rebased, and code reaches it through its symbol like a
//! static. A scalar pointer constant needs nothing: lowering emits its target's symbol.

use crate::jit::Unit;
use relax_backend::rir::Sym;
use crate::sandbox::initial_bytes;
use crate::syms::SymKind;
use std::collections::HashSet;
use relax_session::sync::Mutex;

/// The address of constant data object `addr` as every domain must see it: unchanged when its
/// image (and the data it points to) holds no address inside the compile domain's block; else a
/// writable per-domain block (`Unit::rw_sym`: SymClass::Domain, never folded, so code reads it
/// through its symbol), its pointer words patched to the re-homed children, registered as initial data so
/// live and later domains get it rebased (`materialize`, `create`). Bottom-up; `seen` keeps shared
/// children (and cycles) to one copy.
pub(crate) fn rehome_const(u: &Unit, addr: u64) -> u64 {
    let mut seen = std::collections::HashMap::new();
    rehome(u, addr, &mut seen, false)
}

/// The per-domain copy of constant data object `addr` whatever its words hold (its children
/// re-homed as `rehome_const` does): what code compiled against such a copy addresses -- a
/// domain symbol -- when it is linked from the disk cache (cache.rs link_symbol tag 10).
/// `addr` itself when it cannot be copied (not the start of a read-only object).
pub(crate) fn const_copy(u: &Unit, addr: u64) -> u64 {
    let mut seen = std::collections::HashMap::new();
    rehome(u, addr, &mut seen, true)
}

/// Captures static `sym`'s initial image (just evaluated into its storage) and the image of
/// every anonymous mutable block its words point into, then (the caller) materializes it. A
/// static initializer that runs as code fills its promoted temporaries (`&CONST` /
/// `&[..]` borrows lowered as a per-domain block written by the initializer, lower.rs
/// promote_rvalue) in the compile domain only; without their images every other domain's copy
/// of the static pointed at zeroed blocks (a game's kit read each event payload's
/// FieldDefs as zeros: no names). `rehome` does the same for constants.
pub(crate) fn capture_static(u: &Unit, sym: Sym) {
    capture_static_image(u, sym, None);
}

pub(crate) fn capture_static_sized(u: &Unit, sym: Sym, size: usize) {
    capture_static_image(u, sym, Some(size));
}

fn capture_static_image(u: &Unit, sym: Sym, size: Option<usize>) {
    let mut seen = HashSet::new();
    for w in crate::sandbox::capture_initial_data_sized(u, sym, size) {
        if let Some(rw) = u.syms.rw_sym_at(w) {
            capture_rw(u, rw.id, &mut seen);
        }
    }
}

/// Gives anonymous mutable block `id` (made by constant evaluation: a promoted temporary) and
/// every such block its image points into an initial image, and copies them into the live
/// domains: they have none until something names them.
fn capture_rw(u: &Unit, id: u32, seen: &mut HashSet<u32>) {
    if !seen.insert(id) {
        return;
    }
    let sym = Sym::new(id);
    for w in crate::sandbox::capture_initial_data_sized(u, sym, None) {
        if let Some(rw) = u.syms.rw_sym_at(w) {
            capture_rw(u, rw.id, seen);
        }
    }
    materialize(u, sym);
}

fn rehome(u: &Unit, addr: u64, seen: &mut std::collections::HashMap<u64, u64>, force: bool) -> u64 {
    if let Some(&a) = seen.get(&addr) {
        return a;
    }
    let (lo, hi) = (u.syms.dom0(), u.syms.dom0() + BLOCK_SIZE as u64);
    let Some((start, len, align, mutable)) = u.syms.object_of(addr) else { return addr };
    if mutable || start != addr || (lo..hi).contains(&start) {
        return addr;
    }
    // a cycle back to this object keeps the shared address until the copy exists (patched below)
    seen.insert(addr, addr);
    let mut bytes = unsafe { std::slice::from_raw_parts(start as *const u8, len as usize).to_vec() };
    // only the words that are pointers by the object's type: an integer that happens to equal
    // an address inside the block (a char pair of unicode-segmentation's word_cat_table did, in
    // some runs) is not a reference to a static, and copying such a constant into a per-domain
    // block took it off the shared data for nothing (and the disk cache named the copy as a
    // fresh, zeroed block: the warm run read a length of 0). An object whose kind cannot tell
    // is scanned word by word, as before.
    let pw = u.ptr_bytes() as usize;
    let words: Vec<usize> = match crate::syms::pointer_offsets(u, start, &bytes) {
        Some(offs) => offs.into_iter().map(|o| o as usize).filter(|&o| o + pw <= bytes.len()).collect(),
        None => (0..bytes.len() / pw).map(|i| i * pw).collect(),
    };
    let mut reaches = false;
    for &k in &words {
        let w = crate::syms::word_in(u, &bytes, k);
        if (lo..hi).contains(&w) {
            // a static (materialized when laid out) or an anonymous mutable block: one constant
            // evaluation made (a promoted temporary) has no initial image yet -- every domain needs it
            if let Some(rw) = u.syms.rw_sym_at(w) {
                capture_rw(u, rw.id, &mut HashSet::new());
            }
            reaches = true;
            continue;
        }
        let Some((cs, _, _, cmut)) = u.syms.object_of(w) else { continue };
        if cmut || cs == start {
            continue;
        }
        let moved = rehome(u, cs, seen, false);
        if moved != cs {
            bytes[k..k + pw].copy_from_slice(&u.ptr_word(moved + (w - cs)));
            reaches = true;
        }
    }
    if !reaches && !force {
        seen.insert(addr, addr);
        return addr;
    }
    // an anonymous mutable block: per domain (SymClass::Domain), never folded
    let sym = u.rw_sym(len.max(1), align.max(1), match u.syms.kind_at(start) { crate::syms::DataKind::Typed(t) => Some(t), _ => None });
    let new = u.syms.addr(sym);
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), new as *mut u8, bytes.len()) };
    // a word pointing into the object itself (a self-referential constant) points at the copy
    for &k in &words {
        let w = crate::syms::word_in(u, &bytes, k);
        if (start..start + len).contains(&w) {
            unsafe { crate::syms::write_ptr(u, new + k as u64, new + (w - start)) };
        }
    }
    seen.insert(addr, new);
    crate::zone_alloc::kept_with(|| u.syms.const_copies.lock().unwrap_or_else(|e| e.into_inner()).insert(sym.id, start));
    crate::sandbox::capture_initial_data(u, sym);
    materialize(u, sym);
    new
}

/// Each block made by `create` and its creating unit's compile-domain base. Only that unit's
/// symbols describe the statics at offsets in the block.
static BLOCKS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Bytes of a domain block (the unit's writable region; a block is address space until touched).
pub const BLOCK_SIZE: usize = crate::jit::UNIT_RW_SIZE as usize;

/// The domain a thread nothing assigned one to starts in (one native code started and calls
/// into JIT code, e.g. a platform callback): the compile domain of the runtime's unit (the
/// program's, `call_jit` / `set_runtime_unit`; a process can hold other units: the macro world's,
/// test units). 0 before any unit ran code.
pub fn default_base() -> u64 {
    let u = crate::jit::cur_unit();
    if u.is_null() { 0 } else { unsafe { (&*u).syms.dom0() } }
}

/// The calling thread's domain block (slot 0 of its thread-local block).
pub fn current() -> u64 {
    unsafe { *(crate::jit::tls_block() as *const u64) }
}

/// Puts the calling thread in the domain whose block is `base`; returns the one it was in.
pub fn enter(base: u64) -> u64 {
    register_current(base);
    select(base)
}

/// Switches the static block and heap together, preserving the thread's registrations.
pub(crate) fn select(base: u64) -> u64 {
    let slot = crate::jit::tls_block() as *mut u64;
    let heap = domains().iter().find(|d| d.info.base == base && base != 0)
        .and_then(|d| d.heap.as_deref()).map_or(std::ptr::null(), |h| h as *const _);
    unsafe {
        crate::zone_alloc::domain::enter(heap);
        std::mem::replace(&mut *slot, base)
    }
}

struct ThreadRegistration {
    base: u64,
    previous: u64,
    token: u64,
    _thread: std::marker::PhantomData<*mut ()>,
}

impl Drop for ThreadRegistration {
    fn drop(&mut self) {
        if current() != self.previous { select(self.previous); }
        if self.token != 0 {
            let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
            t.registrations.retain(|&r| r != (self.base, self.token));
            thread_finished(self.base, self.token);
        }
    }
}

/// An initializer borrows the compiler thread. Its scope owns only a registration it added.
pub(crate) fn enter_initializer(base: u64, previous: u64) -> impl Drop {
    let scope = ThreadRegistration { base, previous, token: register_current(base), _thread: std::marker::PhantomData };
    if base != previous { select(base); }
    scope
}

/// A domain's code as something native calls it back with (`foreign_scope`): its static block
/// and heap, read with no lock by `foreign_enter` on whatever thread the call comes. Records are
/// never freed (one per domain incarnation that registers a callback): a stale scope is marked
/// dead by `destroy` and enters nothing.
struct ForeignScope {
    base: std::sync::atomic::AtomicU64,
    /// the heap's arena (`zone_alloc::domain::raw`; null: the system heap)
    heap: *const (),
}
unsafe impl Send for ForeignScope {}
unsafe impl Sync for ForeignScope {}

static SCOPES: Mutex<Vec<&'static ForeignScope>> = Mutex::new(Vec::new());

/// What a callback that the calling thread's code hands to native code (an audio entry, a fence
/// notify, any function native code calls later on a thread of its own) must run in: the
/// calling thread's domain. Native code records it with the callback and calls `foreign_enter`
/// / `foreign_leave` around each call, so the callback sees this domain's statics and allocates
/// in its heap on whatever thread it is called (a thread nothing put in a domain is in the
/// default one: `rt_tls_block`). 0 for a thread that never ran JIT code. Takes a lock:
/// call it where the callback is registered, never on a realtime path.
pub fn foreign_scope() -> u64 {
    match crate::jit::tls_block_if_any() {
        0 => 0,
        // the thread's own heap is its domain's (`enter` puts it in both)
        b => scope_record(unsafe { *(b as *const u64) }, crate::zone_alloc::domain::current()),
    }
}

/// `foreign_scope` of the domain whose static block is at `base` (0: none), as native code that
/// is in no domain names it.
pub fn foreign_scope_of(base: u64) -> u64 {
    let heap = domains().iter().find(|d| d.info.base == base && base != 0)
        .and_then(|d| d.heap.as_deref()).map_or(std::ptr::null(), |h| crate::zone_alloc::domain::raw(h));
    scope_record(base, heap)
}

/// The run's app domain (`run::app_domain`) as a `foreign_scope` record, for a call native code
/// makes on a thread that is in no domain (`jit::app_call`: a waker, a UI router, any callback
/// passed on with no scope of its own). 0: no app domain launched, a program run directly is in
/// the compile domain itself. A record of a run that ended enters nothing (`destroy`).
static RUN_SCOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `RUN_SCOPE`: no lock, a realtime thread reads it.
#[inline]
pub(crate) fn run_scope() -> u64 {
    RUN_SCOPE.load(std::sync::atomic::Ordering::Acquire)
}

fn scope_record(base: u64, heap: *const ()) -> u64 {
    if base == 0 {
        return 0;
    }
    let _kept = crate::zone_alloc::kept();
    let mut scopes = SCOPES.lock().unwrap_or_else(|e| e.into_inner());
    let found = scopes.iter().find(|s| s.base.load(std::sync::atomic::Ordering::Acquire) == base && s.heap == heap).copied();
    let s = found.unwrap_or_else(|| {
        let s: &'static ForeignScope = Box::leak(Box::new(ForeignScope { base: std::sync::atomic::AtomicU64::new(base), heap }));
        scopes.push(s);
        s
    });
    s as *const ForeignScope as u64
}

/// What `foreign_enter` found on the thread, for `foreign_leave`.
#[derive(Clone, Copy)]
pub struct ForeignSaved {
    base: u64,
    heap: *const (),
    entered: bool,
}

impl ForeignSaved {
    const NONE: Self = Self { base: 0, heap: std::ptr::null(), entered: false };

    /// As plain words (a host hook that cannot name this type carries it so).
    pub fn into_words(self) -> [u64; 3] {
        [self.base, self.heap as u64, self.entered as u64]
    }
    pub fn from_words(w: [u64; 3]) -> ForeignSaved {
        ForeignSaved { base: w[0], heap: w[1] as *const (), entered: w[2] != 0 }
    }
}

/// Puts the calling thread (any: a realtime audio thread, a driver's worker) in the domain of
/// `scope` (`foreign_scope`) for a call into its code. A switch of arenas
/// briefly takes their chunk locks. Staying in the same domain takes no lock or allocation.
/// A thread's first call into JIT code sets up its TLS. `foreign_leave` restores nested scopes.
#[inline]
pub fn foreign_enter(scope: u64) -> ForeignSaved {
    enter_foreign_scope(scope, false).unwrap_or(ForeignSaved::NONE)
}

/// An allocator call already in its owner's domain keeps the calling thread's current TLS.
/// An unpublished scope has no code to enter, even when the unit still hosts other domains.
pub(crate) fn enter_foreign_scope(scope: u64, keep_current: bool) -> Option<ForeignSaved> {
    if scope == 0 { return None; }
    let s = unsafe { &*(scope as *const ForeignScope) };
    let base = s.base.load(std::sync::atomic::Ordering::Acquire);
    if base == 0 { return None; }
    if keep_current && crate::zone_alloc::domain::current() == s.heap {
        let slot = crate::jit::tls_block_if_any();
        if slot != 0 && unsafe { *(slot as *const u64) } == base { return Some(ForeignSaved::NONE); }
    }
    crate::jit::fresh_thread();
    let slot = crate::jit::tls_block() as *mut u64;
    let heap = crate::zone_alloc::domain::current();
    unsafe {
        let prev = std::mem::replace(&mut *slot, base);
        if heap != s.heap {
            crate::zone_alloc::domain::restore(s.heap);
        }
        Some(ForeignSaved { base: prev, heap, entered: true })
    }
}

/// Ends the call `foreign_enter` began on this thread.
#[inline]
pub fn foreign_leave(saved: ForeignSaved) {
    if !saved.entered {
        return;
    }
    unsafe {
        *(crate::jit::tls_block() as *mut u64) = saved.base;
        if crate::zone_alloc::domain::current() != saved.heap {
            crate::zone_alloc::domain::restore(saved.heap);
        }
    }
}

/// For Relax std (`__relax_domain_base`): the base a thread it starts inherits.
pub extern "C" fn relax_domain_base() -> u64 {
    current()
}

/// For Relax std (`std::relax::domain`): the id of the app domain the calling thread runs in
/// (0: the compile domain, or a non-HAL program running directly).
pub extern "C" fn relax_domain_id() -> u32 {
    current_app_domain().unwrap_or(0)
}

/// For Relax std (`__relax_domain_enter`): the first thing a started thread does.
pub extern "C" fn relax_domain_enter(base: u64, token: u64) {
    crate::jit::host_boundary("relax_domain_enter", move || {
        let _kept = crate::zone_alloc::kept();
        unsafe {
            let t = crate::domain_threads::data(crate::jit::tls_block());
            if token != 0 { t.registrations.push((base, token)); }
        }
        enter(base);
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
                t.os_id = crate::inspect::threads::self_os_id();
                t.handle = crate::os::thread::current();
                t.waiting = crate::os::thread::waiting_cell();
            }
        }
    })
}

fn register_current(base: u64) -> u64 {
    if base == 0 { return 0; }
    let _kept = crate::zone_alloc::kept();
    let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
    if t.registrations.iter().any(|r| r.0 == base) { return 0; }
    let token = relax_domain_reserve(base);
    if token != 0 {
        t.registrations.push((base, token));
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
                t.os_id = crate::inspect::threads::self_os_id();
                t.handle = crate::os::thread::current();
                t.waiting = crate::os::thread::waiting_cell();
            }
        }
    }
    token
}

static NEXT_THREAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Reserve before OS thread creation: main may return before a child reaches its entry.
pub extern "C" fn relax_domain_reserve(base: u64) -> u64 {
    crate::jit::host_boundary("relax_domain_reserve", move || {
        let token = NEXT_THREAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base && base != 0) {
            d.threads.push(DomainThread::new(token, format!("thread-{token}"), 0, 0));
            return token;
        }
        0
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Callback {
    id: DomainId,
    base: u64,
    started: std::time::Instant,
}

pub(crate) fn callback() -> Option<Callback> {
    let base = current();
    domains().iter().find(|d| d.info.base == base && base != 0).map(|d| Callback { id: d.info.id, base, started: d.started })
}

impl Callback {
    pub(crate) fn domain(self) -> DomainId { self.id }

    pub(crate) fn running(self) -> bool {
        domains().iter().any(|d| d.info.base == self.base && d.started == self.started && !d.cancel && matches!(d.info.state, DomainState::Running))
    }

    /// A host worker may call a domain's wake without becoming a permanent app thread. Reserve
    /// under the teardown lock, reject an outgoing incarnation, and retire its TLS after the call.
    pub(crate) fn call<R>(self, f: impl FnOnce() -> R) -> Option<R> {
        self.invoke(false, f)
    }

    /// Close a producer already owned by this incarnation, including during cooperative stop.
    pub(crate) fn cleanup<R>(self, f: impl FnOnce() -> R) -> Option<R> {
        self.invoke(true, f)
    }

    fn invoke<R>(self, cleanup: bool, f: impl FnOnce() -> R) -> Option<R> {
        let token = {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.base == self.base && d.started == self.started)?;
            if d.info.id == 0 { drop(ds); return crate::jit::guarded(f); }
            if d.reclaiming || !cleanup && (d.cancel || !matches!(d.info.state, DomainState::Running)) { return None; }
            let token = NEXT_THREAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            d.threads.push(DomainThread::new(token, "host callback".into(), crate::inspect::threads::self_os_id(), crate::os::thread::current()));
            token
        };
        // (under a recovery point: a run's end that comes while it is in the program's code ends
        // the call, None, instead of leaving the thread in the ended code with what it holds)
        crate::jit::domain_callback(self.base, token, || crate::jit::guarded(f))
    }
}

pub extern "C" fn relax_domain_name(name: *const u8) {
    crate::jit::host_boundary("relax_domain_name", move || {
        let base = current();
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        let Some((_, token)) = t.registrations.iter().find(|r| r.0 == base) else { return };
        let name = unsafe { std::ffi::CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned();
        if let Some(d) = domains().iter_mut().find(|d| d.info.base == base) {
            if let Some(entry) = d.threads.iter_mut().find(|e| e.token == *token) { entry.name = name; }
        }
    })
}

/// Releases one reservation when a thread finishes its TLS destructors, its spawn fails, or
/// the initializer that reserved it returns. The last release can complete domain teardown.
pub extern "C" fn thread_finished(base: u64, token: u64) {
    crate::jit::host_boundary("thread_finished", move || {
        if token == 0 { return; }
        let id = {
            let mut ds = domains();
            let Some(d) = ds.iter_mut().find(|d| d.info.base == base) else { return };
            d.threads.retain(|e| e.token != token);
            d.info.id
        };
        teardown(id);
        CHANGED.notify_all();
    })
}

/// The offset in a domain block of what `s` names, when its storage is per domain: a static, a
/// writable block, a writable data object (promoted inside an initializer).
fn offset_of(u: &Unit, s: Sym) -> Option<u64> {
    match u.syms.kind(s.id)? {
        SymKind::Static(_) | SymKind::Rw(_) => Some(u.syms.value(s)),
        SymKind::Data(i) => {
            let (start, _, _, mutable) = u.syms.obj_info(i)?;
            mutable.then(|| (start - u.syms.dom0()).wrapping_add(s.off as u64))
        }
        _ => None,
    }
}

/// Access the original bytes under the image lock. Symbol resolution and recursion run
/// after it is released. The domain owns the destination or has stopped its mutators.
/// `fresh_zero`: the destination is fresh zero pages (a new domain's block), so an all-zero image
/// needs no copy (nor a fault of its pages). `initial_meta` spares an all-zero image's comparison
/// the image's own pages, and an image without domain addresses the scan for them.
fn scan_initial(u: &Unit, sym: u32, at: u64, copy: bool, fresh_zero: bool) -> Option<(bool, Vec<(usize, u64)>)> {
    let meta = u.syms.initial_meta(sym);
    let images = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = images.get(&sym)?;
    if meta & crate::syms::INITIAL_ALL_ZERO != 0 {
        if copy {
            if !fresh_zero {
                unsafe { std::ptr::write_bytes(at as *mut u8, 0, bytes.len()) };
            }
            return Some((false, Vec::new()));
        }
        let live = unsafe { std::slice::from_raw_parts(at as *const u8, bytes.len()) };
        return Some((!crate::syms::Syms::is_all_zero(live), Vec::new()));
    }
    let changed = if copy {
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        false
    } else {
        unsafe { std::slice::from_raw_parts(at as *const u8, bytes.len()) != bytes.as_slice() }
    };
    let mut words = Vec::new();
    if meta & crate::syms::INITIAL_NO_DOMAIN_PTR == 0 {
        crate::sandbox::domain_words(u, bytes, |off, word| words.push((off, word)));
    }
    Some((changed, words))
}

/// Writes the initial image of `sym` (and of the writable data it points to) into the block at
/// `base`, its in-block pointers rebased. `seen`: what this call already did.
fn materialize_in(u: &Unit, base: u64, sym: u32, seen: &mut HashSet<u32>, fresh_zero: bool) {
    let Some(own) = offset_of(u, Sym::new(sym)) else { return };
    if !seen.insert(sym) { return; }
    // no declared initializer: a block lowering fills by code when it runs stays zero
    let at = base + own;
    let Some((_, words)) = scan_initial(u, sym, at, true, fresh_zero) else { return };
    for (o, w) in words {
        let Some(t) = crate::syms::domain_target_at(u, w) else { continue };
        if let Some(to) = offset_of(u, t) {
            unsafe { crate::syms::write_ptr(u, at + o as u64, base + to) };
            if !matches!(u.syms.kind(t.id), Some(SymKind::Static(_) | SymKind::Rw(_))) {
                materialize_in(u, base, t.id, seen, fresh_zero);
            }
        }
    }
}

/// The statics of the definitions `ours` takes whose bytes in the compile domain (domain 0) are no
/// longer their initial images, counting the writable blocks and data each points to: how many
/// statics, and every symbol whose bytes differ (`restore_initial` writes them back). A live test
/// session's rerun reads it (harness_live.rs `fresh_statics`). Domain 0's images already hold its
/// own addresses, so no word needs rebasing.
pub(crate) fn changed_statics(u: &Unit, ours: impl Fn(crate::program::DefId) -> bool) -> (usize, Vec<u32>) {
    let ids: Vec<u32> = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let mut seen = HashSet::new();
    let mut syms = Vec::new();
    let mut statics = 0;
    for id in ids {
        if matches!(u.syms.kind(id), Some(SymKind::Static(d)) if ours(d)) && changed_in(u, id, &mut seen, &mut syms) {
            statics += 1;
        }
    }
    (statics, syms)
}

/// `changed_statics` of one symbol and the writable storage its image points to (a static it
/// names is its own entry): whether any of it differs.
fn changed_in(u: &Unit, sym: u32, seen: &mut HashSet<u32>, syms: &mut Vec<u32>) -> bool {
    if !seen.insert(sym) {
        return false;
    }
    let Some(own) = offset_of(u, Sym::new(sym)) else { return false };
    let Some((mut changed, words)) = scan_initial(u, sym, u.syms.dom0() + own, false, false) else { return false };
    if changed {
        syms.push(sym);
    }
    for (_, w) in words {
        let Some(t) = crate::syms::domain_target_at(u, w) else { continue };
        if !matches!(u.syms.kind(t.id), Some(SymKind::Static(_))) {
            changed |= changed_in(u, t.id, seen, syms);
        }
    }
    changed
}

/// Writes the initial images of `syms` (`changed_statics`) back into the compile domain. The
/// caller makes sure no thread runs in it.
pub(crate) fn restore_initial(u: &Unit, syms: &[u32]) {
    for &sym in syms {
        let (Some(own), Ok(bytes)) = (offset_of(u, Sym::new(sym)), initial_bytes(u, sym)) else { continue };
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (u.syms.dom0() + own) as *mut u8, bytes.len()) };
    }
}

/// The threads the domain whose block is at `base` counts on besides the one whose OS id is
/// `but` (a live test session's harness): their names. One reserved and not started yet counts.
pub(crate) fn threads_besides(base: u64, but: u64) -> Vec<String> {
    domains().iter().find(|d| d.info.base == base)
        .map_or_else(Vec::new, |d| d.threads.iter().filter(|t| t.os_id != but).map(|t| t.name.clone()).collect())
}

/// Makes a new domain's block: reserved once (it never moves), holding the initial image of
/// every static laid out so far. Returns its base.
pub fn create(u: &Unit) -> u64 {
    // a wasm32 program's statics are in its window (web32.rs)
    let base = if crate::web32::on() { crate::web32::alloc(BLOCK_SIZE) } else { crate::os::mem::alloc_rw(BLOCK_SIZE) };
    let ids: Vec<u32> = u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).keys().copied().collect();
    let mut seen = HashSet::new();
    // (alloc_rw's block is fresh zero pages; a wasm32 window's may be reused)
    let fresh_zero = !crate::web32::on();
    for id in ids {
        materialize_in(u, base, id, &mut seen, fresh_zero);
    }
    {
        let _kept = crate::zone_alloc::kept();
        BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).push((base, u.syms.dom0()));
    }
    // (a program's signal handler then finds room in the resource table from its first create)
    crate::domain_res::make_room();
    base
}

/// Gives a domain's block back (every thread of the domain is gone).
pub fn destroy(base: u64) {
    unpublish(base);
    release(base);
}

fn unpublish(base: u64) {
    for sc in SCOPES.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let _ = sc.base.compare_exchange(base, 0, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Relaxed);
    }
    forget_tls_keys(base);
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(b, _)| b != base);
}

fn release(base: u64) {
    if crate::web32::on() { crate::web32::free(base, BLOCK_SIZE) } else { crate::os::mem::free(base, BLOCK_SIZE) }
}

/// Copies a newly captured image into this unit's live blocks. Another unit can have an
/// unrelated static at the same offset, including while a live edit runs its proc macros.
pub(crate) fn materialize(u: &Unit, sym: Sym) {
    let blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    for &(base, owner) in blocks.iter() {
        if owner == u.syms.dom0() {
            materialize_in(u, base, sym.id, &mut HashSet::new(), false);
        }
    }
}

/// The live blocks other than domain 0 (tests, inspect).
pub fn blocks() -> Vec<u64> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|&(base, _)| base).collect()
}

// ---------------------------------------------------------------------------------------------
// Apps as domains: load an app's crate graph into the running unit, run its main in a domain.
// ---------------------------------------------------------------------------------------------

/// A domain's id (the host's session id when a host names it: `AppSpec::id`). 0 is the app
/// `makepad run` booted.
pub type DomainId = u32;

/// Where a domain is.
#[derive(Clone, Debug, PartialEq)]
pub enum DomainState {
    /// loading: the phase it is in
    Compiling(String),
    Running,
    /// main panicked (or faulted): the message
    Crashed(String),
    /// main returned (the exit code of `fn main() -> ExitCode`)
    Exited(i32),
    /// `stop` marked it
    Stopped,
}

/// Runs a closure on the calling thread, with whatever the host sets up around it (its
/// capabilities, the launch a HAL session is opened with): the host's hook around the app's `main`.
pub type Around = std::sync::Arc<dyn Fn(&mut dyn FnMut()) + Send + Sync>;

/// The app to start as a domain.
#[derive(Clone, Default)]
pub struct AppSpec {
    /// the cargo package (as `makepad run <package>`)
    pub package: String,
    /// cargo flags (features, ...) as `makepad run <package> <flags>`
    pub cargo_flags: Vec<String>,
    pub units_json: String,
    /// the app's arguments
    pub args: Vec<String>,
    /// A boot invocation's exact argv, including argv[0] and non-UTF8 arguments.
    pub argv: Option<Vec<Vec<u8>>>,
    /// the domain this one is embedded in
    pub parent: Option<DomainId>,
    /// the id the host allocated (its session id); None: the next free one
    pub id: Option<DomainId>,
    /// the host's hook around the app's whole run, on the domain's thread (host-native code,
    /// never JIT code; nothing app-specific)
    pub around: Option<Around>,
}

/// One domain, as `list` / `state` report it.
#[derive(Clone, Debug)]
pub struct DomainInfo {
    pub id: DomainId,
    pub package: String,
    pub parent: Option<DomainId>,
    pub state: DomainState,
    /// the base of its static block
    pub base: u64,
    /// crates of its package graph / shared with the unit already / loaded for it
    pub crates: usize,
    pub reused: usize,
    pub loaded: usize,
    /// the crates loaded for it
    pub new_crates: Vec<String>,
    /// ms from the call of `start` to main being called, split: package graph + build scripts,
    /// loading the new crates, the rest (find main, block, thread)
    pub resolve_ms: f64,
    pub load_ms: f64,
    pub spawn_ms: f64,
    /// ms from `start` to the domain's first frame (None: not yet)
    pub first_frame_ms: Option<f64>,
    pub threads: usize,
    pub thread_names: Vec<String>,
    pub arena_in_use: usize,
    pub arena_committed: usize,
    /// bytes touched in small chunks / in live slots / in large blocks (the arena's detail)
    pub arena_detail: (usize, usize, usize),
    /// address space the heap's regions reserved (a full region makes the heap reserve another)
    pub arena_reserved: usize,
    pub static_committed: u64,
}

/// A thread a domain counts on.
struct DomainThread {
    token: u64,
    name: String,
    os_id: u64,
    /// what `os::thread::kick` takes; 0 until the thread entered
    handle: u64,
    /// `os::thread::waiting_cell`, once it entered
    waiting: usize,
}

impl DomainThread {
    fn new(token: u64, name: String, os_id: u64, handle: u64) -> DomainThread {
        // (a handle here: made on the thread itself)
        DomainThread { token, name, os_id, handle, waiting: if handle != 0 { crate::os::thread::waiting_cell() } else { 0 } }
    }
}

/// The heap and its owner leases keep this context alive. The unit can be retired while native
/// callers still hold blocks, so keep the end flag independently of the unit.
struct ProgramAllocatorCtx {
    alloc: unsafe extern "C" fn(usize, usize, bool) -> *mut u8,
    dealloc: unsafe extern "C" fn(*mut u8, usize, usize),
    path: String,
    heap: std::sync::atomic::AtomicPtr<crate::zone_alloc::domain::Heap>,
    scope: std::sync::atomic::AtomicU64,
    code_ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ProgramAllocatorCtx {
    fn resolve(u: &Unit) -> Result<Option<std::sync::Arc<Self>>, String> {
        let Some(allocator) = u.global_allocator_static() else { return Ok(None) };
        if u.global_allocator().is_none() {
            return Err(format!("cannot resolve global allocator {}", u.prog.def_path(allocator)));
        }
        let entry = |name| {
            u.core_path(&["heap", name])
                .map(|d| u.entry(u.fn_id(crate::jit::FnKey::Inst(d, Vec::new()))) as usize)
                .filter(|addr| *addr != 0)
                .ok_or_else(|| format!("cannot make {name} entry for global allocator {}", u.prog.def_path(allocator)))
        };
        // Each core entry is extern "C" with the corresponding field's signature.
        let alloc = entry("__relax_program_alloc")?;
        let dealloc = entry("__relax_program_dealloc")?;
        Ok(Some(crate::zone_alloc::kept_with(|| unsafe {
            std::sync::Arc::new(Self {
                alloc: std::mem::transmute(alloc),
                dealloc: std::mem::transmute(dealloc),
                path: u.prog.def_path(allocator),
                heap: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
                scope: std::sync::atomic::AtomicU64::new(0),
                code_ended: u.code_ended.clone(),
            })
        })))
    }

    /// Both native trampolines dispatch without locking or allocating on a thread already
    /// in the block's domain. A cross-domain call switches arenas, taking their chunk locks
    /// briefly as a cross-domain free does. The recovery point lets the native op return even
    /// when the run ends inside the allocator.
    fn call<F: FnOnce()>(&self, f: F) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        if self.code_ended.load(Acquire) { return false; }
        unsafe extern "C" fn thunk<F: FnOnce()>(data: *mut u8) {
            if let Some(f) = unsafe { &mut *data.cast::<Option<F>>() }.take() { f(); }
        }
        let mut call = Some(f);
        crate::jit::app_call_scoped(Some(self.scope.load(Acquire)), thunk::<F>, std::ptr::from_mut(&mut call).cast())
    }

    fn checked_alloc(&self, size: usize, align: usize, zeroed: bool, result: impl FnOnce(*mut u8, bool)) -> bool {
        self.call(|| unsafe {
            let p = (self.alloc)(size, align, zeroed);
            let valid = p.is_null() || crate::zone_alloc::domain::heap_owns(self.heap.load(std::sync::atomic::Ordering::Relaxed), p);
            result(p, valid);
        })
    }

    unsafe extern "C" fn alloc(ctx: usize, size: usize, align: usize, zeroed: bool, out: *mut *mut u8) -> bool {
        let ctx = unsafe { &*(ctx as *const Self) };
        ctx.checked_alloc(size, align, zeroed, |p, valid| {
            if !valid {
                unsafe { Self::outside(std::ptr::from_ref(ctx) as usize, p, size, align) };
            }
            unsafe { out.write(p) };
        })
    }

    unsafe extern "C" fn outside(ctx: usize, p: *mut u8, size: usize, align: usize) -> ! {
        let ctx = unsafe { &*(ctx as *const Self) };
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "relax: the program's #[global_allocator] `{}` returned {:#x} ({size} bytes, align {align}), outside the memory its domain owns (its heap, its statics and its tracked mappings): under `makepad run` an allocator must sit on `System`, a static, or tracked anonymous mappings; the process ends", ctx.path, p as usize);
        crate::os::fault::die_by(6)
    }

    unsafe extern "C" fn dealloc(ctx: usize, p: *mut u8, size: usize, align: usize) -> bool {
        let ctx = unsafe { &*(ctx as *const Self) };
        ctx.call(|| unsafe { (ctx.dealloc)(p, size, align) })
    }

    // A probe can expose an untracked source such as native C code, sbrk, a raw syscall,
    // or a file-backed mapping. Every later routed allocation still checks its own block.
    fn probe(&self) -> Result<Option<String>, String> {
        let interrupted = || format!("global allocator `{}` probe interrupted", self.path);
        for (size, align) in [(16, 8), (4096, 8), (4096, 4096), (256 << 10, 8), (4 << 20, 8)] {
            let mut block = std::ptr::null_mut();
            let mut owned = false;
            if !self.checked_alloc(size, align, false, |p, valid| { block = p; owned = valid; }) {
                return Err(interrupted());
            }
            if block.is_null() { continue; }
            // The allocator that made this probe block can free it directly, including on refusal.
            let freed = unsafe { Self::dealloc(std::ptr::from_ref(self) as usize, block, size, align) };
            if !freed { return Err(interrupted()); }
            if !owned {
                return Ok(Some(format!("relax: the program's #[global_allocator] `{}` returned {:#x} for a {size}-byte probe, outside the memory its domain owns (its heap, its statics and its tracked mappings) -- an untracked allocator (such as C code, sbrk, or a raw syscall): allocator routing is off for this domain, so provided crates' run ops use the domain's heap and any buffer freed or resized across the program/loader boundary may corrupt memory or abort", self.path, block as usize)));
            }
        }
        Ok(None)
    }
}

/// Field drop order unregisters the heap and drains owner leases before freeing their context,
/// including if a provided crate unwinds from its teardown hook.
struct ProgramHeap {
    heap: Box<crate::zone_alloc::domain::DomainHeap>,
    allocator: Option<std::sync::Arc<ProgramAllocatorCtx>>,
}

impl ProgramHeap {
    fn new(base: u64, allocator: Option<std::sync::Arc<ProgramAllocatorCtx>>) -> Option<Self> {
        use crate::zone_alloc::domain::{raw, DomainHeap, ProgramAllocator};
        let program = allocator.as_deref().map(|ctx| ProgramAllocator {
            ctx: std::ptr::from_ref(ctx) as usize,
            alloc: ProgramAllocatorCtx::alloc,
            dealloc: ProgramAllocatorCtx::dealloc,
            outside: ProgramAllocatorCtx::outside,
        });
        let heap = crate::zone_alloc::kept_with(|| unsafe { DomainHeap::new(program, (base as usize, BLOCK_SIZE)) })?;
        if let Some(ctx) = &allocator {
            ctx.heap.store(heap.as_ptr().cast_mut(), std::sync::atomic::Ordering::Relaxed);
            ctx.scope.store(scope_record(base, raw(&*heap)), std::sync::atomic::Ordering::Release);
        }
        Some(Self { heap, allocator })
    }

    fn install(self, loading: &Loading, base: u64, probe: bool) -> Result<DomainId, Vec<String>> {
        let allocator = self.allocator.as_ref().filter(|_| probe).cloned();
        {
            let mut ds = domains();
            let d = ds.iter_mut().find(|d| d.info.id == loading.0).expect("loading domain");
            d.info.base = base;
            d.heap = Some(self);
        }
        // Loading keeps the registered heap alive. A lazy probe entry can compile or call
        // native code, so run it outside the domain lock and the compiler owner request.
        if let Some(allocator) = allocator {
            match allocator.probe() {
                Err(error) => return fail(loading.0, vec![error]),
                // Tracked anonymous mappings pass the probe. Only an untracked source
                // takes this fallback, including allocations made inside native C bundles.
                Ok(Some(line)) => {
                    eprintln!("{line}");
                    let ds = domains();
                    if let Some(heap) = ds.iter().find(|d| d.info.id == loading.0).and_then(|d| d.heap.as_ref()) {
                        heap.stop_routing();
                    }
                }
                Ok(None) => {}
            }
        }
        Ok(loading.0)
    }
}

impl std::ops::Deref for ProgramHeap {
    type Target = crate::zone_alloc::domain::DomainHeap;
    fn deref(&self) -> &Self::Target { &self.heap }
}

impl Drop for ProgramHeap {
    fn drop(&mut self) {
        if self.heap.retains_statics_on_drop() {
            // A plain fork child keeps the heap registered, including its allocator entries.
            std::mem::forget(self.allocator.take());
        }
    }
}

struct Domain {
    info: DomainInfo,
    started: std::time::Instant,
    /// the app's argv (argv[0] first); empty: the process's (domain 0)
    args: Vec<Vec<u8>>,
    /// the domain's main thread has returned (its block can go)
    thread_done: bool,
    /// the main's thread token (its row in `threads`; 0: none started)
    main: u64,
    /// the main is parked at a stale fault:
    /// it leaves only at its run's end, so a stop does not wait for it to return
    main_held: bool,
    compiling: bool,
    reclaiming: bool,
    cancel: bool,
    /// the threads that still held the domain when a relaunch could not reuse it were reported
    /// (report_retained: once)
    reported: bool,
    /// the unit whose code it runs (0: not started on one yet)
    unit: usize,
    threads: Vec<DomainThread>,
    heap: Option<ProgramHeap>,
}

/// The argv of the domain whose block is at `base` (None: the process's own).
pub(crate) fn args_of(base: u64) -> Option<Vec<Vec<u8>>> {
    domains().iter().find(|d| d.info.base == base && !d.args.is_empty()).map(|d| d.args.clone())
}

static DOMAINS: Mutex<Vec<Domain>> = Mutex::new(Vec::new());
static CHANGED: relax_session::sync::Condvar = relax_session::sync::Condvar::new();
type Observer = std::sync::Arc<dyn Fn(DomainId, &DomainState) + Send + Sync>;
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

/// The registry lock, held in the kept phase: the registry is process state, so whatever a
/// mutator allocates while holding it (records, names, strings) lands in the kept heap (the
/// program's), whichever phase the calling thread is in. Values built before the lock is taken are copied in with
/// `kept_clone`.
struct Registry {
    guard: relax_session::sync::MutexGuard<'static, Vec<Domain>>,
    _kept: crate::zone_alloc::PhaseGuard,
}
impl std::ops::Deref for Registry {
    type Target = Vec<Domain>;
    fn deref(&self) -> &Vec<Domain> { &self.guard }
}
impl std::ops::DerefMut for Registry {
    fn deref_mut(&mut self) -> &mut Vec<Domain> { &mut self.guard }
}
impl Registry {
    fn wait(self) -> Self {
        let Registry { guard, _kept } = self;
        Registry { guard: CHANGED.wait(guard).unwrap_or_else(|e| e.into_inner()), _kept }
    }
    fn wait_timeout(self, left: std::time::Duration) -> Self {
        let Registry { guard, _kept } = self;
        Registry { guard: CHANGED.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner()).0, _kept }
    }
}
fn domains() -> Registry {
    let kept = crate::zone_alloc::kept();
    Registry { guard: DOMAINS.lock().unwrap_or_else(|e| e.into_inner()), _kept: kept }
}

/// The program thread `os_id` as its domain knows it -- `<package> thread-<n>`, or the name it gave
/// itself -- for a thread the OS names by its creator (Linux: one spawned unnamed takes its
/// creator's name, often the binary's: a deadlock read `makepad.jit-e85 (T41)`). None: no domain
/// has it, or the registry is busy (a reader never waits for it).
pub fn program_thread_name(os_id: u64) -> Option<String> {
    let ds = match DOMAINS.try_lock() {
        Ok(ds) => ds,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    ds.iter().find_map(|d| d.threads.iter().find(|t| t.os_id == os_id && os_id != 0).map(|t| format!("{} {}", d.info.package, t.name)))
}

/// The host's callback for state changes (compiling phases, running, crashed, exited).
pub fn set_observer(f: impl Fn(DomainId, &DomainState) + Send + Sync + 'static) {
    *OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(f));
}

fn set_state(id: DomainId, st: DomainState) {
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.id == id) {
            if x.cancel && matches!(st, DomainState::Compiling(_) | DomainState::Running) { return; }
            x.info.state = st.clone();
        }
    }
    notify_state(id, &st);
}

fn boot_domain(package: &str, base: u64, unit: usize) -> Domain {
    Domain {
        info: DomainInfo { id: 0, package: package.to_string(), parent: None, state: DomainState::Running, base, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_names: Vec::new(), arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
        started: std::time::Instant::now(),
        args: Vec::new(),
        thread_done: false,
        main: 0,
        main_held: false,
        compiling: false, reclaiming: false, cancel: false, reported: false, unit, threads: Vec::new(), heap: None,
    }
}

/// A non-HAL `makepad run` booted `package` in the unit's own domain: domain 0.
pub(crate) fn register_boot(package: &str, base: u64) {
    domains().push(boot_domain(package, base, 0));
    let token = relax_domain_reserve(base);
    relax_domain_enter(base, token);
}

/// Collects pending query diagnostics before a boot host publishes or enters its unit.
pub fn boot_unit_errors(unit: &mut Unit) -> &[String] {
    unit.flush_query_errors(false);
    &unit.errors
}

/// Runs a single-app boot's constructors and main on a guarded program stack. Domain zero and
/// its callback scope remain live for detached threads after main returns or panics.
///
/// # Safety
/// `up` must point to a permanently live unit. The caller must own the boot main thread, and
/// `entry` must be the entry of `main_def` in `root_crate` of that unit.
pub unsafe fn run_boot_entry(
    up: *mut Unit,
    package: &str,
    root_crate: u32,
    main_def: crate::program::DefId,
    entry: u64,
) -> Result<(), String> {
    run_boot_main(up, package, |u| crate::run::main_call(u, main_def, entry),
        |base| crate::sections::run_constructors(up, root_crate, Some(base)))
}

/// Enters a code-only startup snapshot using its ordered constructor and entry slots.
///
/// # Safety
/// The caller owns the boot main thread and keeps the unit and its snapshot code live.
/// The slots must have the constructor, main, and lang-start ABIs of the recorded crate.
pub unsafe fn run_boot_entry_slots(
    up: *mut Unit, package: &str, root_crate: u32, ctor_slots: &[u32],
    main_slot: u32, lang_start_slot: Option<u32>,
) -> Result<(), String> {
    run_boot_main(up, package, |u| {
        for id in ctor_slots.iter().copied().chain([main_slot]).chain(lang_start_slot) {
            if id as usize >= u.fns.len() {
                return Err(format!("invalid boot slot {id} for root crate {root_crate}"));
            }
        }
        let main = u.entry(main_slot);
        Ok(match lang_start_slot { Some(start) => (u.entry(start), main), None => (main, 0) })
    }, |base| {
        for &id in ctor_slots {
            let entry = (&*up).entry(id);
            crate::jit::call_jit_in(up, base, entry, 0)
                .map_err(|p| format!("constructor slot {id} (before main) {}: {}", p.kind, p.message))?;
        }
        Ok(())
    })
}

unsafe fn run_boot_main(
    up: *mut Unit, package: &str,
    prepare: impl FnOnce(&mut Unit) -> Result<(u64, u64), String>,
    constructors: impl FnOnce(u64) -> Result<(), String>,
) -> Result<(), String> {
    let base = (&*up).syms.dom0();
    {
        let mut ds = domains();
        if let Some(d) = ds.iter_mut().find(|d| d.info.id == 0) {
            if d.info.base != base {
                return Err(format!("domain 0 already belongs to {} at {:#x}", d.info.package, d.info.base));
            }
            d.unit = up as usize;
            d.info.state = DomainState::Running;
            d.thread_done = false;
        } else {
            ds.push(boot_domain(package, base, up as usize));
        }
    }
    let token = relax_domain_reserve(base);
    let registration = ThreadRegistration { base, previous: current(), token, _thread: std::marker::PhantomData };
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == 0) {
        d.main = token;
        if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) {
            t.name = format!("boot-main-{package}");
        }
    }
    relax_domain_enter(base, token);
    RUN_SCOPE.store(foreign_scope_of(base), std::sync::atomic::Ordering::Release);
    crate::jit::ensure_altstack();
    crate::jit::MAIN_TID.store(crate::jit::current_thread_id(), std::sync::atomic::Ordering::Relaxed);
    let program = crate::os::program_thread();

    let prepared = crate::owner::call(crate::owner::Class::Program, || {
        let errs = boot_unit_errors(&mut *up);
        if let Some(first) = errs.first() {
            for e in errs { eprintln!("[FAIL] jit-boot: {package} unit error: {e}"); }
            return Err(format!("{package} has {} unit error(s): {first}", errs.len()));
        }
        prepare(&mut *up).inspect_err(|e| eprintln!("[FAIL] jit-boot: {package} main: {e}"))
    });
    let run = |target, arg| {
        constructors(base)
            .inspect_err(|e| eprintln!("[FAIL] jit-boot: {package}: {e}"))?;
        match crate::jit::call_jit_in(up, base, target, arg) {
            Ok(_) => { end(0, DomainState::Exited(0)); Ok(()) }
            Err(p) if p.kind == EXIT_KIND => Ok(()),
            Err(p) => {
                let report = crate::owner::call(crate::owner::Class::Job, || (&*up).report(&p));
                let errs = crate::owner::call(crate::owner::Class::Program, || boot_unit_errors(&mut *up).to_vec());
                eprintln!("[FAIL] jit-boot: {package} main {}: {}\n{report}", p.kind, p.message);
                for e in errs { eprintln!("[FAIL] jit-boot: {package} compile error: {e}"); }
                end(0, DomainState::Crashed(format!("{}: {}", p.kind, p.message)));
                Err(format!("{package} panicked: {} ({})", p.message, p.kind))
            }
        }
    };
    let result = prepared.and_then(|(target, arg)| {
        let mut result = Ok(());
        crate::stack::on_program_stack(crate::jit::program_stack_changed, || result = run(target, arg));
        result
    });
    // Preparation and constructor errors also end the main thread. end keeps its first reason.
    if let Err(e) = &result { end(0, DomainState::Crashed(e.clone())); }
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == 0) { d.thread_done = true; }
    drop(registration);
    program.end_with_thread();
    result
}

/// The domain running on the calling thread presented its first frame (jit.rs `relax_first_present`).
pub(crate) fn first_present() {
    let base = current();
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.base == base && x.info.first_frame_ms.is_none()) {
            x.info.first_frame_ms = Some(x.started.elapsed().as_secs_f64() * 1e3);
            crate::run::domain_present(format!("{} (id {})", x.info.package, x.info.id));
        }
    }
    CHANGED.notify_all();
}

fn snapshot(d: &Domain) -> DomainInfo {
    let mut i = d.info.clone();
    i.threads = d.threads.len();
    i.thread_names = d.threads.iter().map(|t| t.name.clone()).collect();
    (i.arena_in_use, i.arena_committed) = d.heap.as_ref().map_or((0, 0), |h| h.stats());
    i.arena_detail = d.heap.as_ref().map_or((0, 0, 0), |h| { let x = h.detail(); (x.0, x.1, x.2) });
    i.arena_reserved = d.heap.as_ref().map_or(0, |h| h.ranges().map(|r| r.1).sum());
    i
}
fn with_block_memory(mut i: DomainInfo) -> DomainInfo {
    // mincore may walk a large reservation. It needs no domain lock and returns failure if a
    // concurrent teardown removed the mapping; memory inspection is an independent snapshot.
    i.static_committed = if i.base == 0 { 0 } else { block_committed(i.base) };
    i
}
/// Each domain heap's chunk states with resident bytes (`memory`; walks every chunk header).
pub fn heap_states() -> Vec<(DomainId, [usize; 29])> {
    domains().iter().filter_map(|d| Some((d.info.id, d.heap.as_ref()?.states()))).collect()
}

pub fn list() -> Vec<DomainInfo> {
    let snapshots: Vec<_> = domains().iter().map(snapshot).collect();
    snapshots.into_iter().map(with_block_memory).collect()
}

/// The app domain's heap: (requested live bytes, committed bytes), without the block walk of
/// `info` (the flight recorder's 1-s counter).
pub fn app_heap_stats() -> Option<(usize, usize)> {
    let id = crate::run::app_domain()?;
    domains().iter().find(|d| d.info.id == id).and_then(|d| d.heap.as_ref().map(|h| h.stats()))
}

pub fn state(id: DomainId) -> Option<DomainState> {
    domains().iter().find(|d| d.info.id == id).map(|d| d.info.state.clone())
}

/// How long ago domain `id` presented its first frame (`first_present`: a window's frame, or a
/// tray app's first tray); None before it has. No snapshot: the run's window looks every turn.
pub fn presented_ago(id: DomainId) -> Option<std::time::Duration> {
    let d = domains();
    let d = d.iter().find(|d| d.info.id == id)?;
    let at = std::time::Duration::from_secs_f64(d.info.first_frame_ms? / 1e3);
    Some(d.started.elapsed().saturating_sub(at))
}

pub fn info(id: DomainId) -> Option<DomainInfo> {
    let snapshot = domains().iter().find(|d| d.info.id == id).map(snapshot);
    snapshot.map(with_block_memory)
}

/// Waits (up to `timeout`) until domain `id` presented its first frame, or ended: its first frame
/// time in ms since `start`.
pub fn wait_first_frame(id: DomainId, timeout: std::time::Duration) -> Option<f64> {
    let end = std::time::Instant::now() + timeout;
    let mut d = domains();
    loop {
        if crate::run_threads::ending() {
            return None;
        }
        match d.iter().find(|x| x.info.id == id) {
            Some(x) if x.info.first_frame_ms.is_some() => return x.info.first_frame_ms,
            Some(x) if matches!(x.info.state, DomainState::Crashed(_) | DomainState::Exited(_) | DomainState::Stopped) => return None,
            None => return None,
            _ => {}
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        d = d.wait_timeout(left);
    }
}

/// How a domain is to end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    /// through the app's own exit path (the host's window close): not Relax's to do
    Quit,
    /// now
    Kill,
}

/// The HAL already delivered quit (or freed the session). Close admission and
/// retire this run. Its thread registrations are the completion latch: the
/// last TLS exit reclaims the mapping, never a clock or a forced termination.
/// The host may launch a fresh id while this latch is still outstanding.
/// The threads still there now are on their way out (a pool's worker, a thread
/// in its TLS destructors): no report. One that holds the domain when it is
/// wanted again is (report_retained), as is one a run's end leaves (end_run).
pub fn retire(id: DomainId) -> Result<(), String> {
    if id == 0 { return Err("domain 0 is the process's own app".into()); }
    {
        let mut ds = domains();
        let d = ds.iter_mut().find(|d| d.info.id == id).ok_or_else(|| format!("no domain {id}"))?;
        d.cancel = true;
    }
    CHANGED.notify_all();
    teardown(id);
    Ok(())
}

/// A relaunch could not reuse domain `id` (still_owned): the threads that hold its mapping since
/// its stop are reported, once.
pub fn report_retained(id: DomainId) {
    let names = {
        let mut ds = domains();
        let Some(d) = ds.iter_mut().find(|d| d.info.id == id) else { return };
        if std::mem::replace(&mut d.reported, true) { return; }
        d.threads.iter().map(|t| t.name.clone()).collect::<Vec<_>>()
    };
    if !names.is_empty() { report_teardown_threads(id, &names); }
}

/// The app's end at quit: admission closes, its pools and workers are cancelled (`retire`),
/// and this waits for the app's own main to return (its quit handling is done: nothing of the
/// app runs on the caller's heap any more). A worker still alive after that (blocked in I/O the
/// app never cancels) keeps the domain's mapping and is reported; it never holds up the quit.
/// A relaunch uses `retire` and a fresh id instead.
pub fn stop(id: DomainId, _how: Stop) -> Result<(), String> {
    retire(id)?;
    wait_app_thread(id);
    Ok(())
}

/// Until the domain's main has returned and no teardown is under way (or the domain is gone). A
/// main parked at a stale fault returns only at its run's end, which comes after this: it is not waited for.
/// (A quit waited for a main held at a stale access, and the access waited for the run's end: the
/// app ignored SIGTERM, 11-08.)
fn wait_app_thread(id: DomainId) {
    let mut d = domains();
    loop {
        match d.iter().find(|x| x.info.id == id) {
            // (a teardown already under way, started by the last worker's exit, completes first)
            Some(x) if x.reclaiming || !x.thread_done && !x.main_held && (x.compiling || x.info.base != 0) => {}
            _ => return,
        }
        d = d.wait();
    }
}

/// Thread `os_id` parked at a stale fault until its run ends. A domain's stop no longer waits
/// for its main once the main has parked there.
pub(crate) fn held_for_good(os_id: u64) {
    if os_id == 0 { return; }
    let mut ds = domains();
    for d in ds.iter_mut() {
        if d.main != 0 && d.threads.iter().any(|t| t.token == d.main && t.os_id == os_id) {
            d.main_held = true;
        }
    }
    drop(ds);
    CHANGED.notify_all();
}

/// What ending a run found (`end_run`).
#[derive(Debug, Default)]
pub struct RunEnd {
    /// the program's threads there were when it began
    pub threads: usize,
    /// ms from the code's end until the last of them left, or until the grace ran out
    pub ms: f64,
    /// still there when the grace ran out: (domain, name, OS id). Each leaves as soon as it gets
    /// back from whatever native call it is in; its domain's memory waits for it, nothing else does.
    pub left: Vec<(DomainId, String, u64)>,
    /// native frames left behind on the way, by name (jit::abandoned_frames, all runs so far)
    pub abandoned: Vec<(String, u32)>,
    /// threads that called into an ended run with no way out, all runs so far
    pub called_in: u64,
    /// what the run held of the OS, back
    pub released: crate::domain_res::Released,
}

impl RunEnd {
    /// The end's line for the run's ledger, the same on every platform.
    pub fn line(&self) -> String {
        let mut l = format!("run end: {} threads, {:.1} ms", self.threads, self.ms);
        if !self.left.is_empty() {
            let names: Vec<String> = self.left.iter().map(|t| format!("{} (tid {})", t.1, t.2)).collect();
            l += &format!("; left: {}", names.join(", "));
        }
        if !self.abandoned.is_empty() {
            let names: Vec<String> = self.abandoned.iter().map(|t| format!("{} x{}", t.0, t.1)).collect();
            l += &format!("; native frames left behind: {}", names.join(", "));
        }
        if self.called_in != 0 {
            l += &format!("; native threads that called in, held: {}", self.called_in);
        }
        l += &self.released.line();
        l
    }
}

/// Threads that called into a run that ended with no way out (`jit::end_on_fault`): native code the
/// host did not stop first. They stay where they are.
static CALLED_IN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// (signal context)
pub(crate) fn note_called_into_ended_run(_pc: u64) {
    CALLED_IN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

static RUN_END_WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// What wakes the host's own waits a thread of the program can be in: native code a kick does not
/// bring back (its condvar's wait goes on after the signal), which is the host's to wake.
pub fn set_run_end_wake(wake: fn()) {
    let _ = RUN_END_WAKE.set(wake);
}

/// Kicks the threads of the domains on `unit` once: ends the waits they are in. True: some are left.
fn kick_threads(unit: usize) -> bool {
    if let Some(wake) = RUN_END_WAKE.get() {
        wake();
    }
    let me = crate::os::thread::current();
    let mut any = false;
    for d in domains().iter().filter(|d| d.unit == unit && d.info.id != 0) {
        for t in &d.threads {
            any = true;
            if t.handle != 0 && t.handle != me {
                crate::os::thread::end_kick(t.handle, t.waiting);
            }
        }
    }
    any
}

/// Ends a run: every thread of every app domain on unit `up` ends, whatever it is doing, and its
/// domain's memory goes with the last of them (`teardown`).
///
/// The code goes first (`Unit::end_code`): a thread in it faults at its next instruction and leaves
/// (`jit::end_on_fault`). A thread in native code is left alone there, holding what it holds, and
/// faults when it gets back: no native frame above the fault is cut off. A kick ends the wait of a
/// thread blocked in a system call (EINTR); the system call's return is the way back. So a thread
/// ends with nothing of the runtime's on it, and the only memory its frames could have locked is
/// the domain's own, which goes with it.
///
/// A thread that does not leave within `grace` (a native wait nobody ends) does not hold up the
/// caller: it is named and kicked on until it goes.
///
/// `up` null: the run's boot ended before its unit was in (its build failed), so it has no code
/// and no program threads; nothing is ended.
pub fn end_run(up: *mut Unit, grace: std::time::Duration) -> RunEnd {
    let unit = up as usize;
    let (threads, bases) = {
        let mut ds = domains();
        let mut n = 0;
        let mut bases = Vec::new();
        for d in ds.iter_mut().filter(|d| d.unit == unit && d.info.id != 0) {
            d.cancel = true;
            n += d.threads.len();
            if d.info.base != 0 {
                bases.push(d.info.base);
            }
        }
        (n, bases)
    };
    note_ending(&bases, true);
    CHANGED.notify_all();
    let start = std::time::Instant::now();
    // (first: from here a signal, a fork or a thread's exit calls nothing of the run's)
    let callbacks = crate::domain_res::take_back_callbacks(&bases);
    if !up.is_null() {
        unsafe { (*up).end_code() };
    }
    let mut backoff = std::time::Duration::from_millis(1);
    let end = |left, ms| RunEnd {
        threads,
        ms,
        left,
        abandoned: crate::jit::abandoned_frames(),
        called_in: CALLED_IN.load(std::sync::atomic::Ordering::Relaxed),
        released: crate::domain_res::Released { callbacks, ..crate::domain_res::give_back_run(&bases) },
    };
    loop {
        let spent = start.elapsed();
        let any = kick_threads(unit) | crate::jit::kick_app_callers(&bases);
        let ds = domains();
        if !any && !ds.iter().any(|d| d.unit == unit && d.info.id != 0 && (d.reclaiming || d.compiling)) {
            drop(ds);
            note_ending(&bases, false);
            return end(Vec::new(), start.elapsed().as_secs_f64() * 1e3);
        }
        if spent >= grace {
            let left: Vec<_> = ds
                .iter()
                .filter(|d| d.unit == unit && d.info.id != 0)
                .flat_map(|d| d.threads.iter().map(|t| (d.info.id, t.name.clone(), t.os_id)))
                .collect();
            drop(ds);
            for id in left.iter().map(|l| l.0).collect::<HashSet<_>>() {
                let names: Vec<String> = left.iter().filter(|l| l.0 == id).map(|l| l.1.clone()).collect();
                report_teardown_threads(id, &names);
            }
            let end = end(left, spent.as_secs_f64() * 1e3);
            keep_kicking(unit, bases);
            return end;
        }
        drop(ds.wait_timeout(backoff.min(grace - spent)));
        backoff = (backoff * 2).min(std::time::Duration::from_millis(50));
    }
}

/// Kicks the threads a run's end left until the last has gone, on a thread of its own.
fn keep_kicking(unit: usize, bases: Vec<u64>) {
    let _kept = crate::zone_alloc::kept();
    let _ = std::thread::Builder::new().name("run-end-left".into()).spawn(move || {
        while kick_threads(unit) | crate::jit::kick_app_callers(&bases) {
            drop(domains().wait_timeout(std::time::Duration::from_secs(1)));
        }
        note_ending(&bases, false);
    });
}

/// The domain blocks of the runs ending now, for the fault handler (no lock there). A block stays
/// in here until the last thread of its run has gone, so no later run can have its address.
static ENDING: [std::sync::atomic::AtomicU64; 64] = [const { std::sync::atomic::AtomicU64::new(0) }; 64];

fn note_ending(bases: &[u64], ending: bool) {
    use std::sync::atomic::Ordering::AcqRel;
    for &b in bases {
        let (from, to) = if ending { (0, b) } else { (b, 0) };
        // (none free: more domains than ever ran at once; a fault on such a thread is fatal as ever)
        let _ = ENDING.iter().find(|s| s.compare_exchange(from, to, AcqRel, std::sync::atomic::Ordering::Relaxed).is_ok());
    }
}

/// Is the calling thread in a run that is ending? (a fault handler may ask)
pub(crate) fn current_is_ending() -> bool {
    use std::sync::atomic::Ordering::Acquire;
    let b = crate::jit::tls_block_if_any();
    if b == 0 {
        return false;
    }
    let base = unsafe { *(b as *const u64) };
    base != 0 && ENDING.iter().any(|s| s.load(Acquire) == base)
}

/// Close admission to app callbacks before the host cancels its producers and joins threads.
pub fn begin_stop(id: DomainId) {
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id && id != 0) { d.cancel = true; }
    CHANGED.notify_all();
}

/// JIT-channel integration point: a teardown record, never an app failure.
/// Thread ids disambiguate repeated or OS-truncated names across incarnations.
pub fn report_teardown_threads(domain: DomainId, names: &[String]) {
    let threads = domains().iter().find(|d| d.info.id == domain)
        .map(|d| d.threads.iter().map(|t| (t.name.clone(), t.os_id)).collect::<Vec<_>>())
        .unwrap_or_default();
    if threads.is_empty() { return; }
    eprintln!("relax domain: {domain}: retaining mapping until thread exit: {}", names.join(", "));
    crate::inspect::say_teardown_threads(domain, &threads);
}

static FREED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn freed_by_teardown() -> u64 { FREED.load(std::sync::atomic::Ordering::Relaxed) }

fn notify_state(id: DomainId, state: &DomainState) {
    CHANGED.notify_all();
    // Closing a parent may join its children, whose teardown also notifies this observer.
    // No registry lock may span that callback.
    let observer = OBSERVER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(f) = observer { f(id, state); }
}

fn teardown(id: DomainId) {
    let mut ds = domains();
    let Some(d) = ds.iter_mut().find(|d| d.info.id == id) else { return };
    if id == 0 || d.compiling || !d.threads.is_empty() { return; }
    if d.reclaiming || d.thread_done && d.info.base == 0 { return; }
    d.reclaiming = true;
    let base = std::mem::take(&mut d.info.base);
    let heap = d.heap.take();
    let args = std::mem::take(&mut d.args);
    let threads = std::mem::take(&mut d.threads);
    let crates = std::mem::take(&mut d.info.new_crates);
    drop(ds);
    // Unmapping and dropping tables can take time. Registry readers (including the UI) must
    // not wait behind those operations, and stop must not report completion ahead of them.
    // An address the heap owns must stay mapped until the heap is unregistered and its
    // owner leases have drained. Otherwise a loader free could reach a reused static address.
    let mut freed = 0;
    if base != 0 {
        unpublish(base);
    }
    let ranges = heap.as_ref().map(|heap| heap.ranges().collect::<Vec<_>>()).unwrap_or_default();
    let mapped = heap.as_ref().map(|heap| heap.mapped_ranges()).unwrap_or_default();
    if let Some(heap) = heap.as_ref() {
        for &(base, size) in ranges.iter().chain(&mapped) {
            crate::run_end::heap_goes(base..base + size);
            crate::inspect::heap::forget_range(base, size);
        }
        freed += (heap.stats().1 + heap.metadata_bytes()) as u64;
        freed += mapped.iter().map(|&(_, size)| size as u64).sum::<u64>();
    }
    if base != 0 {
        crate::run_end::heap_goes(base as usize..base as usize + BLOCK_SIZE);
    }
    // A plain fork child keeps inherited PA heaps registered, including their static ranges.
    let retain_statics = heap.as_ref().is_some_and(|h| h.retains_statics_on_drop());
    drop(heap);
    if base != 0 && !retain_statics {
        freed += block_committed(base);
        release(base);
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    for (base, size) in ranges.into_iter().chain(mapped) {
        crate::run_end::leftovers::heap_gone(base, size);
    }
    drop((args, threads, crates));
    // The process heap keeps what the domain's threads freed in their malloc arenas (free but
    // held, growing every cycle): hand it back before the stop completes.
    crate::memstat::trim();
    let mut ds = domains();
    let d = ds.iter_mut().find(|d| d.info.id == id).expect("reclaiming domain");
    d.thread_done = true;
    if matches!(d.info.state, DomainState::Compiling(_) | DomainState::Running) || d.cancel && !matches!(d.info.state, DomainState::Exited(_) | DomainState::Crashed(_)) {
        d.info.state = DomainState::Stopped;
    }
    let state = d.info.state.clone();
    FREED.fetch_add(freed, std::sync::atomic::Ordering::Relaxed);
    drop(ds);
    notify_state(id, &state);
    // A replacement must not start until the outgoing run's final observer returned. The
    // observer carries this id; delivering it later could close the replacement's HAL session.
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id) { d.reclaiming = false; }
    CHANGED.notify_all();
}

pub(crate) fn cancelled(id: DomainId) -> bool { domains().iter().find(|d| d.info.id == id).is_some_and(|d| d.cancel) }
pub(crate) fn compile_phase(id: DomainId, phase: &str) -> Result<(), String> {
    if cancelled(id) { return Err("domain compilation cancelled".into()); }
    set_state(id, DomainState::Compiling(phase.into()));
    if cancelled(id) { return Err("domain compilation cancelled".into()); }
    Ok(())
}

// Keys are domain-local records, not OS keys that survive each restart. Domain 0 also owns
// keys for native callback threads; every ThreadData holds only its own values.
/// Per key: its destructor and whether it is late (domain_threads::key_create).
static TLS_KEYS: Mutex<Vec<(u64, Vec<Option<(usize, bool)>>)>> = Mutex::new(Vec::new());
pub(crate) fn tls_key_create(base: u64, dtor: usize, late: bool) -> u32 {
    let _kept = crate::zone_alloc::kept();
    let mut keys = TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match keys.iter().position(|k| k.0 == base) {
        Some(i) => i,
        None => { keys.push((base, Vec::new())); keys.len() - 1 }
    };
    let values = &mut keys[i].1;
    let key = values.len() as u32;
    values.push(Some((dtor, late)));
    key
}
pub(crate) fn tls_key_delete(base: u64, key: u32) {
    let mut keys = TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, values)) = keys.iter_mut().find(|k| k.0 == base) {
        if let Some(k) = values.get_mut(key as usize) { *k = None; }
    }
}
pub(crate) fn tls_destructor(base: u64, key: u32) -> Option<(usize, bool)> {
    TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|k| k.0 == base)?.1.get(key as usize).copied().flatten()
}
pub(crate) fn forget_tls_keys(base: u64) {
    TLS_KEYS.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| k.0 != base);
}

// ---- crate identity

/// Crates of the unit by identity: what loaded them (the boot, a domain start) recorded.
static LOADED: Mutex<Vec<(u64, u32, String, Vec<String>, String)>> = Mutex::new(Vec::new());

/// What makes two crates of two package graphs the same compiled crate: name, source file, edition,
/// cfg set (features and the build script's cfgs), the env!() environment (build script output
/// included), the proc-macro flag, and, by extern name, the identities of its dependencies.
/// Per crate of `g`, in `order` (every crate after its dependencies).
pub(crate) fn identities(g: &crate::unitgraph::Graph, cfgs: &[crate::cfg::CfgSet], order: &[usize]) -> Vec<u64> {
    use std::hash::{Hash, Hasher};
    let mut out = vec![0u64; g.crates.len()];
    for &ci in order {
        let c = &g.crates[ci];
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (&c.name, &c.src_path, c.edition, c.proc_macro).hash(&mut h);
        let mut set = cfgs[ci].set.clone();
        set.sort_unstable();
        set.hash(&mut h);
        let mut env = g.env[ci].clone();
        env.sort_unstable();
        env.hash(&mut h);
        for (d, ext) in &c.deps {
            (ext, out.get(*d).copied().unwrap_or(0)).hash(&mut h);
        }
        out[ci] = h.finish();
    }
    out
}

pub(crate) fn record_loaded(ident: u64, krate: u32, c: &crate::crates::CrateUnit, cfg: &crate::cfg::CfgSet) {
    // the record is process state (see `Registry`): all of it is built in the kept heap
    let _kept = crate::zone_alloc::kept();
    let mut set = cfg.set.clone();
    set.sort_unstable();
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    loaded.retain(|x| x.0 != ident);
    loaded.push((ident, krate, c.name.clone(), set, c.src_path.clone()));
}

/// Why a crate of the app's graph is loaded again when the unit has one of its name: the cfg
/// entries (features) that differ, a different source, or else a dependency (or env) that does.
fn namesake_diff(c: &crate::crates::CrateUnit, cfg: &crate::cfg::CfgSet) -> Option<String> {
    let mut set = cfg.set.clone();
    set.sort_unstable();
    let l = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    let other = l.iter().rev().find(|x| x.2 == c.name)?;
    if other.4 != c.src_path {
        return Some(format!("{}: source {} vs {}", c.name, c.src_path, other.4));
    }
    let plus: Vec<&String> = set.iter().filter(|x| !other.3.contains(x)).collect();
    let minus: Vec<&String> = other.3.iter().filter(|x| !set.contains(x)).collect();
    if plus.is_empty() && minus.is_empty() {
        return Some(format!("{}: same cfg, a dependency or its env differs", c.name));
    }
    let f = |v: Vec<&String>| v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(" ");
    Some(format!("{}: cfg +[{}] -[{}]", c.name, f(plus), f(minus)))
}

fn lookup_loaded(ident: u64) -> Option<u32> {
    LOADED.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|x| x.0 == ident).map(|x| x.1)
}

// ---- measurements

/// (resident set, proportional set) of the process in KB. Linux: /proc (statm, smaps_rollup);
/// macOS: the resident size and, as the proportional figure, the physical footprint (task_info,
/// what Activity Monitor shows); 0 where neither exists.
pub fn process_memory_kb() -> (u64, u64) {
    let rss = crate::memstat::resident() / 1024;
    let pss = std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("Pss:")).and_then(|l| l.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok())))
        .or_else(|| crate::memstat::footprint().map(|b| b / 1024))
        .unwrap_or(0);
    (rss, pss)
}

/// Where the process's memory sits, for the stop report: glibc malloc (in use / free but held /
/// mmapped), thread count, and the proportional set by mapping kind (the biggest ones).
pub fn process_breakdown() -> String {
    let mut out = String::new();
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct MallInfo2 { arena: usize, ordblks: usize, smblks: usize, hblks: usize, hblkhd: usize, usmblks: usize, fsmblks: usize, uordblks: usize, fordblks: usize, keepcost: usize }
        extern "C" { fn mallinfo2() -> MallInfo2; }
        let m = unsafe { mallinfo2() };
        let kb = |x: usize| x / 1024;
        out.push_str(&format!("malloc_kb: arena={} in_use={} free_held={} mmapped={} | ", kb(m.arena), kb(m.uordblks), kb(m.fordblks), kb(m.hblkhd)));
        let (cc, cl, _) = crate::zone_alloc::compiler_stats();
        let (touched, slots, large, _) = crate::zone_alloc::compiler_detail();
        out.push_str(&format!("compiler_zone_kb: committed={} live={} small_touched={} small_slots={} large={} | ", cc / 1024, cl / 1024, touched / 1024, slots / 1024, large / 1024));
        let up = crate::run::running_unit();
        if !up.is_null() {
            let u = unsafe { &*up };
            out.push_str(&format!("unit: fns={} bodies={} consts={} statics={} body_deps={} files={} crates={} | ", u.fns.len(), u.bodies.len(), u.consts.len(), u.statics.len(), u.body_deps.len(), u.prog.files.len(), u.prog.crates.len()));
        }
        let threads = std::fs::read_to_string("/proc/self/status").ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("Threads:")).and_then(|l| l.split_whitespace().nth(1).map(str::to_string)))
            .unwrap_or_default();
        let roll = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap_or_default();
        let field = |n: &str| roll.lines().find(|l| l.starts_with(n)).and_then(|l| l.split_whitespace().nth(1).map(str::to_string)).unwrap_or_default();
        out.push_str(&format!("threads={threads} anon_kb={} file_rss_kb={} | pss_kb/size_kb x count by mapping: ", field("Anonymous:"), field("Rss:").parse::<u64>().unwrap_or(0).saturating_sub(field("Anonymous:").parse::<u64>().unwrap_or(0))));
        if let Ok(smaps) = std::fs::read_to_string("/proc/self/smaps") {
            let mut by: std::collections::HashMap<String, (u64, u64, u32)> = Default::default();
            let mut cur = String::new();
            // the unnamed anonymous regions (malloc arenas, thread stacks): size/resident kB, biggest resident first
            let mut anon: Vec<(u64, u64, String)> = Vec::new();
            let mut cur_size = 0u64;
            let mut cur_range = String::new();
            for l in smaps.lines() {
                let first = l.split_whitespace().next().unwrap_or("");
                if first.contains('-') && !first.ends_with(':') {
                    let mut it = l.split_whitespace();
                    let range = it.next().unwrap_or("");
                    let name = it.nth(4).unwrap_or("[anon]");
                    let (a, b) = range.split_once('-').unwrap_or(("0", "0"));
                    let size = u64::from_str_radix(b, 16).unwrap_or(0).saturating_sub(u64::from_str_radix(a, 16).unwrap_or(0)) / 1024;
                    cur = name.rsplit('/').next().unwrap_or(name).to_string();
                    cur_size = size;
                    cur_range = range.to_string();
                    let e = by.entry(cur.clone()).or_default();
                    e.1 += size;
                    e.2 += 1;
                } else if let Some(v) = l.strip_prefix("Pss:") {
                    let pss: u64 = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    by.entry(cur.clone()).or_default().0 += pss;
                } else if let Some(v) = l.strip_prefix("Rss:") {
                    let rss: u64 = v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
                    if cur == "[anon]" && rss >= 1024 { anon.push((rss, cur_size, cur_range.clone())); }
                }
            }
            let mut v: Vec<_> = by.into_iter().collect();
            v.sort_unstable_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
            for (n, (pss, size, count)) in v.into_iter().take(8) {
                out.push_str(&format!("{n}={pss}/{size}x{count} "));
            }
            anon.sort_by(|a, b| b.0.cmp(&a.0));
            out.push_str("| anon regions rss/size: ");
            for (rss, size, range) in anon.iter().take(24) { out.push_str(&format!("{rss}/{size}@{} ", range.split('-').next().unwrap_or(""))); }
        }
    }
    // elsewhere the OS's own figures (macOS: physical footprint, compressed, malloc zones)
    #[cfg(not(target_os = "linux"))]
    {
        out.push_str(&crate::memstat::process_rss().2);
    }
    out
}

/// Bytes resident on Unix (mincore), or committed on Windows (VirtualQuery).
pub fn block_committed(base: u64) -> u64 {
    if base == 0 { return 0; }
    #[cfg(unix)]
    {
        extern "C" {
            fn getpagesize() -> i32;
            fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32;
        }
        let page = unsafe { getpagesize() } as usize;
        let mut v = vec![0u8; BLOCK_SIZE / page];
        if unsafe { mincore(base as *mut u8, BLOCK_SIZE, v.as_mut_ptr()) } == 0 {
            return v.iter().filter(|b| **b & 1 != 0).count() as u64 * page as u64;
        }
    }
    #[cfg(windows)]
    {
        use crate::os::win32::{MemoryBasicInformation, VirtualQuery};
        let (mut at, end) = (base as usize, base as usize + BLOCK_SIZE);
        let mut committed = 0;
        while at < end {
            let mut info: MemoryBasicInformation = unsafe { std::mem::zeroed() };
            if unsafe { VirtualQuery(at as *const u8, &mut info, std::mem::size_of::<MemoryBasicInformation>()) } == 0 { break; }
            let next = (info.base as usize).saturating_add(info.region_size).min(end);
            if next <= at { break; }
            if info.state == crate::os::win32::MEM_COMMIT { committed += next - at; }
            at = next;
        }
        return committed as u64;
    }
    #[cfg(not(windows))]
    { let _ = base; 0 }
}

// ---- start

fn fail(id: DomainId, e: Vec<String>) -> Result<DomainId, Vec<String>> {
    if crate::run_state::observed() && !cancelled(id) {
        for error in &e { crate::run_state::diagnostic(Some(id), crate::diag::from_legacy(error, "run")); }
    }
    if cancelled(id) { set_state(id, DomainState::Stopped); return Ok(id); }
    else { set_state(id, DomainState::Crashed(e.first().cloned().unwrap_or_default())); }
    // The host can read these after the loader's compiler-thread guard has ended.
    Err(crate::zone_alloc::kept_clone(&e))
}

/// Starts an app as a domain of the running unit `up` (the `makepad run` unit, or any unit that
/// was set up as one): resolves its package with the code `makepad run` uses, loads the crates the
/// unit does not have yet (a crate is shared when its identity matches: `identities`), makes the
/// domain's static block, and runs the app's `main` on a thread of its own in that domain.
/// Returns once main is called; progress and the end are reported through `state` / the observer.
/// Host-native and privileged: only the host calls it.
pub fn start(up: *mut Unit, spec: AppSpec) -> Result<DomainId, Vec<String>> {
    let id = prepare(&spec)?;
    start_prepared(up, spec, id)
}

/// Registration is synchronous, so HAL stop cannot race ahead of the loader's first instruction.
pub fn prepare(spec: &AppSpec) -> Result<DomainId, Vec<String>> {
    let t0 = std::time::Instant::now();
    let id = {
        let mut d = domains();
        let id = spec.id.unwrap_or_else(|| d.iter().map(|x| x.info.id + 1).max().unwrap_or(1));
        // a relaunch starts the app again under its id: the ended run's record and block go
        if let Some(k) = d.iter().position(|x| x.info.id == id) {
            let old = &d[k];
            if id == 0 || old.compiling || old.reclaiming || !old.threads.is_empty() || old.info.base != 0 {
                return Err(vec![format!("domain {id} still owns its previous run ({})", owner_of(old))]);
            }
            d.remove(k);
        }
        d.push(Domain {
            info: DomainInfo { id, package: spec.package.clone(), parent: spec.parent, state: DomainState::Compiling("package graph".into()), base: 0, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_names: Vec::new(), arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
            started: t0,
            args: spec.argv.clone().unwrap_or_else(|| std::iter::once(spec.package.clone().into_bytes()).chain(spec.args.iter().map(|a| a.clone().into_bytes())).collect()),
            thread_done: false,
            main: 0,
            main_held: false,
            compiling: true, reclaiming: false, cancel: false, reported: false, threads: Vec::new(), unit: 0, heap: None,
        });
        id
    };
    Ok(id)
}

/// What a domain's previous run still holds, for the refusal to start it again.
fn owner_of(d: &Domain) -> String {
    let mut held = Vec::new();
    if d.compiling { held.push("its loader is still compiling".to_string()); }
    if d.reclaiming { held.push("its teardown is still running".to_string()); }
    if !d.threads.is_empty() {
        let names = d.threads.iter().take(8).map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ");
        held.push(format!("{} threads still alive: {names}", d.threads.len()));
    }
    if held.is_empty() && d.info.base != 0 { held.push(format!("its memory is not reclaimed yet ({:?})", d.info.state)); }
    held.join("; ")
}

/// Why `id`'s previous run cannot hand over to a new one yet (None: it can, or there is none).
pub fn still_owned(id: DomainId) -> Option<String> {
    let d = domains();
    let old = d.iter().find(|x| x.info.id == id)?;
    (old.compiling || old.reclaiming || !old.threads.is_empty() || old.info.base != 0).then(|| owner_of(old))
}

pub fn loading_failed(id: DomainId, message: &str) {
    let _loading = Loading(id);
    let _ = fail(id, vec![message.into()]);
}
struct Loading(DomainId);
impl Drop for Loading {
    fn drop(&mut self) {
        if let Some(d) = domains().iter_mut().find(|d| d.info.id == self.0) { d.compiling = false; }
        teardown(self.0);
        CHANGED.notify_all();
    }
}

fn start_prepared(up: *mut Unit, spec: AppSpec, id: DomainId) -> Result<DomainId, Vec<String>> {
    // a loader is a compile job: it waits outside the compiler phase while an allocator swap or
    // a fork holds the job gate
    let _job = crate::jit::compile_job();
    let _z = crate::zone_alloc::compiler_thread();
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} start_prepared at t={:.1} ms", crate::clock::ms_since_start()); }
    let loading = Loading(id);
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id) { d.unit = up as usize; }
    let t0 = std::time::Instant::now();
    // The app's first start takes the boot's resolved package (same process, same instant). Taken
    // before anything can end this start, so a relaunch always resolves its own.
    let boot_resolved = if crate::run::app_domain() == Some(id) { crate::run::take_boot_resolved() } else { None };
    if cancelled(id) { return Ok(id); }
    set_state(id, DomainState::Compiling("package graph".into()));
    let sess = unsafe { crate::jit::unit_session(up) };
    let workspace = crate::run::workspace_dir();
    let target_dir = crate::dirs::relax_dir().display().to_string();
    let std_dir = crate::std_dir();
    let from_boot = boot_resolved.is_some();
    let resolved = match boot_resolved {
        Some(r) => r,
        None => match crate::run::resolve_package(&sess, &workspace, &spec.package, &spec.cargo_flags, &spec.units_json, &target_dir, &std_dir, crate::run::ResolveFor::Domain(id), false) {
            Ok(r) => r,
            Err(crate::run::ResolveError::ProvidedChanged(change)) => {
                set_state(id, DomainState::Stopped);
                crate::reload::host::offer_provided(change, Some(id));
                return Ok(id);
            }
            Err(crate::run::ResolveError::Failed(e)) => return fail(id, vec![e]),
        },
    };
    let resolve_ms = t0.elapsed().as_secs_f64() * 1e3;
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} resolved at t={:.1} ms ({resolve_ms:.1} ms)", crate::clock::ms_since_start()); }
    if compile_phase(id, "loading crates").is_err() { return Ok(id); }
    let crate::run::Resolved { g, order, cfgs, live_inputs, .. } = resolved;
    let idents = identities(&g, &cfgs, &order);
    let t1 = std::time::Instant::now();
    let upn = up as usize;
    let loaded = unsafe { load_graph(up, &g, &order, &cfgs, &idents, id, !from_boot) };
    let (root, n_reused, new_names) = match loaded {
        Ok(x) => x,
        Err(e) => return fail(id, e),
    };
    crate::run_state::emit(crate::run_state::Event::Warm { domain: Some(id), warm: new_names.is_empty() });
    let load_ms = t1.elapsed().as_secs_f64() * 1e3;
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} loaded ({load_ms:.1} ms) at t={:.1} ms", crate::clock::ms_since_start()); }
    if compile_phase(id, "link").is_err() { return Ok(id); }
    let t2 = std::time::Instant::now();
    // the libraries the new crates link; the native library's callbacks are the fns of the
    // domain's crates (its root and what that depends on)
    let linked = {
        let read = crate::jit::front_read("domain link");
        let (prog, _) = read.unit(up);
        crate::run::link_libraries(prog, &g.link_libs, &g.link_search, g.native.as_ref(), Some(&domain_crates(prog, root)))
    };
    let (_, missing, callbacks) = match linked {
        Ok(linked) => linked,
        Err(error) => {
            eprintln!("relax domain: {error}");
            return fail(id, vec![error]);
        }
    };
    let t_linked = std::time::Instant::now();
    if let Err(error) = crate::owner::call(crate::owner::Class::Program, || crate::run::bind_native_callbacks(unsafe { &*(upn as *const Unit) }, &callbacks, Some(id))) {
        eprintln!("relax domain: {error}");
        return fail(id, vec![error]);
    }
    if !missing.is_empty() && crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax domain: libraries not found: {:?}", missing);
    }
    // the macro world only the load needed goes again (hot reload and later loads rebuild it)
    if crate::pmhost::free_world() {
        let _ = crate::run_threads::spawn("run-trim", crate::memstat::trim);
    }
    if compile_phase(id, "main").is_err() { return Ok(id); }
    let t_bound = std::time::Instant::now();
    let mut t_main = t_bound;
    let prepared = crate::owner::call(crate::owner::Class::Program, || unsafe {
        if cancelled(id) { return Err("domain compilation cancelled".into()); }
        let u = &mut *(upn as *mut Unit);
        if crate::run::app_domain() == Some(id) { crate::layout::set_root_crate(root); }
        let main_def = crate::run::find_main(&u.prog, root).ok_or_else(|| format!("no `fn main` at the root of {}", spec.package))?;
        let fid = u.fn_id(crate::jit::FnKey::Inst(main_def, Vec::new()));
        crate::wasm_export::entry(u.wasm_export_id, fid);
        let entry = u.entry(fid);
        let (target, arg) = crate::run::main_call(u, main_def, entry)?;
        // Hosted domains share the unit's allocator shim. A different allocator in the hosted
        // package is already ignored by its JIT code.
        let allocator = ProgramAllocatorCtx::resolve(u)?;
        // Only a run op (`#[relax_api(run)]`) allocates in the program's heap, so only a program
        // that binds a crate with one is probed, or ever routes to its allocator. Any other
        // program, with whatever allocator, runs as it does without provided crates, and its
        // allocator shims check nothing (Unit::routes_allocator).
        let probe = u.routes_allocator;
        t_main = std::time::Instant::now();
        Ok::<_, String>((target, arg, create(u), allocator, probe))
    });
    if crate::preload::trace() {
        let ms = |a: std::time::Instant, b: std::time::Instant| b.saturating_duration_since(a).as_secs_f64() * 1e3;
        eprintln!("boot-trace: domain {id} main prepared at t={:.1} ms (libraries {:.1}, callbacks {:.1}, main {:.1}, statics {:.1} ms)", crate::clock::ms_since_start(),
            ms(t2, t_linked), ms(t_linked, t_bound), ms(t_bound, t_main), ms(t_main, std::time::Instant::now()));
    }
    let (target, arg, base, allocator, probe) = match prepared {
        Ok(x) => x,
        Err(e) => return fail(id, vec![e]),
    };
    // the domain's arena is program memory: the kept heap
    let heap = match ProgramHeap::new(base, allocator.filter(|_| probe)) {
        Some(h) => h,
        None => { destroy(base); return fail(id, vec!["reserving domain heap".into()]); }
    };
    heap.install(&loading, base, probe)?;
    {
        let mut d = domains();
        if let Some(x) = d.iter_mut().find(|x| x.info.id == id) {
            x.info.crates = g.crates.len();
            x.info.reused = n_reused;
            x.info.loaded = new_names.len();
            x.info.new_crates = crate::zone_alloc::kept_clone(&new_names);
            x.info.resolve_ms = resolve_ms;
            x.info.load_ms = load_ms;
            x.info.spawn_ms = t2.elapsed().as_secs_f64() * 1e3;
        }
    }
    if cancelled(id) { return Ok(id); }
    if crate::run::app_domain() == Some(id) {
        crate::reload::domain_loaded(live_inputs.map(crate::reload::PendingInputs::finish));
        // a restarted run's app is in, its state handed over: the restart completed
        crate::hot_failure::restored();
    }
    // the domain's main thread (its name, its handle) is process state
    if crate::preload::trace() { eprintln!("boot-trace: domain {id} launching at t={:.1} ms", crate::clock::ms_since_start()); }
    let launched = crate::zone_alloc::kept_with(|| launch_main(upn, id, base, target, arg, Some(root), &spec.package, spec.around.clone()));
    if let Err(e) = launched {
        return fail(id, vec![e]);
    }
    Ok(id)
}

/// `root`: the program crate whose constructors run before its main (None: an entry that is no
/// program's main, a fixture's).
fn launch_main(upn: usize, id: DomainId, base: u64, target: u64, arg: u64, root: Option<u32>, package: &str, around: Option<Around>) -> Result<std::thread::JoinHandle<()>, String> {
    if crate::run::app_domain() == Some(id) {
        // (its block and heap are in the registry: a native thread's call finds them from now)
        RUN_SCOPE.store(foreign_scope_of(base), std::sync::atomic::Ordering::Release);
    }
    let token = relax_domain_reserve(base);
    let name = format!("domain-{id}-{package}");
    if let Some(d) = domains().iter_mut().find(|d| d.info.id == id) {
        d.unit = upn;
        d.main = token;
        if let Some(t) = d.threads.iter_mut().find(|t| t.token == token) { t.name = name.clone(); }
    }
    let spawned = std::thread::Builder::new().name(name).stack_size(64 << 20).spawn(move || {
        crate::jit::ensure_altstack();
        if crate::run::app_domain() == Some(id) {
            crate::jit::MAIN_TID.store(crate::jit::current_thread_id(), std::sync::atomic::Ordering::Relaxed);
            // the app's main thread at the QoS a native app's main thread has (macOS: user-
            // interactive; AppKit gives it to the process main thread, which under makepad run
            // is the HAL's). At the default QoS the scheduler moved the race's UI thread to the
            // efficiency cores 20-25% of the time whenever the performance cores were busy
            // (ARMIPC, mini); a native app's never goes there.
            makepad_cpu_budget::set_ui_thread();
        }
        let up = upn as *mut Unit;
        relax_domain_enter(base, token);
        // the domain's main thread runs the program: its signal handlers run here (os/progsig.rs)
        let _program = crate::os::program_thread();
        let mut run = || {
            // A stop between spawning and entry must never run app code.
            {
                let mut ds = domains();
                let d = ds.iter_mut().find(|d| d.info.id == id).expect("starting domain");
                if d.cancel { return; }
                d.info.state = DomainState::Running;
            }
            notify_state(id, &DomainState::Running);
            // the platform's start code runs the program's constructors before its main (sections.rs)
            if let Some(root) = root {
                if let Err(e) = unsafe { crate::sections::run_constructors(up, root, Some(base)) } {
                    end(id, DomainState::Crashed(e));
                    return;
                }
            }
            if crate::run::app_domain() == Some(id) { crate::first_frame::main_entered(); }
            match unsafe { crate::jit::call_jit_in(up, base, target, arg) } {
                Ok(_) => end(id, DomainState::Exited(0)),
                // `process::exit` on the domain's thread (exit_current) already ended it
                Err(p) if p.kind == EXIT_KIND => {}
                // the run ended under it (`end_run`): teardown says Stopped
                Err(p) if p.kind == crate::jit::RUN_ENDED_KIND => {}
                Err(p) => end(id, DomainState::Crashed(format!("{}: {}", p.kind, p.message))),
            }
        };
        // the program's main runs on a program stack (large, lazily committed, guarded)
        crate::stack::on_program_stack(crate::jit::program_stack_changed, || match &around {
            Some(a) => a(&mut run),
            None => run(),
        });
        if let Some(x) = domains().iter_mut().find(|x| x.info.id == id) {
            x.thread_done = true;
        }
        CHANGED.notify_all();
        _program.end_with_thread();
    });
    match spawned {
        Ok(h) => Ok(h),
        Err(e) => { thread_finished(base, token); Err(format!("starting the domain's thread: {e}")) }
    }
}

/// The kind of the `PanicInfo` a domain thread's `process::exit` leaves with (the code is its message).
pub(crate) const EXIT_KIND: &str = "domain exit";

/// The domain ends in `st` (exited or crashed); a domain that already ended keeps its first end.
fn end(id: DomainId, st: DomainState) {
    if crate::run::app_domain() == Some(id) {
        crate::first_frame::app_ended();
        if crate::hot_failure::replacement_running() {
            if let DomainState::Crashed(why) = &st { crate::hot_failure::restart_failed(why); }
        }
    }
    if matches!(state(id), Some(DomainState::Compiling(_) | DomainState::Running)) {
        set_state(id, st);
    }
}

/// The app domain whose block is `base` (None: the compile domain, or none).
pub(crate) fn id_of_base(base: u64) -> Option<DomainId> {
    if base == 0 {
        return None;
    }
    domains().iter().find(|d| d.info.base == base && d.info.id != 0).map(|d| d.info.id)
}

/// The id of the app domain whose block is the calling thread's (None: the compile domain, or a
/// thread that is in none).
pub(crate) fn current_app_domain() -> Option<DomainId> {
    let base = current();
    domains().iter().find(|d| d.info.base == base && d.info.id != 0).map(|d| d.info.id)
}

/// `std::process::exit(code)` on a thread of an app domain ends that domain, not the process:
/// the domain is Exited(code) and the thread leaves its run (the frames' cleanups do not run, as
/// for an exit). Every recovery point on the way (the program's catch_unwind, rt_catch_panic)
/// passes the exit on to the next one, up to the thread's start: an exit is never contained. The
/// run's own app domain ending ends the process from the host (with `code`), so the program's
/// atexit handlers run here first, as exit() runs them. False on any other thread: the caller
/// exits the process.
pub(crate) fn exit_current(code: i32) -> bool {
    let Some(id) = current_app_domain() else { return false };
    if crate::run::app_domain() == Some(id) {
        crate::os::proc::run_program_atexit();
    }
    end(id, DomainState::Exited(code));
    crate::jit::leave_thread(EXIT_KIND, code.to_string())
}

/// A compile error or fault the run cannot go on past (`COMPILE_ERRORS_FATAL`): in an app domain
/// it crashes that domain only. False on any other thread: the caller ends the process.
pub(crate) fn crash_current(msg: &str) -> bool {
    let Some(id) = current_app_domain() else { return false };
    end(id, DomainState::Crashed(msg.to_string()));
    true
}

/// Whether the calling thread runs an app domain (not the process's own app).
pub(crate) fn in_app_domain() -> bool {
    current_app_domain().is_some()
}

/// Waits for compilation, all registered threads and reclamation to finish.
pub fn wait_thread_done(id: DomainId) {
    let mut d = domains();
    loop {
        match d.iter().find(|x| x.info.id == id) {
            Some(x) if x.compiling || x.reclaiming || !x.threads.is_empty() || x.info.base != 0 => {}
            _ => return,
        }
        d = d.wait();
    }
}

/// The host starts an app as a domain of the program `makepad run` booted (`start` on its unit).
pub fn start_prepared_in_run(spec: AppSpec, id: DomainId) -> Result<DomainId, Vec<String>> {
    // the run's boot, handed to its app domain's load, is over when this returns or unwinds: the
    // program started, or it will not (run.rs BOOT_IN_DOMAIN). Only the run's end clears the app
    // domain, and it waits for this.
    struct BootOver(DomainId);
    impl Drop for BootOver {
        fn drop(&mut self) {
            if crate::run::app_domain() == Some(self.0) { crate::run::domain_boot_over(); }
        }
    }
    let _boot = BootOver(id);
    let up = crate::run::running_unit();
    if up.is_null() { let _loading = Loading(id); return fail(id, vec!["no program is running".into()]); }
    start_prepared(up, spec, id)
}
pub fn start_in_run(spec: AppSpec) -> Result<DomainId, Vec<String>> {
    let up = crate::run::running_unit();
    if up.is_null() {
        return Err(vec!["no program is running".to_string()]);
    }
    start(up, spec)
}

/// The crates of a domain: its root and everything that depends on, std's included.
pub(crate) fn domain_crates(prog: &crate::program::Program, root: u32) -> HashSet<u32> {
    let mut seen = HashSet::from([root]);
    let mut todo = vec![root];
    while let Some(k) = todo.pop() {
        for &(_, d) in &prog.crates[k as usize].deps {
            if seen.insert(d) { todo.push(d); }
        }
    }
    seen
}

#[cfg(test)]
mod load_step_gate {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::thread::ThreadId;

    static ON: AtomicBool = AtomicBool::new(false);
    pub(super) static STEPS_BEGUN: AtomicUsize = AtomicUsize::new(0);
    // A loader occupies one place in arrival order until the test releases it.
    static HELD: Mutex<VecDeque<(ThreadId, usize)>> = Mutex::new(VecDeque::new());
    static CHANGED: Condvar = Condvar::new();

    pub(super) fn hold_load_steps(on: bool) {
        let mut held = HELD.lock().unwrap();
        if on { STEPS_BEGUN.store(0, Ordering::SeqCst); }
        ON.store(on, Ordering::Relaxed);
        if !on { held.clear(); }
        CHANGED.notify_all();
    }

    pub(super) fn before_step(k: usize) {
        if !ON.load(Ordering::Relaxed) { return; }
        let mut held = HELD.lock().unwrap();
        if !ON.load(Ordering::Relaxed) { return; }
        let loader = std::thread::current().id();
        held.push_back((loader, k));
        CHANGED.notify_all();
        drop(CHANGED.wait_while(held, |q| q.iter().any(|h| h.0 == loader)).unwrap());
    }

    pub(super) fn wait_for_loaders(n: usize) -> usize {
        let held = CHANGED.wait_while(HELD.lock().unwrap(), |q| q.len() < n).unwrap();
        held[0].1
    }

    pub(super) fn wait_load_step_held() -> usize { wait_for_loaders(1) }

    pub(super) fn release_load_step() {
        HELD.lock().unwrap().pop_front().expect("a loader at the gate");
        CHANGED.notify_all();
    }
}

/// Compare the current revision of each shared crate with disk. A changed crate and the
/// dependants built against its old revision must load again. Called on the owner.
unsafe fn reread_loaded(up: *mut Unit, idents: &[u64], changed: &mut HashSet<u32>) {
    let prog = &(*up).prog;
    let candidates: HashSet<_> = idents.iter().filter_map(|i| lookup_loaded(*i)).collect();
    let mut current = std::collections::BTreeMap::new();
    for module in &prog.mods {
        let file = module.file as usize;
        let Some(&krate) = prog.file_crate.get(file) else { continue };
        if candidates.contains(&krate) {
            if let Some(path) = prog.file_paths.get(file) { current.insert((krate, path), file); }
        }
    }
    // every changed file, with the bytes on disk now: the program's source registry keeps the
    // first snapshot of a path for good (source ids name paths across revisions), so the new
    // revision reads these through an overlay -- without it a second relaunch after an edit
    // loaded the first relaunch's text again
    let mut fresh: Vec<(String, Vec<u8>)> = Vec::new();
    for ((krate, path), file) in current {
        if path.is_empty() { continue; }
        let pf = &prog.files[file];
        match crate::vfs::read(path) {
            Ok(src) if src.as_slice() == &pf.src[..pf.src_len as usize] => {}
            Ok(src) => {
                changed.insert(krate);
                if !fresh.iter().any(|f| &f.0 == path) { fresh.push((path.clone(), src)); }
            }
            Err(_) => { changed.insert(krate); }
        }
    }
    if !fresh.is_empty() {
        let _fw = crate::jit::front_write();
        let sources = &mut (*up).prog.sources;
        for (path, src) in fresh {
            *sources = std::sync::Arc::new(sources.overlay(&path, src.into()));
        }
    }
}

/// The loader asks the owner for one complete crate at a time. Between requests the crate
/// indices belong to the loader and the program can serve other domains.
unsafe fn load_graph(up: *mut Unit, g: &crate::unitgraph::Graph, order: &[usize], cfgs: &[crate::cfg::CfgSet], idents: &[u64], id: DomainId, reread: bool) -> Result<(u32, usize, Vec<String>), Vec<String>> {
    use crate::modules::{Dep, NewCrate};
    use crate::owner::{call, Class::Program};
    let epochs = || (crate::reload::program_edits(), crate::jit::patch_epoch());
    let mut changed = HashSet::new();
    let (std_deps, mut checked) = call(Program, || {
        let checked = epochs();
        // The boot graph was just read. A later edit invalidates that shortcut too.
        if reread { reread_loaded(up, idents, &mut changed); }
        let prog = &(*up).prog;
        let std_count = crate::std_pre_crates(&prog.session, prog.std_simd, prog.std_overflow_checks).len();
        let deps: Vec<_> = (0..std_count).map(|k| (prog.syms.str(prog.crates[k].name).to_string(), Dep::Existing(k as u32))).collect();
        (deps, checked)
    });
    let mut crate_of = vec![u32::MAX; g.crates.len()];
    let mut reused = 0;
    let mut why_new = Vec::new();
    let mut errs = Vec::new();
    for &ci in order {
        #[cfg(test)]
        load_step_gate::before_step(reused + why_new.len());
        call(Program, || {
            #[cfg(test)]
            load_step_gate::STEPS_BEGUN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if cancelled(id) { return Err(vec!["domain compilation cancelled".to_string()]); }
            let now = epochs();
            if now != checked {
                reread_loaded(up, idents, &mut changed);
                checked = now;
            }

            let c = &g.crates[ci];
            let graph_deps = c.deps.iter().filter(|(d, _)| crate_of[*d] != u32::MAX);
            if let Some(k) = lookup_loaded(idents[ci]) {
                // A concurrent loader may have published either this crate or its dependencies.
                // The identity names the package graph; the indices name the actual revisions:
                // the record is reused when it was built against every crate this load selected
                // for its dependencies. Its list holds more than those (the std crates, and an
                // entry per `extern crate .. as ..` alias, ahead of them), so membership, not
                // position, decides.
                let prog = &(*up).prog;
                let deps = &prog.crates[k as usize].deps;
                let dependency_changed = graph_deps.clone().any(|(d, _)| !deps.iter().any(|&(_, dep)| dep == crate_of[*d]));
                if !dependency_changed && !changed.contains(&k) {
                    crate_of[ci] = k;
                    reused += 1;
                    return Ok(());
                }
            }

            if why_new.is_empty() { compile_phase(id, "load").map_err(|e| vec![e])?; }
            why_new.push(namesake_diff(c, &cfgs[ci]).unwrap_or_else(|| c.name.clone()));
            let mut deps = std_deps.clone();
            deps.extend(graph_deps.map(|(d, ext)| (ext.clone(), Dep::Existing(crate_of[*d]))));
            let nc = NewCrate { name: c.name.clone(), path: c.src_path.clone(), edition: c.edition, cfg: cfgs[ci].clone(), deps, proc_macro: c.proc_macro };
            crate::crates::set_crate_env(&c.name, g.env[ci].clone());
            let added = crate::modules::add_crates(up, &[nc], true, Some(id))?;
            // Even when stop arrived during collection, publish the completed crate.
            crate_of[ci] = added.crates[0];
            {
                let _fw = crate::jit::front_write();
                record_loaded(idents[ci], added.crates[0], c, &cfgs[ci]);
                (*up).bind_added_provided(&added.crates);
            }
            errs.extend(added.errs);
            Ok(())
        })?;
    }
    // As for boot, unresolved imports and signature errors are reported and the load goes on.
    if !errs.is_empty() {
        if crate::run_state::observed() {
            for e in &errs { crate::run_state::diagnostic(Some(id), crate::diag::from_legacy(e, "typeck")); }
        }
        let max: usize = std::env::var("RELAX_ERRORS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
        eprintln!("relax domain: {} diagnostics in the loaded crates (first {}):", errs.len(), max.min(errs.len()));
        for e in errs.iter().take(max) { eprintln!("  {}", e); }
    }
    if cancelled(id) { return Err(vec!["domain compilation cancelled".into()]); }
    let root = crate_of[g.root];
    if root == u32::MAX {
        return Err(vec![format!("the package root {} did not load", g.crates[g.root].name)]);
    }
    Ok((root, reused, why_new))
}

// ---- the test vehicle: `makepad run <package> --domain <package2> ..`

/// Starts each of `packages` as a domain, one after the other, once the primary app presented its first
/// frame (or after 3 minutes), and reports on stderr for each: the crates shared and loaded, the
/// time to its first frame, the process's memory before the start, at its first frame and 10 s
/// later, and what its static block holds.
pub(crate) fn run_vehicle(up: *mut Unit, packages: Vec<String>) {
    let upn = up as usize;
    // The vehicle's package names, its thread (name) and what it prints are process state (kept
    // heap), whatever phase the caller is in.
    let _k = crate::zone_alloc::kept();
    let packages = packages.clone();
    let _ = crate::run_threads::spawn("run-domains", move || {
        let up = upn as *mut Unit;
        let wait = std::time::Duration::from_secs(180);
        let primary = crate::run::app_domain().unwrap_or(0);
        let ff0 = wait_first_frame(primary, wait);
        let (rss, pss) = process_memory_kb();
        eprintln!("relax domain: id={primary} first_frame_ms={} rss_kb={} pss_kb={}", ff0.map_or("none".to_string(), |x| format!("{x:.0}")), rss, pss);
        for pkg in packages {
            let (rss0, pss0) = process_memory_kb();
            let t = std::time::Instant::now();
            let id = match start(up, AppSpec { package: pkg.clone(), ..Default::default() }) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("relax domain: {pkg}: start failed: {}", e.join(" | "));
                    continue;
                }
            };
            let started_ms = t.elapsed().as_secs_f64() * 1e3;
            let ff = wait_first_frame(id, wait);
            let (rss1, pss1) = process_memory_kb();
            crate::run_threads::sleep(std::time::Duration::from_secs(10));
            let (rss2, pss2) = process_memory_kb();
            let i = info(id).unwrap();
            eprintln!(
                "relax domain: id={id} pkg={pkg} state={:?} crates={} reused={} new={} start_call_ms={started_ms:.0} resolve_ms={:.0} load_ms={:.0} spawn_ms={:.0} first_frame_ms={} block_committed_kb={} new_crates=[{}] rss_kb={rss0}/{rss1}/{rss2} pss_kb={pss0}/{pss1}/{pss2}",
                i.state, i.crates, i.reused, i.loaded, i.resolve_ms, i.load_ms, i.spawn_ms,
                ff.map_or("none".to_string(), |x| format!("{x:.0}")), block_committed(i.base) / 1024, i.new_crates.join(",")
            );
        }
        for d in list() {
            eprintln!("relax domain: list id={} pkg={} state={:?} first_frame_ms={:?}", d.id, d.package, d.state, d.first_frame_ms.map(|x| x.round()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::FnKey;
    use crate::program::DefId;

    fn boot_fixture(source: &str) -> (*mut Unit, u32, DefId, u64) {
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let path = std::env::temp_dir().join(format!("relax-boot-{}.rs", std::process::id()));
        std::fs::write(&path, source).unwrap();
        let sess = std::sync::Arc::new(crate::Session::default());
        let (prog, core, root) = crate::load_with_std(&sess, path.to_str().unwrap(), "boot_fixture", false).unwrap();
        std::fs::remove_file(path).unwrap();
        let main = crate::run::find_main(&prog, root).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let unit = Box::leak(Unit::new(prog, tcx, core));
        let up = unit as *mut Unit;
        unsafe { crate::jit::set_runtime_unit(up); }
        let entry = crate::owner::call(crate::owner::Class::Program, || unit.entry(unit.fn_id(FnKey::Inst(main, vec![]))));
        (up, root, main, entry)
    }

    #[test]
    fn boot_entry_keeps_dom0_mapped_for_detached_child_threads() {
        isolated_test!(boot_entry_keeps_dom0_mapped_for_detached_child_threads);
        use std::sync::atomic::{AtomicU64, Ordering};
        let (up, root, main, entry) = boot_fixture(r#"
            use std::sync::atomic::{AtomicU64, Ordering};
            static MARK: AtomicU64 = AtomicU64::new(0);
            fn main() {
                let before = MARK.load(Ordering::Acquire);
                std::thread::Builder::new().name("makepad-log".into()).spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    while MARK.load(Ordering::Acquire) == before { std::thread::yield_now(); }
                    assert_eq!(std::thread::current().name(), Some("makepad-log"));
                    MARK.fetch_add(1, Ordering::Release);
                }).unwrap();
                if before == 0 { panic!("early boot panic"); }
            }
        "#);
        let base = unsafe { (&*up).syms.dom0() };
        let marker = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let def = (0..u.prog.defs.len() as u32).map(DefId)
                .find(|&d| u.prog.def(d).krate == root && u.prog.name(d) == "MARK").unwrap();
            &*(u.static_addr(def) as *const AtomicU64)
        });
        for before in [0, 2] {
            let unit = up as usize;
            let result = std::thread::spawn(move || unsafe {
                let result = run_boot_entry(unit as *mut Unit, "fixture", root, main, entry);
                let ds = domains();
                let d = ds.iter().find(|d| d.info.id == 0).unwrap();
                assert!(d.thread_done && d.threads.iter().all(|t| t.token != d.main), "boot main kept a reservation");
                result
            }).join().unwrap();
            let info = list().into_iter().find(|d| d.id == 0).unwrap();
            if before == 0 {
                assert!(result.unwrap_err().contains("early boot panic"));
                assert!(matches!(info.state, DomainState::Crashed(ref why) if why.contains("early boot panic")));
            } else {
                result.unwrap();
                assert_eq!(info.state, DomainState::Exited(0));
            }
            assert_eq!(info.base, base, "main left its unit's static block mapped");
            assert_ne!(run_scope(), 0, "native callbacks have a boot scope");
            // Release the child only after the runner has returned. Wait through its TLS
            // destructors so a fault there also fails the isolated process.
            marker.store(before + 1, Ordering::Release);
            let mut ds = domains();
            while !ds.iter().find(|d| d.info.id == 0).unwrap().threads.is_empty() { ds = ds.wait(); }
            assert_eq!(marker.load(Ordering::Acquire), before + 2, "detached child completed its static write");
        }
    }

    #[test]
    fn boot_entry_runs_constructors_and_main_result() {
        isolated_test!(boot_entry_runs_constructors_and_main_result);
        check_boot_constructors(false);
    }

    #[test]
    fn boot_entry_slots_run_recorded_constructors_and_main_result() {
        isolated_test!(boot_entry_slots_run_recorded_constructors_and_main_result);
        check_boot_constructors(true);
    }

    fn check_boot_constructors(by_slot: bool) {
        let section = if cfg!(target_vendor = "apple") { "__DATA,__mod_init_func" } else if cfg!(windows) { ".CRT$XCU" } else { ".init_array" };
        let (up, root, main, entry) = boot_fixture(&format!(r#"
            static mut COUNT: u64 = 0;
            extern "C" fn init() {{ unsafe {{ COUNT += 1; }} }}
            #[used]
            #[link_section = "{section}"]
            static CTOR: extern "C" fn() = init;
            fn main() -> std::process::ExitCode {{
                assert_eq!(unsafe {{ COUNT }}, 1);
                std::process::ExitCode::SUCCESS
            }}
        "#));
        if by_slot {
            let (ctor, main, start) = crate::owner::call(crate::owner::Class::Program, || unsafe {
                let u = &mut *up;
                let ctor = crate::cache::tests::slot(u, root, "init");
                (ctor, u.fn_id(FnKey::Inst(main, vec![])), crate::run::lang_start_slot(u, main).unwrap())
            });
            unsafe { run_boot_entry_slots(up, "fixture", root, &[ctor], main, start) }.unwrap();
        } else {
            unsafe { run_boot_entry(up, "fixture", root, main, entry) }.unwrap();
        }
        let base = unsafe { (&*up).syms.dom0() };
        assert_eq!(run_scope(), foreign_scope_of(base));
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let slot = crate::run::lang_start_slot(u, main).unwrap().unwrap();
            assert!(u.fns[slot as usize].compiled, "boot executed the Termination wrapper for main");
        });
    }

    /// A host worker's call into a domain (Callback::call, jit::domain_callback) runs on a block
    /// and a registration of its own; after it the worker is back in the domain it was in, with
    /// no registration there it did not have and none left in the domain it called.
    #[test]
    fn a_host_callback_leaves_the_worker_as_it_found_it() {
        isolated_test!(a_host_callback_leaves_the_worker_as_it_found_it);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (a, b) = (0x7100_0000u64, 0x7200_0000u64);
        // two running domains, booted on threads that end; b is an app domain (id 0 calls direct)
        for (name, base) in [("a", a), ("b", b)] {
            std::thread::spawn(move || register_boot(name, base)).join().unwrap();
        }
        domains().iter_mut().find(|d| d.info.base == b).unwrap().info.id = 7;
        std::thread::spawn(move || {
            let registered = |base: u64| unsafe { crate::domain_threads::data(crate::jit::tls_block()) }.registrations.iter().any(|r| r.0 == base);
            select(b);
            let into_b = callback().expect("b is a running domain");
            // the worker is in a, which it only selected (a native worker's domain)
            select(a);
            assert_eq!(into_b.call(current), Some(b), "the call runs in b");
            assert_eq!(current(), a, "the worker is back in a");
            assert!(!registered(a), "the call's return registered the worker in a");
            assert!(!registered(b) && threads_besides(b, 0).is_empty(), "the call's registration in b ended with it");
        }).join().unwrap();
        domains().retain(|d| d.info.base != a && d.info.base != b);
    }

    #[test]
    fn initializer_scopes_only_retire_their_own_registration() {
        isolated_test!(initializer_scopes_only_retire_their_own_registration);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let base = 0x7000_0000;
        let saved = current();
        register_boot("fixture", base);
        let harness = crate::inspect::threads::self_os_id();
        std::thread::spawn(move || {
            let previous = current();
            let count = || threads_besides(base, harness).len();
            {
                let _outer = enter_initializer(base, previous);
                assert_eq!(current(), base);
                assert_eq!(count(), 1, "outer initializer owns one reservation");
                {
                    let _inner = enter_initializer(base, base);
                    assert_eq!(count(), 1, "nested initializer shares the reservation");
                }
                assert_eq!(current(), base);
                assert_eq!(count(), 1, "outer initializer is still running");
            }
            assert_eq!(current(), previous);
            assert_eq!(count(), 0, "return releases the outer reservation");

            let panic = std::panic::catch_unwind(|| {
                let _scope = enter_initializer(base, previous);
                panic!("unwind through the initializer");
            });
            assert!(panic.is_err());
            assert_eq!(current(), previous);
            assert_eq!(count(), 0, "unwinding releases the reservation");

            select(base);
            {
                let _scope = enter_initializer(base, base);
                assert_eq!(count(), 1, "an already selected domain can still need a reservation");
            }
            assert_eq!(count(), 0, "the scope owned that reservation");
            { let _scope = enter_initializer(previous, base); }
            assert_eq!(current(), base);
            assert_eq!(count(), 0, "restoring a selected domain must leave it unregistered");
            enter(base);
            { let _scope = enter_initializer(base, base); }
            assert_eq!(count(), 1, "a plain entry lasts until thread exit");
        }).join().unwrap();
        assert!(threads_besides(base, harness).is_empty(), "the worker's TLS retired its plain entry");
        select(saved);
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        t.registrations.retain(|&(b, _)| b != base);
        domains().retain(|d| d.info.base != base);
    }

    /// Two domains on the same compiled code: each has its own statics, a pointer inside a static
    /// image points into its own block, a static laid out after a domain exists is copied into it.
    #[test]
    fn domains_have_their_own_statics() {
        isolated_test!(domains_have_their_own_statics);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // initializers run as code (no CTFE), each through call_jit_initializer on this thread
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        let sess = &std::sync::Arc::new(session);
        let root = std::env::temp_dir().join(format!("relax-domains-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            static mut COUNTER: u64 = 5;
            static mut CELL: u64 = 1;
            static PCELL: *mut u64 = unsafe { &CELL as *const u64 as *mut u64 };
            static mut LATE: u64 = 40;
            static mut ZEROS: [u64; 4] = [0; 4];
            fn bump(out: *mut u64) { unsafe { COUNTER += 1; *out = COUNTER; } }
            fn zeros(out: *mut u64) { unsafe { ZEROS[1] += 3; *out = ZEROS[1] + ZEROS[3]; } }
            fn through(out: *mut u64) { unsafe { *PCELL += 10; *out = CELL; } }
            fn late(out: *mut u64) { unsafe { LATE += 1; *out = LATE; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (bump, through, late, zeros) = (def(&u, "bump"), def(&u, "through"), def(&u, "late"), def(&u, "zeros"));
        let (counter, cell, pcell, late_static, zeros_static) = (def(&u, "COUNTER"), def(&u, "CELL"), def(&u, "PCELL"), def(&u, "LATE"), def(&u, "ZEROS"));
        let up = &mut *u as *mut Unit;
        let entry = |u: &mut Unit, d: DefId| { let id = u.fn_id(FnKey::Inst(d, Vec::new())); u.entry(id) };
        let call = |base: u64, entry: u64| -> u64 {
            let mut out = 0u64;
            unsafe { crate::jit::call_jit_in(up, base, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let dom0 = u.syms.dom0();
        let start = current();
        // the unit's domain as a booted program's (a thread that enters it takes a reservation),
        // booted on a thread that ends: this one starts outside it
        std::thread::spawn(move || register_boot("fixture", dom0)).join().unwrap();
        let registered = |base: u64| unsafe { crate::domain_threads::data(crate::jit::tls_block()) }.registrations.iter().any(|r| r.0 == base);
        assert!(!registered(dom0), "this thread starts outside the unit's domain");
        // the statics exist (and have offsets) before the second domain is made
        for d in [counter, cell, pcell, zeros_static] {
            let s = u.static_sym(d);
            assert!(u.syms.value(s) > 0 && u.syms.value(s) < BLOCK_SIZE as u64, "an offset, not an address");
            assert_eq!(u.syms.addr(s), dom0 + u.syms.value(s));
        }
        // their initializers ran in dom0 on this thread, each registering it for its call only
        assert!(!registered(dom0), "an initializer's call left this thread registered in the unit's domain");
        let (e_bump, e_through, e_zeros) = (entry(&mut u, bump), entry(&mut u, through), entry(&mut u, zeros));
        // what capture found: an all-zero image (its domain copy skipped on fresh zero pages), one
        // with no domain address, one holding a static's address
        let (zs, counter_sym, pcell_sym) = (u.static_sym(zeros_static).id, u.static_sym(counter).id, u.static_sym(pcell).id);
        use crate::syms::{INITIAL_ALL_ZERO, INITIAL_NO_DOMAIN_PTR};
        assert_eq!(u.syms.initial_meta(zs), INITIAL_ALL_ZERO | INITIAL_NO_DOMAIN_PTR);
        assert_eq!(u.syms.initial_meta(counter_sym), INITIAL_NO_DOMAIN_PTR);
        assert_eq!(u.syms.initial_meta(pcell_sym) & INITIAL_NO_DOMAIN_PTR, 0, "PCELL holds CELL's address");
        assert_eq!(call(dom0, e_bump), 6);
        assert_eq!(call(dom0, e_zeros), 3);
        let b = create(&u);
        // the all-zero static starts zero in the new domain (its fresh pages, not a copy)
        assert_eq!(call(b, e_zeros), 3);
        assert_ne!(b, dom0);
        // the new domain starts from the INITIAL image (5), not the running state (6)
        assert_eq!(call(b, e_bump), 6);
        assert_eq!(call(b, e_bump), 7);
        assert_eq!(call(dom0, e_bump), 7);
        assert_eq!(call(dom0, e_bump), 8);
        assert_eq!(call(b, e_bump), 8);
        // PCELL holds the address of CELL: in the domain's own block
        assert_eq!(call(dom0, e_through), 11);
        assert_eq!(call(b, e_through), 11);
        assert_eq!(call(b, e_through), 21);
        assert_eq!(call(dom0, e_through), 21);
        let ps = u.static_sym(pcell);
        let cs = u.static_sym(cell);
        let (pcell_off, cell_off) = (u.syms.value(ps), u.syms.value(cs));
        unsafe {
            assert_eq!(*((dom0 + pcell_off) as *const u64), dom0 + cell_off);
            assert_eq!(*((b + pcell_off) as *const u64), b + cell_off);
        }
        // a static first named after the domain exists is copied into it
        let e_late = entry(&mut u, late);
        assert!(u.statics.get(&late_static).is_none());
        assert_eq!(call(dom0, e_late), 41);
        assert_eq!(call(b, e_late), 41);
        assert_eq!(call(b, e_late), 42);
        assert_eq!(call(dom0, e_late), 42);
        // a changed all-zero static is found changed, and goes back to zero (changed_statics,
        // restore_initial: a live test session's rerun)
        let (_, changed) = changed_statics(&u, |d| d == zeros_static || d == counter);
        assert!(changed.contains(&zs) && changed.contains(&counter_sym), "both changed in dom0");
        restore_initial(&u, &changed);
        assert!(!changed_statics(&u, |d| d == zeros_static).1.contains(&zs), "restored to zero");
        assert_eq!(call(dom0, e_zeros), 3);
        assert_eq!(call(dom0, e_bump), 6, "COUNTER restored to its initial 5");
        // the thread is back in the domain it was in
        assert_eq!(current(), start);
        assert_eq!(enter(b), start);
        assert_eq!(enter(dom0), b);
        destroy(b);
        assert!(!blocks().contains(&b));
        select(start);
        let t = unsafe { crate::domain_threads::data(crate::jit::tls_block()) };
        t.registrations.retain(|&(r, _)| r != dom0);
        domains().retain(|d| d.info.base != dom0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A static whose array length is a named constant (`[u8; N]`) is laid out and captured at its
    /// full size: a domain created afterwards starts from all N bytes of the initial image (the
    /// image was once sized by an unnormalized type, so a domain saw the first byte only).
    #[test]
    fn static_array_with_const_length_keeps_its_image_in_a_domain() {
        isolated_test!(static_array_with_const_length_keeps_its_image_in_a_domain);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-domains-arr-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            const N: usize = 5;
            static TABLE: [u8; N] = [3, 1, 4, 1, 5];
            fn sum(out: *mut u64) { let mut s = 0u64; let mut i = 0; while i < N { s = s * 10 + TABLE[i] as u64; i += 1; } unsafe { *out = s; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (sum, table) = (def(&u, "sum"), def(&u, "TABLE"));
        let up = &mut *u as *mut Unit;
        let _ = u.static_sym(table);
        let id = u.fn_id(FnKey::Inst(sum, Vec::new()));
        let entry = u.entry(id);
        let b = create(&u);
        let mut out = 0u64;
        unsafe { crate::jit::call_jit_in(up, b, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, 31415);
        destroy(b);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A constant pointing at a static (directly or through data it points to) is per domain:
    /// each domain's copy points at its own static; a constant that reaches no static stays shared.
    #[test]
    fn const_pointing_at_static_is_per_domain() {
        isolated_test!(const_pointing_at_static_is_per_domain);
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let sess = &std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-domains-const-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("fixture.rs");
        std::fs::write(&source, r#"
            static mut S: u64 = 3;
            const DIRECT: &[*mut u64; 1] = &[unsafe { &raw mut S }];
            const NESTED: &[&[*mut u64; 1]; 1] = &[&[unsafe { &raw mut S }]];
            const PLAIN: &[u64; 2] = &[4, 5];
            fn direct(out: *mut u64) { unsafe { *DIRECT[0] += 1; *out = *DIRECT[0]; } }
            fn nested(out: *mut u64) { unsafe { *NESTED[0][0] += 10; *out = *NESTED[0][0]; } }
            fn plain(out: *mut u64) { unsafe { *out = PLAIN[1]; } }
        "#).unwrap();
        let mut prog = crate::program::Program::new(sess);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(sess, &[]), Vec::new()).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let mut u = Unit::new(prog, tcx, 0);
        let def = |u: &Unit, name: &str| DefId(u.prog.defs.iter().position(|d| u.prog.syms.str(d.name) == name).unwrap() as u32);
        let (direct, nested, plain) = (def(&u, "direct"), def(&u, "nested"), def(&u, "plain"));
        let up = &mut *u as *mut Unit;
        let entry = |u: &mut Unit, d: DefId| { let id = u.fn_id(FnKey::Inst(d, Vec::new())); u.entry(id) };
        let call = |base: u64, entry: u64| -> u64 {
            let mut out = 0u64;
            unsafe { crate::jit::call_jit_in(up, base, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
            out
        };
        let dom0 = u.syms.dom0();
        let (e_direct, e_nested, e_plain) = (entry(&mut u, direct), entry(&mut u, nested), entry(&mut u, plain));
        let b = create(&u);
        assert_eq!(call(dom0, e_direct), 4);
        assert_eq!(call(b, e_direct), 4);
        assert_eq!(call(b, e_nested), 14);
        assert_eq!(call(dom0, e_nested), 14);
        assert_eq!(call(dom0, e_direct), 15);
        assert_eq!(call(b, e_plain), 5);
        assert!(u.errors.is_empty(), "{:?}", u.errors);
        destroy(b);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A quit's stop waits for the app's main to return. A main parked at a fault (its stale access
    /// parked until the run's end, which comes after that wait) never does: the stop waits no more
    /// once it parks. (The quit waited for it and the app ignored SIGTERM, 11-08.)
    #[test]
    fn a_stop_does_not_wait_for_a_main_parked_at_a_fault() {
        isolated_test!(a_stop_does_not_wait_for_a_main_parked_at_a_fault);
        let (id, main_os_id): (DomainId, u64) = (77, 4242);
        domains().push(Domain {
            info: DomainInfo { id, package: "held".into(), parent: None, state: DomainState::Running, base: 0x7000_0000, crates: 0, reused: 0, loaded: 0, new_crates: Vec::new(), resolve_ms: 0.0, load_ms: 0.0, spawn_ms: 0.0, first_frame_ms: None, threads: 0, thread_names: Vec::new(), arena_in_use: 0, arena_committed: 0, arena_detail: (0, 0, 0), arena_reserved: 0, static_committed: 0 },
            started: std::time::Instant::now(),
            args: Vec::new(),
            thread_done: false,
            main: 9,
            main_held: false,
            compiling: false, reclaiming: false, cancel: false, reported: false, unit: 0,
            threads: vec![DomainThread::new(9, "domain-77-held".into(), main_os_id, 0), DomainThread::new(10, "worker".into(), 4343, 0)],
            heap: None,
        });
        let stop = std::thread::spawn(move || wait_app_thread(id));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!stop.is_finished(), "the stop waits for a main that runs");
        // a worker parked at a fault leaves the main running: the stop still waits for the main
        held_for_good(4343);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!stop.is_finished(), "a parked worker is not the main");
        held_for_good(main_os_id);
        let t0 = std::time::Instant::now();
        while !stop.is_finished() && t0.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(stop.is_finished(), "the stop no longer waits for the main parked at a fault");
        stop.join().unwrap();
        domains().retain(|d| d.info.id != id);
    }
}

#[cfg(test)]
#[path = "domain_tests.rs"]
mod teardown_tests;

#[cfg(test)]
static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&BLOCKS, Mutex::new(Vec::new()));
    reset(&DOMAINS, Mutex::new(Vec::new()));
    reset(&TLS_KEYS, Mutex::new(Vec::new()));
    reset(&LOADED, Mutex::new(Vec::new()));
    reset(&RUN_SCOPE, std::sync::atomic::AtomicU64::new(0));
}
