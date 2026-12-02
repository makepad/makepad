//! The dataflow timeline (DESIGN.md §8): what work ran where, what each piece waited for and who
//! released it, recorded only while a client asks (`timeline start` .. `timeline stop`).
//!
//! Records go to per-thread rings (no lock, no allocation after a thread's first record):
//! - spans: the UI thread's phases (makepad's ui_hang phases: each event's dispatch, draw lists,
//!   widget draw, present, GPU waits, ...), the owner's service of each request;
//! - waits: every wait the registry sees (owner requests, query latches, program mutex / condvar /
//!   park / once / join), with what it waited on;
//! - wakes: the program's futex wakes (mutex unlock with waiters, condvar notify, unpark) and
//!   the owner finishing a request -- the edges that end waits.
//!
//! Analysis per frame (a frame = the UI thread's work that led up to a Draw, `frames_of`; a wake
//! that drew nothing is an event-only beat, `beats_of`): busy and waiting time per thread, the
//! critical path (from the frame's end back through each wait to the thread that ended it), total
//! work vs critical path vs wall, and the waits on the path ranked. `timeline save` writes the capture as a `.mkpf`
//! profile recording (makepad-prof-stream), the format an app and `pf` queries read.
//!
//! The hitch watcher runs a frame from the first phase after the previous frame to the UI
//! thread's next event-loop wait (idle or GPU) after a Draw. Idle waits for input that drew
//! nothing or for the next vsync do not count toward its frame time.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};
use relax_session::sync::Mutex;

/// The markers' flag (one relaxed load at each marker site; makepad and Relax std read it
/// through the loader symbols `relax_recording` / `__relax_recording`): on while the timeline
/// records or a watcher wants frame spikes.
#[no_mangle]
pub static RELAX_RECORDING: AtomicBool = AtomicBool::new(false);
/// the timeline's rings record
pub static RINGS_ON: AtomicBool = AtomicBool::new(false);
/// frame spikes are watched (`watch`, `events follow=1`, `--agent`)
static FRAME_WATCH: AtomicBool = AtomicBool::new(false);

/// UI frames finished (the UI thread next waited in the event loop after a Draw) while frame
/// markers are on (hitch detection, on by default): the per-frame denominator of `heap frame`
/// and other rates.
pub static FRAMES: AtomicU64 = AtomicU64::new(0);

/// frames slower than this are `hitch` events (ns; 0: off): always on, RELAX_HITCH_MS
/// (default 50) or `hitch ms=<n>|off`
pub static HITCH_NS: AtomicU64 = AtomicU64::new(0);

pub fn flag_update() {
    let rec = RINGS_ON.load(Relaxed) || super::pstream::on();
    RELAX_RECORDING.store(rec || FRAME_WATCH.load(Relaxed) || HITCH_NS.load(Relaxed) > 0, Release);
    // the wait hook: the timeline's rings, the prof stream and the UI thread's frame log want waits
    let f: fn(bool, &'static str, &'static str, u64) = wait_trace;
    crate::waits::TRACE.store(if rec || HITCH_NS.load(Relaxed) > 0 { f as usize } else { 0 }, Release);
}

/// Hitch detection on at inspect's start (RELAX_HITCH_MS, default 50; 0: off).
pub fn hitch_init() {
    let ms = std::env::var("RELAX_HITCH_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(50);
    HITCH_NS.store(ms * 1_000_000, Relaxed);
    flag_update();
}

/// Frame-time spike detection on (a watcher attached) or off.
pub fn set_frame_watch(on: bool) {
    FRAME_WATCH.store(on, Relaxed);
    flag_update();
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Kind {
    SpanBegin = 1,
    SpanEnd,
    WaitBegin,
    WaitEnd,
    /// a futex wake: `a` = the futex address
    Wake,
    /// the owner finished a request: `a` = the requester's handle
    Served,
    /// the UI thread's event loop waits for events (makepad's `ui_idle`) / is woken: the turns of
    /// the loop, in the rings only (`beats_of`)
    IdleBegin,
    IdleEnd,
}

#[derive(Clone, Copy)]
pub struct Rec {
    pub t: u64,
    pub kind: u8,
    pub label_len: u16,
    pub label: u64,
    pub a: u64,
    pub b: u64,
}

pub const RING: usize = 1 << 16;

pub struct Ring {
    pub recs: Box<[std::cell::UnsafeCell<Rec>]>,
    pub next: AtomicUsize,
    pub os_id: u64,
    pub handle: u64,
    /// the capture this ring's records belong to (rings are reused across captures)
    pub epoch: AtomicU64,
    /// its thread has ended: a run's end frees it (`reset_statics`)
    pub ended: AtomicBool,
}

// a ring is written by its own thread only and read after the capture stopped
unsafe impl Sync for Ring {}

pub static RINGS: Mutex<Vec<&'static Ring>> = Mutex::new(Vec::new());
pub static EPOCH: AtomicU64 = AtomicU64::new(0);
pub static STARTED_NS: AtomicU64 = AtomicU64::new(0);
pub static STOPPED_NS: AtomicU64 = AtomicU64::new(0);

struct RingEnds(&'static Ring);

impl Drop for RingEnds {
    fn drop(&mut self) {
        self.0.ended.store(true, Relaxed);
    }
}

thread_local! {
    static MY: Cell<*const Ring> = const { Cell::new(std::ptr::null()) };
    static ENDS: Cell<Option<RingEnds>> = const { Cell::new(None) };
}

fn ring() -> Option<&'static Ring> {
    let p = MY.try_with(|m| m.get()).ok()?;
    if !p.is_null() {
        return Some(unsafe { &*p });
    }
    // a ring is process state (the owner records on its own thread too)
    let _k = crate::zone_alloc::kept();
    let r: &'static Ring = Box::leak(Box::new(Ring {
        recs: (0..RING).map(|_| std::cell::UnsafeCell::new(Rec { t: 0, kind: 0, label_len: 0, label: 0, a: 0, b: 0 })).collect(),
        next: AtomicUsize::new(0),
        os_id: super::threads::self_os_id(),
        handle: crate::waits::me(),
        epoch: AtomicU64::new(EPOCH.load(Relaxed)),
        ended: AtomicBool::new(false),
    }));
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).push(r);
    let _ = MY.try_with(|m| m.set(r));
    let _ = ENDS.try_with(|e| e.set(Some(RingEnds(r))));
    Some(r)
}

/// The markers record: a timeline capture runs or a prof viewer is attached.
#[inline]
pub fn recording() -> bool {
    RINGS_ON.load(Relaxed) || super::pstream::on()
}

/// Appends a record to this thread's ring and, while a viewer is attached, its prof stream ring
/// (callers check `recording()` first).
pub fn push(kind: Kind, label: &'static str, a: u64, b: u64) {
    if super::pstream::on() {
        super::pstream::push(kind as u8, label, a, b);
    }
    ring_push(kind, label, a, b);
}

/// Appends a record to this thread's ring only (the idle markers, which the prof stream has no
/// kind for).
fn ring_push(kind: Kind, label: &'static str, a: u64, b: u64) {
    if !RINGS_ON.load(Relaxed) {
        return;
    }
    let Some(r) = ring() else { return };
    let e = EPOCH.load(Relaxed);
    if r.epoch.load(Relaxed) != e {
        r.epoch.store(e, Relaxed);
        r.next.store(0, Relaxed);
    }
    let i = r.next.fetch_add(1, Relaxed);
    if i >= RING {
        return; // full: the capture keeps its first RING records per thread
    }
    unsafe {
        *r.recs[i].get() = Rec { t: crate::clock::wall_ns(), kind: kind as u8, label_len: label.len().min(u16::MAX as usize) as u16, label: label.as_ptr() as u64, a, b };
    }
}

/// A span of this thread's timeline until the guard drops (nothing when nothing records).
pub struct Span(&'static str, bool);

pub fn span(name: &'static str) -> Span {
    let on = recording();
    if on {
        push(Kind::SpanBegin, name, 0, 0);
    }
    Span(name, on)
}

impl Drop for Span {
    fn drop(&mut self) {
        if self.1 {
            push(Kind::SpanEnd, self.0, 0, 0);
        }
    }
}

/// A wait of this thread's timeline on `object` until the guard drops, ended by the latest
/// `relax_wake(object)` (a wait the wait registry does not hold: the owner idle).
pub struct Wait(bool);

pub fn wait(what: &'static str, object: u64) -> Wait {
    let on = recording();
    if on {
        push(Kind::WaitBegin, what, object, 0);
    }
    Wait(on)
}

impl Drop for Wait {
    fn drop(&mut self) {
        if self.0 {
            push(Kind::WaitEnd, "", 0, 0);
        }
    }
}

// ------------------------------------------------------------------ marker entries

/// makepad's UI phases (platform thread/ui_hang.rs, found by dlsym): a phase begins / ends;
/// `name` is a static string of the program.
pub extern "C" fn relax_span_begin(name: *const u8, len: usize) {
    let name = unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(name, len)) };
    if name == "idle" {
        ring_push(Kind::IdleBegin, "idle", 0, 0);
        if FRAME_WATCH.load(Relaxed) || HITCH_NS.load(Relaxed) > 0 {
            frame_idle(true);
        }
        return;
    }
    if recording() {
        push(Kind::SpanBegin, name, 0, 0);
    }
    if FRAME_WATCH.load(Relaxed) || HITCH_NS.load(Relaxed) > 0 {
        frame_watch(true, name);
    }
}

pub extern "C" fn relax_span_end(name: *const u8, len: usize) {
    let name = unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(name, len)) };
    if name == "idle" {
        ring_push(Kind::IdleEnd, "idle", 0, 0);
        if FRAME_WATCH.load(Relaxed) || HITCH_NS.load(Relaxed) > 0 {
            frame_idle(false);
        }
        return;
    }
    if recording() {
        push(Kind::SpanEnd, name, 0, 0);
    }
    if FRAME_WATCH.load(Relaxed) || HITCH_NS.load(Relaxed) > 0 {
        frame_watch(false, name);
    }
}

// ---- frames: spikes and hitches (always on; per UI thread, no lock)
//
// A frame runs from the first phase after the previous frame to the UI thread's next wait in
// the event loop (idle or for the GPU) after a Draw. Its idle waits for input that drew nothing
// or for the next vsync do not count. Each frame's phases, the UI thread's waits and its lazy
// compiles go to a fixed log (cleared per frame): a frame over the hitch threshold is analysed
// from it after it ends and raised as a `hitch` event (at most HITCH_PER_S a second; the rest
// are counted).

const FRAME_RECS: usize = 8192;
const HITCH_PER_S: u64 = 4;

#[derive(Clone, Copy)]
pub struct FRec {
    pub t: u64,
    /// 1 phase begin, 2 phase end, 3 wait begin, 4 wait end, 5 compile begin, 6 compile end,
    /// 7 idle begin, 8 idle end.
    pub kind: u8,
    pub name: &'static str,
    pub detail: &'static str,
}

pub struct FrameLog {
    pub depth: u32,
    pub start: u64,
    /// running average of frame time (ns)
    pub avg: u64,
    pub idle: u64,
    pub idle_t0: u64,
    pub in_idle: bool,
    pub drew: bool,
    pub recs: Vec<FRec>,
    pub dropped: u32,
    pub compile_depth: u32,
    pub compile_t0: u64,
    pub compile_ns: u64,
    pub compiles: u32,
    /// probe / count values at the frame's start (only while probes are installed)
    pub probes0: Vec<(String, u64, u64)>,
    /// the frame's waits (outermost): open depth, the open one's start and whether it is on the
    /// owner, their time (of it on the owner) and count (the flight recorder's frame summary)
    pub wait_depth: u32,
    pub wait_t0: u64,
    pub wait_owner: bool,
    pub wait_ns: u64,
    pub owner_ns: u64,
    pub waits: u32,
    /// the open wait began inside a lazy compile; the frame's waits inside lazy compiles (of them
    /// on the owner): the summary's compile and wait times overlap by this much
    pub wait_in_compile: bool,
    pub cwait_ns: u64,
    pub cowner_ns: u64,
    /// the turns of the event loop: what woke this one, and the wakes a Draw may still take in
    pub turns: Turns,
}

/// The UI thread's turns of its event loop (from an idle wait's end to the next) as the frame
/// watcher sees them go by, framed by `frames_of`'s rule: a turn that drew nothing is a wake of
/// its own unless a Draw follows it with no gap over `FRAME_GAP_NS` between the root phases (the
/// frame then starts at it). The timeline's `beats_of` and `why-slow` count the same wakes.
#[derive(Default)]
pub struct Turns {
    /// this turn's first root phase: what woke the loop ("" before one)
    pub woke: &'static str,
    pub drew: bool,
    /// turns since the last frame that drew nothing and that a Draw may still take in
    pub chain: u64,
    pub root_end: u64,
}

#[derive(Debug, PartialEq)]
pub enum TurnEnd {
    /// no phase ran
    Idle,
    /// drew nothing: a wake, unless a Draw takes it in later
    Quiet(&'static str),
    /// drew, and took in this many of the wakes before it
    Drew(u64),
}

impl Turns {
    fn root_begin(&mut self, now: u64, name: &'static str) {
        if now.saturating_sub(self.root_end) > makepad_prof_stream::model::FRAME_GAP_NS {
            // a gap: no Draw takes in the wakes before it
            self.chain = 0;
        }
        if self.woke.is_empty() {
            self.woke = name;
        }
    }

    fn root_end(&mut self, now: u64) {
        self.root_end = now;
    }

    fn draw(&mut self) {
        self.drew = true;
    }

    pub fn end(&mut self) -> TurnEnd {
        let woke = std::mem::take(&mut self.woke);
        let end = if woke.is_empty() {
            TurnEnd::Idle
        } else if self.drew {
            TurnEnd::Drew(std::mem::take(&mut self.chain))
        } else {
            self.chain += 1;
            TurnEnd::Quiet(woke)
        };
        self.drew = false;
        end
    }
}

thread_local! {
    static FL: std::cell::RefCell<Option<Box<FrameLog>>> = const { std::cell::RefCell::new(None) };
}

pub static HITCHES: AtomicU64 = AtomicU64::new(0);

/// Turns of the UI thread's event loop that drew nothing (woken by a timer, a task, a signal and
/// no Draw ran) while frame markers are on (`Turns`), of them the ones a Draw took in after
/// (`QUIET_TAKEN`), and what woke the last `QUIET_RING` (each turn's first phase, a static str
/// packed as `detail` reads it; 0 once taken in): `why-slow`'s count of wakes beside the frames
/// that drew (`FRAMES`). A frame may take in wakes from before a reader's mark (`QUIET_CUT`, the
/// latest mark): `QUIET_TAKEN_CUT` counts those, so a window counts its own wakes only.
pub static QUIET: AtomicU64 = AtomicU64::new(0);
pub static QUIET_TAKEN: AtomicU64 = AtomicU64::new(0);
pub static QUIET_CUT: AtomicU64 = AtomicU64::new(0);
pub static QUIET_TAKEN_CUT: AtomicU64 = AtomicU64::new(0);
const QUIET_RING: usize = 64;
static QUIET_WOKE: [AtomicU64; QUIET_RING] = [const { AtomicU64::new(0) }; QUIET_RING];

fn quiet_wake(woke: &'static str) {
    let n = QUIET.load(Relaxed) as usize;
    QUIET_WOKE[n % QUIET_RING].store((woke.as_ptr() as u64 & ((1 << 47) - 1)) | ((woke.len().min(u16::MAX as usize) as u64) << 48), Release);
    QUIET.store(n as u64 + 1, Release);
}

/// A frame took in the last `n` wakes (the UI thread's, the one that counts them).
fn quiet_taken(n: u64) {
    if n == 0 {
        return;
    }
    let q = QUIET.load(Relaxed);
    let from = q.saturating_sub(n);
    for i in q.saturating_sub(n.min(QUIET_RING as u64))..q {
        QUIET_WOKE[i as usize % QUIET_RING].store(0, Release);
    }
    let cut = QUIET_CUT.load(Acquire);
    if from < cut && cut <= q {
        QUIET_TAKEN_CUT.fetch_add(cut - from, Release);
    }
    QUIET_TAKEN.fetch_add(n, Release);
}

/// A mark for `ui_wakes_since`: frames that drew, wakes seen, taken in, taken in across a mark.
pub fn ui_wakes_mark() -> [u64; 4] {
    let seen = QUIET.load(Acquire);
    QUIET_CUT.store(seen, Release);
    [FRAMES.load(Relaxed), seen, QUIET_TAKEN.load(Acquire), QUIET_TAKEN_CUT.load(Acquire)]
}

/// The frames that drew and the wakes that drew nothing since `mark`, with what woke the wakes
/// (of the last `QUIET_RING` seen): None while no frame markers run. The wakes a Draw may still
/// take in count, as the timeline counts them at its stop.
pub fn ui_wakes_since(mark: [u64; 4]) -> Option<(u64, u64, Vec<(&'static str, usize)>)> {
    if !FRAME_WATCH.load(Relaxed) && HITCH_NS.load(Relaxed) == 0 {
        return None;
    }
    let [frames0, seen0, taken0, cut0] = mark;
    let (frames1, seen1) = (FRAMES.load(Relaxed), QUIET.load(Acquire));
    let (taken1, cut1) = (QUIET_TAKEN.load(Acquire), QUIET_TAKEN_CUT.load(Acquire));
    // the wakes seen since the mark that no frame took in
    let taken = taken1.saturating_sub(taken0).saturating_sub(cut1.saturating_sub(cut0));
    let first = seen0.max(seen1.saturating_sub(QUIET_RING as u64));
    let woke = tally((first..seen1).map(|i| QUIET_WOKE[i as usize % QUIET_RING].load(Acquire)).filter(|&w| w != 0).map(detail));
    Some((frames1.saturating_sub(frames0), seen1.saturating_sub(seen0).saturating_sub(taken), woke))
}
static HITCH_SKIPPED: AtomicU64 = AtomicU64::new(0);
static HITCH_LAST_NS: AtomicU64 = AtomicU64::new(0);
static HITCH_WINDOW: AtomicU64 = AtomicU64::new(0);

fn frame_rec(l: &mut FrameLog, kind: u8, name: &'static str, detail: &'static str) {
    if l.recs.len() < FRAME_RECS {
        l.recs.push(FRec { t: crate::clock::wall_ns(), kind, name, detail });
    } else {
        l.dropped += 1;
    }
}

/// A phase begins / ends on this thread (makepad's ui_hang markers).
fn frame_watch(begin: bool, name: &'static str) {
    let _k = crate::zone_alloc::kept();
    let now = crate::clock::wall_ns();
    if begin && name == "gpu-wait" {
        frame_finish(now);
    }
    let _ = FL.try_with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else { return };
        let l = g.get_or_insert_with(|| {
            Box::new(FrameLog { depth: 0, start: 0, avg: 0, idle: 0, idle_t0: 0, in_idle: false, drew: false, recs: Vec::with_capacity(FRAME_RECS), dropped: 0, compile_depth: 0, compile_t0: 0, compile_ns: 0, compiles: 0, probes0: Vec::new(), wait_depth: 0, wait_t0: 0, wait_owner: false, wait_ns: 0, owner_ns: 0, waits: 0, wait_in_compile: false, cwait_ns: 0, cowner_ns: 0, turns: Turns::default() })
        });
        if begin {
            if l.start == 0 {
                l.start = now;
                l.idle = 0;
                l.drew = false;
                l.recs.clear();
                l.dropped = 0;
                l.compile_ns = 0;
                l.compiles = 0;
                l.probes0.clear();
                l.wait_ns = 0;
                l.owner_ns = 0;
                l.waits = 0;
                l.cwait_ns = 0;
                l.cowner_ns = 0;
                if l.wait_depth > 0 {
                    l.wait_t0 = now;
                }
                if HITCH_NS.load(Relaxed) > 0 && super::instrument::any_counters() {
                    l.probes0 = super::instrument::counters();
                }
            }
            if l.depth == 0 {
                super::flightrec::ui_root(now);
                l.turns.root_begin(now, name);
            }
            l.depth += 1;
            frame_rec(l, 1, name, "");
            return;
        }
        l.depth = l.depth.saturating_sub(1);
        if l.start != 0 {
            frame_rec(l, 2, name, "");
        }
        if l.depth == 0 {
            super::flightrec::ui_root(0);
            l.turns.root_end(now);
        }
        if name == "Draw" {
            l.turns.draw();
            if l.start != 0 {
                l.drew = true;
            }
        }
    });
}

/// Idle waits are explicit so short input and vsync waits never inflate frame time.
fn frame_idle(begin: bool) {
    let _k = crate::zone_alloc::kept();
    let now = crate::clock::wall_ns();
    if begin {
        frame_finish(now);
    }
    let _ = FL.try_with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else { return };
        let Some(l) = g.as_mut() else { return };
        if begin {
            if l.depth != 0 {
                return;
            }
            // a turn ends: one that ran and drew nothing is a wake of its own until a Draw takes it in
            match l.turns.end() {
                TurnEnd::Quiet(woke) => quiet_wake(woke),
                TurnEnd::Drew(n) => quiet_taken(n),
                TurnEnd::Idle => {}
            }
            if l.start != 0 {
                frame_rec(l, 7, "idle", "");
            }
            l.in_idle = true;
            l.idle_t0 = now;
        } else if l.in_idle {
            l.in_idle = false;
            if l.start != 0 {
                l.idle += now - l.idle_t0.max(l.start);
                frame_rec(l, 8, "idle", "");
            }
        }
    });
}

/// Finish at a root event-loop wait so the work after Draw stays in the frame.
fn frame_finish(now: u64) {
    let done = FL.try_with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else { return None };
        let Some(l) = g.as_mut() else { return None };
        if l.depth != 0 || l.start == 0 || !l.drew {
            return None;
        }
        FRAMES.fetch_add(1, Relaxed);
        let ms = now.saturating_sub(l.start).saturating_sub(l.idle);
        // a wait still open at the frame's end counts up to it
        let (open_w, open_o) = if l.wait_depth > 0 { let w = now.saturating_sub(l.wait_t0.max(l.start)); (w, if l.wait_owner { w } else { 0 }) } else { (0, 0) };
        let (open_cw, open_co) = if l.wait_in_compile { (open_w, open_o) } else { (0, 0) };
        super::flightrec::frame(super::flightrec::Fr {
            t0: l.start,
            t1: now,
            idle: l.idle,
            compile_ns: l.compile_ns,
            compiles: l.compiles,
            wait_ns: l.wait_ns + open_w,
            owner_ns: l.owner_ns + open_o,
            waits: l.waits,
            cwait_ns: l.cwait_ns + open_cw,
            cowner_ns: l.cowner_ns + open_co,
        });
        let avg = l.avg;
        l.avg = if avg == 0 { ms } else { (avg * 15 + ms) / 16 };
        let start = l.start;
        l.start = 0;
        // a test run's slow frames are its verdict's, not the inbox's
        if !crate::jit::FIRST_PRESENT.load(Relaxed) || super::TEST_RUN.load(Relaxed) {
            return None;
        }
        let spike = FRAME_WATCH.load(Relaxed) && avg > 0 && ms > 100_000_000 && ms > avg * 4;
        let th = HITCH_NS.load(Relaxed);
        let hitch = th > 0 && ms >= th;
        if !spike && !hitch {
            return None;
        }
        let analysis = if hitch { Some(super::hooks::analyse_hitch(l, start, now)) } else { None };
        Some((spike, ms, avg, analysis))
    });
    let Ok(Some((spike, ms, avg, analysis))) = done else { return };
    if analysis.is_some() {
        super::flightrec::hitch(ms, avg);
    }
    if spike {
        super::events::emit(
            "spike",
            "frame",
            &format!("\"frame_ms\":{:.1},\"typical_ms\":{:.1},\"more\":[\"why-slow\",\"timeline start\",\"frame slowest\"]", ms as f64 / 1e6, avg as f64 / 1e6),
        );
    }
    if let Some(a) = analysis {
        let n = HITCHES.fetch_add(1, Relaxed) + 1;
        // at most HITCH_PER_S events a second; the others are counted in the next one
        let sec = now / 1_000_000_000;
        let w = HITCH_WINDOW.load(Relaxed);
        let in_window = if w >> 8 == sec { w & 0xff } else { 0 };
        if in_window >= HITCH_PER_S {
            HITCH_SKIPPED.fetch_add(1, Relaxed);
            return;
        }
        HITCH_WINDOW.store((sec << 8) | (in_window + 1), Relaxed);
        let skipped = HITCH_SKIPPED.swap(0, Relaxed);
        let last = HITCH_LAST_NS.swap(now, Relaxed);
        let since_last = if last == 0 { String::new() } else { format!(",\"since_last_hitch_ms\":{:.0}", now.saturating_sub(last) as f64 / 1e6) };
        super::events::emit(
            "hitch",
            &format!("hitch {}", n),
            &format!(
                "\"frame_ms\":{:.1},\"threshold_ms\":{},\"typical_ms\":{:.1},\"hitch\":{},\"not_reported\":{}{},{},\"more\":[\"events on=hitch\",\"why-slow\",\"timeline start\",\"probes\"]",
                ms as f64 / 1e6,
                HITCH_NS.load(Relaxed) / 1_000_000,
                avg as f64 / 1e6,
                n,
                skipped,
                since_last,
                a
            ),
        );
    }
}

/// A lazy compile on this thread (jit.rs rt_compile): counted in the frame log of a UI thread
/// that is inside a frame (outermost compile only).
pub struct CompileMark(bool);

impl CompileMark {
    #[inline]
    pub fn begin() -> CompileMark {
        if HITCH_NS.load(Relaxed) == 0 {
            return CompileMark(false);
        }
        let on = FL
            .try_with(|c| {
                let Ok(mut g) = c.try_borrow_mut() else { return false };
                let Some(l) = g.as_mut() else { return false };
                if l.start == 0 {
                    return false;
                }
                l.compile_depth += 1;
                if l.compile_depth == 1 {
                    l.compile_t0 = crate::clock::wall_ns();
                    frame_rec(l, 5, "compile", "");
                }
                true
            })
            .unwrap_or(false);
        CompileMark(on)
    }
}

impl Drop for CompileMark {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        let _ = FL.try_with(|c| {
            let Ok(mut g) = c.try_borrow_mut() else { return };
            let Some(l) = g.as_mut() else { return };
            l.compile_depth = l.compile_depth.saturating_sub(1);
            if l.compile_depth == 0 {
                l.compile_ns += crate::clock::wall_ns().saturating_sub(l.compile_t0);
                l.compiles += 1;
                frame_rec(l, 6, "compile", "");
            }
        });
    }
}

/// The wait registry's hook (relax_base::waits::TRACE, set while recording): a wait begins (its
/// kind, detail label and object) or ends.
fn wait_trace(begin: bool, kind: &'static str, detail: &'static str, object: u64) {
    if HITCH_NS.load(Relaxed) > 0 {
        let _ = FL.try_with(|c| {
            let Ok(mut g) = c.try_borrow_mut() else { return };
            if let Some(l) = g.as_mut() {
                if l.start != 0 {
                    frame_rec(l, if begin { 3 } else { 4 }, kind, detail);
                }
                // the frame summary's waits (outermost only)
                if begin {
                    if l.wait_depth == 0 {
                        l.wait_t0 = crate::clock::wall_ns();
                        l.wait_owner = kind == "owner";
                        l.wait_in_compile = l.compile_depth > 0;
                    }
                    l.wait_depth += 1;
                } else if l.wait_depth > 0 {
                    l.wait_depth -= 1;
                    if l.wait_depth == 0 && l.start != 0 {
                        let w = crate::clock::wall_ns().saturating_sub(l.wait_t0.max(l.start));
                        l.wait_ns += w;
                        if l.wait_owner {
                            l.owner_ns += w;
                        }
                        if l.wait_in_compile {
                            l.cwait_ns += w;
                            if l.wait_owner {
                                l.cowner_ns += w;
                            }
                        }
                        l.waits += 1;
                    }
                }
            }
        });
    }
    if !recording() {
        return;
    }
    if begin {
        // the detail string travels packed in `b`: pointer (47 bits) and length (16 bits)
        push(Kind::WaitBegin, kind, object, (detail.as_ptr() as u64 & ((1 << 47) - 1)) | ((detail.len().min(0xffff) as u64) << 48));
    } else {
        push(Kind::WaitEnd, "", 0, 0);
    }
}

// ---- the GPU lane: spans the platform reports when its command buffers complete (Metal:
// GPUStartTime / GPUEndTime; Vulkan: timestamp queries calibrated to the CPU clock), in the
// host's raw monotonic clock (Linux CLOCK_MONOTONIC, macOS CLOCK_UPTIME_RAW = mach_absolute_time)

pub static GPU: Mutex<Vec<(u64, u64, &'static str)>> = Mutex::new(Vec::new());
const GPU_MAX: usize = 1 << 16;

/// The raw monotonic clock in ns (the domain of the platform's GPU span times).
fn raw_now_ns() -> u64 {
    #[cfg(unix)]
    {
        #[repr(C)]
        struct Ts {
            s: i64,
            ns: i64,
        }
        extern "C" {
            fn clock_gettime(id: i32, ts: *mut Ts) -> i32;
        }
        #[cfg(target_vendor = "apple")]
        let id = 8; // CLOCK_UPTIME_RAW
        #[cfg(not(target_vendor = "apple"))]
        let id = 1; // CLOCK_MONOTONIC
        let mut ts = Ts { s: 0, ns: 0 };
        unsafe { clock_gettime(id, &mut ts) };
        ts.s as u64 * 1_000_000_000 + ts.ns as u64
    }
    #[cfg(not(unix))]
    {
        crate::clock::wall_ns()
    }
}

/// makepad's GPU backends: a pass (`name`, static) ran on the GPU from `begin` to `end` (raw
/// monotonic ns). Recorded only while the timeline records.
pub extern "C" fn relax_gpu_span(name: *const u8, len: usize, begin: u64, end: u64) {
    let _kept = crate::zone_alloc::kept();
    if !recording() || end < begin {
        return;
    }
    let name = unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(name, len)) };
    if super::pstream::viewing() {
        super::pstream::gpu_span(name, begin, end);
    }
    if !RINGS_ON.load(Relaxed) {
        return;
    }
    // raw -> the timeline's clock (wall_ns): the offset between the two read now
    let off = raw_now_ns() as i128 - crate::clock::wall_ns() as i128;
    let map = |t: u64| (t as i128 - off).max(0) as u64;
    let mut g = GPU.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() < GPU_MAX {
        g.push((map(begin), map(end), name));
    }
}

/// Relax std's futex wakes (sync/raw.rs: a contended unlock, a notify, an unpark).
pub extern "C" fn relax_wake(addr: usize) {
    if recording() {
        push(Kind::Wake, "", addr as u64, 0);
    }
}

// ------------------------------------------------------------------ capture control

/// `n` of each name, most first (then by name).
pub fn tally<'a>(names: impl Iterator<Item = &'a str>) -> Vec<(&'a str, usize)> {
    let mut v: Vec<(&str, usize)> = Vec::new();
    for n in names {
        match v.iter_mut().find(|x| x.0 == n) {
            Some(x) => x.1 += 1,
            None => v.push((n, 1)),
        }
    }
    v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    v
}

#[cfg(test)]
mod tests {
    /// The always-on frame watcher counts the same: a turn that ran and drew nothing is a quiet
    /// wake, named by its first phase, unless a frame takes it in; a turn that drew is a frame
    /// (`why-slow`'s UI line).
    #[test]
    fn the_frame_watcher_counts_quiet_wakes_by_what_woke_them() {
        super::set_frame_watch(true);
        let wakes = std::thread::spawn(|| {
            let turn = |drew: bool| {
                super::frame_idle(false);
                super::frame_watch(true, "Timer");
                super::frame_watch(false, "Timer");
                if drew {
                    super::frame_watch(true, "Draw");
                    super::frame_watch(false, "Draw");
                }
                super::frame_watch(true, "tasks");
                super::frame_watch(false, "tasks");
                super::frame_idle(true);
            };
            // two wakes before the mark, one after it: the Draw right after takes in all three,
            // the window's own one off its count; the wake after the Draw stands
            turn(false);
            turn(false);
            let mark = super::ui_wakes_mark();
            for drew in [false, true, false] {
                turn(drew);
            }
            super::ui_wakes_since(mark)
        })
        .join()
        .unwrap();
        super::set_frame_watch(false);
        assert_eq!(wakes, Some((1, 1, vec![("Timer", 1)])));
    }

    #[test]
    fn a_draw_takes_in_the_wakes_up_to_it_not_those_before_a_gap() {
        use super::TurnEnd::*;
        let mut t = super::Turns::default();
        let mut turn = |t0: u64, names: &[&'static str]| {
            for (i, n) in names.iter().enumerate() {
                let at = t0 + i as u64 * 100_000;
                t.root_begin(at, n);
                if *n == "Draw" {
                    t.draw();
                }
                t.root_end(at + 50_000);
            }
            t.end()
        };
        let ms = 1_000_000;
        // an idle app's timer: 500 ms apart, each wake stands
        assert_eq!(turn(0, &["Timer", "tasks"]), Quiet("Timer"));
        assert_eq!(turn(500 * ms, &["Timer", "tasks"]), Quiet("Timer"));
        // 60 Hz: the wakes 5 ms before the Draw are its frame's (the first stood: 500 ms gap)
        assert_eq!(turn(1000 * ms, &["platform-ops"]), Quiet("platform-ops"));
        assert_eq!(turn(1005 * ms, &["platform-ops"]), Quiet("platform-ops"));
        assert_eq!(turn(1010 * ms, &["platform-ops", "Draw", "submit"]), Drew(2));
        // a wake 40 ms before a Draw stands (the gap is over FRAME_GAP_NS)
        assert_eq!(turn(1020 * ms, &["Timer"]), Quiet("Timer"));
        assert_eq!(turn(1060 * ms, &["Draw"]), Drew(0));
        // a turn with no phase is no wake
        assert_eq!(t.end(), Idle);
    }
}

pub fn detail(b: u64) -> &'static str {
    let (p, n) = (b & ((1 << 47) - 1), (b >> 48) as usize);
    if p == 0 || n == 0 {
        return "";
    }
    unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(p as *const u8, n)) }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    // the rings of the threads that stay go on with them; no one reads these rings outside a capture
    RINGS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| {
        let ended = r.ended.load(Relaxed);
        if ended {
            drop(Box::from_raw(*r as *const Ring as *mut Ring));
        }
        !ended
    });
    reset(&GPU, Mutex::new(Vec::new()));
}
