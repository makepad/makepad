//! Building a slot's code: the compile-on-first-call path, RIR builds, deferred loads, in-flight builds.

use super::*;

/// One compile the main thread waited for (RELAX_MAIN_COMPILE_LOG): wall interval, the slot,
/// how it was satisfied and where its wall time went (ns).
#[derive(Clone, Copy, Default)]
pub struct MainCompile {
    pub start: u64,
    pub end: u64,
    pub slot: u32,
    /// MAIN_HOW_*: the first way the slot was satisfied
    pub how: u8,
    /// typeck ahead off the unit, waiting for owner thread, front (typeck + lower on owner thread),
    /// back (opt + codegen off the unit), on owner thread after back end, waiting for another thread's build
    pub ns: [u64; 6],
    /// thread CPU of the front, the optimisation and the code generation (wall vs CPU: work vs
    /// waiting / descheduling)
    pub cpu: [u64; 3],
    /// RIR instructions entering optimisation (after the front's inlining) and entering codegen
    pub insts: [u32; 2],
    /// the longest owner-queue wait of its requests (ns), and what the owner served when that
    /// request was queued: class + 1 (0: idle) and requester
    pub behind_ns: u64,
    pub behind: u8,
    pub behind_from: u64,
    /// where that served request was made (its owner::call site)
    pub behind_site: Option<&'static std::panic::Location<'static>>,
    /// compile jobs running at its start, and the queued speculative, O2 and O3 builds (after the
    /// first present only: postframe.rs)
    pub jobs: u32,
    pub queued: [u32; 3],
    /// (RELAX_MAIN_COMPILE_LOG) the owner's front of the slot itself, not its candidates': the
    /// take and lowering, the inline candidates (with their nested fronts), the tail facts, the
    /// rest of the preparation (wall ns)
    pub front: [u64; 4],
    /// its preparation's shape: ready candidates, deferred candidates, tail facts
    pub prep: [u32; 3],
    /// the back end on this thread: the memo key, its lookup, a hit's copies, a miss's copy of the
    /// preparation, the signatures and notes after codegen, the memo store, the pc section (wall ns)
    pub back: [u64; 7],
    /// the program's collect epoch at the compile's start and end (moved: a front write, such as a
    /// crate loaded on demand, ran inside it)
    pub epoch: [u64; 2],
    /// the slot's own take of a lowering made ahead (wall ns): taken, and refused or absent
    pub take: [u64; 2],
    /// the wall between the phases: before the type check, the owner's front request outside
    /// split_begin's front, its hand-back to the caller, the finish's own work on the owner, and
    /// the finish's hand-back (ns)
    pub gap: [u64; 5],
    /// (the owner's end of a request, for its hand-back)
    pub mark: u64,
    /// the finish's own work: the deferred candidates' RIR and the end of the flight, the slot's
    /// own optimised RIR, the install, and the cache record's deferral inside it (wall ns)
    pub fin: [u64; 4],
    /// the install by part: its references, the emit and link, the code index and its notes, the
    /// pc map and history, the real-time walk and references noted, the borrow check's note, the
    /// rest of the install, and install_compiled's work after it (wall ns)
    pub inst: [u64; 8],
    /// the preparation's rest by part: the digest gate's digest, a baseline body's copy of its
    /// lowering (wall ns)
    pub prest: [u64; 2],
    /// install_compiled's work after the install by part: up to the speculative builds' queueing
    /// (the counter, the tier verdict, O2's queueing), that queueing, and the completed body's drop
    /// (wall ns)
    pub aft: [u64; 3],
    /// the owner's own work between requests when main's longest owner wait began and the owner
    /// served no request (owner::OWN_NOW; 0: none)
    pub behind_own: u8,
}

pub(super) fn slot_note<T: Copy + Default>(v: &relax_session::sync::Mutex<Vec<T>>, id: u32, f: impl FnOnce(&mut T)) {
    let mut g = v.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() <= id as usize {
        g.resize(id as usize + 1, T::default());
    }
    f(&mut g[id as usize]);
}

pub(super) struct PrepDepth(pub(super) u32);

impl PrepDepth {
    pub(super) fn enter() -> PrepDepth {
        PrepDepth(PREP_DEPTH.with(|d| { let n = d.get() + 1; d.set(n); n }))
    }
}

impl Drop for PrepDepth {
    fn drop(&mut self) {
        PREP_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub const MAIN_HOW_NAMES: [&str; 7] = ["done", "cache", "spec", "inflight", "split", "plain", "memo"];

/// The compile record work on this thread adds to: the served request's requester's on the
/// owner, this thread's own elsewhere.
pub(crate) fn main_rec_target() -> *const () {
    let at = MAIN_REC_AT.try_with(|r| r.get()).unwrap_or(std::ptr::null());
    if !at.is_null() {
        return at as *const ();
    }
    MAIN_REC.try_with(|c| c as *const std::cell::Cell<Option<MainCompile>> as *const ()).unwrap_or(std::ptr::null())
}

/// Adds to the main thread's current record (no-op elsewhere).
pub(super) fn main_rec(f: impl FnOnce(&mut MainCompile)) {
    let at = main_rec_target() as *const std::cell::Cell<Option<MainCompile>>;
    if at.is_null() {
        return;
    }
    // SAFETY: the requester whose record it is waits for this request (or it is this thread's)
    let c = unsafe { &*at };
    if let Some(mut r) = c.get() {
        f(&mut r);
        c.set(Some(r));
    }
}

/// A request of the main thread's compile waited `queue` ns in the owner's queue, queued while the
/// owner served class `class` (u8::MAX: idle) for thread `from` (owner.rs, on the requester).
pub(crate) fn main_rec_behind(queue: u64, class: u8, from: u64, site: Option<&'static std::panic::Location<'static>>, own: u8) {
    main_rec(|r| {
        if queue > r.behind_ns {
            r.behind_ns = queue;
            r.behind_own = own;
            r.behind = if class == u8::MAX { 0 } else { class + 1 };
            r.behind_from = from;
            r.behind_site = site;
        }
    });
}

pub(super) fn main_how(how: u8) {
    if cfg!(feature = "makepados") && how != 3 && BOOT_COMPILE_KIND.get() == Some(u8::MAX) {
        BOOT_COMPILE_KIND.set(Some(how));
    }
    main_rec(|r| {
        if r.how == u8::MAX {
            r.how = how;
        }
    });
}

/// std::relax::realtime_thread: the calling thread counts as real-time from now on (as one
/// RELAX_RT_THREADS names, or one with a real-time policy), and as a thread that holds a core
/// against a deadline in the CPU budget (its placement of builds: `fast_room`).
pub(crate) extern "C" fn __relax_realtime_thread() {
    RT_THREAD.with(|t| t.set(true));
    makepad_cpu_budget::set_thread_deadline(true);
    realtime_live(None);
    realtime_resume_urgent();
}

/// The calling thread's Background work is behind while it lives (`set_thread_work`), and the kind
/// it had again after.
pub(super) struct WorkBehind(pub(super) u8);

impl WorkBehind {
    pub(super) fn on() -> WorkBehind {
        let was = makepad_cpu_budget::thread_work();
        makepad_cpu_budget::set_thread_work(makepad_cpu_budget::WORK_BEHIND);
        WorkBehind(was)
    }
}

impl Drop for WorkBehind {
    fn drop(&mut self) {
        makepad_cpu_budget::set_thread_work(self.0);
    }
}

/// A real-time thread is live: std::relax::realtime_thread marked one, a thread took a name
/// RELAX_RT_THREADS lists, or one under a real-time policy compiled lazily.
pub(crate) fn rt_live() -> bool {
    RT_LIVE.load(Ordering::Relaxed)
}

/// Real-time thread `name` (None: the calling thread) is live. Nothing after the first call.
pub(crate) fn realtime_live(name: Option<&str>) {
    if RT_LIVE.load(Ordering::Relaxed) || RT_LIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    if crate::run::VERBOSE.load(Ordering::Relaxed) {
        crate::zone_alloc::kept_with(|| {
            let name = name.map_or_else(|| os::thread::name(os::thread::current()), str::to_string);
            eprintln!("relax: real-time thread `{name}` is live: tier-up builds run at idle priority from now on");
        });
    }
    queue::wake_all();
}

/// Thread name `name` is one RELAX_RT_THREADS lists (contains one of its names).
pub(crate) fn rt_named(name: &str) -> bool {
    !name.is_empty() && rt_names().iter().any(|n| name.contains(n.as_str()))
}

/// The calling thread runs under a real-time policy, marked itself (std::relax::realtime_thread),
/// or RELAX_RT_THREADS=name,.. names it. Asked at each lazy compile, not cached: a thread's
/// policy and name are set after it starts.
/// is_realtime_thread for a runtime entry that must not panic: a thread past its locals'
/// teardown counts as one.
pub(crate) fn realtime_thread_entry() -> bool {
    RT_THREAD.try_with(|t| t.get()).unwrap_or(true) || os::thread::realtime() || !rt_names().is_empty() && rt_named(&os::thread::name(os::thread::current()))
}

pub fn is_realtime_thread() -> bool {
    if RT_THREAD.with(|t| t.get()) || os::thread::realtime() {
        return true;
    }
    !rt_names().is_empty() && rt_named(&os::thread::name(os::thread::current()))
}

pub(super) unsafe fn compile_slot_on_stack(up: *mut Unit, id: u32) -> u64 {
    // Direct requests can bypass rt_compile_in. Never let an unnamed pool
    // slot reach the legacy front, owner build or lazy flight.
    if !(&*up).hydrate.is_ready() && (&*up).hydrate.pool_bridge().is_some() {
        if let Some(at) = pool_before_front(up, id) { return at; }
    }
    if let Some(bridge) = (&*up).hydrate.pool_bridge() {
        if bridge.symbol(id).is_some() && !(&*up).fns[id as usize].is_compiled() {
            if let Some(at) = pool_demand::demand_post_attach(up, id) { return at; }
            if (&*up).front.slot_keys.get(&id).is_none() {
                let result = Unit::demand_pool_slot(up, id);
                if let Err(e) = result {
                    eprintln!("relax: cannot bind pool slot {id}: {e}");
                    return (&*up).failed_hydration_target();
                }
            }
        }
    }
    // a real-time thread (audio callback) should never meet a lazy stub: the program marks its
    // real-time code (std::relax::realtime) and everything it reaches is compiled then, and
    // hot reload compiles what patched code reaches before installing it (reload.rs). One that
    // still does is reported with what it compiled and how long the thread stalled, and
    // everything that slot reaches is compiled at once, ahead of its next calls (and recorded
    // for the next run's mark).
    if !owner::is_owner() && queue::takes_jobs() && is_realtime_thread() && !(*up).aux && !(&*up).fns[id as usize].is_compiled() {
        realtime_live(None);
        // the JIT code that called it (which code version missed it, and whether the reach had
        // walked it): a frame-pointer walk, taken on every miss (the thread stalls for a compile
        // anyway), so a miss in a run nobody traced still says where the reach has its hole
        let mut frames = [0u64; crate::inspect::heap::DEPTH];
        let nframes = crate::inspect::heap::capture_host(&mut frames) as usize;
        let t = wall_ns();
        let a = compile_slot_on_stack_rt(up, id);
        realtime_reach(up, vec![id], "miss");
        let dt = wall_ns() - t;
        crate::postframe::rt_compile(t, dt);
        let n = RT_LAZY.fetch_add(1, Ordering::Relaxed);
        RT_LAZY_NS.fetch_add(dt, Ordering::Relaxed);
        // the first few and every long stall by name, with their caller (RELAX_RT_TRACE: every
        // miss's caller); the total at exit (run.rs summary)
        let named = n < 3 || dt >= 1_000_000;
        if named {
            let name = (&*up).display_name(id);
            eprintln!("relax: real-time thread `{}` stalled {:.2} ms compiling `{}` on its first call (a lazy compile on a real-time thread)", os::thread::name(os::thread::current()), dt as f64 / 1e6, name);
        }
        if nframes > 0 && (named || rt_trace()) {
            let upn = up as usize;
            owner::post(owner::Class::Publish, move || unsafe { realtime_miss_caller(upn as *mut Unit, id, &frames[..nframes]) });
        }
        return a;
    }
    // RELAX_CACHE_TRACE: which code version a program thread's lazy call came from (the
    // trace says whether the slot then linked or compiled)
    if crate::cache::trace_on() && !owner::is_owner() && !(&*up).fns[id as usize].is_compiled() {
        let mut frames = [0u64; crate::inspect::heap::DEPTH];
        let n = crate::inspect::heap::capture_host(&mut frames) as usize;
        let upn = up as usize;
        owner::post(owner::Class::Publish, move || unsafe { trace_lazy_caller(upn as *mut Unit, id, &frames[..n]) });
    }
    compile_slot_on_stack_rt(up, id)
}

/// The cache trace's `caller` line of a lazy call of slot `id` (owner thread).
pub(super) unsafe fn trace_lazy_caller(up: *mut Unit, id: u32, frames: &[u64]) {
    let u = &*up;
    let who = frames.iter().map(|r| r.wrapping_sub(1)).find(|pc| u.find_fn(*pc).is_some())
        .map_or("no JIT frame".to_string(), |pc| describe_code(u, pc).unwrap_or_else(|| format!("{:#x}", pc)));
    crate::cache::trace_lookup(u, id, &format!("caller {}", who.replace(['\t', '\n'], " ")));
}

pub(super) unsafe fn compile_slot_on_stack_rt(up: *mut Unit, id: u32) -> u64 {
    let _census_context = (&*up).exec_context(relax_codegen::exec_census::active() && crate::exec_profile::is_call(up as usize, id));

    let cost_origin = if relax_codegen::fncost::enabled() && crate::clock::TYS_ORIGIN.try_with(|o| o.get() == "fncost-ahead").unwrap_or(false) { "ahead" } else { "lazy-on-call" };
    let _cost = relax_codegen::fncost::Record::new(id, 0, cost_origin);
    relax_codegen::fncost::event("call", id);
    let on_main = MAIN_TID.load(Ordering::Relaxed) == me() && !owner::is_owner();
    // every program thread's lazy compile is recorded while the flight recorder runs: a long one
    // is named there with where its time went (an app lock held across a first call is held that
    // long, and the UI waiting for that lock waits for the compile)
    let _label = on_main.then(|| crate::postframe::ActiveLabelGuard::enter(3, &(&*up).fns[id as usize].name()));
    let recorded = on_main || !owner::is_owner() && crate::inspect::flightrec::on();
    if recorded {
        let mut rec = MainCompile { start: wall_ns(), slot: id, how: u8::MAX, ..Default::default() };
        if main_compile_log() { rec.epoch[0] = (&*up).tcx.collect_epoch.load(Ordering::Relaxed); }
        if FIRST_PRESENT.load(Ordering::Relaxed) {
            rec.jobs = BG_ACTIVE.load(Ordering::Relaxed);
            let len = |n: Option<usize>| n.map_or(u32::MAX, |n| n as u32);
            let counts = queue::counts();
            rec.queued = [len(Some(counts[0] + counts[3])), len(Some(counts[1])), len(Some(counts[2]))];
        }
        MAIN_REC.with(|c| c.set(Some(rec)));
    }
    let r = compile_slot_on_stack_inner(up, id);
    if recorded {
        if let Some(mut rec) = MAIN_REC.with(|c| c.take()) {
            rec.end = wall_ns();
            if main_compile_log() { rec.epoch[1] = (&*up).tcx.collect_epoch.load(Ordering::Relaxed); }
            let name = (&*up).fns[id as usize].name();
            if rec.end - rec.start >= crate::postframe::STALL_LOG_NS {
                lazy_long_event(name, &rec);
            }
            if on_main {
                crate::postframe::main_compile(name, &rec);
                if main_compile_log() {
                    MAIN_COMPILES.lock().unwrap().push(rec);
                }
            }
        }
    }
    r
}

/// The flight recorder's line for a long lazy compile (`compile.lazy-long`): the thread that made
/// the first call, the wall time, where it went and how the slot was satisfied (a = slot,
/// b = wall us).
pub(super) fn lazy_long_event(name: &str, r: &MainCompile) {
    let ms = |ns: u64| ns as f64 / 1e6;
    let how = MAIN_HOW_NAMES.get(r.how as usize).copied().unwrap_or("?");
    let text = format!("{:.1} ms on {}: owner queue {:.1}, typeck ahead {:.1}, front {:.1}, back {:.1}, finish {:.1}, in-flight wait {:.1}; {how}; #{} {}",
        ms(r.end - r.start), os::thread::name(os::thread::current()), ms(r.ns[1]), ms(r.ns[0]), ms(r.ns[2]), ms(r.ns[3]), ms(r.ns[4]), ms(r.ns[5]), r.slot, short_name(name));
    crate::inspect::flightrec::event("compile.lazy-long", &text, r.slot as u64, (r.end - r.start) / 1000);
}

#[inline]
pub(super) unsafe fn slot_ready_fast(u: &Unit, id: u32) -> Option<u64> {
    if u.session.runtime.profile || u.session.options.no_codegen { return None; }
    let stub = u.slots.stub(id);
    let cur = SlotWord::of(&u.slots, id).load(Ordering::Acquire);
    (cur != 0 && cur != stub).then_some(cur)
}

// A lazy call is timed on its calling thread, including waits for the owner. The owner's
// compile_slot_locked can satisfy the request in its second cache lookup after a race.
static BOOT_LINK_MAIN_COUNT: AtomicU64 = AtomicU64::new(0);
static BOOT_LINK_MAIN_NS: AtomicU64 = AtomicU64::new(0);
static BOOT_LINK_OTHER_COUNT: AtomicU64 = AtomicU64::new(0);
static BOOT_LINK_OTHER_NS: AtomicU64 = AtomicU64::new(0);
static BOOT_COMPILE_MAIN_COUNT: AtomicU64 = AtomicU64::new(0);
static BOOT_COMPILE_MAIN_NS: AtomicU64 = AtomicU64::new(0);
static BOOT_COMPILE_OTHER_COUNT: AtomicU64 = AtomicU64::new(0);
static BOOT_COMPILE_OTHER_NS: AtomicU64 = AtomicU64::new(0);
static SLOWEST_MIN_NS: AtomicU64 = AtomicU64::new(0);
pub(super) static AHEAD_VALUE_DEFERS: AtomicU64 = AtomicU64::new(0);
pub(super) static SPEC_OUTCOMES: [AtomicU64; 36] = [const { AtomicU64::new(0) }; 36];
pub(super) static STARTUP_SPEC_QUEUED: AtomicU64 = AtomicU64::new(0);
static STARTUP_SPEC_BUILT: AtomicU64 = AtomicU64::new(0);
static STARTUP_SPEC_HITS: AtomicU64 = AtomicU64::new(0);
static STARTUP_SPEC_LATE: AtomicU64 = AtomicU64::new(0);
/// Startup admissions last only through the first present. In particular a
/// failed take must leave the slot eligible for normal speculation afterwards.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum StartupSlot {
    #[default]
    Unseen,
    Queued,
    Waiting,
    Staged,
    ReadyUse,
    LateUse,
    Used,
}

pub(super) static STARTUP_SLOTS: relax_session::sync::Mutex<Vec<StartupSlot>> = relax_session::sync::Mutex::new(Vec::new());

fn startup_slot(id: u32, visit: impl FnOnce(&mut StartupSlot) -> bool) -> bool {
    let mut g = STARTUP_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    if past_startup() { return false; }
    if g.len() <= id as usize {
        crate::zone_alloc::kept_with(|| g.resize(id as usize + 1, StartupSlot::Unseen));
    }
    visit(&mut g[id as usize])
}

pub(super) fn reserve_startup_spec(id: u32) -> bool {
    startup_slot(id, |s| {
        if *s != StartupSlot::Unseen { return false; }
        *s = StartupSlot::Queued;
        true
    })
}

/// The first request orders demand against staging, before waiting for a
/// claim or a flight. A second requester cannot turn a late use into a hit.
pub(super) fn startup_demand(id: u32) -> bool {
    startup_slot(id, |s| match *s {
        StartupSlot::Unseen | StartupSlot::Queued => { *s = StartupSlot::Waiting; false }
        StartupSlot::Staged => { *s = StartupSlot::ReadyUse; true }
        StartupSlot::ReadyUse | StartupSlot::LateUse => true,
        _ => false,
    })
}

pub(super) fn startup_spec_staged(id: u32) {
    startup_slot(id, |s| {
        *s = match *s {
            StartupSlot::Queued => StartupSlot::Staged,
            StartupSlot::Waiting => StartupSlot::LateUse,
            _ => return false,
        };
        STARTUP_SPEC_BUILT.fetch_add(1, Ordering::Relaxed);
        true
    });
}

/// Called by the owner after confirming that staged code was installed.
pub(super) fn startup_spec_used(id: u32) -> bool {
    startup_slot(id, |s| {
        let count = match *s {
            StartupSlot::ReadyUse => &STARTUP_SPEC_HITS,
            StartupSlot::LateUse => &STARTUP_SPEC_LATE,
            _ => return false,
        };
        *s = StartupSlot::Used;
        count.fetch_add(1, Ordering::Relaxed);
        true
    })
}

pub(super) fn startup_spec_report() {
    *STARTUP_SLOTS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
    if !crate::run::VERBOSE.load(Ordering::Relaxed) { return; }
    eprintln!("relax: ahead: {} deferred before emitting RIR for missing values", AHEAD_VALUE_DEFERS.load(Ordering::Relaxed));
    eprintln!("relax: ahead: spec detail {:?}", SPEC_OUTCOMES.each_ref().map(|n| n.load(Ordering::Relaxed)));
    eprintln!("relax: startup memo pc: {} raw row hits, {} file-local encodings",
        bmemo::STATS[7].load(Ordering::Relaxed), bmemo::STATS[8].load(Ordering::Relaxed));
    let queued = STARTUP_SPEC_QUEUED.load(Ordering::Relaxed);
    if queued == 0 { return; }
    let built = STARTUP_SPEC_BUILT.load(Ordering::Relaxed);
    let hits = STARTUP_SPEC_HITS.load(Ordering::Relaxed);
    let late = STARTUP_SPEC_LATE.load(Ordering::Relaxed);
    eprintln!("relax: startup speculation: {queued} queued, {built} staged, {hits} ready hits, {late} late uses");
}

const EMPTY_SLOWEST: [(u64, u32, bool, String); 10] = [const { (0, 0, false, String::new()) }; 10];
static SLOWEST: relax_session::sync::Mutex<[(u64, u32, bool, String); 10]> =
    relax_session::sync::Mutex::new(EMPTY_SLOWEST);

/// The times and slot names describe only the run before its first present.
pub(super) fn reset_statics() {
    pool_demand::reset_statics();
    for counter in [
        &BOOT_LINK_MAIN_COUNT, &BOOT_LINK_MAIN_NS, &BOOT_LINK_OTHER_COUNT, &BOOT_LINK_OTHER_NS,
        &BOOT_COMPILE_MAIN_COUNT, &BOOT_COMPILE_MAIN_NS, &BOOT_COMPILE_OTHER_COUNT, &BOOT_COMPILE_OTHER_NS,
        &SLOWEST_MIN_NS, &AHEAD_VALUE_DEFERS, &STARTUP_SPEC_QUEUED, &STARTUP_SPEC_BUILT, &STARTUP_SPEC_HITS, &STARTUP_SPEC_LATE,
    ] {
        counter.store(0, Ordering::Relaxed);
    }
    *SLOWEST.lock().unwrap_or_else(|e| e.into_inner()) = EMPTY_SLOWEST;
    *STARTUP_SLOTS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
    for c in &SPEC_OUTCOMES { c.store(0, Ordering::Relaxed); }
}

thread_local! {
    static BOOT_COMPILE_KIND: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// Observe the owner's existing cache/compile decision, scoped across nested calls and panics.
unsafe fn boot_compile_locked(up: *mut Unit, id: u32, request: SlotRequest, timed: bool) -> (Compiled, bool) {
    if !timed { return (compile_request_locked(up, id, request), false); }
    struct Restore(Option<u8>);
    impl Drop for Restore {
        fn drop(&mut self) { BOOT_COMPILE_KIND.set(self.0); }
    }
    let _restore = Restore(BOOT_COMPILE_KIND.replace(Some(u8::MAX)));
    let result = compile_request_locked(up, id, request);
    let compiled = match BOOT_COMPILE_KIND.get() {
        Some(4 | 5) => true, // split or plain compile
        // An explicitly O3 function can compile before the ordinary front end runs.
        Some(u8::MAX) => (&*up).fns[id as usize].is_o3(Ordering::Relaxed),
        _ => false,
    };
    (result, compiled)
}

fn boot_slot_done(dt: u64, main: bool, compiled: bool, id: u32, name: &str) {
    let (count, ns) = match (compiled, main) {
        (false, true) => (&BOOT_LINK_MAIN_COUNT, &BOOT_LINK_MAIN_NS),
        (false, false) => (&BOOT_LINK_OTHER_COUNT, &BOOT_LINK_OTHER_NS),
        (true, true) => (&BOOT_COMPILE_MAIN_COUNT, &BOOT_COMPILE_MAIN_NS),
        (true, false) => (&BOOT_COMPILE_OTHER_COUNT, &BOOT_COMPILE_OTHER_NS),
    };
    count.fetch_add(1, Ordering::Relaxed);
    ns.fetch_add(dt, Ordering::Relaxed);
    if dt > SLOWEST_MIN_NS.load(Ordering::Relaxed) {
        let mut top = SLOWEST.lock().unwrap_or_else(|e| e.into_inner());
        if dt > top[9].0 {
            let _kept = crate::zone_alloc::kept();
            top[9] = (dt, id, compiled, short_name(name).to_owned());
            top.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
            SLOWEST_MIN_NS.store(top[9].0, Ordering::Relaxed);
        }
    }
}

pub fn boot_compile_prof_summary() -> String {
    use std::fmt::Write;
    let mut line = String::new();
    for (name, count, ns) in [
        ("link_main", &BOOT_LINK_MAIN_COUNT, &BOOT_LINK_MAIN_NS),
        ("link_other", &BOOT_LINK_OTHER_COUNT, &BOOT_LINK_OTHER_NS),
        ("compile_main", &BOOT_COMPILE_MAIN_COUNT, &BOOT_COMPILE_MAIN_NS),
        ("compile_other", &BOOT_COMPILE_OTHER_COUNT, &BOOT_COMPILE_OTHER_NS),
    ] {
        let _ = write!(line, "{name}={}/{:.2}ms ", count.load(Ordering::Relaxed), ns.load(Ordering::Relaxed) as f64 / 1e6);
    }
    line.push_str("slowest=");
    let top = SLOWEST.lock().unwrap_or_else(|e| e.into_inner());
    for (i, (dt, id, compiled, name)) in top.iter().take_while(|s| s.0 != 0).enumerate() {
        if i != 0 { line.push(','); }
        let kind = if *compiled { "compile" } else { "link" };
        let _ = write!(line, "{kind}#{id}({name})/{:.2}ms", *dt as f64 / 1e6);
    }
    line
}

pub(super) unsafe fn compile_slot_on_stack_inner(up: *mut Unit, id: u32) -> u64 {
    let boot_start = (cfg!(feature = "makepados") && !FIRST_PRESENT.load(Ordering::Relaxed)).then(wall_ns);
    let note = |compiled| {
        if let Some(start) = boot_start {
            if FIRST_PRESENT.load(Ordering::Acquire) { return; }
            let dt = wall_ns().saturating_sub(start);
            boot_slot_done(dt, MAIN_TID.load(Ordering::Relaxed) == me(), compiled, id, &(&*up).fns[id as usize].name());
        }
    };
    // Inside a unit call (a constant's initializer or a nested build), and on every
    // thread of a fork child, the whole build runs here with no worker to split it to.
    if owner::is_owner() || !queue::takes_jobs() {
        // (a cancellation must not unwind through the JIT frames above: the call gets a stub that
        // panics, and the Rust frame that ran the code -- run_init_code -- cancels the request)
        // (no park: a call made on the owner -- a constant's code -- gets the error stub)
        let depth0 = BUILD_STACK.with(|s| s.borrow().len());
        return match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            park_slot(u32::MAX, || boot_compile_locked(up, id, SlotRequest::Nested, boot_start.is_some()))
        })) {
            Ok((Compiled::Code(a), compiled)) => { note(compiled); a }
            Ok((Compiled::Back(_) | Compiled::FirstO3, _)) => unreachable!("a nested compile is never split"),
            Err(p) if p.is::<crate::preempt::OwnerBusy>() => {
                // the builds the cancellation unwound out of: closed (the JIT code runs on with
                // the stub; a caller that catches the cancellation may build them again)
                close_builds_above(depth0);
                BUSY_PENDING.with(|b| b.set(true));
                let u = &mut *up;
                let (code, relocs) = error_stub(u, "the compiler's owner thread is busy with an earlier request (the request is cancelled)");
                u.emit_or_redirect(&code, &relocs, "error stub").unwrap_or(0)
            }
            Err(p) => std::panic::resume_unwind(p),
        };
    }
    if let Some(at) = slot_ready_fast(&*up, id) { return at; }
    let background = owner::background_thread();
    let staged = !background && cold_start_front(&(&*up).front) && startup_demand(id);
    let _startup = if background { StartupCompile::new() } else { StartupCompile::foreground() };
    let _domain = if background { None } else { crate::domain::begin_compile() };
    let _wait = owner::foreground_thread().then(crate::postframe::ui_wait);
    let class = owner::Class::Program;
    let on_main = MAIN_TID.load(Ordering::Relaxed) == me();
    // the slot's body (and its small callees') type check runs before its front: other threads
    // keep compiling meanwhile. Code linked ahead or found in the disk cache needs no front end:
    // that is tried first (in a unit call: a check without it saw no cache and type-checked
    // bodies -- parsing whole files' lazy bodies -- for code the cache had).
    // With an empty store, avoid the extra owner trip until a build or edit could have
    // supplied code to install. The front still does its own authoritative lookup.
    // SPEC-V: a body whose twin has code runs that (borrow_twin): no compile here
    let twin_ran = (&*up).fns[id as usize].is_twin_ran(Ordering::Relaxed);
    // (the store is the program's: a macro world's unit has its own)
    let own_store = (&*up).aux && (&*up).cache.is_some();
    if twin_ran || own_store || !CODE_CACHE_EMPTY.load(Ordering::Relaxed)
        || SPEC_FNS.load(Ordering::Relaxed) > 0 && !cold_start_front(&(&*up).front)
        || crate::cache::warm_count::get(crate::cache::warm_count::O1V_WRITTEN) > 0 || crate::reload::program_edits() != 0 {
        if on_main { install_ahead_main_request(); }
        let r = owner::call(class, || {
            let link = || {
                let w0 = wall_ns();
                let a = ready_code_locked(up, id)?;
                if !background { startup_taken(&mut *up, id); }
                if (&*up).prog.session.runtime.profile && crate::exec_profile::is_call(up as usize, id) {
                    (&*up).exec_note(id, crate::exec_profile::CALL);
                }
                compile_wall_add(up, w0);
                Some(a)
            };
            let warm = (*up).cache.is_some() && (own_store || !CODE_CACHE_EMPTY.load(Ordering::Relaxed));
            if warm {
                if let Some(a) = link() { return Some(a); }
            }
            if twin_ran {
                if let Some(a) = (&mut *up).borrow_twin(id) { return Some(a); }
            }
            if !warm && (*up).cache.is_some() { link() } else { None }
        });
        if let Some(a) = r {
            note(false);
            return a;
        }
    }
    LAZY_FRONTS.fetch_add(1, Ordering::Relaxed);
    if crate::inspect::flightrec::on() && (twin_ran || TWINS_RAN.load(Ordering::Relaxed) > 0 && (&*up).plain_twin_of(id).is_some()) {
        // (the twin could not lend its code: why the base compiles on this thread)
        let why = if twin_ran { "its twin ran" } else { "its twin ran only inlined into twin code" };
        crate::inspect::flightrec::event("specv.lazy-base", &format!("#{} {}: first call of a base slot ({}), compiled on the calling thread", id, short_name(&(&*up).fns[id as usize].name()), why), id as u64, twin_ran as u64);
    }
    let claim = match ClaimGuard::acquire(up, id) {
        Ok(guard) => guard,
        Err(ready) => return ready,
    };
    // The claim covers the O3 take and install. Marking the slot in flight
    // as well would let the snapshot wait for its own root.
    let mut request = if claim.is_some() { SlotRequest::SplitO3 } else { SlotRequest::Outer };
    let tm = main_compile_log();
    let t = wall_ns();
    if tm { main_rec(|r| r.gap[0] += t.saturating_sub(r.start)); }
    // A staged closure no longer has a pending lowering. This hint only
    // skips front-end work, the owner still checks and installs the code.
    if !staged && !(&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
        typeck_ahead_slot(up, id);
    }
    main_rec(|r| r.ns[0] += wall_ns() - t);
    // (RELAX_MAIN_COMPILE_LOG: a request's hand-back, from the owner's end of it)
    let handed = |i: usize| if tm {
        let e = wall_ns();
        main_rec(|r| if r.mark != 0 { r.gap[i] += e.saturating_sub(r.mark); r.mark = 0; });
    };
    loop {
        let t = wall_ns();
        #[cfg(test)]
        LAZY_FRONT_REQUESTS.fetch_add(1, Ordering::Relaxed);
        // (None: the front gave the owner back to waiting program requests, and the build it would
        // have waited for there has ended since: owner::may_yield)
        let Some(front) = owner::call_or_yield(class, || {
            main_rec(|r| r.ns[1] += wall_ns() - t);
            let w0 = wall_ns();
            COMPILE_LAST.store(w0, Ordering::Relaxed);
            busy::note(busy::LAZY);
            if crate::postframe::log_on() && FIRST_PRESENT.load(Ordering::Relaxed) {
                // (main's compile: the post-present log names its slot by key)
                if on_main {
                    let k = crate::zone_alloc::kept_with(|| slot_key(&*up, id));
                    *crate::postframe::LOG_KEY.lock().unwrap() = k;
                }
            }
            let (r, compiled) = park_slot(id, || boot_compile_locked(up, id, request, boot_start.is_some()));
            if let Compiled::Code(_) = r {
                if !background { startup_taken(&mut *up, id); }
                compile_note(up, id, w0);
            }
            if tm {
                let e = wall_ns();
                main_rec(|m| { m.gap[1] += e - w0; m.mark = e; });
            }
            (r, w0, compiled)
        }) else {
            if let Some(at) = slot_ready_fast(&*up, id) { return at; }
            continue;
        };
        handed(2);
        let (work, w0) = match front {
            (Compiled::Code(a), _, compiled) => { note(compiled); return a; }
            (Compiled::FirstO3, w0, _) => {
                let t = wall_ns();
                let retry = request == SlotRequest::OwnerSnapshot;
                let _inputs = O3Inputs::demand(&unit_session(up), w0, !background, retry);
                // A live edit can preempt an off-owner front. A cancellation
                // must never unwind through the calling program's JIT frames.
                let at = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile_first_o3(up, id))) {
                    Ok(at) => at,
                    Err(p) if crate::preempt::is_cancelled(&*p) => None,
                    Err(p) => std::panic::resume_unwind(p),
                };
                main_rec(|r| r.ns[3] += wall_ns() - t);
                if let Some(at) = at {
                    main_how(4);
                    if crate::run::VERBOSE.load(Ordering::Relaxed) {
                        eprintln!("relax O3 always: {} waited {:.1} ms for its O3 build", (&*up).fns[id as usize].name(), (wall_ns() - w0) as f64 / 1e6);
                    }
                    note(true);
                    return at;
                }
                // Another install or edit may have won. Recheck on the owner
                // before retrying with an unrestricted take, then fall back
                // to the regular tier if O3 itself refused the build.
                request = if retry { SlotRequest::O3Failed } else { SlotRequest::OwnerSnapshot };
                continue;
            }
            (Compiled::Back(w), w0, _) => (w, w0),
        };
        let mut guard = FlightGuard::new(up, work.slots.clone());
        let done = work.run();
        let t = wall_ns();
        let r = owner::publish(|| {
            let t1 = wall_ns();
            SPLIT_NS[2].fetch_add(t1 - t, Ordering::Relaxed);
            main_rec(|r| r.ns[4] += t1 - t);
            test_compile_panic(up, id);
            let r = park_slot(id, || split_finish(up, done, &mut guard));
            if let Split::Installed(_) = r {
                compile_note(up, id, w0);
            }
            if tm {
                let e = wall_ns();
                main_rec(|m| { m.gap[3] += e - t1; m.mark = e; });
            }
            r
        });
        handed(4);
        match r {
            Split::Installed(a) => { note(true); return a; }
            Split::Restart => continue,
            Split::Spec | Split::Failed(_) => unreachable!("a lazy compile's finish installs"),
        }
    }
}

#[cfg(not(unix))]
pub(super) struct Compiling;

#[cfg(not(unix))]
pub(super) fn compiling(_slot: u32) -> Compiling {
    Compiling
}

#[cfg(windows)]
pub(super) fn adopt_thread() {
    os::progexc::adopt();
}

#[cfg(not(any(unix, windows)))]
pub(super) fn adopt_thread() {}

/// Sets COMPILE_INNERMOST while it lives; the value before comes back after.
pub(super) struct CompileInnermost(pub(super) bool);

#[cfg(windows)]
pub(crate) fn compile_innermost() -> bool {
    CompileInnermost::get()
}

impl CompileInnermost {
    pub(super) fn set(v: bool) -> CompileInnermost {
        CompileInnermost(COMPILE_INNERMOST.try_with(|c| c.replace(v)).unwrap_or(false))
    }
    pub(super) fn get() -> bool {
        COMPILE_INNERMOST.try_with(|c| c.get()).unwrap_or(false)
    }
}

impl Drop for CompileInnermost {
    fn drop(&mut self) {
        let _ = COMPILE_INNERMOST.try_with(|c| c.set(self.0));
    }
}

/// JIT code made a lazy call of `slot` inside a compile on this thread with no `call_jit_in`
/// between: something interrupted the compile and ran program code (a handler installed around
/// the trampoline of os/progsig.rs: a raw rt_sigaction, a JIT address a native library was given
/// as its handler). That compile would wait for what the interrupted one holds, so the process
/// ends now and says so. No allocation and no lock: the interrupted compile may hold them.
#[cold]
#[inline(never)]
pub(super) fn compile_reentered(slot: u32) -> ! {
    #[cfg(unix)]
    let sig = os::progsig::last_signal();
    #[cfg(not(unix))]
    let sig = 0;
    let mut line = [0u8; 192];
    let mut n = 0;
    let mut put = |b: &[u8]| {
        let k = b.len().min(line.len() - n);
        line[n..n + k].copy_from_slice(&b[..k]);
        n += k;
    };
    let dec = |mut v: u64| {
        let mut d = [0u8; 20];
        let mut i = d.len();
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        (d, i)
    };
    put(b"relax: internal compiler error: a lazy call (slot ");
    let (d, i) = dec(slot as u64);
    put(&d[i..]);
    put(b") from JIT code that interrupted a compile on its thread (last signal ");
    let (d, i) = dec(sig as u64);
    put(&d[i..]);
    put(b"): the process ends\n");
    os::fault::raw_stderr(&line[..n]);
    crate::inspect::flightrec::event("compile.reentry", "a lazy call inside a compile, from JIT code that interrupted it (a: slot, b: the last signal the trampoline took on this thread)", slot as u64, sig as u64);
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn _exit(code: i32) -> !;
        }
        _exit(101)
    }
    #[cfg(not(unix))]
    std::process::abort()
}

/// After an outer compile of slot `id` that began at `w0` installed it (unit call): the
/// execution profile's call and the compile-wall statistics.
pub(super) unsafe fn compile_note(up: *mut Unit, id: u32, w0: u64) {
    if QUIT_SEEN.load(Ordering::Relaxed) {
        quit_compile_note(&*up, id, w0);
    }
    if (&*up).prog.session.runtime.profile && crate::exec_profile::is_call(up as usize, id) && (&*up).fns[id as usize].is_compiled() && (&*up).fns[id as usize].meta().build_err.is_none() {
        (&*up).exec_note(id, crate::exec_profile::CALL);
    }
    busy::touch();
    compile_wall_add(up, w0);
}

/// Compile-wall statistics for one outer compile that began at `w0` (on the owner thread).
pub(super) unsafe fn compile_wall_add(up: *mut Unit, w0: u64) {
    {
        let w1 = wall_ns();
        COMPILE_LAST.store(w1, Ordering::Relaxed);
        let u = &mut *up;
        u.stats.compile_wall_ns += w1 - w0;
        u.stats.last_compile_end_ns = w1;
        let b = (w1 / 100_000_000) as usize;
        if b < 6000 {
            if u.stats.timeline.len() <= b {
                crate::zone_alloc::kept_with(|| u.stats.timeline.resize(b + 1, (0, 0)));
            }
            u.stats.timeline[b].0 += 1;
            u.stats.timeline[b].1 += w1 - w0;
        }
    }
}

/// Builds (or reuses) a slot's optimised RIR, then generates machine code.
pub unsafe fn compile_fn(up: *mut Unit, id: u32) -> Result<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>), String> {
    compile_fn_with_features(up, id).map(|(code, map, relocs, _)| (code, map, relocs))
}

/// Keep the emitter's feature dependencies attached until the code is recorded.
pub(crate) unsafe fn compile_fn_with_features(up: *mut Unit, id: u32) -> Result<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>, u64), String> {
    let _census_context = (&*up).exec_context(relax_codegen::exec_census::active() && crate::exec_profile::is_call(up as usize, id));

    let _why = why_compile(&*up, id);
    let _cost = relax_codegen::fncost::Record::ensure(id, 0, "ahead");
    cost_name(up, id);
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let runtime = &session.runtime;
    // a foreign fn reached through its slot (a fn-pointer value made before the front end
    // used the loader address directly, a vtable or generic path): a veneer to the symbol
    // the loader resolves for direct calls, so it behaves exactly like the C function
    if let FnKey::Inst(d, _) = (&*up).fns[id as usize].key().clone() {
        if (&*up).prog.def(d).kind == crate::program::DefKind::ForeignFn {
            let u = &mut *up;
            return match u.foreign_addr(d) {
                // a jump to the C address (the cache neither records nor looks up foreign fns)
                Some(a) => { let _warm = relax_codegen::warm::Scope::slot(id, "foreign veneer emission"); let code = x64::jump_to(a); relax_codegen::fncost::code(code.len()); Ok((code, Vec::new(), Vec::new(), relax_backend::rir::IrFeature::CoreAbi.bit())) },
                None => Err(format!("unknown foreign function `{}` -- link its library (#[link])", u.prog.name(d))),
            };
        }
    }
    // A transformed twin: sandboxed RIR, or the constant-evaluation lowering.
    let twin_func = match *(&*up).fns[id as usize].key() {
        FnKey::Sandbox(base) => {
            let f = crate::sandbox::twin_rir(up, id, base)?;
            // O3 must start from confined RIR, never from the base slot's host RIR.
            (&mut *up).set_rir(id, f.clone());
            Some(f)
        },
        FnKey::Ctfe(base) => {
            let f = crate::ctfe_twin::twin_rir(up, id, base)?;
            (&mut *up).set_rir(id, f.clone());
            Some(f)
        },
        _ => None,
    };
    let tb = cpu_ns();
    if twin_func.is_none() {
        crate::tui::item_begin(&(&*up).fns[id as usize].name());
        let built = build_rir(up, id);
        crate::tui::item_end();
        built?;
    }
    let u = &mut *up;
    let t0 = cpu_ns();
    // plain compile: front + optimisation (with the inline candidates' builds) count as front
    main_rec(|r| r.cpu[0] += t0 - tb);
    let rir = twin_func.as_ref().or_else(|| u.fns[id as usize].meta().rir.as_deref())
        .ok_or_else(|| format!("no RIR after building {}", u.fns[id as usize].name()))?;
    let cg = tier0_codegen_rir(options, rir, u.opt.fold, u.opt.layout);
    if !matches!(*u.fns[id as usize].key(), FnKey::Ctfe(_)) {
        crate::wasm_export::capture(u.wasm_export_id, id, &cg);
    }
    let cg = with_loop_counters(cg, loop_syms(u, id));
    let func = &cg;
    // without O3 these are the only compiles: allocate thoroughly
    let env_full;
    let env = if func.baseline || (TIER1_ENABLED.load(Ordering::Relaxed) && !func.full) {
        &u.env
    } else {
        let e = &u.env;
        env_full = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near };
        &env_full
    };
    compile_watch(Some((&format!("codegen {}", func.name), relax_codegen::opt::inst_count(func))));
    let mps = crate::memstat::peak_start();
    let c = crate::memstat::tagged(crate::memstat::Tag::Codegen, || {
        let _arena = crate::zone_alloc::job("codegen", runtime.burst_arena);
        compile_for_slots(options, func, env, None).map(copied_out)
    });
    crate::memstat::note_big("codegen", &func.name, mps, || cg_shape(func));
    compile_watch(None);
    let c = c?;
    note_frame(id, c.frame_size, slot_bytes(func), false);
    code_sig(id, func, &c.code, c.alloc_sig, false);
    crate::syms::reloc_sig(u, || crate::syms::stable_fn_name(u, id), &c.code, &c.relocs, &c.pc_map);
    dump_o1(func, &c);
    let n = relax_codegen::opt::inst_count(func) as u32;
    let t3 = cpu_ns();
    main_rec(|r| {
        r.cpu[2] += t3 - t0;
        r.insts[1] += n;
    });
    u.stats.codegen_ns += cpu_ns() - t0;
    u.fns[id as usize].meta_mut().cg_ns = cpu_ns() - t0;
    u.stats.compiled += 1;
    COMPILED_FNS.fetch_add(1, Ordering::Relaxed);
    if !u.aux { jit_obs().inc_fns_compiled(1); }
    crate::boot_stats::fn_installed(id, u.aux, c.code.len());
    Ok((c.code, c.pc_map, c.relocs, c.used_features))
}

/// makepad inspect's instrumented builds: slot `id` built again from its RIR with `edit` applied
/// (probe calls added), then installed as part of patch group `gen` -- `rollback_gen(gen)`
/// restores the code it replaced. Nothing is recorded in the disk cache and the slot's RIR stays
/// the plain one (O3 and O2 installs skip slots marked by FnEntry::is_instrumented).
pub(crate) unsafe fn install_instrumented(up: *mut Unit, id: u32, gen: u32, base: Option<relax_backend::rir::Func>, kind: CodeKind, edit: &mut dyn FnMut(&mut relax_backend::rir::Func, &Unit)) -> Result<u64, String> {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let runtime = &session.runtime;
    match (&*up).fns[id as usize].key().clone() {
        FnKey::Sandbox(_) => return Err("a sandboxed twin cannot be instrumented".into()),
        FnKey::Ctfe(_) => return Err("a constant-evaluation twin cannot be instrumented".into()),
        FnKey::Inst(d, _) if (&*up).prog.def(d).kind == crate::program::DefKind::ForeignFn => return Err("a foreign fn has no body".into()),
        _ => {}
    }
    if (&*up).fns[id as usize].meta().rir.is_none() {
        build_rir(up, id)?;
    }
    // a `tier <fn> o1` pin is O1 code: baseline RIR is built again at O1 first
    let mut kind = kind;
    if kind.tier == tier::O1 && base.is_none() {
        if (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| upgradable(r)) {
            let _ = build_rir_mode(up, id, RirMode::Normal);
        }
        if (&*up).fns[id as usize].meta().rir.as_ref().is_some_and(|r| r.baseline) {
            kind.tier = tier::BASELINE;
        }
    }
    let u = &mut *up;
    let mut f: relax_backend::rir::Func = match base {
        Some(f) => f,
        None => {
            let Some(rir) = u.fns[id as usize].meta().rir.clone() else { return Err("no RIR for this slot".into()) };
            (*rir).clone()
        }
    };
    edit(&mut f, u);
    if !u.aux { crate::harness::reach::note(id, f.inl_slots.iter().copied()); }
    let cg = tier0_codegen_rir(options, &f, u.opt.fold, u.opt.layout);
    let c = {
        let _arena = crate::zone_alloc::job("instrumented codegen", runtime.burst_arena);
        relax_codegen::native::compile(options, &cg, &u.env).map(copied_out)
    }?;
    note_frame(id, c.frame_size, slot_bytes(&cg), false);
    let _as = code_as(kind);
    u.install(id, &c.code, &c.relocs, c.pc_map, gen)
}

/// makepad inspect's by-name probes: slot `id`'s body lowered again with probe calls at `points`
/// (lower.rs ProbePoint), as baseline RIR (no inlining of user fns: the probe calls stay calls
/// for probes.rs to guard). The slot's own RIR is untouched. What each point found comes back.
/// Field watches (lower.rs WatchField) are lowered in the same pass: the writes they instrumented
/// come back as (slot, source position).
pub(crate) unsafe fn relower_with_probes(up: *mut Unit, id: u32, points: Vec<crate::lower::ProbePoint>, watches: Vec<crate::lower::WatchField>) -> Result<(relax_backend::rir::Func, Vec<(u32, Result<(), String>)>, Vec<(u32, u64)>), String> {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let _ = crate::lower::PROBE_POINTS.try_with(|p| *p.borrow_mut() = points);
    let _ = crate::lower::PROBE_RESULTS.try_with(|p| p.borrow_mut().clear());
    let _ = crate::lower::WATCH_FIELDS.try_with(|p| *p.borrow_mut() = watches);
    let _ = crate::lower::WATCH_RESULTS.try_with(|p| p.borrow_mut().clear());
    let lowered = build_rir_lowered(up, id);
    let _ = crate::lower::PROBE_POINTS.try_with(|p| p.borrow_mut().clear());
    let _ = crate::lower::WATCH_FIELDS.try_with(|p| p.borrow_mut().clear());
    let results = crate::lower::PROBE_RESULTS.try_with(|p| std::mem::take(&mut *p.borrow_mut())).unwrap_or_default();
    let watched = crate::lower::WATCH_RESULTS.try_with(|p| std::mem::take(&mut *p.borrow_mut())).unwrap_or_default();
    let mut lowered = lowered?;
    if crate::coverage::on() {
        crate::coverage::instrument(up, id, &mut lowered);
    }
    let (prep, _) = prepare_rir_from(up, id, false, Some(lowered), RirMode::Baseline)?;
    let (func, _) = optimize_rir(options, id, prep)?;
    Ok((func, results, watched))
}

pub(super) fn note_frame(id: u32, frame: u32, slots: u32, tier1: bool) {
    let _k = crate::zone_alloc::kept();
    let (mut g, child_slots) = if queue::takes_jobs() {
        (FRAMES.lock().unwrap_or_else(|e| e.into_inner()), None)
    } else {
        let Ok(frames) = FRAMES.try_lock() else { return };
        let Ok(slots) = FRAME_SLOTS.try_lock() else { return };
        (frames, Some(slots))
    };
    if g.len() <= id as usize {
        g.resize(id as usize + 1, (0, 0));
    }
    let mut h = child_slots.unwrap_or_else(|| FRAME_SLOTS.lock().unwrap_or_else(|e| e.into_inner()));
    if h.len() <= id as usize {
        h.resize(id as usize + 1, (0, 0));
    }
    if tier1 {
        g[id as usize].1 = frame;
        h[id as usize].1 = slots;
    } else {
        g[id as usize].0 = frame;
        h[id as usize].0 = slots;
    }
}

/// bytes of a function's stack slots (aggregates, address-taken locals) after slot colouring;
/// the rest of a frame is spill slots, saved registers and call staging
pub(super) fn slot_bytes(f: &relax_backend::rir::Func) -> u32 {
    f.slots.iter().map(|s| (s.size + s.align - 1) / s.align * s.align).sum()
}

/// RELAX_CODE_SIG=<file>: one line per compiled function (its stable name -- instance type
/// arguments included, syms::stable_fn_name --, ` [O3]` / ` [baseline]` after it for an O3 /
/// baseline-tier build, code bytes,
/// RIR hash + allocation signature):
/// back-end refactors compare these between builds for equal output, and two runs of one
/// program compare them for build-order independence (tools/hrcheck/fe/sigcmp.py).
/// A slot's name in RELAX_CODE_SIG output: its stable name, with the DefId of an instance (two
/// inherent impls in one module share a def path; DefIds are stable for one source tree).
pub(super) fn sig_name(u: &Unit, id: u32) -> String {
    let mut n = crate::syms::stable_fn_name(u, id);
    if (id as usize) < u.fns.len() {
        if let FnKey::Inst(d, _) = u.fns[id as usize].key() {
            n.push_str(&format!("@{}", d.0));
        }
    }
    n
}

/// Miscompile bisection knobs (read once), the same at every tier (O1, O2 and O3): RELAX_NOINL=<pats>
/// builds the matching callers without user-code inlining (`all:<pats>`: no inlining at all),
/// RELAX_NOINL_CALLEE=<pats> never inlines the matching callees. A pattern list is comma-separated
/// name substrings, or `hash:M/R` (name hash % M == R). O3 builds read them from the tier's config,
/// which takes these (Tier1Cfg::noinl).
pub(super) fn noinl_env(options: &crate::options::Options) -> (&Option<String>, &Option<String>) {
    (&options.noinl, &options.noinl_callee)
}

/// RELAX_NOINL for caller `name`: `None` when it inlines as usual, `Some(all)` when it inlines no
/// user code (`all`: nothing at all, Relax core's callees too).
pub(super) fn noinl_caller(pat: Option<&str>, name: &str) -> Option<bool> {
    let pat = pat?;
    let (all, pat) = match pat.strip_prefix("all:") {
        Some(p) => (true, p),
        None => (false, pat),
    };
    name_matches(name, pat).then_some(all)
}

/// RELAX_DUMP_RIR=<name suffix>: optimised RIR of matching fns to stderr (also inline-only
/// callees, which RELAX_DUMP never sees); RELAX_INL_TRACE=<substring>: "inlined X into Y".
/// RELAX_DUMP_RIR matching: a name suffix, or `~text` for a name containing text (closures:
/// `~{closure#1292}@` -- their position suffix changes between builds)
pub(super) fn dump_rir_match(name: &str, w: &str) -> bool {
    match w.strip_prefix('~') {
        Some(t) => name.contains(t),
        None => name.ends_with(w),
    }
}

/// Bisection knobs for the block-order passes (relayout, rotate_loops): RELAX_NO_LAYOUT_FN=<pats>
/// skips them for matching fns, RELAX_LAYOUT_ONLY=<pats> runs them only for matching fns.
pub(super) fn layout_for(options: &crate::options::Options, n: &str) -> bool {
    let (no, only) = (&options.no_layout_fn, &options.layout_only);
    if let Some(p) = no {
        if name_matches(n, p) {
            return false;
        }
    }
    if let Some(p) = only {
        return name_matches(n, p);
    }
    true
}

/// RELAX_NOHINT=<pats>: core callees that do not get the implicit #[inline] (bisection)
pub(super) fn nohint_env(options: &crate::options::Options) -> Option<&str> {
    options.nohint.as_deref()
}

pub(super) fn name_matches(n: &str, pat: &str) -> bool {
    if let Some(rest) = pat.strip_prefix("hash:") {
        let h = n.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let mut it = rest.split('/');
        let m: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1).max(1);
        let r: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        return h % m == r;
    }
    pat.split(',').any(|p| n.contains(p))
}

/// Synthetic shims and glue have no source tokens; retain their RIR after install
/// up to this instruction cap so giant derived drop glue is still freed.
pub(super) const SYNTHETIC_INLINE_MAX_INSTS: usize = 250;

pub(super) fn is_synthetic_inline_key(key: &FnKey) -> bool {
    matches!(key, FnKey::Shim(_))
        || matches!(key, FnKey::Glue(kind, _) if *kind != GLUE_UNNAMED)
}

/// Bounded equivalent of `relax_codegen::opt::inst_count(r) <= limit`.
pub(super) fn rir_insts_le(r: &relax_backend::rir::Func, limit: usize) -> bool {
    if r.blocks.len() > limit {
        return false;
    }
    let mut n = 0usize;
    for b in &r.blocks {
        n = n.saturating_add(b.insts.len() + 1);
        if n > limit {
            return false;
        }
    }
    true
}

pub(crate) fn inline_source_wanted(u: &Unit, id: u32, full: bool) -> bool {
    if is_synthetic_inline_key(u.fns[id as usize].key()) {
        return true;
    }
    let options = &u.prog.session.options;
    let attr = match *u.fns[id as usize].key() {
        FnKey::Inst(d, _) => inline_attrs(&u.prog, d),
        _ => 0,
    };
    let src = src_size(u, id);
    crate::simd::covered(options, &u.fns[id as usize].name())
        || attr & relax_codegen::opt::ATTR_ALWAYS != 0
        || src <= inline_src_toks(options, u.tier1.is_some() && !full)
        || (attr & relax_codegen::opt::ATTR_HINT != 0 && src <= INLINE_HINT_SRC_TOKS)
}

/// Source size of a slot's function in tokens (cheap pre-filter for inlining: comments, doc
/// text and long names do not count).
/// src_size of an instance of fn `d` (the size is the definition's).
pub(super) fn def_src_size(u: &Unit, d: DefId) -> u32 {
    let def = u.prog.def(d);
    if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
        return u32::MAX;
    }
    let it = u.prog.files[def.file as usize].ast.item(def.item);
    let toks = &u.prog.files[def.file as usize].toks;
    let a = toks.partition_point(|t| t.lo < it.lo);
    let b = toks.partition_point(|t| t.lo < it.hi);
    (b - a) as u32
}

pub(super) fn src_span(u: &Unit, id: u32) -> Option<(u32, u32, u32)> {
    Some(match u.fns[id as usize].key() {
        FnKey::Inst(d, _) => {
            let def = u.prog.def(*d);
            if !matches!(def.kind, DefKind::Fn | DefKind::AssocFn) {
                return None;
            }
            let it = u.prog.files[def.file as usize].ast.item(def.item);
            (def.file, it.lo, it.hi)
        }
        FnKey::Closure(file, ce, _) if *ce & crate::tcx::ASYNC_FN_BODY != 0 => {
            let b = u.prog.files[*file as usize].ast.block(crate::ast::BlockId(*ce & !crate::tcx::ASYNC_FN_BODY));
            (*file, b.lo, b.hi)
        }
        // (an unverified-mode twin is its base's body)
        FnKey::Plain(b) => return src_span(u, *b),
        FnKey::Sandbox(_) | FnKey::Ctfe(_) => return None,
        FnKey::Closure(file, ce, _) => {
            let (lo, hi) = u.prog.files[*file as usize].ast.expr_span(crate::ast::ExprId(*ce));
            (*file, lo, hi)
        }
        FnKey::Shim(_) | FnKey::Glue(..) => return None,
    })
}

pub fn src_size(u: &Unit, id: u32) -> u32 {
    let Some((file, lo, hi)) = src_span(u, id) else { return u32::MAX };
    let toks = &u.prog.files[file as usize].toks;
    let a = toks.partition_point(|t| t.lo < lo);
    let b = toks.partition_point(|t| t.lo < hi);
    (b - a) as u32
}

/// Marked `#[relax(O2)]` or higher, or hinted (relax_level): the O2 worker builds it at O2; a
/// program thread's build before that is O1 (its entry until the O2 code replaces it).
pub(super) fn marked_hot(u: &Unit, id: u32) -> bool {
    relax_level(u, id) >= 2
}

/// Source-size bound (tokens) of baseline inline candidates.
pub(super) const BASE_INLINE_SRC_TOKS: u32 = 40;

/// Baseline code inlines tiny drop glue (the optimiser's free-inline size rule decides which): each
/// glue instance is a slot a cold start's main thread compiles on its first call (1.6 k of 21 k
/// before the first present in Calculator) and most are a few instructions.

/// A callee a baseline caller may inline: a Relax core fn instance small in source.
pub(super) fn base_inline_wanted(u: &Unit, c: u32) -> bool {
    match u.fns[c as usize].key() {
        FnKey::Glue(..) => true,
        FnKey::Inst(d, _) => u.prog.def(*d).krate == u.core_crate && src_size(u, c) <= BASE_INLINE_SRC_TOKS,
        _ => false,
    }
}

pub(super) const BASE_LEAF_SRC_TOKS: u32 = 40;

pub(super) fn base_leaf_wanted(u: &Unit, c: u32) -> bool {
    match u.fns[c as usize].key() {
        FnKey::Inst(d, _) => u.prog.def(*d).krate == u.core_crate && src_size(u, c) <= BASE_LEAF_SRC_TOKS,
        FnKey::Glue(kind, _) => *kind != GLUE_CLONE && *kind != GLUE_UNNAMED && !is_drop_plan_glue(*kind),
        _ => false,
    }
}

/// The legacy switches restore baseline inlining of normal bodies.
pub(crate) fn baseline_leaf_only(options: &crate::options::Options) -> bool {
    !relax_backend::stats::opt_off(options, "-fastbase") && !relax_backend::stats::opt_off(options, "-basenoinl")
        && !baseline_skip_inline(options)
}

pub(super) fn baseline_skip_inline(options: &crate::options::Options) -> bool {
    relax_backend::stats::opt_off(options, "+basenoinl_all")
}

pub(super) fn inline_src_toks(options: &crate::options::Options, tier1: bool) -> u32 {
    options.inline_src.unwrap_or(if tier1 { INLINE_SRC_TOKS_WITH_TIER1 } else { INLINE_SRC_TOKS_DEFAULT })
}

/// Nested build time so far inside the current build.
pub(super) unsafe fn nested_build_ns() -> u64 {
    // try_with: a thread's TLS destructors (std's key_dtor) can compile after this thread's
    // Rust thread-locals are gone
    BUILD_CHILD.try_with(|c| c.borrow().last().copied().unwrap_or(0)).unwrap_or(0)
}

pub(super) fn child_push() {
    let _ = BUILD_CHILD.try_with(|c| c.borrow_mut().push(0));
}

/// Ends a timed build of `dt` ns: returns its nested part and charges `dt` to the parent.
pub(super) fn child_pop(dt: u64) -> u64 {
    BUILD_CHILD
        .try_with(|c| {
            let mut c = c.borrow_mut();
            let nested = c.pop().unwrap_or(0);
            if let Some(top) = c.last_mut() {
                *top += dt;
            }
            nested
        })
        .unwrap_or(0)
}

pub(super) fn me() -> u64 {
    os::thread::current()
}

/// Marks a background driver thread (stats: its type checks ahead count as workers').
/// This pool thread now runs a tier-up or speculative build (`true`) or checks ahead of the
/// program's own builds (`false`: their rules, ahead_foreground).
pub(super) fn set_worker(worker: bool) {
    IS_WORKER.with(|w| w.set(worker));
}

/// The calling thread's id (os thread id).
pub fn current_thread_id() -> u64 {
    me()
}

/// Slot `id` of unit `up` is open in this request's frame (its build is on the owner's stack above
/// the request's start): a build of it now is recursion.
pub(super) fn open_here(up: *mut Unit, id: u32) -> bool {
    BUILD_STACK.try_with(|s| s.borrow().contains(&(up as usize, id))).unwrap_or(false)
}

/// Starts building slot `id`. Err: this request is building it already (recursion). Open in an
/// earlier request lower on the owner's stack (this one was served inside its wait): this
/// request is cancelled (owner::busy_if_nested), so the slot never gets an error stub that
/// depends on that timing.
pub(crate) unsafe fn begin_build(up: *mut Unit, id: u32) -> Result<(), String> {
    let f = &mut (&mut *up).fns[id as usize];
    if f.is_building() {
        // open in an earlier request lower on the owner's stack: this nested one is cancelled
        if !open_here(up, id) {
            owner::busy_if_nested();
        }
        return Err("recursive build".to_string());
    }
    f.set_building(true);
    owner::pure_note(owner::PURE_BG_FRONT);
    let _ = BUILD_STACK.try_with(|s| s.borrow_mut().push((up as usize, id)));
    Ok(())
}

/// Waits (owner) until slot `id`'s back end, running off the unit, is finished: its Finish is
/// served meanwhile. A request served nested inside an earlier request's wait does not wait:
/// the back end may be that request's own (a patch's batch), which cannot end before this one.
pub(super) unsafe fn wait_inflight(up: *mut Unit, id: u32) {
    if !queue::takes_jobs() {
        end_flight(up, &[id]);
        return;
    }
    if !(&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
        return;
    }
    // a slot this thread's own batch put in flight (compile_batch_off_lock): its back end starts
    // only after all fronts, so a later front of the same batch builds what it needs itself
    if BATCH_FLIGHT.with(|b| b.borrow().contains(&id)) {
        return;
    }
    owner::busy_if_nested();
    // a back end the owner's own step split off for the reach and no reach build took yet: run here
    // (realtime_back_for_wait). (In a publish the wait bails or is a bug, as below.)
    if owner::is_owner() {
        owner::forbid_in_publish("a wait", id);
        if realtime_back_for_wait(up, id) && !(&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
            return;
        }
    }
    let end = flight_end(up, id);
    let flight = &(&*up).flights[&id];
    let (root, holder) = (flight.root, flight.holder);
    // the build runs at the class of who waits for it, or it could starve behind that class's work
    let _priority = queue::promote(up as usize, root, owner::waiter_class());
    // a program thread's front gives the owner back rather than wait here while program requests
    // queue (owner::may_yield): it asks again once the build ended
    owner::pump_wait_build(id, end.name, holder, &|| !(&*up).fns[id as usize].is_inflight(Ordering::Acquire) || owner::may_yield());
    if (&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
        owner::yield_for_build(yielded(up, id))
    }
}

/// A slot in flight (Fn::inflight), as who waits for it sees it (the owner's: Unit::flights).
pub(crate) struct Flight {
    /// the thread running its build (waits::me)
    pub(super) holder: u64,
    /// the slot its build was queued for: a deferred candidate's build is its caller's
    pub(super) root: u32,
    /// what the threads that gave the owner back sleep on
    pub(super) end: Option<std::sync::Arc<FlightEnd>>,
}

/// Ends a split build's flights if its back end or its finish unwinds.
pub(super) struct FlightGuard {
    up: *mut Unit,
    slots: Vec<u32>,
    armed: bool,
}

impl FlightGuard {
    pub(super) fn new(up: *mut Unit, slots: Vec<u32>) -> Self {
        Self { up, slots, armed: true }
    }

    pub(super) fn disarm(&mut self) { self.armed = false; }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if self.armed && !self.slots.is_empty() {
            let up = self.up;
            let slots = std::mem::take(&mut self.slots);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if owner::is_owner() {
                    unsafe { end_flight(up, &slots) };
                } else {
                    owner::publish(|| unsafe { end_flight(up, &slots) });
                }
            }));
        }
    }
}

/// The end of a slot's flight.
pub(crate) struct FlightEnd {
    pub(super) ended: relax_session::sync::Mutex<bool>,
    pub(super) wake: relax_session::sync::Condvar,
    /// the slot's fn, as the wait registry labels the wait (kept for good: labels are 'static)
    pub(super) name: &'static str,
}

/// Independent of the owner's FlightEnd: an owner front that yields must wake on
/// end_flight even when its own requesting thread still holds the lazy claim.
pub(super) struct LazyFlight {
    claim_holder: u64,
    holder: u64,
    root: u32,
    claimed: bool,
    inflight: bool,
    end: Option<std::sync::Arc<FlightEnd>>,
}

fn flight_shard(unit: usize, slot: u32) -> &'static FlightShard {
    &INFLIGHT_ENDS[((unit >> 4) ^ slot as usize) & 15]
}

/// Demand claims a slot before checking it, before the owner can see an in-flight build.
pub(super) fn demand_claimed(unit: usize, id: u32) -> bool {
    !queue::takes_jobs() || flight_shard(unit, id).lock().unwrap_or_else(|e| e.into_inner())
        .get(&(unit, id)).is_some_and(|f| f.claimed)
}

struct ClaimGuard(usize, u32);

impl ClaimGuard {
    unsafe fn acquire(up: *mut Unit, id: u32) -> Result<Option<Self>, u64> {
        if owner::is_owner() || BATCH_FLIGHT.with(|b| b.borrow().contains(&id)) || LAZY_CLAIM.with(|c| c.get()) {
            return Ok(None);
        }
        let unit = up as usize;
        let tid = me();
        while queue::takes_jobs() {
            let (wait, owner_back) = {
                let _kept = crate::zone_alloc::kept();
                let mut shard = flight_shard(unit, id).lock().unwrap_or_else(|e| e.into_inner());
                // An install can finish between the first fast check and acquiring the shard.
                if let Some(at) = slot_ready_fast(&*up, id) { return Err(at); }
                let Some(f) = shard.get_mut(&(unit, id)) else {
                    shard.insert((unit, id), LazyFlight { claim_holder: tid, holder: tid, root: id, claimed: true, inflight: false, end: None });
                    LAZY_CLAIM.with(|c| c.set(true));
                    return Ok(Some(Self(unit, id)));
                };
                if f.holder == tid { return Ok(None); }
                let end = f.end.get_or_insert_with(|| std::sync::Arc::new(FlightEnd {
                    ended: relax_session::sync::Mutex::new(false),
                    wake: relax_session::sync::Condvar::new(),
                    name: "lazy compile",
                })).clone();
                (Yielded { unit, slot: id, root: f.root, holder: f.holder, class: owner::waiter_class(), end },
                    f.inflight && f.holder == owner::owner_tid())
            };
            // A realtime front can leave its back end for the next taker.
            if owner_back && realtime_back_off_owner(up, wait.root) { continue; }
            let _idle = JobIdle::enter();
            wait.wait();
        }
        Ok(None)
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        LAZY_CLAIM.with(|c| c.set(false));
        finish_lazy_flight(self.0, self.1, true);
    }
}

fn finish_lazy_flight(unit: usize, id: u32, claim: bool) {
    // A fork child never touches a shard a vanished thread may have locked.
    if !queue::takes_jobs() { return; }
    let end = {
        let mut shard = flight_shard(unit, id).lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = shard.get_mut(&(unit, id)) else { return };
        if claim {
            f.claimed = false;
            f.claim_holder = 0;
        } else {
            f.inflight = false;
            if f.claimed {
                f.holder = f.claim_holder;
                f.root = id;
            }
        }
        if f.claimed || f.inflight { return; }
        shard.remove(&(unit, id)).and_then(|f| f.end)
    };
    if let Some(end) = end {
        *end.ended.lock().unwrap_or_else(|e| e.into_inner()) = true;
        end.wake.notify_all();
    }
}

/// Slots `slots` are in flight from now, in a build of `root` on thread `holder` (owner).
pub(super) unsafe fn begin_flight(up: *mut Unit, root: u32, holder: u64, slots: &[u32]) {
    reserve_flight(up, root, holder, slots, SplitKind::Demand);
}

/// Check a speculative reservation in the same shard as the demand claim.
/// Release earlier slots before returning the completed fronts to demand.
pub(super) unsafe fn reserve_flight(up: *mut Unit, root: u32, holder: u64, slots: &[u32], kind: SplitKind) -> bool {
    let _kept = crate::zone_alloc::kept();
    for (i, &x) in slots.iter().enumerate() {
        if queue::takes_jobs() {
            let unit = up as usize;
            let mut shard = flight_shard(unit, x).lock().unwrap_or_else(|e| e.into_inner());
            // Demand owns the root even when it runs O3 without a split
            // flight. A speculative child must not overwrite that claim.
            if kind == SplitKind::Spec && shard.get(&(unit, x)).is_some_and(|f| f.claimed) {
                drop(shard);
                end_flight(up, &slots[..i]);
                return false;
            }
            if kind == SplitKind::Startup {
                let taken = shard.contains_key(&(unit, x));
                let busy = owner::main_waiting() || owner::request_waiting();
                // Once a single front is prepared, sending it back to its worker
                // releases the owner without unwinding the whole preparation.
                // A claimant on this slot always takes precedence.
                if taken || past_startup() || busy && slots.len() != 1 {
                    SPEC_OUTCOMES[if taken { 22 } else { 23 }].fetch_add(1, Ordering::Relaxed);
                    drop(shard);
                    end_flight(up, &slots[..i]);
                    return false;
                }
                if busy { SPEC_OUTCOMES[24].fetch_add(1, Ordering::Relaxed); }
            }
            let f = shard.entry((unit, x)).or_insert(LazyFlight { claim_holder: 0, holder, root, claimed: false, inflight: true, end: None });
            f.inflight = true;
            f.holder = holder;
            f.root = root;
        } else if kind != SplitKind::Demand {
            end_flight(up, &slots[..i]);
            return false;
        }
        let u = &mut *up;
        u.fns[x as usize].set_inflight(true, Ordering::Release);
        let flight = u.flights.entry(x).or_insert(Flight { holder, root, end: None });
        (flight.holder, flight.root) = (holder, root);
    }
    true
}

/// Slots `slots` are no longer in flight: who waits for them off the owner goes on (owner).
pub(super) unsafe fn end_flight(up: *mut Unit, slots: &[u32]) {
    let _kept = crate::zone_alloc::kept();
    let u = &mut *up;
    for &x in slots {
        u.fns[x as usize].set_inflight(false, Ordering::Release);
        finish_lazy_flight(up as usize, x, false);
        if let Some(flight) = u.flights.remove(&x) {
            if queue::takes_jobs() {
                if let Some(end) = flight.end {
                    *end.ended.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    end.wake.notify_all();
                }
            } else {
                // Only this thread survived the fork. Leave the parent's mutex and condvar alone.
                std::mem::forget(flight.end);
            }
        }
    }
}

/// A front gave the owner back (owner::yield_for_build): what its requester waits for off the owner.
pub(crate) struct Yielded {
    pub(super) unit: usize,
    pub(super) slot: u32,
    pub(super) root: u32,
    pub(super) holder: u64,
    pub(super) class: u8,
    pub(super) end: std::sync::Arc<FlightEnd>,
}

/// The end of slot `id`'s flight, for someone who waits for it (owner).
pub(super) unsafe fn flight_end(up: *mut Unit, id: u32) -> std::sync::Arc<FlightEnd> {
    let _kept = crate::zone_alloc::kept();
    let u = &mut *up;
    let name = u.fns[id as usize].name();
    let flight = u.flights.get_mut(&id).expect("a slot in flight has a flight");
    flight.end.get_or_insert_with(|| std::sync::Arc::new(FlightEnd {
        ended: relax_session::sync::Mutex::new(false),
        wake: relax_session::sync::Condvar::new(),
        name: *u.flight_names.entry(id).or_insert_with(|| Box::leak(Box::from(name.as_ref()))),
    })).clone()
}

pub(super) unsafe fn yielded(up: *mut Unit, id: u32) -> Yielded {
    let end = flight_end(up, id);
    let flight = &(&*up).flights[&id];
    Yielded { unit: up as usize, slot: id, root: flight.root, holder: flight.holder, class: owner::waiter_class(), end }
}

impl Yielded {
    /// Off the owner, until the build ended: it keeps no CPU token and its build runs at its class.
    pub(crate) fn wait(self) {
        let _priority = queue::promote(self.unit, self.root, self.class);
        let _budget = crate::pool::suspend();
        let _w = crate::waits::begin(crate::waits::Kind::Build, self.slot as u64, self.holder, self.end.name);
        let mut ended = self.end.ended.lock().unwrap_or_else(|e| e.into_inner());
        while !*ended && queue::takes_jobs() {
            ended = self.end.wake.wait_timeout(ended, std::time::Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// Builds open on this frame's stack above `depth` that a caught panic left open (no end_build
/// ran): closed, each in its own unit. Left `building`, the slot could never be built again in
/// this frame -- each later build of it a "recursive build", a compile error.
pub(super) unsafe fn close_builds_above(depth: usize) {
    for (unit, x) in BUILD_STACK.with(|s| { let mut s = s.borrow_mut(); let d = depth.min(s.len()); s.split_off(d) }) {
        (&mut *(unit as *mut Unit)).fns[x as usize].set_building(false);
    }
}

/// close_builds_above at its drop (a step that catches its panics, such as const_drain's).
pub(super) struct CloseBuildsAbove(pub(super) usize);

impl Drop for CloseBuildsAbove {
    fn drop(&mut self) {
        unsafe { close_builds_above(self.0) };
    }
}

pub(crate) unsafe fn end_build(up: *mut Unit, id: u32) {
    let at = BUILD_STACK.try_with(|s| s.borrow().iter().rposition(|x| *x == (up as usize, id))).ok().flatten();
    if let Some(i) = at {
        // builds opened above it that a caught panic left open: closed with it
        close_builds_above(i + 1);
        BUILD_STACK.with(|s| s.borrow_mut().truncate(i));
        (&mut *up).fns[id as usize].set_building(false);
    }
    BUILD_GEN.fetch_add(1, Ordering::Release);
}

/// A served request's frame (JIT_THREADS.md §2.12): the per-request compile state of the
/// owner thread, fresh for every request it serves and restored after (also nested inside
/// another request's wait, also when the request panics).
pub(crate) struct Frame {
    pub(super) build_stack: Vec<(usize, u32)>,
    pub(super) build_child: Vec<u64>,
    pub(super) build_depth: u32,
    pub(super) deferred: bool,
    pub(super) o2_build: bool,
    pub(super) o2_snapshot: bool,
    pub(super) o3_first: bool,
    pub(super) o3_first_at: u64,
    pub(super) missing: (Vec<(u32, String)>, usize),
    /// the type layer's computations in progress (layouts, struct tails, folds: its cycle guards)
    pub(super) cycles: relax_types::cycle::Active,
    pub(super) rec: *const std::cell::Cell<Option<MainCompile>>,
    pub(super) tainted: bool,
    pub(super) taint_built: Vec<(usize, u32)>,
    pub(super) busy: bool,
}

/// Enters a fresh frame for a request whose requester's compile record is at `rec`.
pub(crate) fn frame_enter(rec: *const ()) -> Frame {
    // The owner can serve another request during a query wait.
    flush_link_code();
    Frame {
        build_stack: BUILD_STACK.with(|s| std::mem::take(&mut *s.borrow_mut())),
        build_child: BUILD_CHILD.with(|c| std::mem::take(&mut *c.borrow_mut())),
        build_depth: BUILD_DEPTH.with(|d| d.replace(0)),
        deferred: DEFERRED_ABORT.with(|a| a.replace(false)),
        o2_build: O2_BUILD.with(|c| c.replace(false)),
        o2_snapshot: O2_SNAPSHOT.with(|c| c.replace(false)),
        o3_first: O3_FIRST.with(|c| c.replace(false)),
        o3_first_at: O3_FIRST_AT.with(|c| c.replace(0)),
        missing: crate::program::missing_save(),
        cycles: relax_types::cycle::take(),
        rec: MAIN_REC_AT.with(|r| r.replace(rec as *const std::cell::Cell<Option<MainCompile>>)),
        tainted: TAINTED.with(|t| t.replace(false)),
        taint_built: TAINT_BUILT.with(|b| std::mem::take(&mut *b.borrow_mut())),
        busy: BUSY_PENDING.with(|b| b.replace(false)),
    }
}

/// Leaves a request's frame: the state of the frame below it comes back. True: a compile in it
/// was cancelled and nothing turned that into the request's cancellation yet (its result is not
/// to be used).
pub(crate) fn frame_leave(f: Frame) -> bool {
    // builds a panic left open (backstop: their bookkeeping normally closes them), each in the
    // unit it was opened in
    for (unit, id) in BUILD_STACK.with(|s| std::mem::take(&mut *s.borrow_mut())) {
        let u = unit as *mut Unit;
        if (id as usize) < unsafe { (&*u).fns.len() } {
            unsafe { (&mut *u).fns[id as usize].set_building(false) };
        }
    }
    BUILD_STACK.with(|s| *s.borrow_mut() = f.build_stack);
    BUILD_CHILD.with(|c| *c.borrow_mut() = f.build_child);
    BUILD_DEPTH.with(|d| d.set(f.build_depth));
    DEFERRED_ABORT.with(|a| a.set(f.deferred));
    O2_BUILD.with(|c| c.set(f.o2_build));
    O2_SNAPSHOT.with(|c| c.set(f.o2_snapshot));
    O3_FIRST.with(|c| c.set(f.o3_first));
    O3_FIRST_AT.with(|c| c.set(f.o3_first_at));
    crate::program::missing_restore(f.missing);
    relax_types::cycle::restore(f.cycles);
    MAIN_REC_AT.with(|r| r.set(f.rec));
    // what a tainted request built is not kept for others to inline
    for (unit, id) in TAINT_BUILT.with(|b| std::mem::replace(&mut *b.borrow_mut(), f.taint_built)) {
        let u = unsafe { &mut *(unit as *mut Unit) };
        if !u.fns[id as usize].is_building() {
            if u.fns[id as usize].meta_mut().rir.take().is_some() && !u.aux {
                clear_left_out_owner_built(id);
            }
        }
    }
    TAINTED.with(|t| t.set(f.tainted));
    BUSY_PENDING.with(|b| b.replace(f.busy))
}

/// Amount released at settle. Counted bytes are live-heap deltas; without heap
/// accounting RIR uses the structural estimate (which excludes nested instruction operands).
#[derive(Default)]
pub struct SettleDrops {
    pub fns: usize,
    pub rir: u64,
    pub typeck: u64,
    pub lower: u64,
    pub spec: u64,
    /// the longest step of the sweep on the owner (ns)
    pub max_sweep_ns: u64,
    pub front_pending: bool,
    pub(super) retired_rir: Vec<std::sync::Arc<relax_backend::rir::Func>>,
    pub(super) retired_bodies: Vec<std::sync::Arc<Body>>,
    pub(super) retired_ctfe: crate::fxhash::HashMap<(DefId, Vec<TyId>), (u64, std::sync::Arc<Body>)>,
    pub(super) retired_memos: Vec<crate::conc::Detached<TyId, bool>>,
    pub(super) retired_spec: ExpiredSpec,
}

impl SettleDrops {
    /// What the slots and the unit let go of on the owner is destroyed here, by the requester
    /// after its request: freeing thousands of checked bodies and instruction graphs held the owner
    /// (and a frame's lazy call behind it) for tens of ms.
    pub fn release(&mut self) {
        let before = crate::memstat::live_total();
        if !crate::memstat::enabled() {
            self.rir += self.retired_rir.iter().filter(|r| std::sync::Arc::strong_count(r) == 1)
                .map(|r| crate::memreport::rir_bytes(r)).sum::<u64>();
        }
        self.retired_rir.clear();
        if crate::memstat::enabled() { self.rir += freed_since(before); }
        let before = crate::memstat::live_total();
        self.retired_bodies.clear();
        self.retired_ctfe = Default::default();
        self.typeck += freed_since(before);
        let before = crate::memstat::live_total();
        self.retired_memos.clear();
        self.lower += freed_since(before);
        let before = crate::memstat::live_total();
        self.retired_spec = Default::default();
        self.spec += freed_since(before);
    }
}

/// Speculative code the TTL sweep took from its slots (`expire_spec_now`), destroyed off the owner.
#[derive(Default)]
pub(crate) struct ExpiredSpec {
    pub(super) code: Vec<Box<SpecCode>>,
    pub(super) rir: Vec<std::sync::Arc<relax_backend::rir::Func>>,
}

pub fn take_completed_drops() -> SettleDrops {
    SettleDrops {
        fns: DONE_RIR_FNS.swap(0, Ordering::Relaxed) as usize,
        rir: DONE_RIR_BYTES.swap(0, Ordering::Relaxed),
        typeck: DONE_BODY_BYTES.swap(0, Ordering::Relaxed),
        ..Default::default()
    }
}

/// An O3 retry may ask the owner to rebuild a slot once its previous body is gone.
/// Owner only, for the program unit (auxiliary units have their own slot numbers).
pub(super) fn clear_left_out_owner_built(slot: u32) {
    LEFT_OUTS.lock().unwrap_or_else(|e| e.into_inner()).forget_body(slot);
}

impl LeftOuts {
    fn forget_body(&mut self, slot: u32) {
        let Some(built) = &mut self.owner_built else { return };
        // A request recorded by left_out_wait can still be awaiting its first drain.
        if built.contains(&slot) && !self.waits.iter().any(|w| w.owner.contains(&slot))
            && !self.due.iter().any(|(_, slots)| slots.contains(&slot)) {
            built.remove(&slot);
        }
    }
}

/// The cache recorder and speculation have consumed the installed slot. Backends retain
/// Arc snapshots; queued/active O3 jobs and a nested O1 build still pin this slot.
/// Current closure owners can be rechecked; old file versions must survive hot reload.
pub(super) fn drop_completed_body(u: &mut Unit, id: u32) {
    if !queue::takes_jobs() { return; }
    if u.keep_compile_state || !u.prog.session.runtime.settle_drop || RT_KEEP.with(|k| k.get()) { return; }
    let f = &u.fns[id as usize];
    if !f.is_compiled() || f.is_building() || f.is_inflight(Ordering::Acquire) { return; }
    // Most installed slots have no owned body, or are still reusable inline inputs.
    // Avoid touching tier queues when there is nothing this installation can release.
    let drop_rir = f.meta().rir.as_ref().is_some_and(|r| {
        if is_synthetic_inline_key(f.key()) {
            !rir_insts_le(r, SYNTHETIC_INLINE_MAX_INSTS)
        } else {
            !inline_source_wanted(u, id, false)
        }
    });
    let drop_body = u.bodies.get(&id).is_some_and(|b| u.prog.def(b.def).file == b.file
        && b.closure_sigs.keys().all(|ce| {
            u.fn_map.get(&FnKey::Closure(b.file, *ce, id)).is_some_and(|child| {
                let child = &u.fns[child as usize];
                child.is_compiled() || child.meta().rir.is_some()
            })
        }));
    if !drop_rir && !drop_body { return; }
    let queue = queue::tiers();
    let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if queue.iter().any(|x| x.0 == id) || active.contains(&id) { return; }
    let before = crate::memstat::live_total();
    // Inline candidates still have startup readers, including callers not lowered yet.
    // Oversized synthetic bodies can be lowered again for those readers.
    if drop_rir {
        u.fns[id as usize].meta_mut().normal_rir = None;
        u.fns[id as usize].meta_mut().lowering = None;
    }
    let rir = if drop_rir { u.fns[id as usize].meta_mut().rir.take() } else { None };
    if let Some(r) = rir {
        if !u.aux { clear_left_out_owner_built(id); }
        let bytes = if std::sync::Arc::strong_count(&r) == 1 { crate::memreport::rir_bytes(&r) } else { 0 };
        drop(r);
        DONE_RIR_FNS.fetch_add(1, Ordering::Relaxed);
        DONE_RIR_BYTES.fetch_add(if crate::memstat::enabled() { freed_since(before) } else { bytes }, Ordering::Relaxed);
    }
    let before = crate::memstat::live_total();
    if drop_body {
        u.bodies.remove(&id);
    }
    DONE_BODY_BYTES.fetch_add(freed_since(before), Ordering::Relaxed);
}

/// A stored body lives until its slot lets it go (a run's inline candidates for the whole run):
/// its arrays give back what growing them over-allocated (a fifth of a large program's RIR).
pub(super) fn shrink_rir(f: &mut relax_backend::rir::Func) {
    // (only where it is worth a reallocation: an eighth over, and a cache line)
    fn trim<T>(v: &mut Vec<T>) {
        let over = v.capacity() - v.len();
        if over > v.len() / 8 && over * std::mem::size_of::<T>() >= 64 {
            v.shrink_to_fit();
        }
    }
    for b in &mut f.blocks {
        trim(&mut b.insts);
        trim(&mut b.pos);
    }
    trim(&mut f.blocks);
    trim(&mut f.vregs);
    trim(&mut f.slots);
    trim(&mut f.dbg);
    trim(&mut f.inl);
    trim(&mut f.inl_slots);
    trim(&mut f.inl_digest);
    trim(&mut f.inl_waits);
    trim(&mut f.nonnull);
    trim(&mut f.nocapture);
}

/// How far a whole-program compile (check.rs compile_all) or run-ahead O3 may grow between its
/// settles on a machine with `ram` bytes of memory: a thirty-second of it, from 384 MB (a settle
/// every few hundred MB costs rebuilds) to 1 GB so large developer machines also settle cleanly
/// instead of letting 3 GB pile up per phase.
pub fn compile_settle_growth(ram: u64) -> u64 {
    (ram / 32).clamp(384 << 20, 1024 << 20)
}

pub(super) fn freed_since(before: i64) -> u64 {
    before.saturating_sub(crate::memstat::live_total()).max(0) as u64
}

/// Settle (the run is quiet after first present): drop the type side's solver cache and the
/// query values nothing holds, which a query derives again on demand. Caller holds the unit
/// lock; FRONT_RW excludes the off-lock checkers. None when a checker is busy (retried). The
/// settle waits for the front to come free off the owner, as a waiting writer (run.rs
/// `try_settle`): the readers that overlap without a gap in a big app stop at their next point.
pub unsafe fn retire_type_side(up: *mut Unit) -> Option<(usize, usize)> {
    let _front = front_try_write()?;
    Some((*up).tcx.retire_settled())
}

/// Like [`retire_type_side`], waiting up to `ms` for concurrent short `front_read`s to drain
/// (pumping owner publishes while on the owner thread), and immediately giving way if a foreground
/// `Program` request, a collected capture, or exit arrives.
pub unsafe fn retire_type_side_unless(up: *mut Unit, ms: u64) -> Option<(usize, usize)> {
    let _front = front_write_unless(ms, &|| {
        owner::program_waiting() || crate::run::capture_running() || QUIT_SEEN.load(Ordering::Relaxed)
    })?;
    Some((*up).tcx.retire_settled())
}

/// [`retire_type_side_unless`], and under the same front write the type context's memos outside
/// its query tables (`Tcx::retire_extra_memos`: their tables are freed only while no reader can
/// be inside one). The run's periodic settle (run.rs `try_settle`).
pub unsafe fn retire_type_side_and_memos_unless(up: *mut Unit, ms: u64) -> Option<(usize, usize)> {
    let _front = front_write_unless(ms, &|| {
        owner::program_waiting() || crate::run::capture_running() || QUIT_SEEN.load(Ordering::Relaxed)
    })?;
    // An unlinked walk joins every worker before retiring a wave. Release
    // speculative checks first so their query values are no longer pinned.
    if (*up).cache_target_only { (*up).front.retire_memos(); }
    let retired = (*up).tcx.retire_settled();
    (*up).tcx.retire_extra_memos();
    Some(retired)
}

/// Slots one step of the settle sweep looks at: each step is one owner request, so a frame's
/// request waits for at most one step.
pub const SETTLE_STEP: usize = 4096;

/// Reclaim rebuildable compile state, in one request (a check's settle, tests): every step of
/// `SettleSweep` at once. On the owner, outside any compilation.
pub unsafe fn settle_drop(up: *mut Unit) -> SettleDrops {
    let mut s = SettleSweep::default();
    while !s.step(up, usize::MAX) {}
    s.drops
}

/// The settle sweep: what an installed slot no longer needs (its RIR, its checked body) and the
/// unit's rebuildable memos go, in steps of at most `SETTLE_STEP` slots, each step one owner request
/// (the run monitor's: `step` returns false until the sweep is over). A main-thread request waits for
/// one step, not for a sweep of every slot (a large app's cold start: one request held the owner 10-50 ms
/// every 2 s while the UI dragged), and nothing is freed on the owner: what the steps take goes to the
/// requester (`SettleDrops::release`).
///
/// The steps run as Program or Background requests, which no pump serves: no front is open on the owner's stack
/// then (`frame_leave` closes a request's builds), so the only slots building are those of a
/// one-request sweep served inside a front (a check's settle). Between steps compiles go on and each
/// step decides from the slot states as they are then. The pins (the running set and its inputs) are
/// taken in the first steps: a slot queued for O3 after them keeps its own RIR (each RIR step reads
/// the queues again); its callees are rebuilt when its build needs them, as for a slot queued just
/// after a sweep.
#[derive(Default)]
pub struct SettleSweep {
    pub(super) phase: u8,
    pub(super) at: usize,
    /// the slots when the sweep began (slots made since wait for the next sweep)
    pub(super) n: usize,
    pub(super) pinned: std::collections::HashSet<u32>,
    /// the counting slots near the threshold, (decayed cost, slot): pinned hottest first while
    /// the RIR they and their callees hold fits `SWEEP_COUNTING_RIR_CAP`
    pub(super) soft: Vec<(u64, u32)>,
    /// estimated bytes of the RIR the counting slots pinned so far
    pub(super) soft_bytes: usize,
    /// A parked profile still needs the RIR its counters describe. It has
    /// no scheduled build that needs the transitive closure of its callees.
    pub(super) parked: std::collections::HashSet<u32>,
    /// in place of `SWEEP_COUNTING_RIR_CAP`
    pub(super) counting_rir_cap: Option<usize>,
    /// the slots with code of their own when the scan passed them
    pub(super) compiled_count: usize,
    /// the code starts whose digests are still as taken at lowering, resolved a batch a step
    pub(super) digest_work: Vec<u64>,
    pub(super) meta_begun: bool,
    pub(super) walk: Vec<u32>,
    pub(super) bodies: Vec<u32>,
    pub drops: SettleDrops,
}

/// The RIR the settle sweep keeps for slots that only count their calls (not queued, not
/// building): what they and their callees hold, estimated, hottest slot first. A large app's
/// lukewarm set pinned the RIR of most of the program through its callees; a slot past the cap
/// that turns hot is lowered again when its build asks.
pub(super) const SWEEP_COUNTING_RIR_CAP: usize = 128 << 20;

/// Code starts whose digests a sweep step resolves (gate::compact_taken_digests_at).
pub(super) const SWEEP_DIGEST_BATCH: usize = 256;

/// The bytes of the RIR slot `f` holds, estimated from its instruction counts (the cap's unit).
fn rir_estimate(f: &FnEntry) -> usize {
    [&f.meta().rir, &f.meta().normal_rir, &f.meta().lowering].into_iter().flatten()
        .map(|r| std::mem::size_of::<relax_backend::rir::Func>() + relax_codegen::opt::inst_count(r) * std::mem::size_of::<relax_backend::rir::Inst>())
        .sum()
}

/// The code starts whose digests the gate may still read: the code every slot runs now, the
/// versions a rollback of a live patch restores (the newest entries of `SlotHistory::prev` down
/// to the last one made before any patch), and run-ahead O3's stand-ins no call has taken yet.
unsafe fn active_code_starts(up: *mut Unit) -> crate::fxhash::HashSet<u64> {
    let u = &*up;
    let mut active: crate::fxhash::HashSet<u64> = Default::default();
    for f in u.fns.iter() {
        if f.code != 0 {
            active.insert(f.code);
        }
        if f.patch_gen() > 0 {
            if let Some(h) = &f.meta().history {
                for p in h.prev.iter().rev() {
                    if p.0 != 0 {
                        active.insert(p.0);
                    }
                    if p.3 == 0 {
                        break;
                    }
                }
            }
        }
    }
    if let Some(a) = AHEAD_O3.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|a| a.unit == up as usize) {
        active.extend(a.standins.values().map(|&(at, _)| at).filter(|&at| at != 0));
    }
    active
}

pub(super) const SWEEP_PINS: u8 = 0;

pub(super) const SWEEP_SCAN: u8 = 1;

pub(super) const SWEEP_CALLEES: u8 = 2;

pub(super) const SWEEP_PARENTS: u8 = 3;

pub(super) const SWEEP_RIR: u8 = 4;

pub(super) const SWEEP_BODIES: u8 = 5;

pub(super) const SWEEP_MEMOS: u8 = 6;

pub(super) const SWEEP_DONE: u8 = 7;

/// between the callees of the queued set and the parents: the counting slots, under their cap
pub(super) const SWEEP_SOFT: u8 = 8;

/// after the memos: the code tables' digests (resolved, and the superseded bodies' let go)
pub(super) const SWEEP_CODE_META: u8 = 9;

impl SettleSweep {
    /// One step on the owner, `budget` slots at most; true once the sweep is over.
    pub unsafe fn step(&mut self, up: *mut Unit, budget: usize) -> bool {
        let started = wall_ns();
        let done = self.step_inner(up, budget);
        self.drops.max_sweep_ns = self.drops.max_sweep_ns.max(wall_ns().saturating_sub(started));
        done
    }

    pub(super) unsafe fn step_inner(&mut self, up: *mut Unit, mut budget: usize) -> bool {
        let u = &mut *up;
        loop {
            match self.phase {
                SWEEP_PINS => {
                    self.drops = take_completed_drops();
                    self.n = u.fns.len();
                    // the O3 queue and the builds running: they and their known RIR inputs keep
                    // their RIR (each queued caller would check the shared callees again)
                    self.pinned = queue::tiers().iter().map(|x| x.0)
                        .chain(TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().copied())
                        .chain(ahead_o3_pinned_slots(up))
                        .collect();
                    // aot: the slots whose callees are speculated after the burst keep their RIR until then
                    self.pinned.extend(AOT_DEFERRED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|x| x.0 == up as usize).map(|x| x.1));
                    self.phase = SWEEP_SCAN;
                }
                SWEEP_SCAN => {
                    // the running set keeps its RIR, its callees too (below): code that turned hot
                    // (queued, counted, built at O3) and, while its RIR fits the cap
                    // (SWEEP_COUNTING_RIR_CAP), code whose decayed cost is an eighth of the
                    // threshold or more -- it is what tiers up next: O3, retier, its callers' inline
                    // snapshots. Dropped, every O3 build of the running set rebuilt that RIR on the
                    // owner (lane SETTLE: an app's O3 tail, the owner 38% in settle_drop and its
                    // rebuilds while the workers waited)
                    let end = self.n.min(self.at.saturating_add(budget));
                    let tier = u.tier1.as_ref().map(|t| (t.threshold, tier_clock()));
                    for id in self.at as u32..end as u32 {
                        if let Some((threshold, now)) = tier {
                            let rec = tier_rec(&u.slots, id);
                            let st = (*rec.add(3)).load(Ordering::Relaxed);
                            if st == T_QUEUED {
                                if !self.parked.contains(&id) { self.pinned.insert(id); }
                            } else if st == T_COUNTING && self.counting_rir_cap != Some(0) {
                                // (not what tiers up now: kept while it fits, SWEEP_SOFT)
                                let cost = tier_cost_now(rec, threshold, now).0;
                                if cost >= threshold / REFILL_DIV {
                                    self.soft.push((cost, id));
                                }
                            }
                        }
                        let f = &u.fns[id as usize];
                        self.compiled_count += f.is_compiled() as usize;
                        if f.is_building() {
                            self.pinned.insert(id);
                            // prepare_rir records its callees before yielding between their builds,
                            // and snapshots their RIR only after that loop. Keep those
                            // not-yet-snapshotted inputs.
                            self.pinned.extend(f.meta().calls.iter().copied());
                        }
                    }
                    budget -= end - self.at;
                    self.at = end;
                    if self.at < self.n {
                        return false;
                    }
                    // Queued jobs have not enumerated their inline snapshots yet. Their known RIR
                    // dependency graph is still pending input too; dropping it would make each
                    // queued caller recheck shared callees. The edges survive slot RIR eviction
                    // (warm rebuilds).
                    self.walk = self.pinned.iter().copied().collect();
                    self.phase = SWEEP_CALLEES;
                }
                SWEEP_CALLEES => {
                    while let Some(id) = self.walk.pop() {
                        for &callee in &u.fns[id as usize].meta().rir_refs {
                            if self.pinned.insert(callee) { self.walk.push(callee); }
                        }
                        budget = budget.saturating_sub(1);
                        if budget == 0 && !self.walk.is_empty() {
                            return false;
                        }
                    }
                    // (coldest first: the hottest is popped first)
                    self.soft.sort_unstable();
                    self.phase = SWEEP_SOFT;
                }
                SWEEP_SOFT => {
                    // a counting slot is pinned with every callee its RIR names, or not at all:
                    // the cap is asked between two slots
                    let cap = self.counting_rir_cap.unwrap_or(SWEEP_COUNTING_RIR_CAP);
                    loop {
                        while let Some(id) = self.walk.pop() {
                            for &callee in &u.fns[id as usize].meta().rir_refs {
                                if self.pinned.insert(callee) {
                                    self.soft_bytes += rir_estimate(&u.fns[callee as usize]);
                                    self.walk.push(callee);
                                }
                            }
                            budget = budget.saturating_sub(1);
                            if budget == 0 && !self.walk.is_empty() {
                                return false;
                            }
                        }
                        if self.soft_bytes > cap {
                            self.soft = Vec::new();
                        }
                        let Some((_, id)) = self.soft.pop() else { break };
                        if self.pinned.insert(id) {
                            self.soft_bytes += rir_estimate(&u.fns[id as usize]);
                            self.walk.push(id);
                        }
                        budget = budget.saturating_sub(1);
                        if budget == 0 {
                            return false;
                        }
                    }
                    self.pinned.extend(self.parked.drain());
                    // a pinned closure's parents keep their bodies (it is lowered from them)
                    self.walk = self.pinned.iter().copied().collect();
                    self.phase = SWEEP_PARENTS;
                }
                SWEEP_PARENTS => {
                    while let Some(mut id) = self.walk.pop() {
                        while let FnKey::Closure(_, _, parent) = *u.fns[id as usize].key() {
                            if parent == u32::MAX { break; }
                            self.pinned.insert(parent);
                            id = parent;
                        }
                        budget = budget.saturating_sub(1);
                        if budget == 0 && !self.walk.is_empty() {
                            return false;
                        }
                    }
                    self.at = 0;
                    self.phase = SWEEP_RIR;
                }
                SWEEP_RIR => {
                    // what is queued or building at O3 (or run-ahead O3) now keeps its RIR as well
                    self.pinned.extend(queue::tiers().iter().map(|x| x.0));
                    self.pinned.extend(TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
                    self.pinned.extend(ahead_o3_pinned_slots(up));
                    let ahead_active = ahead_o3_found_work();
                    let captured = u.immutable_dispatch() && !crate::gate::keeping();
                    let end = self.n.min(self.at.saturating_add(budget));
                    let mut left_outs = (!u.aux).then(|| LEFT_OUTS.lock().unwrap_or_else(|e| e.into_inner()));
                    for id in self.at..end {
                        let f = &mut u.fns[id];
                        if f.meta.is_none() { continue; }
                        // A pool seed already recorded its baseline at build time.
                        // First use has its inline map but still needs pending verdicts.
                        // A legacy speculative install also reads the baseline bit.
                        let spec_needs_rir = !f.is_compiled() && !ahead_active
                            && f.meta().spec.as_ref().is_some_and(|s| s.record && s.baseline && s.held.is_none())
                            && !(captured && f.meta().rir.as_ref().is_some_and(|r| r.pending.is_empty()));
                        if !f.is_inflight(Ordering::Acquire) && !f.is_building() && !spec_needs_rir && !self.pinned.contains(&(id as u32)) {
                            // Drop all three graph handles on the requester.
                            let meta = f.meta_mut();
                            self.drops.retired_rir.extend(meta.normal_rir.take());
                            self.drops.retired_rir.extend(meta.lowering.take());
                            if let Some(r) = meta.rir.take() {
                                if let Some(st) = &mut left_outs { st.forget_body(id as u32); }
                                self.drops.fns += 1;
                                self.drops.retired_rir.push(r);
                            }
                        }
                    }
                    budget -= end - self.at;
                    self.at = end;
                    if self.at < self.n {
                        return false;
                    }
                    self.bodies = u.bodies.keys().copied().collect();
                    self.phase = SWEEP_BODIES;
                }
                SWEEP_BODIES => {
                    // Current bodies can be checked again. Old file versions cannot: closures still
                    // refer to their original expression IDs, so keep old_bodies and any old-version
                    // current body.
                    while let Some(id) = self.bodies.pop() {
                        let f = &u.fns[id as usize];
                        let drop = !f.is_inflight(Ordering::Acquire) && !f.is_building() && f.meta().rir.is_none() && !self.pinned.contains(&id)
                            && u.bodies.get(&id).is_some_and(|b| u.prog.def(b.def).file == b.file);
                        if drop {
                            if let Some(b) = u.bodies.remove(&id) { self.drops.retired_bodies.push(b); }
                        }
                        budget = budget.saturating_sub(1);
                        if budget == 0 && !self.bodies.is_empty() {
                            return false;
                        }
                    }
                    if u.bodies.capacity() > 2 * u.bodies.len() + 1024 { u.bodies.shrink_to_fit(); }
                    self.drops.retired_ctfe = std::mem::take(&mut *u.ctfe_fn_bodies.lock().unwrap_or_else(|e| e.into_inner()));
                    self.phase = SWEEP_MEMOS;
                }
                SWEEP_MEMOS => {
                    {
                        let patch = patch_epoch();
                        let collect = u.tcx.collect_epoch.load(Ordering::SeqCst);
                        let mut leaves = u.front.leaf_lowerings.lock().unwrap_or_else(|e| e.into_inner());
                        let mut bytes = 0;
                        leaves.retain(|_, l| {
                            if l.patch != patch || l.collect != collect || bytes + l.bytes > LEAF_CACHE_BYTES { return false; }
                            bytes += l.bytes;
                            true
                        });
                        u.front.leaf_lowering_bytes.store(bytes, Ordering::Relaxed);
                    }
                    // RIR and checked body ownership belong to the unit, not the off-lock front.
                    // A busy checker only postpones shared memo-node reclamation.
                    if let Some(_front) = front_try_write() {
                        let (fns, pinned) = (&u.fns, &self.pinned);
                        let eligible = |id: u32| {
                            let f = &fns[id as usize];
                            !f.is_inflight(Ordering::Acquire) && !f.is_building() && f.meta().rir.is_none() && !pinned.contains(&id)
                        };
                        // Lcx itself is stack-scoped and already gone. These are its retained memo results.
                        u.coro_rir.retain_exclusive(|id, _| !eligible(*id));
                        self.drops.retired_memos.push(u.unwind_drop_cache.detach());
                        self.drops.retired_memos.push(u.unpin_cache.detach());
                    } else {
                        self.drops.front_pending = true;
                    }
                    // Force the existing TTL sweep now; never evict young speculative code or
                    // change what RELAX_SPEC_TTL_MS=0 means.
                    if let Some((now, ttl)) = spec_expiry_due(&unit_session(up).options) {
                        self.drops.retired_spec = expire_spec_now(now, ttl);
                    }
                    self.phase = SWEEP_CODE_META;
                }
                SWEEP_CODE_META => {
                    if !self.meta_begun {
                        self.meta_begun = true;
                        // the digests of bodies no slot runs or comes back to go, once they are
                        // well more than the bodies in use (a tier-up or a patch leaves one each)
                        let (digests, origins) = u.code.read().unwrap_or_else(|e| e.into_inner()).digest_counts();
                        if digests > self.compiled_count + 1024 || origins > self.compiled_count + 1024 {
                            let active = active_code_starts(up);
                            u.code.write().unwrap_or_else(|e| e.into_inner()).retire_superseded(&active);
                        }
                        if crate::gate::keeping() && !crate::gate::trace_or_probe() {
                            self.digest_work = u.code.read().unwrap_or_else(|e| e.into_inner()).taken_digest_starts();
                        }
                    }
                    // a batch a step: each resolves its names' identities on the owner
                    if !self.digest_work.is_empty() {
                        let batch = self.digest_work.split_off(self.digest_work.len().saturating_sub(SWEEP_DIGEST_BATCH));
                        crate::gate::compact_taken_digests_at(u, &batch);
                        if !self.digest_work.is_empty() {
                            return false;
                        }
                    }
                    self.phase = SWEEP_DONE;
                }
                _ => return true,
            }
        }
    }
}

/// Type-checks, lowers and optimises a slot's function into `fns[id].rir`. An internal
/// compiler panic becomes this function's compile error (Relax itself never goes down on bad
/// input).
/// Instances whose type arguments nest deeper than this are not built: polymorphic recursion
/// that grows its types (`convert::<Wrap<S>>()` inside `convert::<S>`) never ends otherwise
/// (rustc: "reached the recursion limit while instantiating", recursion_limit = 128).
pub const INSTANCE_DEPTH_LIMIT: u32 = 128;

pub unsafe fn build_rir(up: *mut Unit, id: u32) -> Result<(), String> {
    build_rir_mode(up, id, RirMode::Tier0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RirMode {
    Tier0,
    Baseline,
    Normal,
}

/// O3 consumes normal O1 RIR, including its small inline candidates. A
/// baseline machine-code body stays installed until hotness replaces it; only
/// the saved optimization input is upgraded here, reusing the existing lowering.
pub(super) unsafe fn build_rir_mode(up: *mut Unit, id: u32, mode: RirMode) -> Result<(), String> {
    if let FnKey::Inst(_, args) = (&*up).fns[id as usize].key() {
        let u = &*up;
        if args.iter().any(|t| u.tcx.tys.depth(*t) > INSTANCE_DEPTH_LIMIT) {
            return Err(format!("reached the recursion limit while instantiating `{}` (type arguments nested deeper than {})", u.fns[id as usize].name(), INSTANCE_DEPTH_LIMIT));
        }
    }
    // where an internal panic happened is recorded by the one panic hook, per thread, silently
    // inside this scope (the report carries it). The hook is never swapped: a per-build swap
    // silenced every other thread's panics, could lose the hook, and blocked on std's hook lock.
    install_ice_hook();
    crate::lifeline::clear_panic_at();
    let scope = IceScope::enter();
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let child0 = BUILD_CHILD.try_with(|c| c.borrow().len()).unwrap_or(0);
    let partial0 = partial_layouts();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build_rir_unguarded(up, id, mode)));
    if partial_layouts() != partial0 {
        // built from a layout so far: its RIR goes when the coroutine cycle is framed (coro_relower)
        CORO_STALE.with(|l| l.borrow_mut().push(id));
    }
    drop(scope);
    if r.is_err() {
        // the unwound builds' bookkeeping
        let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for (unit, x) in open.into_iter().rev() {
            end_build(unit as *mut Unit, x);
        }
        let _ = BUILD_CHILD.try_with(|c| c.borrow_mut().truncate(child0));
    }
    match r {
        Ok(r) => r,
        Err(p) => {
            if crate::preempt::is_preempted(&*p) || p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() { std::panic::resume_unwind(p); }
            // a constant it evaluated needs a module not loaded yet (const_eval_to_valtree)
            if p.is::<crate::preempt::NeedsLoad>() { return Err(DEFERRED_RETRY.to_string()); }
            let msg = if let Some(s) = p.downcast_ref::<&str>() {
                s.to_string()
            } else if let Some(s) = p.downcast_ref::<String>() {
                s.clone()
            } else {
                "panic".to_string()
            };
            let u = &mut *up;
            let at = crate::lifeline::panic_at();
            Err(if let Some(fatal) = p.downcast_ref::<crate::infer::diagnostics::FatalError>() {
                positioned_fatal(u, id, &fatal.0)
            } else {
                build_failure(up, id, format!("internal compiler error in {} (Relax {}): {} -- Relax bug, report it", u.fns[id as usize].name(), at, msg))
            })
        }
    }
}

/// RIR a Normal build replaces: baseline code, or (SPEC-V) an unverified lowering (noalias withheld,
/// calls to twins) -- upgraded only once the body's verdict is clean.
pub(super) fn upgradable(r: &relax_backend::rir::Func) -> bool {
    r.baseline || r.plain_calls || !r.withheld_noalias.is_empty()
}

/// `f` is a normal body and the slot's RIR `cur` an O2 build's full body: `f` goes beside it
/// (FnEntry::normal_rir), not over it. (A wasm export's bodies are all full.)
pub(super) fn beside_full(cur: Option<&relax_backend::rir::Func>, f: &relax_backend::rir::Func) -> bool {
    !export_full() && cur.is_some_and(|r| r.full) && !f.full && !upgradable(f)
}

/// The RIR a caller below O2 inlines for slot `f`: its normal O1 body, never an O2 build's full
/// one (read only by O2 and O3 builds) -- O1 code is a function of its recorded inputs, not of
/// which tier-up ran first. None while the slot's RIR is full and no normal body was built yet.
pub(crate) fn inline_body(f: &FnEntry) -> Option<&std::sync::Arc<relax_backend::rir::Func>> {
    match &f.meta().rir {
        Some(r) if r.full && !export_full() => f.meta().normal_rir.as_ref(),
        r => r.as_ref(),
    }
}

/// Slot `f`'s RIR is an O2 build's full body with no normal body beside it: a caller below O2 has
/// it built (from a fresh lowering, as the slot's first normal build would be).
pub(super) fn needs_normal(f: &FnEntry) -> bool {
    !export_full() && f.meta().rir.as_ref().is_some_and(|r| r.full) && f.meta().normal_rir.is_none()
}

/// Slot `f` has no body for its callers to inline that a fresh lowering of its source builds: none
/// yet, a baseline body (upgraded from a fresh lowering), or an O2 build's full body without its
/// normal one (needs_normal). A lowering taken for it and given up goes back then (TakenBack).
pub(super) fn lowering_wanted(f: &FnEntry) -> bool {
    inline_body(f).is_none_or(|r| r.baseline)
}

pub(super) unsafe fn build_rir_unguarded(up: *mut Unit, id: u32, mode: RirMode) -> Result<(), String> {
    let normal = mode == RirMode::Normal && !matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_));
    (&mut *up).check_before_lowering(id);
    // SPEC-V: no upgrade of a body without a clean verdict (its RIR stays baseline)
    if normal && !(&*up).refresh_verified(id) && (&*up).fns[id as usize].meta().rir.is_some() {
        return Ok(());
    }
    let mut lowered = None;
    let mut relower = false;
    // a normal build for callers below O2 while the RIR is an O2 build's full body
    let fresh = normal && !o2_build() && needs_normal(&(&*up).fns[id as usize]);
    {
        let u = &mut *up;
        if let Some(r) = &u.fns[id as usize].meta().rir {
            let to_o2 = normal && (o2_build() || export_full()) && !r.full;
            if !normal || !(upgradable(r) || to_o2 || fresh) || u.fns[id as usize].is_building() || u.fns[id as usize].is_inflight(Ordering::Acquire) {
                return Ok(());
            }
            // the verdict is clean (checked above). An unverified lowering is lowered again (below)
            // instead of upgraded when it sends calls to unverified-mode twins (SPEC-V: verified code
            // calls the slots themselves) or lacks the run-time disjoint-index checks the verdict
            // asks for (D3); otherwise the upgrade starts from the lowering the baseline RIR kept
            // (prepare_rir_from gives it its noalias facts back), never from the baseline body. An
            // O2 build of normal RIR starts from that RIR.
            if fresh {
                // the normal body beside a full one: from a fresh lowering (set_rir keeps it beside)
            } else if r.plain_calls || !u.fns[id as usize].is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(id).is_some() {
                u.fns[id as usize].meta_mut().rir = None;
                if !u.aux { clear_left_out_owner_built(id); }
            } else if !upgradable(r) {
                lowered = Some((**r).clone());
            } else if let Some(l) = &u.fns[id as usize].meta().lowering {
                lowered = Some((**l).clone());
            } else {
                // none kept (a body the back-end memo gave): lowered again
                relower = true;
            }
        }
        if let Some(e) = &u.fns[id as usize].meta().build_err {
            return Err(e.to_string());
        }
    }
    if let FnKey::Sandbox(base) = *(&*up).fns[id as usize].key() {
        if normal { build_rir_mode(up, base, RirMode::Normal)?; }
        let f = crate::sandbox::twin_rir(up, id, base)?;
        (&mut *up).set_rir(id, f);
        return Ok(());
    }
    if let FnKey::Ctfe(base) = *(&*up).fns[id as usize].key() {
        let f = crate::ctfe_twin::twin_rir(up, id, base)?;
        (&mut *up).set_rir(id, f);
        return Ok(());
    }
    if lowered.is_none() && !fresh && !relower && (&*up).fns[id as usize].meta().rir.is_some() {
        return Ok(());
    }
    if let Some(e) = &(&*up).fns[id as usize].meta().build_err {
        return Err(e.to_string());
    }
    begin_build(up, id)?;
    // `building` stays set until the RIR is stored: inlining builds callees, which may lead
    // back here (derived impls of mutually recursive types)
    // exclusive build time: builds nest (inlining builds callees)
    child_push();
    let t0 = cpu_ns();
    let res = build_rir_body(up, id, lowered, mode);
    let dt = cpu_ns() - t0;
    let nested = child_pop(dt);
    (&mut *up).fns[id as usize].meta_mut().build_ns = dt.saturating_sub(nested);
    end_build(up, id);
    res
}

pub(super) unsafe fn build_rir_body(up: *mut Unit, id: u32, lowered: Option<relax_backend::rir::Func>, mode: RirMode) -> Result<(), String> {
    let _census_context = (&*up).exec_context(false);
    let _census = relax_codegen::exec_census::Record::new(id, 0, "ahead", true);
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let given = lowered.is_some();
    // (the bodies built while this one is: their own limits, never a caller's size-first build's)
    let _outer = SizeFirstBuild::set(false);
    let prep = prepare_rir_from(up, id, false, lowered, mode)?;
    // a wasm export's O1 build also makes the size-first body a cold slot ships
    // (wasm_export::size_first_on); the JIT-limit body stays the slot's RIR
    let size_first = (export_full() && !prep.0.func.baseline && crate::wasm_export::size_first_on()).then(|| prep.0.clone());
    let t0 = cpu_ns();
    let (func, inlined) = optimize_rir(options, id, prep.0)?;
    let dt = cpu_ns() - t0;
    if owner::is_owner() && owner::serving().0 == owner::Class::Publish {
        let k = match *(&*up).fns[id as usize].key() { FnKey::Shim(_) => 0, FnKey::Inst(..) => 1, FnKey::Closure(..) => 2, FnKey::Glue(..) => 3, FnKey::Sandbox(_) => 4, FnKey::Plain(_) => 5, FnKey::Ctfe(_) => 6 };
        let i = (k * 2 + given as usize) * 3 + mode as usize;
        let mut m = PUB_OPT.lock().unwrap_or_else(|e| e.into_inner());
        let e = crate::zone_alloc::kept_with(|| m.get_or_insert_with(Default::default).entry((owner::serving_line(), BUILD_WHY.with(|w| w.get()) as usize * 100 + i)).or_insert((0, 0)) as *mut (u64, u64));
        unsafe { (*e).0 += 1; (*e).1 += dt; }
    }
    store_rir(up, id, func, inlined, dt + prep.1, RIR_OWN);
    if let Some(p) = size_first {
        let _size_first = SizeFirstBuild::set(true);
        if let Ok((f, _)) = optimize_rir(options, id, p) {
            crate::wasm_export::stash_size_first(id, crate::zone_alloc::kept_with(|| f.clone()));
        }
    }
    Ok(())
}

pub(super) struct BuildWhy(pub(super) bool);

impl BuildWhy {
    pub(super) fn enter(w: u8) -> Self {
        BuildWhy(BUILD_WHY.with(|c| if c.get() == 0 { c.set(w); true } else { false }))
    }
}

impl Drop for BuildWhy {
    fn drop(&mut self) {
        if self.0 { BUILD_WHY.with(|c| c.set(0)); }
    }
}

/// The run summary's line for PUB_OPT.
pub(crate) fn publish_opt_summary() -> String {
    const KINDS: [&str; 7] = ["shim", "inst", "closure", "glue", "sandbox", "plain", "ctfe"];
    const MODES: [&str; 3] = ["tier0", "baseline", "normal"];
    let mut rows: Vec<(u64, String)> = Vec::new();
    let m = PUB_OPT.lock().unwrap_or_else(|e| e.into_inner());
    for (&(line, i), &(n, ns)) in m.iter().flatten() {
        let (why, i) = (i / 100, i % 100);
        let (k, g, md) = (i / 6, (i / 3) % 2, i % 3);
        rows.push((ns, format!("jit.rs:{} {} {} {} {} {}x {:.0} ms", line, ["other", "or_skip", "fact", "cand", "cand-up"][why], KINDS[k], if g == 1 { "given" } else { "taken" }, MODES[md], n, ns as f64 / 1e6)));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.truncate(12);
    rows.into_iter().map(|r| r.1).collect::<Vec<_>>().join("; ")
}

/// What the optimisation of one function needs, taken under the unit lock: its lowered RIR,
/// the options, the inlinable callees' RIR (shared), the read-only data range. With it,
/// `optimize_rir` runs without the lock (pipelined compiles, compile_split).
/// Where a `#[thread_local]` static lives (Unit::thread_local_place).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TlsPlace {
    /// its offset (SymKind::ThreadLocal): from the thread pointer when `fixed`, else in the
    /// thread-local block
    pub sym: relax_backend::rir::Sym,
    pub fixed: bool,
    /// Some(size): a non-zero image, copied from the static's own storage on a thread's first
    /// access; its flag byte follows the value
    pub init: Option<u32>,
}

#[derive(Clone)]
pub struct Prep {
    pub(super) func: relax_backend::rir::Func,
    pub(super) cfg: relax_codegen::opt::OptCfg,
    pub(super) callees: Vec<(u32, std::sync::Arc<relax_backend::rir::Func>, u8)>,
    pub(super) ro: Option<relax_backend::passes::RoReader>,
    pub(super) relayout: bool,
    pub(super) name: String,
    /// inline candidates whose own optimisation is deferred to the back end (split compiles):
    /// (slot, inline attributes if inlinable, their preparation)
    pub(super) deferred: Vec<(u32, Option<u8>, Prep)>,
    /// nounwind answers for its tail-shaped invokes (tail_nounwind_facts)
    pub(super) facts: Vec<(u32, bool)>,
}

unsafe fn annotate_lowering(up: *mut Unit, id: u32, from_ahead: bool, func: &mut relax_backend::rir::Func) {
    // Reused RIR already carries its source probes, including inlinees.
    // GiveBack retains the fresh lowering before probes are added, so a
    // deferred front retry is instrumented once when it is taken again.
    if from_ahead && crate::coverage::on() {
        crate::coverage::instrument(up, id, func);
        func.digest = None;
    }
    // Keep the wrapper's sandbox calls in the saved RIR, not just its O1 codegen
    // copy. O3 and callers inlining this wrapper must also call the twins; base
    // slots of module functions are RIR sources, not patchable host implementations.
    if let FnKey::Inst(d, _) = (&*up).fns[id as usize].key() {
        if crate::sandbox::is_wrapper_crate(&*up, (&*up).prog.def(*d).krate)
            && crate::sandbox::redirect_wrapper(up, func) {
            func.digest = None;
        }
    }
}

const LEAF_CACHE_BYTES: usize = 4 << 20;

fn trivial_leaf(f: &relax_backend::rir::Func, max_calls: usize) -> bool {
    use relax_backend::rir::{Inst, Term};
    f.blocks.len() <= 6 && !f.naked && !f.plain_calls
        && f.withheld_noalias.is_empty() && f.inl.is_empty()
        && !f.slots.iter().any(|s| s.size >= BIG_SLOT)
        && f.blocks.iter().map(|b| b.insts.len()).sum::<usize>() <= relax_codegen::opt::INLINE_FREE_INSTS
        && f.blocks.iter().any(|b| matches!(b.term, Term::Ret(_)))
        && !f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..) | Term::Resume))
        && f.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i, Inst::Call(..))).count() <= max_calls
}

/// Attribute constant reads to the leaf. Its callers record their copy of that
/// slot, also when a later caller gets the snapshot from the cache.
struct LeafReadScope {
    up: *mut Unit,
    id: u32,
    depth: usize,
    old_d3: bool,
}

impl Drop for LeafReadScope {
    fn drop(&mut self) {
        unsafe {
            close_builds_above(self.depth + 1);
            (&*self.up).fns[self.id as usize].set_d3_lowered(self.old_d3, Ordering::Relaxed);
        }
        BUILD_STACK.with(|s| s.borrow_mut().truncate(self.depth));
    }
}

fn leaf_snapshot(u: &Unit, id: u32, patch: u64, collect: u64, file: u32, needs_d3: bool) -> Option<(std::sync::Arc<relax_backend::rir::Func>, bool)> {
    let map = u.front.leaf_lowerings.lock().unwrap_or_else(|e| e.into_inner());
    let l = map.get(&id)?;
    (l.patch == patch && l.collect == collect && l.file == file && (l.d3 || !needs_d3)).then(|| (l.func.clone(), l.d3))
}

/// The caller has checked source size and inline attributes. Only source lowering is
/// permitted here. A missing front during a publish is collected by the caller.
unsafe fn raw_leaf_rir(up: *mut Unit, id: u32, max_calls: usize) -> Option<std::sync::Arc<relax_backend::rir::Func>> {
    let u = &*up;
    let slot = &u.fns[id as usize];
    let patch = patch_epoch();
    let collect = u.tcx.collect_epoch.load(Ordering::SeqCst);
    let file = u.key_file(slot.key());
    let cacheable = matches!(*slot.key(), FnKey::Inst(..));
    let reuse = u.reload_rir.is_none() && !crate::boundary::on() && !GATE_LOWER.with(|g| g.get());
    let needs_d3 = u.disjoint_checks(id).is_some();
    let old_d3 = slot.is_d3_lowered(Ordering::Relaxed);
    if reuse && cacheable {
        if let Some((raw, _)) = leaf_snapshot(u, id, patch, collect, file, needs_d3) {
            SPEC_OUTCOMES[16].fetch_add(1, Ordering::Relaxed);
            return trivial_leaf(&raw, max_calls).then_some(raw);
        }
    }

    let current = slot.meta().rir.as_ref().filter(|r| reuse && r.baseline && r.file == file && (old_d3 || !needs_d3));
    // Taking a complete lowering just to reject it for inlining leaves the next
    // caller (or a real build of the slot) to start over. The size and control
    // flow checks do not depend on resolving its temporary callee numbers.
    if current.is_none() && reuse && cacheable && cold_start_front(&u.front) && (old_d3 || !needs_d3) {
        let pending = u.front.lowered.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(LoweredState::Ready(l)) = pending.get(&id) {
            if l.patch == patch && l.epoch == collect && l.file == file && (l.d3 || !needs_d3) && !l.func.plain_calls
                && l.consts.is_empty() && l.tls.is_empty()
                && !slot.name().contains("core::arch::") && !trivial_leaf(&l.func, max_calls) {
                return None;
            }
        }
    }
    let raw = current.and_then(|r| {
        if let Some(l) = slot.meta().lowering.as_ref().filter(|l| !l.plain_calls) {
            return Some(l.clone());
        }
        // A baseline build can rewrite oversized stack slots. Only use its final
        // body as a source when it still has the lowering's instruction digest.
        (trivial_leaf(r, max_calls) && r.pending.is_empty() && r.digest.as_deref().is_some_and(|d| d == &r.lowering_digest())).then(|| r.clone())
    });
    let keep_rejected = cacheable && reuse && cold_start_front(&u.front);
    let (mut raw, d3) = if let Some(raw) = raw {
        (raw, old_d3)
    } else {
        // Preserve the installed RIR's D3 status when a separate source lowering
        // observes a newer verdict. Only this snapshot owns the new check bit.
        let depth = BUILD_STACK.with(|s| { let mut s = s.borrow_mut(); s.push((up as usize, id)); s.len() - 1 });
        let reading = LeafReadScope { up, id, depth, old_d3 };
        SPEC_OUTCOMES[if cacheable { 17 } else { 18 }].fetch_add(1, Ordering::Relaxed);
        let mut f = source_rir(up, id).ok()?;
        let d3 = (&*up).fns[id as usize].is_d3_lowered(Ordering::Relaxed);
        drop(reading);
        annotate_lowering(up, id, true, &mut f);
        if needs_d3 && !d3 { return None; }
        if !trivial_leaf(&f, max_calls) && !keep_rejected { return None; }
        if f.digest.is_none() { f.digest = Some(crate::gate::take(&f)); }
        (std::sync::Arc::new(f), d3)
    };
    let usable = trivial_leaf(&raw, max_calls);
    if !usable && !keep_rejected { return None; }
    let u = &*up;
    let flag = patch_flag(u, id);
    if raw.patch_flag != flag { std::sync::Arc::make_mut(&mut raw).patch_flag = flag; }
    if cacheable && reuse && u.reload_rir.is_none() && patch == patch_epoch() && collect == u.tcx.collect_epoch.load(Ordering::SeqCst)
        && !TAINTED.with(|t| t.get()) && u.coro_waiting.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        let mut map = u.front.leaf_lowerings.lock().unwrap_or_else(|e| e.into_inner());
        let total = u.front.leaf_lowering_bytes.load(Ordering::Relaxed).saturating_sub(map.get(&id).map_or(0, |l| l.bytes));
        let bytes = crate::memreport::rir_bytes(&raw) as usize;
        // The first sweep restores the normal cache budget. Retaining
        // startup leaves until then avoids checking their source twice.
        if total + bytes <= LEAF_CACHE_BYTES || cold_start_front(&u.front) {
            // The snapshot used off-owner and the retained entry outlive the lowering's arena.
            raw = crate::zone_alloc::kept_with(|| {
                let kept = std::sync::Arc::new((*raw).clone());
                SPEC_OUTCOMES[19].fetch_add(1, Ordering::Relaxed);
                map.insert(id, LeafLowering { patch, collect, file, d3, bytes, func: kept.clone() });
                kept
            });
            u.front.leaf_lowering_bytes.store(total + bytes, Ordering::Relaxed);
        }
    }
    usable.then_some(raw)
}

/// Type check + lower `id` (or take `lowered`), and build the RIR of the callees O1 may inline
/// (`defer`: only their preparations, optimised with the caller's back end). Returns the
/// preparation and the cpu ns of inline preparation outside nested builds.
pub(super) unsafe fn prepare_rir_from(up: *mut Unit, id: u32, defer: bool, lowered: Option<relax_backend::rir::Func>, mode: RirMode) -> Result<(Prep, u64), String> {
    let _census_context = (&*up).exec_context(relax_codegen::exec_census::active() && crate::exec_profile::is_call(up as usize, id));

    let _why = why_function(&*up, id, "lower-fn");
    let _cost = relax_codegen::fncost::Record::ensure(id, 0, "ahead");
    cost_name(up, id);
    let _cost_opt = relax_codegen::fncost::phase(4);
    let depth = PrepDepth::enter();
    let tm = depth.0 == 1 && main_compile_log();
    let tw0 = if tm { wall_ns() } else { 0 };
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    // Freeze the mode before lowering, which may release the lock or cross present.
    // (real-time code is never baseline: it runs against a device's deadline)
    // SPEC-V: a body without a clean verdict is baseline code with its `noalias` facts dropped
    let unverified = !(&*up).verdict_clean(id);
    (&*up).fns[id as usize].set_unverified(unverified, Ordering::Relaxed);
    if unverified { note_unverified(&*up, id); }
    let baseline = unverified || mode == RirMode::Baseline || mode == RirMode::Tier0 && !o2_build() && !RT_KEEP.with(|k| k.get()) && match options.t0_baseline {
        crate::options::Tier0Baseline::Off => false,
        crate::options::Tier0Baseline::Startup => startup_phase() || ahead_foreground() || (&*up).fns[id as usize].is_baseline_hint(Ordering::Relaxed),
        crate::options::Tier0Baseline::Always => true,
    };
    let from_ahead = lowered.is_none();
    if owner::bailing() { O3_OWNER[20].fetch_add(1, Ordering::Relaxed); }
    // (inside a build tree's take: what this preparation asks for comes after these, tree_bail)
    let asks0 = tree_asks_len();
    let r = match lowered {
        Some(f) => Ok(f),
        None => {
            let prev = PREP_LOWER.with(|p| p.replace(true));
            let tl = if owner::bailing() { cpu_ns() } else { 0 };
            let tg = cpu_ns();
            let r = build_rir_inner(up, id);
            crate::gate::note_lowering(cpu_ns().saturating_sub(tg));
            if tl != 0 { o3_owner(19, tl); }
            PREP_LOWER.with(|p| p.set(prev));
            r
        }
    };
    // inside a take: its own front is needed (noted); an inline candidate's build fails as not
    // built (its caller's preparation bails with every front noted), an outermost one bails now
    if matches!(&r, Err(e) if e == NEEDS_FRONT) {
        if COLLECTING.with(|c| c.get()) == 0 {
            let _ = bail_for_fronts(Vec::new());
        }
        return Err(NEEDS_FRONT.to_string());
    }
    if let Err(e) = &r {
        (&mut *up).reload_errors.insert(id);
        (&mut *up).fns[id as usize].meta_mut().build_err = Some(crate::zone_alloc::slots_with(|| e.as_str().into()));
    }
    let mut func = r?;
    let tw1 = if tm { wall_ns() } else { 0 };
    // inside a take its lowering came from lowering ahead (a take runs no front): given back if the
    // take bails after this point (its candidates' fronts, its build budget), so the next round
    // takes it again instead of needing it fronted again
    let mut give_back = GiveBack(up, id, (from_ahead && owner::bailing() && matches!(*(&*up).fns[id as usize].key(), FnKey::Inst(..) | FnKey::Closure(..) | FnKey::Plain(..))).then(|| func.clone()));
    annotate_lowering(up, id, from_ahead, &mut func);
    relax_codegen::fncost::size(true, &func);
    // the digest gate (gate.rs): the digest of the body as lowered, before the build's settings,
    // inlining and passes; it rides the body through them and into its callers' contexts
    let td = if tm { wall_ns() } else { 0 };
    if func.digest.is_none() { func.digest = Some(crate::gate::take(&func)); }
    let tc = if tm { wall_ns() } else { 0 };
    let u = &mut *up;
    let baseline = baseline && !u.pairs_sincos(&func);
    // Keep the source lowering for expected upgrades. A cold large body can re-lower if it gets hot.
    if baseline && (unverified || marked_hot(u, id) || inline_source_wanted(u, id, false)) {
        func.lowering = Some(std::sync::Arc::new(func.clone()));
    }
    if tm {
        let e = wall_ns();
        main_rec(|r| { r.prest[0] += tc - td; r.prest[1] += e - tc; });
    }
    func.baseline = baseline;
    if unverified {
        func.withheld_noalias = std::mem::take(&mut func.noalias);
    } else if !func.withheld_noalias.is_empty() {
        // SPEC-V: an unverified lowering reused now that the verdict is clean gets its facts back
        let w = std::mem::take(&mut func.withheld_noalias);
        func.noalias.extend(w);
    }
    // O2: a `#[relax(O2)]` fn built by the O2 worker (o2_thread) compiles as O1 does without
    // O3; its on-demand builds on the program's threads stay O1
    let full = !baseline && (o2_build() && marked_hot(u, id) || export_full());
    func.full = full;
    let _o2_scope = O2Scope::set(full);
    let mut cfg = u.opt;
    if baseline {
        // Baseline candidates come from the core leaf policy or its legacy control.
        cfg.inline_all = false;
        // The explicit no-inlining control also disables core leaves.
        if baseline_skip_inline(options) {
            cfg.inline = false;
        }
    }
    if let Some(all) = noinl_caller(noinl_env(options).0.as_deref(), &u.fns[id as usize].name()) {
        cfg.inline_all = false;
        // `all:<pats>`: no inlining at all in the matching callers (core builtins too)
        if all {
            cfg.inline = false;
        }
    }
    let mut nested_ns = 0u64;
    let t0 = cpu_ns();
    let tw2 = if tm { wall_ns() } else { 0 };
    let mut snap = Vec::new();
    let mut deferred = Vec::new();
    let mut skipped: Vec<(u32, &str)> = Vec::new();
    // the candidates left out for a pending verdict, and (inside a take) the slots whose fronts
    // the take could not make: the body's pending slots (Func::pending)
    let mut left: Vec<u32> = Vec::new();
    // the callees chosen from the source above: only they are inline candidates -- not every
    // callee that happens to have RIR already (built for another caller, or called first), which
    // made O1 code depend on what was compiled before
    let mut wanted: Vec<u32> = Vec::new();
    // the lowered body's direct callees, kept for the callers' cycle check (inline_cycle)
    let mut callees = Vec::new();
    for b in &func.blocks {
        for i in &b.insts {
            if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = i {
                if *c != id && !callees.contains(c) {
                    callees.push(*c);
                }
            }
        }
    }
    (&mut *up).fns[id as usize].meta_mut().calls = crate::zone_alloc::slots_with(|| callees.as_slice().into());
    // inline candidates come from warm blocks only: a callee called only on a panic / error
    // path stays a call and its RIR is not built for it
    // A closure inherits its source parent's explicit mark, but never its dynamic hot hint.
    let mut source = id;
    if full {
        while let FnKey::Closure(_, _, parent) = *(&*up).fns[source as usize].key() {
            if parent == source || parent as usize >= (&*up).fns.len() { break; }
            source = parent;
        }
    }
    let hint_warm = full && relax_mark(&*up, source) >= 2;
    let warm: Vec<u32> = if cfg.inline || hint_warm {
        let cold = cold_blocks(&*up, &func);
        let mut w = Vec::new();
        for (bi, b) in func.blocks.iter().enumerate() {
            if cold[bi] {
                continue;
            }
            for i in &b.insts {
                if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = i {
                    if !w.contains(c) {
                        w.push(*c);
                    }
                }
            }
        }
        w
    } else { Vec::new() };
    let inline_all = cfg.inline_all;
    let noinl_callee = noinl_env(options).1.as_deref();
    let core_hint = full || tier0_core_hint(options, (&*up).tier1.is_some());
    if hint_warm {
        // the Relax core helpers explicitly hot code calls (index, next, push...) are as hot: their RIR,
        // inlined here, and their own code are built the same way
        let u = &*up;
        for &c in &warm {
            if matches!(u.fns[c as usize].key(), FnKey::Inst(d, _) if u.prog.def(*d).krate == u.core_crate) {
                u.fns[c as usize].set_hot_hint(true, Ordering::Relaxed);
            }
        }
    }
    // (instrument) INLINE_STATE's caller tier
    let tier = if baseline { 0 } else if full { 2 } else { 1 };
    let one_shot = depth.0 == 1 && owner::bailing() && startup_spec_job(up as usize, id);
    if one_shot && (owner::main_waiting() || owner::request_waiting()) {
        SPEC_OUTCOMES[25].fetch_add(1, Ordering::Relaxed);
        std::panic::resume_unwind(Box::new(crate::preempt::PublishBail { what: "demand", slots: Vec::new(), builds: Vec::new(), flight: None }));
    }
    if cfg.inline && baseline && baseline_leaf_only(options) {
        let mut needs = Vec::new();
        let mut candidate = |c: u32, max_calls: usize| {
            let u = &mut *up;
            if c == id || !base_leaf_wanted(u, c) || noinl_callee.is_some_and(|p| name_matches(&u.fns[c as usize].name(), p)) { return None; }
            u.check_before_lowering(c);
            let attrs = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, false, core_hint, false);
            let attrs = awaited_attrs(u, c, attrs, tier, &mut left)?;
            if !u.verdict_clean(c) {
                if verdict_awaited(u, c) { left.push(c); }
                return None;
            }
            // A one-shot publish never retries the collected list. Leave
            // subsequent helpers' reservations alone after the first miss.
            let raw = if one_shot || !owner::bailing() {
                raw_leaf_rir(up, c, max_calls)?
            } else {
                collect_fronts(&mut needs, || raw_leaf_rir(up, c, max_calls))??
            };
            Some((c, raw, attrs))
        };
        snap.extend(warm.iter().filter_map(|&c| candidate(c, 2)));
        // Only direct wrappers expose further candidates. Never scan those added below.
        let mut children = Vec::new();
        for (_, wrapper, _) in &snap {
            for b in &wrapper.blocks {
                if matches!(b.term, relax_backend::rir::Term::Unreachable) { continue; }
                for inst in &b.insts {
                    if let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), _, _) = inst {
                        if matches!(*(&*up).fns[*c as usize].key(), FnKey::Inst(..))
                            && !snap.iter().any(|x| x.0 == *c) && !children.contains(c) {
                            children.push(*c);
                        }
                    }
                }
            }
        }
        snap.extend(children.into_iter().filter_map(|c| candidate(c, 0)));
        left.extend(bail_for_fronts(needs));
    } else if cfg.inline {
        // inside a background build's take: the candidates that need a front only the owner could
        // run (rule I-PURE), all of them; the take bails with the list after the loop
        let mut needs: Vec<u32> = Vec::new();
        // callees small enough in source get their RIR built (bottom-up)
        for c in &callees {
            if !warm.contains(c) {
                continue;
            }
            // the process is ending on another thread: this front ends here (its requester
            // then waits until the process is gone)
            if defer && owner::exit_tid() != 0 && !owner::serving_exit() {
                return Err(YIELDED.to_string());
            }
            let u = &mut *up;
            // O1 decides from the source before preparing a callee (its RIR build is the
            // cost: typeck + lower + opt of a body that may never run on its own): small bodies,
            // #[inline] ones and closures (the closures of iterator chains and combinators,
            // called from the adapter instance made for them). User code only with inline_all.
            let builtin = match u.fns[*c as usize].key() {
                // Keep the source call for the O3 witness. An O1 copy
                // would erase its identity before verification.
                FnKey::Inst(d, args) if !full && u.tier1.is_some() && args.is_empty()
                    && relax_front::item_hints::has_contracts(&u.prog)
                    && !relax_backend::stats::opt_off(options, "-contract")
                    && u.prog.def(*d).kind == DefKind::Fn
                    && !relax_front::item_hints::fn_contracts(&u.prog, *d).is_empty() => continue,
                FnKey::Inst(d, _) => u.prog.def(*d).krate == u.core_crate,
                // a closure is a candidate whether or not its parent's checked body is kept right
                // now (settle drops it once its closures are built): a closure without RIR checks
                // the parent again in its own build, which a take fronts as any other front
                FnKey::Closure(..) | FnKey::Shim(_) | FnKey::Glue(..) => true,
                FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => continue,
            };
            if !builtin && !cfg.inline_all {
                if relax_codegen::opt::inline_trace(&u.fns[id as usize].name()) {
                    let why = if unverified { "the caller is unverified: baseline" } else if baseline { "baseline" } else { "user code without inline_all" };
                    eprintln!("inline-trace-o1 {}: out fn#{} {} ({})", u.fns[id as usize].name(), c, u.fns[*c as usize].name(), why);
                }
                continue;
            }
            if baseline && !base_inline_wanted(u, *c) {
                continue;
            }
            // refused callees (#[inline(never)], sandboxed, user code without inline_all,
            // RELAX_NOINL) are not built for inlining: decided before the build, not after
            let attrs = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, *c, inline_all, core_hint, false);
            let source_wanted = baseline && matches!(*u.fns[*c as usize].key(), FnKey::Glue(..)) || inline_source_wanted(u, *c, full);
            if source_wanted && attrs == Err(NOT_INLINABLE_UNVERIFIED) && verdict_awaited(u, *c) {
                inline_state(tier, INLINE_LEFT_OUT);
                left.push(*c);
            }
            let want = source_wanted
                && attrs.is_ok()
                && !noinl_callee.is_some_and(|p| name_matches(&u.fns[*c as usize].name(), p));
            if let Err(why) = attrs.as_ref() {
                if !builtin && relax_codegen::opt::inline_trace(&u.fns[id as usize].name()) {
                    eprintln!("inline-trace-o1 {}: out fn#{} {} ({})", u.fns[id as usize].name(), c, u.fns[*c as usize].name(), why);
                }
            }
            if want && O2_SNAPSHOT.try_with(|c| c.get()).unwrap_or(false) {
                // a snapshot O2 build makes no front end under the lock: candidates with RIR only
                if u.fns[*c as usize].meta().rir.is_some() {
                    wanted.push(*c);
                }
                continue;
            }
            if want {
                wanted.push(*c);
            }
            // a callee whose back end runs off the unit right now: wait for it (its finish is
            // served meanwhile), so what O1 inlines does not depend on timing (O1 RIR must be a
            // function of the source alone: the disk cache's keys and O3's inputs assume it)
            // (also an upgrade deferred by another split compile: its normal RIR, not the baseline RIR
            // it has until that finish)
            if want && u.fns[*c as usize].meta().rir.as_ref().map_or(true, |r| upgradable(r) || !full && needs_normal(&u.fns[*c as usize])) && u.fns[*c as usize].is_inflight(Ordering::Acquire) && u.fns[*c as usize].meta().build_err.is_none() {
                wait_inflight(up, *c);
            }
            let u = &mut *up;
            // open: this request's own recursion leaves it out; open in an earlier request lower
            // on the owner's stack (this one was served inside its wait) it is left out too, and
            // what this request builds is not kept (no RIR for others to inline, no cache
            // record: it depends on that timing)
            if want && u.fns[*c as usize].meta().rir.is_none() && u.fns[*c as usize].is_building() && !open_here(up, *c) {
                TAINTED.with(|t| t.set(true));
            }
            // (an ancestor of this build tree's take is open as the recursion's own are: tree_open)
            let open = u.fns[*c as usize].is_building() || tree_open(*c);
            if want && u.fns[*c as usize].meta().rir.is_none() && relax_codegen::opt::inline_trace(&u.fns[id as usize].name()) {
                let why = if open { if open_here(up, *c) || !u.fns[*c as usize].is_building() { "open on this request: own recursion" } else { "open lower on the owner's stack: tainted" } } else if u.fns[*c as usize].meta().build_err.is_some() { "build error" } else { "" };
                if !why.is_empty() {
                    eprintln!("inline-trace-o1 {}: out fn#{} {} ({})", u.fns[id as usize].name(), c, u.fns[*c as usize].name(), why);
                }
            }
            if want && sig_dir().is_some() && u.fns[*c as usize].meta().rir.is_none() {
                let why = if open { "own-open" } else if u.fns[*c as usize].meta().build_err.is_some() { "err" } else { "" };
                if !why.is_empty() {
                    skipped.push((*c, why));
                }
            }
            // inside a build tree's take the candidate is asked for, not built here (tree_ask): its
            // thread builds it first, in its own takes, and takes this body again
            let asked = if want && u.fns[*c as usize].meta().rir.is_none() && !open && u.fns[*c as usize].meta().build_err.is_none() && tree_askable(u, *c, defer) {
                tree_ask(*c, if defer || baseline { HOW_NEW } else { HOW_T0 })
            } else { TREE_OUT };
            if asked == TREE_LEFT {
                left.push(*c);
            }
            if want && u.fns[*c as usize].meta().rir.is_none() && !open && u.fns[*c as usize].meta().build_err.is_none() && asked == TREE_OUT {
                let tn = cpu_ns();
                if baseline && !defer {
                    // a baseline caller inlines the callee's normal body too (never a start
                    // tier's raw body: what it inlines must not depend on when it was built)
                    let _ = collect_fronts(&mut needs, || build_rir_mode(up, *c, RirMode::Normal));
                } else if defer {
                    // only the callee's front end now, as normal RIR (never a start tier's raw
                    // body); its optimisation runs with the caller's back end, off the lock
                    let Some(r) = collect_fronts(&mut needs, || split_front_as(up, *c, RirMode::Normal)) else { continue };
                    if matches!(&r, Err(e) if e == YIELDED) {
                        return Err(YIELDED.to_string());
                    }
                    if sig_dir().is_some() {
                        match &r {
                            Ok(Front::Codegen(_)) => skipped.push((*c, "split:codegen")),
                            Err(_) => skipped.push((*c, "split:err")),
                            _ => {}
                        }
                    }
                    if let Ok(Front::Opt(p, _)) = r {
                        let u = &*up;
                        // built (its RIR is stored) but not inlined when it calls this fn back
                        let attrs = if inline_cycle(u, id, *c, full) { None } else { awaited_attrs(u, *c, callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, *c, inline_all, core_hint, false), tier, &mut left) };
                        if attrs.is_none() && sig_dir().is_some() && inline_cycle(u, id, *c, full) {
                            skipped.push((*c, "cycle"));
                        }
                        if attrs.is_some() { inline_state(tier, if p.func.baseline { 0 } else { INLINE_BUILT_HERE }); }
                        deferred.push((*c, attrs, p));
                    }
                } else {
                    let _w = BuildWhy::enter(3);
                    let _ = collect_fronts(&mut needs, || build_rir(up, *c));
                }
                nested_ns += cpu_ns() - tn;
            }
            // (a caller below O2 whose callee's RIR is an O2 build's full body: the callee's normal
            // body, built from a fresh lowering and kept beside the full one)
            let fresh = !full && needs_normal(&(&*up).fns[*c as usize]);
            // (an open ancestor of a build tree's take is not upgraded, as split_upgrade does not
            // upgrade a slot being built)
            let up_wanted = want && ((&*up).fns[*c as usize].meta().rir.as_ref().is_some_and(|r| upgradable(r)) || fresh) && !tree_open(*c);
            let asked = if up_wanted && (&*up).fns[*c as usize].meta().build_err.is_none() && tree_askable(&*up, *c, defer) { tree_ask(*c, if fresh { HOW_BESIDE } else { HOW_UP }) } else { TREE_OUT };
            if asked == TREE_LEFT {
                left.push(*c);
            }
            if up_wanted && asked == TREE_OUT {
                let tn = cpu_ns();
                if defer {
                    // the upgrade's preparation now, its optimisation with the caller's back end
                    // (off the owner); its RIR replaces the baseline RIR at the finish
                    if let Some(Some(p)) = collect_fronts(&mut needs, || if fresh { split_normal(up, *c) } else { split_upgrade(up, *c) }) {
                        let u = &*up;
                        let attrs = if inline_cycle(u, id, *c, full) { None } else { awaited_attrs(u, *c, callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, *c, inline_all, core_hint, false), tier, &mut left) };
                        if attrs.is_some() { inline_state(tier, INLINE_BUILT_HERE); }
                        deferred.push((*c, attrs, p));
                    }
                } else {
                    let _w = BuildWhy::enter(4);
                    let _ = collect_fronts(&mut needs, || build_rir_mode(up, *c, RirMode::Normal));
                }
                nested_ns += cpu_ns() - tn;
            }
        }
        let fronts = bail_for_fronts(needs);
        if !fronts.is_empty() {
            PROVISIONAL_COUNT[3].fetch_add(1, Ordering::Relaxed);
            left.extend(fronts);
        }
        let u = &mut *up;
        for &c in &callees {
            // (an upgrade deferred above inlines its normal RIR, not the baseline RIR it has now)
            if !wanted.contains(&c) || deferred.iter().any(|x| x.0 == c) {
                continue;
            }
            let Some(attrs) = awaited_attrs(u, c, callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, inline_all, core_hint, false), tier, &mut left) else {
                continue;
            };
            if let Some(p) = noinl_callee {
                if name_matches(&u.fns[c as usize].name(), p) {
                    continue;
                }
            }
            if u.fns[c as usize].meta().rir.is_some() && inline_cycle(u, id, c, full) {
                if sig_dir().is_some() {
                    skipped.push((c, "cycle"));
                }
                if relax_codegen::opt::inline_trace(&u.fns[id as usize].name()) {
                    eprintln!("inline-trace-o1 {}: out fn#{} {} (inline cycle)", u.fns[id as usize].name(), c, u.fns[c as usize].name());
                }
                continue;
            }
            // a caller below O2 (baseline included) inlines the callee's normal body; an O2 build
            // (full) the RIR as it is
            let f = &u.fns[c as usize];
            let body = if full { f.meta().rir.as_ref() } else { inline_body(f) };
            if body.is_none() && f.meta().rir.is_some() {
                // its normal body is being built elsewhere: left out, and this request's builds
                // are not kept (they depend on that timing)
                inline_state(tier, INLINE_OPEN);
                TAINTED.with(|t| t.set(true));
            }
            if let Some(r) = body {
                if relax_codegen::opt::inline_trace(&u.fns[id as usize].name()) {
                    eprintln!("inline-trace-o1 {}: candidate fn#{} {} ({}{}{})", u.fns[id as usize].name(), c, f.name(), if r.baseline { "baseline" } else if r.full { "full" } else { "normal" }, if r.pending.is_empty() { "" } else { ", provisional" }, if r.plain_calls { ", unverified lowering" } else { "" });
                }
                inline_state(tier, if f.meta().rir.as_ref().is_some_and(|x| !std::sync::Arc::ptr_eq(x, r)) { INLINE_BESIDE_FULL } else { rir_state(f, r) });
                snap.push((c, r.clone(), body_attrs(&u.prog, &u.tcx, &u.fns, c, r, attrs)));
            }
        }
    }
    let u = &*up;
    // RELAX_CODE_SIG_DIR: the inline candidates this preparation had (ready RIR / deferred), per
    // build, as <dir>/<name hash>.prep beside the signed RIR files: `diff -r` of two runs' dirs shows
    // where a build's candidates or their readiness depended on the run's order
    if let Some(dir) = sig_dir() {
        let me = sig_name(u, id);
        let nh = me.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, c| (h ^ c as u64).wrapping_mul(0x100_0000_01b3));
        let mut t = String::new();
        let mut c: Vec<String> = snap.iter().map(|x| format!("ready {}", sig_name(u, x.0))).collect();
        c.extend(deferred.iter().map(|x| format!("deferred {}", sig_name(u, x.0))));
        c.extend(skipped.iter().map(|x| format!("skip-{} {}", x.1, sig_name(u, x.0))));
        c.sort_unstable();
        for l in c {
            t.push_str(&l);
            t.push('\n');
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join(format!("{:016x}.prep", nh))) {
            let _ = write!(f, "== {}\n{}", me, t);
        }
    }
    let name = u.fns[id as usize].name().to_string();
    let relayout = layout_for(options, &name);
    // (their builds count as nested, like the inline candidates')
    let tn = cpu_ns();
    let tw3 = if tm { wall_ns() } else { 0 };
    let mode = if baseline { RirMode::Baseline } else { RirMode::Tier0 };
    let mut func = func;
    // RELAX_OPT=-tailfacts: no facts asked (calls in tail position after invokes and frame
    // addresses passed to calls then stay calls)
    // (answers from a callee body that cannot be had complete now: its slot is pending)
    let unknown = std::cell::RefCell::new(Vec::new());
    let facts = if relax_backend::stats::opt_off(options, "-tailfacts") { Vec::new() } else { tail_nounwind_facts(up, &func, &unknown) };
    if !facts.is_empty() || !relax_backend::stats::opt_off(options, "-tailfacts") {
        tail_nocapture_facts(up, id, &mut func, mode, &snap, &facts, cfg.inline, &unknown);
    }
    let unknown = unknown.into_inner();
    if !unknown.is_empty() {
        PROVISIONAL_COUNT[4].fetch_add(1, Ordering::Relaxed);
        left.extend(unknown);
    }
    nested_ns += cpu_ns() - tn;
    let tw4 = if tm { wall_ns() } else { 0 };
    let prep_ns = (cpu_ns() - t0).saturating_sub(nested_ns);
    // inside a take: fronts its fact builds (or a candidate loop it skipped) noted
    if owner::bailing() {
        left.extend(bail_for_fronts(Vec::new()));
    }
    // inside a build tree's take: the candidates and fact callees it asked for are built first
    // (its lowering goes back: GiveBack)
    tree_bail(id, asks0);
    left.sort_unstable();
    left.dedup();
    func.pending = left;
    // (a later bail of the same take gives it back too: TakenBack)
    if let Some(f) = give_back.2.take() {
        TakenBack::note(up, id, f);
    }
    let u = &*up;
    // (an inline candidate's preparation: the back end inlines it guarded, as its RIR would be)
    func.patch_flag = patch_flag(u, id);
    func.copy_ver = copy_ver(u, id);
    if tm {
        let tw5 = wall_ns();
        let shape = [snap.len() as u32, deferred.len() as u32, facts.len() as u32];
        main_rec(|r| {
            r.front[0] += tw1 - tw0;
            r.front[1] += tw3 - tw2;
            r.front[2] += tw4 - tw3;
            r.front[3] += (tw2 - tw1) + (tw5 - tw4);
            r.prep = shape;
        });
    }
    Ok((Prep { func, cfg, callees: snap, ro: u.ro_reader(), relayout, name, deferred, facts }, prep_ns))
}

/// prepare_rir_from inside a take: the slot's taken lowering, given back to the lowered-ahead table
/// when the take unwinds before the preparation ends (give_back_lowered).
pub(super) struct GiveBack(pub(super) *mut Unit, pub(super) u32, pub(super) Option<relax_backend::rir::Func>);

impl Drop for GiveBack {
    fn drop(&mut self) {
        if let Some(f) = self.2.take() {
            give_back_lowered(unsafe { &*self.0 }, self.1, f);
        }
    }
}

/// Lowers slot `id` without installing anything (boundary.rs audit).
pub unsafe fn lower_for_audit(up: *mut Unit, id: u32) -> Result<(), String> {
    build_rir_inner(up, id).map(|_| ())
}

/// Slot `id`'s canonical, uninlined RIR as lowered: a twin's source (sandbox metering, constant
/// evaluation's step count). Never the tier-dependent optimized base-slot RIR.
pub(crate) unsafe fn source_rir(up: *mut Unit, id: u32) -> Result<relax_backend::rir::Func, String> {
    build_rir_inner(up, id)
}

/// The gate's check and probes (gate.rs, under RELAX_RELOAD_TRACE): slot `id` lowered from the
/// program's text now, as a build lowers it, and the digest of its body as lowered. Nothing is
/// installed, and a lowering made ahead for a build is left for that build.
pub(crate) unsafe fn gate_lower(up: *mut Unit, id: u32) -> Result<std::sync::Arc<relax_backend::rir::BodyDigest>, String> {
    if id as usize >= (&*up).fns.len() {
        return Err(format!("slot {id} is past the slot table"));
    }
    let prev = GATE_LOWER.with(|g| g.replace(true));
    let r = build_rir_inner(up, id);
    GATE_LOWER.with(|g| g.set(prev));
    let mut f = r?;
    // (as prepare_rir_from does before it takes the digest)
    if let FnKey::Inst(d, _) = (&*up).fns[id as usize].key() {
        if crate::sandbox::is_wrapper_crate(&*up, (&*up).prog.def(*d).krate) {
            crate::sandbox::redirect_wrapper(up, &mut f);
        }
    }
    Ok(crate::zone_alloc::kept_with(|| std::sync::Arc::new(f.lowering_digest())))
}

/// A static's initializer in progress. The static's address is recorded before it runs (statics
/// may name each other cyclically), so an initializer that unwinds -- a nested owner request
/// cancelled with OwnerBusy and posted again, a preemption -- would leave the address with no
/// value, and the retried request would read the zeroed storage as the static (a game's
/// kit read every slice of its `static RACE_DEF` as empty). Unwinding marks it like a deferred
/// static instead: the next static_addr runs the initializer again into the same storage.
pub(super) struct PendingInit(pub(super) (usize, u32));

impl PendingInit {
    pub(super) fn arm(u: &Unit, d: DefId) -> PendingInit {
        PendingInit((u.self_ptr.0 as usize, d.0))
    }
    pub(super) fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for PendingInit {
    fn drop(&mut self) {
        crate::zone_alloc::kept_with(|| DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).insert(self.0));
    }
}

/// Whether static `d`'s initializer is waiting for a module the post-boot loader has still to
/// load (its storage holds no value yet). A cached entry naming it is not linked: the slot is
/// built instead, and that build defers (DEFERRED_ABORT). Outside any build the deferral flag
/// is cleared here, the failed link being the whole of its effect.
pub(crate) fn static_deferred(u: &Unit, d: DefId) -> bool {
    let deferred = DEFERRED_STATICS.lock().unwrap_or_else(|e| e.into_inner()).contains(&(u.self_ptr.0 as usize, d.0));
    if deferred && BUILD_DEPTH.with(|b| b.get()) == 0 {
        DEFERRED_ABORT.with(|a| a.set(false));
    }
    deferred
}

pub const DEFERRED_RETRY: &str = "needs a module not loaded yet (the post-boot loader retries)";

/// rustc_const_eval interpret/eval_context.rs load_mir: a constant whose body has type errors is
/// not evaluated (AlreadyReported), also when another evaluation reads it. The check reports its
/// errors (relax_types::const_eval::tainted_body), so the evaluation that read it fails with
/// nothing of its own to report.
pub(crate) fn refuses_tainted(u: &Unit, d: DefId) -> bool {
    let tainted = relax_types::const_eval::tainted_body(&u.tcx, &u.prog, d);
    if tainted { TAINTED_REFUSAL.with(|t| t.set(true)); }
    tainted
}

/// The lowering error of a use of a constant refused by refuses_tainted. The build it ends fails
/// for type errors the check reports: that failure is not reported again (install_error).
pub(crate) const TAINTED_CONST_USE: &str = "its body has type errors";

/// Whether the use of constant `d` at `args` meets refuses_tainted (a trait's associated
/// constant: the impl's, as const_addr resolves it).
pub(crate) fn const_refused(u: &Unit, d: DefId, args: &[TyId]) -> bool {
    let d = if u.prog.def(d).kind == DefKind::AssocConst && u.prog.def(u.prog.def(d).parent).kind == DefKind::Trait {
        let args: Vec<TyId> = args.iter().map(|t| u.tcx.tys.erase_regions(*t)).collect();
        match Instance::expect_resolve(&u.tcx, &u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, &args).def {
            InstanceKind::Item(def) => def,
            _ => return false,
        }
    } else { d };
    relax_types::const_eval::tainted_body(&u.tcx, &u.prog, d)
}

/// One evaluation's view of TAINTED_REFUSAL: it starts clear, and the enclosing evaluation learns
/// of a refusal when it ends (also when it unwinds).
pub(super) struct RefusalFrame(pub(super) bool);

impl RefusalFrame {
    pub(super) fn enter() -> Self { RefusalFrame(TAINTED_REFUSAL.with(|t| t.replace(false))) }
    pub(super) fn refused(&self) -> bool { TAINTED_REFUSAL.with(|t| t.get()) }
}

impl Drop for RefusalFrame {
    fn drop(&mut self) { let prev = self.0; let _ = TAINTED_REFUSAL.try_with(|t| t.set(prev || t.get())); }
}

/// One build on this thread (build_rir_inner): it starts with no miss notes of its own;
/// BUILD_DEPTH, the enclosing work's miss notes (a nested build runs inside another build's
/// lowering or type check) and its DEFERRED_ABORT come back when the build ends, also when it
/// unwinds (an internal error, NeedsLoad).
pub(super) struct BuildFrame { pub(super) prev_abort: bool, pub(super) outer_missing: Option<(Vec<(u32, String)>, usize)> }

impl BuildFrame {
    pub(super) fn enter() -> Self {
        BUILD_DEPTH.with(|d| d.set(d.get() + 1));
        BuildFrame { prev_abort: DEFERRED_ABORT.with(|a| a.replace(false)), outer_missing: Some(crate::program::missing_save()) }
    }
}

impl Drop for BuildFrame {
    fn drop(&mut self) {
        if let Some(outer) = self.outer_missing.take() { crate::program::missing_restore(outer); }
        let _ = DEFERRED_ABORT.try_with(|a| a.set(self.prev_abort || a.get()));
        let _ = BUILD_DEPTH.try_with(|d| d.set(d.get() - 1));
    }
}

pub(super) unsafe fn build_rir_inner(up: *mut Unit, id: u32) -> Result<relax_backend::rir::Func, String> {
    let frame = BuildFrame::enter();
    let r = build_rir_inner_body(up, id);
    let mine = DEFERRED_ABORT.with(|a| a.get());
    let r = if mine { r.and(Err(DEFERRED_RETRY.to_string())) } else { r };
    let r = match r {
        Err(e) => {
            let missing = crate::program::take_missing();
            if missing.is_empty() || e.starts_with(DEFERRED_RETRY) { Err(e) } else {
                // keyed by the outermost build of this unit on this thread: its compile loads them
                let unit = up as usize;
                let key = BUILD_STACK.try_with(|s| s.borrow().iter().find(|b| b.0 == unit).map(|b| b.1)).ok().flatten().unwrap_or(id);
                let mut g = DEFERRED_MISSING.lock().unwrap_or_else(|e| e.into_inner());
                for m in missing { let m = (unit, key, m); if !g.contains(&m) { crate::zone_alloc::kept_with(|| g.push(m.clone())); } }
                Err(format!("{DEFERRED_RETRY}: {e}"))
            }
        }
        ok => ok,
    };
    drop(frame);
    r
}

/// Post-boot loader: loads the skipped modules failed builds needed (unit lock held, outer
/// compile: no front-end reader and no program reference on this thread's stack), collects
/// their items, and lets every failed, uninstalled build run again. False: nothing loaded.
pub unsafe fn load_deferred(up: *mut Unit, id: u32) -> bool {
    // only an outermost request loads (it takes the front's write lock)
    owner::busy_if_nested();
    // the misses of this slot's own failed build; when it has none, the failure it reports
    // came from a build of it nested in another slot's build on a speculative or ahead worker
    // (misses are keyed by that thread's outermost build): every pending miss of this unit is
    // loaded then -- each was demanded by a failed build, so loading it is never wasted. Another
    // unit's misses name its own modules.
    let unit = up as usize;
    let missing: Vec<(u32, String)> = {
        let mut g = DEFERRED_MISSING.lock().unwrap_or_else(|e| e.into_inner());
        let mine = |k: u32| g.iter().any(|&(u, x, _)| u == unit && x == k);
        let own = mine(id);
        let mut taken = Vec::new();
        g.retain(|(u, k, m)| {
            let take = *u == unit && (!own || *k == id);
            if take { taken.push(m.clone()); }
            !take
        });
        taken
    };
    let u = &mut *up;
    // only the skipped files whose outline can bind the missed name
    let mut mods: Vec<u32> = Vec::new();
    let trace = deferred_trace();
    for (m, name) in &missing {
        let skipped = u.prog.skipped_files.contains_key(m);
        let declares = skipped && u.prog.skipped_declares(*m, name);
        if trace {
            eprintln!("relax deferred: miss `{}` in {} ({})", name, u.prog.def_path(u.prog.mods[*m as usize].def),
                if !skipped { "not skipped" } else if declares { "load" } else { "outline does not bind it" });
        }
        if !mods.contains(m) && declares { mods.push(*m); }
    }
    if mods.is_empty() {
        return false;
    }
    // served for a thread that holds a front read (the background coherence check asking for an
    // impl header's array length): the load's front write would wait for that read, which waits
    // for this request, and neither ever went on (relax issue 33: every later lazy compile and
    // live edit waited behind them). The request ends as NeedsLoad instead; its requester loads
    // these once its read has ended (`load_wanted`) and asks again.
    if owner::serving_reader() {
        let mut wanted = LOAD_WANTED.lock().unwrap_or_else(|e| e.into_inner());
        for m in mods {
            if !wanted.contains(&(unit, m)) { crate::zone_alloc::kept_with(|| wanted.push((unit, m))); }
        }
        drop(wanted);
        std::panic::resume_unwind(Box::new(crate::preempt::NeedsLoad));
    }
    load_modules(up, &mods, "demand");
    true
}

/// Loads the skipped modules a front reader's request needed (the caller holds no front read),
/// and names them. Each was skipped when its request ended, and a load takes it off the skipped
/// list (also when it fails to load; DEFERRED_LOADS counts it): a reader that asks again cannot
/// end the same way for the same module.
pub(crate) unsafe fn load_wanted(up: *mut Unit) -> Vec<String> {
    debug_assert_eq!(front_reads_held(), 0, "load_wanted under a front read");
    owner::call(owner::Class::Program, || {
        let mods: Vec<u32> = {
            let mut wanted = LOAD_WANTED.lock().unwrap_or_else(|e| e.into_inner());
            let mods = wanted.iter().filter(|w| w.0 == up as usize).map(|w| w.1).collect();
            wanted.retain(|w| w.0 != up as usize);
            mods
        };
        let u = &*up;
        let names = mods.iter().map(|&m| u.prog.def_path(u.prog.mods[m as usize].def)).collect();
        load_modules(up, &mods, "wanted");
        names
    })
}

/// Loads skipped modules into the running program (unit lock held at depth 1).
pub(super) unsafe fn load_modules(up: *mut Unit, mods: &[u32], why: &str) {
    let u = &mut *up;
    let mut mods: Vec<u32> = mods.iter().copied().filter(|m| u.prog.skipped_files.contains_key(m)).collect();
    if mods.is_empty() { return; }
    let t = wall_ns();
    let _fw = front_write();
    let d0 = u.prog.defs.len();
    // Loading is append-only: with no new definitions, imports can only add bindings,
    // globs or anonymous traits, or resolve a pending import. An empty/cfg-disabled file
    // with none of those changes needs no re-collection or invalidation of waiting bodies.
    let mut bindings_changed = false;
    let mut paths = Vec::new();
    let mut loaded = 0;
    let first_file = u.prog.files.len() as u32;
    let defs = loop {
        let f0 = u.prog.files.len() as u32;
        for m in &mods {
            if let Some((path, ..)) = u.prog.skipped_files.get(m) { paths.push(path.clone()); }
            match u.prog.load_deferred_module_changes(*m) {
                Ok((_, changed)) => bindings_changed |= changed,
                Err(e) => {
                    bindings_changed = true; // collection may have published part of the file
                    eprintln!("relax: loading a deferred module failed: {}", e);
                }
            }
        }
        u.prog.link_deferred_modules(f0, d0);
        loaded += mods.len();
        u.prog.reclaim_caches();
        let defs: Vec<DefId> = (d0 as u32..u.prog.defs.len() as u32).map(DefId).collect();
        if defs.is_empty() && !bindings_changed { break defs; }
        crate::program::collect_misses_begin();
        // the transaction's files are seen by their crates and those crates' dependents only
        // (lead decision 52 R1, as a declaration edit's reload): every other crate's
        // declarations and query results stay
        let visible = u.prog.crates_seeing_files(first_file..u.prog.files.len() as u32);
        let errors = u.tcx.collect_loaded(&u.prog, &defs, &visible);
        // a loaded item's signature, field or impl header names a type in another skipped
        // file: load that too and collect the transaction's items again
        mods = u.prog.misses_to_load(&crate::program::collect_misses_take());
        if !mods.is_empty() {
            let impls: Vec<DefId> = defs.iter().copied().filter(|d| u.prog.def(*d).kind == DefKind::Impl).collect();
            u.tcx.uncollect_impls(&impls);
            continue;
        }
        // collect_added also drains diagnostics of background checks: report the loaded files'
        for e in errors {
            if paths.iter().any(|p| e.starts_with(p.as_str())) { eprintln!("relax: {}", e); }
        }
        break defs;
    };
    if !defs.is_empty() || bindings_changed { u.advance_pool_types(); }
    u.publish_owner_verdicts();
    let resigned = u.tcx.forget_error_signatures();
    // builds that failed for want of these names (here or on a speculative worker) run again
    for f in u.fns.iter_mut().filter(|f| !f.is_compiled()) {
        if let Some(m) = f.meta.as_deref_mut() { m.build_err = None; }
    }
    DEFERRED_LOADS.fetch_add(loaded as u64, Ordering::Relaxed);
    // the live watcher watches the new files from now on
    crate::reload::watch_kick();
    if deferred_trace() {
        eprintln!("relax deferred: {} loaded {} module(s) ({} defs, {} errored signatures reset) in {:.1} ms on {}{}: {}", why, loaded, defs.len(), resigned,
            (wall_ns() - t) as f64 / 1e6, if MAIN_TID.load(Ordering::Relaxed) == me() { "main" } else { "worker" },
            if FIRST_PRESENT.load(Ordering::Acquire) { " after present" } else { " before present" }, paths.join(", "));
    }
}

/// Whether the run loads the files the lazy selection skipped in the background: the completion
/// thread, or for a run no present comes to, the background type check (typeck_bg). Off
/// (RELAX_LAZY_COMPLETE=0), a skipped file comes only when the program or an edit loads it.
pub(crate) fn background_loads() -> bool {
    !std::env::var("RELAX_LAZY_COMPLETE").is_ok_and(|v| v == "0")
}

pub fn start_completion(up: *mut Unit) {
    if !background_loads() { return; }
    if unsafe { (*up).prog.skipped_files.is_empty() } { return; }
    let upn = up as usize;
    { let _k = crate::zone_alloc::kept();
    let _ = crate::run_threads::spawn("run-complete", move || { let _z = crate::zone_alloc::compiler_thread();
        let up = upn as *mut Unit;
        while !FIRST_PRESENT.load(Ordering::Acquire) {
            if crate::preempt::is_stopped() { return; }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        set_worker(true);
        {
            let _r = front_read("completion indexes");
            unsafe { (*up).prog.warm_skipped_indexes() };
        }
        loop {
            // the process is ending: the exit records the program with what is still skipped
            if owner::exit_tid() != 0 { break; }
            while RELOADING.load(Ordering::Acquire) > 0 { std::thread::sleep(std::time::Duration::from_millis(5)); }
            if crate::preempt::is_stopped() { return; }
            // Like O3 admission, a file transaction waits for foreground demand
            // to become quiet. Its parse/derive work cannot release the unit
            // midway; do not start one between a quit handler's lazy calls.
            if !tier1_workers_ready() {
                std::thread::sleep(TIER1_POLL);
                continue;
            }
            // the next skipped file, and its lowering off the unit lock
            let next = {
                let _r = front_read("completion next file");
                let u = unsafe { &*up };
                u.prog.skipped_files.keys().min().copied()
            };
            let Some(m) = next else { break };
            // a hot-reload transaction goes first: a load now would make it wait for the unit
            // lock and refuse its off-lock parse (the collection epoch moved). Checked under
            // the lock: a transaction marks itself before it first takes the lock.
            // Completion is speculative: let demanded code (including the quit
            // handler and destructors) run between files (one file per request). A load is
            // structural work (a front write), so it is a program-class request, not a publish.
            let reloading = owner::call(owner::Class::Program, || {
                let reloading = RELOADING.load(Ordering::Acquire) > 0;
                unsafe {
                    if !reloading && !crate::preempt::is_stopped() && tier1_workers_ready() && !owner::nested() && (*up).prog.skipped_files.contains_key(&m) { load_modules(up, &[m], "completion"); }
                }
                reloading
            });
            if reloading { continue; }
            std::thread::yield_now();
        }
    });
    }
}

/// The skipped files of `mods` a live edit names (reload.rs apply_update), loaded: how many of
/// them were still skipped and are loaded now.
pub unsafe fn load_skipped(up: *mut Unit, mods: &[u32]) -> usize {
    owner::call(owner::Class::Program, || {
        let skipped = || mods.iter().filter(|m| (*up).prog.skipped_files.contains_key(m)).count();
        let before = skipped();
        load_modules(up, mods, "edit");
        before.saturating_sub(skipped())
    })
}

/// The saves among a live edit's `sources` (files no loaded version has) that are files of
/// modules the file selection deferred: their crates read the saved texts from now on, so an
/// outline lookup and the first load (an edit's or a build's) see them. Returns those paths.
pub unsafe fn save_skipped_sources(up: *mut Unit, sources: &[(&str, &[u8])]) -> Vec<String> {
    owner::call(owner::Class::Program, || {
        if !sources.iter().any(|(p, _)| (*up).prog.skipped_module_of(p).is_some()) {
            return Vec::new();
        }
        let _fw = front_write();
        sources.iter().filter(|(p, s)| (*up).prog.save_skipped_source(p, std::sync::Arc::from(*s))).map(|(p, _)| p.to_string()).collect()
    })
}

/// `makepad check` checks every body: the skipped files are loaded first (unit lock).
pub unsafe fn load_all_skipped(up: *mut Unit) {
    owner::call(owner::Class::Program, || {
        // a loaded file's own skipped `mod` children are skipped files in turn
        loop {
            let mods: Vec<u32> = (*up).prog.skipped_files.keys().copied().collect();
            if mods.is_empty() { break; }
            load_modules(up, &mods, "check");
        }
    });
}

/// `makepad check`: the skipped files of the checked crates only (their bodies are what the check
/// reads); other crates' files stay skipped unless a check needs them (check.rs loads them all
/// and checks again then).
pub unsafe fn load_skipped_of(up: *mut Unit, crates: &[u32]) {
    owner::call(owner::Class::Program, || loop {
        let prog = &(*up).prog;
        let mods: Vec<u32> = prog.skipped_files.keys().copied().filter(|m| crates.contains(&prog.mods[*m as usize].krate)).collect();
        if mods.is_empty() { break; }
        load_modules(up, &mods, "check");
    });
}

pub struct Reloading;

impl Reloading {
    pub fn begin() -> Self { RELOADING.fetch_add(1, Ordering::Release); Reloading }
}

impl Drop for Reloading {
    fn drop(&mut self) { RELOADING.fetch_sub(1, Ordering::Release); }
}

pub(super) unsafe fn build_rir_inner_body(up: *mut Unit, id: u32) -> Result<relax_backend::rir::Func, String> {
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    let f = build_rir_lowered(up, id)?;
    let u = &*up;
    let name = u.fns[id as usize].name();
    if !name.starts_with("core::arch::") {
        return Ok(f);
    }
    // core::arch intrinsics: vector instructions in place of std's scalar bodies
    let mut consts = Vec::new();
    if let FnKey::Inst(_, args) = u.fns[id as usize].key() {
        for t in args {
            if let TyKind::Const(v) = u.tcx.tys.kind(*t) {
                // rustc_middle/src/ty/consts/valtree.rs:114-121 and int.rs:384:
                // typed scalar extraction is
                // independent of the const parameter's integer type (e.g. i32 IMM8).
                let value = v.try_to_value(&u.tcx.tys).ok_or("intrinsic const argument did not evaluate")?;
                let scalar = value.valtree.try_to_leaf().ok_or("intrinsic const argument is not scalar")?;
                let (size, signed) = match u.tcx.tys.kind(value.ty) {
                    TyKind::Int(p) => u.tcx.tys.int_info(*p),
                    TyKind::Bool => (1, false),
                    TyKind::Char => (4, false),
                    _ => return Err("intrinsic const argument has a non-scalar type".into()),
                };
                let bits = scalar.to_bits(size as u8);
                let shift = 128 - size * 8;
                let value = if signed { ((bits << shift) as i128) >> shift } else { bits as i128 };
                consts.push(value as i64);
            }
        }
    }
    Ok(crate::simd::lower_intrinsic(options, name, &consts, f))
}

/// The bridge body of `d` when it is a provided crate's bound fn; Ok(None) when `d` compiles
/// from source; Err when its shim is missing or its signature differs from what rustc built (rebuild makepad).
/// `<T as Hash>::hash::<H>`, `<T as Debug>::fmt`, `<T as Display>::fmt` of a provided crate's
/// opaque type T (rustc's layout; its fields are rustc's to read, also by its own impls of
/// these traits, derived or written): forwarded to std's `core::hash::__relax_opaque_hash::<T,
/// H>` / `core::fmt::__relax_opaque_debug::<T>` / `__relax_opaque_display::<T>`, whose
/// `__relax_opaque_hash_into::<T>` / `__relax_opaque_fmt_into::<T>` are bridged here to the
/// ops `#[relax_api(handle, hash, debug, display)]` generates for T (rustc runs the impl; bytes / text come back by callback).
pub(super) unsafe fn provided_fmt_hash(u: &mut Unit, d: DefId, args: &[TyId], id: u32) -> Result<Option<relax_backend::rir::Func>, String> {
    let opaque = |u: &Unit, t: TyId| match u.tcx.tys.kind(t) {
        TyKind::Adt(ad, aa, _) if aa.is_empty() && u.provided_types.contains_key(ad) => Some(*ad),
        _ => None,
    };
    // the bridged helpers
    let hash_into = u.core_path(&["hash", "__relax_opaque_hash_into"]);
    let fmt_into = u.core_path(&["fmt", "__relax_opaque_fmt_into"]);
    if Some(d) == hash_into || Some(d) == fmt_into {
        let Some(ad) = args.first().and_then(|t| opaque(u, *t)) else { return Ok(None) };
        let tr = if Some(d) == hash_into { "Hash>::hash_into" } else { "Fmt>::fmt_into" };
        let key = crate::provided::norm(&format!("<{} as {}", u.prog.def_path(ad), tr));
        let krate = u.prog.def(ad).krate;
        let pc = &u.provided.iter().find(|(k, _)| *k == krate).unwrap().1;
        let Some(shim) = pc.shims.get(key.as_str()).map(|s| s.f) else {
            return Err(format!("`{}` is not provided: mark the type #[relax_api(handle, ..)] with that trait", key));
        };
        let sig = u.tcx.fn_sig(&u.prog, d).cloned().ok_or("no signature")?;
        let ps: Vec<TyId> = sig.params(&u.tcx.tys).iter().map(|p| u.tcx.tys.subst_erasing_regions(*p, args)).collect();
        let ret = u.tcx.tys.unit;
        let shim = u.syms.intern(crate::syms::SymKind::Provided(format!("shim:{}", key)), shim as usize as u64);
        let last = u.syms.intern(crate::syms::SymKind::Provided(format!("last_panic:{}", pc.name)), pc.last_panic as usize as u64);
        return Ok(Some(crate::lower::bridge_func_sig(u, krate, &ps, ret, format!("{} (provided)", key), shim, last)));
    }
    // the trait impls' methods of an opaque type
    let Some((ad, st, op)) = opaque_impl_op(u, d) else { return Ok(None) };
    if let OpaqueOp::Eq | OpaqueOp::Clone = op {
        let krate = u.prog.def(ad).krate;
        let key = crate::provided::opaque_method_key(&u.prog, ad, u.prog.name(d));
        let pc = &u.provided.iter().find(|(k, _)| *k == krate).unwrap().1;
        let Some(shim) = pc.shims.get(key.as_str()).map(|s| s.f) else {
            return Err(format!("`{}` is not provided: mark the type #[relax_api(handle, ..)] with that trait", key));
        };
        let r = u.tcx.tys.intern(TyKind::Ref(false, st, crate::types::RegionId::ERASED));
        let (ps, ret) = if op == OpaqueOp::Eq { (vec![r, r], u.tcx.tys.bool_) } else { (vec![r], st) };
        let shim = u.syms.intern(crate::syms::SymKind::Provided(format!("shim:{}", key)), shim as usize as u64);
        let last = u.syms.intern(crate::syms::SymKind::Provided(format!("last_panic:{}", pc.name)), pc.last_panic as usize as u64);
        return Ok(Some(crate::lower::bridge_func_sig(u, krate, &ps, ret, format!("{} (provided)", key), shim, last)));
    }
    let (helper, hargs) = match op {
        OpaqueOp::Hash => {
            let Some(h) = args.last() else { return Ok(None) };
            (u.core_path(&["hash", "__relax_opaque_hash"]), vec![st, *h])
        }
        OpaqueOp::Debug => (u.core_path(&["fmt", "__relax_opaque_debug"]), vec![st]),
        _ => (u.core_path(&["fmt", "__relax_opaque_display"]), vec![st]),
    };
    let Some(helper) = helper else { return Err("std lacks the provided-type helpers (core::hash / core::fmt __relax_opaque_*)".to_string()) };
    let sig = u.tcx.fn_sig(&u.prog, d).cloned().ok_or("no signature")?;
    let ps: Vec<TyId> = sig.params(&u.tcx.tys).iter().map(|p| u.tcx.tys.subst_erasing_regions(*p, args)).collect();
    let ret = u.tcx.tys.subst_erasing_regions(sig.ret, args);
    let callee = u.fn_id(FnKey::Inst(helper, hargs));
    let name = u.fns[id as usize].name().to_string();
    Ok(Some(crate::lower::forward_func(u, &ps, ret, name, callee)))
}

/// What the owner's build makes of a method of a trait impl for a provided crate's opaque type T
/// in place of its source body (provided_fmt_hash).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum OpaqueOp {
    Eq,
    Clone,
    Hash,
    Debug,
    Display,
}

/// `d` as the owner's build makes it when `d` is a method of a trait impl for a provided crate's
/// opaque type T: (T, the impl's self type, the op). T's `eq` / `clone` are bridged to the op its
/// attribute lists; T not laid out as rustc does, `hash` and Debug / Display `fmt` are forwarded to
/// std's opaque helpers. None: the build lowers `d`'s source body. That is every other method,
/// T's inherent ones included (an unmarked one reads T's fields as any type's do), and an `eq` /
/// `clone` the attribute does not list when T is laid out as rustc does
/// (Unit::provided_rustc_layout). provided_fmt_hash builds by it, and provided_source_body tells
/// the lowering ahead by it, so the two never disagree.
pub(super) fn opaque_impl_op(u: &Unit, d: DefId) -> Option<(DefId, TyId, OpaqueOp)> {
    let def = u.prog.def(d);
    if def.kind != DefKind::AssocFn || u.prog.def(def.parent).kind != DefKind::Impl {
        return None;
    }
    let tr = u.tcx.impl_trait(&u.prog, def.parent)?;
    let st = u.tcx.impl_self(&u.prog, def.parent)?;
    let ad = match u.tcx.tys.kind(st) {
        TyKind::Adt(ad, aa, _) if aa.is_empty() && u.provided_types.contains_key(ad) => *ad,
        _ => return None,
    };
    // a handle laid out as rustc does: its impls read its fields like any type's; Clone and
    // PartialEq stay rustc's when the attribute lists them
    let laid = u.provided_rustc_layout(ad);
    let mname = u.prog.name(d);
    let op = if Some(tr) == u.tcx.lang_items.get(LangItem::PartialEq) && mname == "eq" && u.tcx.impl_trait_args(&u.prog, def.parent) == [st] {
        OpaqueOp::Eq
    } else if Some(tr) == u.tcx.lang_items.get(LangItem::Clone) && mname == "clone" {
        OpaqueOp::Clone
    } else if laid {
        return None;
    } else if Some(tr) == u.core_path(&["hash", "Hash"]) && mname == "hash" {
        OpaqueOp::Hash
    } else if Some(tr) == u.core_path(&["fmt", "Debug"]) && mname == "fmt" {
        OpaqueOp::Debug
    } else if Some(tr) == u.core_path(&["fmt", "Display"]) && mname == "fmt" {
        OpaqueOp::Display
    } else {
        return None;
    };
    if laid {
        let krate = u.prog.def(ad).krate;
        let key = crate::provided::opaque_method_key(&u.prog, ad, mname);
        if !u.provided.iter().find(|(k, _)| *k == krate).is_some_and(|(_, pc)| pc.shims.contains_key(key.as_str())) {
            return None;
        }
    }
    Some((ad, st, op))
}

pub(super) fn provided_bridge(u: &Unit, d: DefId) -> Result<Option<relax_backend::rir::Func>, String> {
    let krate = u.prog.def(d).krate;
    let Some((_, pc)) = u.provided.iter().find(|(k, _)| *k == krate) else {
        return Ok(None);
    };
    if let Some(why) = crate::provided::unbound_reason(&u.prog, &u.tcx, krate, d, &|a| u.provided_types.contains_key(&a)) {
        let key = crate::provided::key(&u.prog, &u.tcx, d);
        if pc.shims.contains_key(key.as_str()) {
            warn_unbound_op(u, d, &key, &pc.name, &format!("this side reads it as unbound ({why})"));
        }
        return Ok(None);
    }
    let key = crate::provided::key(&u.prog, &u.tcx, d);
    match pc.shims.get(key.as_str()) {
        Some(sh) => {
            let ours = crate::provided::sig(&u.prog, &u.tcx, d);
            if crate::provided::norm(sh.sig) != ours {
                return Err(format!("`{}`: rustc built it as `{}`, this source reads `{}`: {}", key, sh.sig, ours, crate::srchash::rebuild_hint(crate::tool_name())));
            }
            // every parameter and the result laid out as rustc does
            if let Some(sg) = u.tcx.fn_sig(&u.prog, d) {
                let cx = crate::layout::LayoutCx::new(&u.prog);
                let tys: Vec<TyId> = sg.params(&u.tcx.tys).iter().copied().chain(std::iter::once(sg.ret)).collect();
                if tys.len() != sh.slots.len() {
                    return Err(format!("`{}`: rustc records {} slots, Relax reads {}: {}", key, sh.slots.len(), tys.len(), crate::srchash::rebuild_hint(crate::tool_name())));
                }
                for (t, slot) in tys.iter().zip(sh.slots) {
                    let empty = matches!(u.tcx.tys.kind(*t), TyKind::Never) || matches!(u.tcx.tys.kind(*t), TyKind::Tuple(v) if v.is_empty());
                    if empty {
                        continue;
                    }
                    let l = u.lay.of(&cx, &u.tcx, *t);
                    if l.size as u64 != slot[0] || l.align as u64 != slot[1] {
                        let ts = crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t);
                        return Err(format!("`{}` passes `{}`, which rustc lays out in {} bytes (align {}) and Relax in {} (align {})", key, ts, slot[0], slot[1], l.size, l.align));
                    }
                    if slot[2] != 0 {
                        if let TyKind::Ref(_, x, _) = u.tcx.tys.kind(*t).clone() {
                            let l = u.lay.of(&cx, &u.tcx, x);
                            if l.size as u64 != slot[2] || l.align as u64 != slot[3] {
                                let ts = crate::typeck::ty_to_string(false, &u.prog, &u.tcx, x);
                                return Err(format!("`{}` passes a reference to `{}`, which rustc lays out in {} bytes (align {}) and Relax in {} (align {})", key, ts, slot[2], slot[3], l.size, l.align));
                            }
                        }
                    }
                }
            }
            let name = format!("{} (provided)", key);
            let shim = u.syms.intern(crate::syms::SymKind::Provided(format!("shim:{}", key)), sh.f as usize as u64);
            let last = u.syms.intern(crate::syms::SymKind::Provided(format!("last_panic:{}", pc.name)), pc.last_panic as usize as u64);
            Ok(crate::lower::bridge_func(u, d, name, shim, last))
        }
        // not marked #[relax_api]: compiled from source
        None => {
            // (a handle's listed Clone/PartialEq/Hash/Debug is rustc's through its own path,
            // provided_fmt_hash: no op of this one)
            if let Some(op) = pc.op_tails.get(&crate::provided::key_tail(&key)).filter(|_| opaque_impl_op(u, d).is_none()) {
                warn_unbound_op(u, d, &key, &pc.name, &format!("no shim under its key `{key}`; the loader's op of that name is `{op}`"));
            }
            Ok(None)
        }
    }
}

/// An op of a provided crate (the loader has a shim for it) whose build lowers its source body:
/// what that body reaches of the loader's side (a loader-only fn, a static rustc's std runs) is
/// then a compile error in JIT code, far from the op. 3% of a Town's cold starts had such errors
/// in the HAL (`<Hal>::new`, World::new's closure, `a11y::consumer_bits`, all in the body of
/// `dispatch_ui`), none in some 190 starts of a rig (11-25..28): always on, one warning line per
/// op, in the form a live session's round shows, so the next one names the op and the reason.
pub(super) fn warn_unbound_op(u: &Unit, d: DefId, key: &str, krate: &str, why: &str) {
    {
        let mut said = UNBOUND_OPS.lock().unwrap_or_else(|e| e.into_inner());
        if said.iter().any(|k| **k == *key) {
            return;
        }
        crate::zone_alloc::kept_with(|| said.push(Box::from(key)));
    }
    let def = u.prog.def(d);
    let at = u.pos_str(def.file, u.prog.files[def.file as usize].ast.item(def.item).lo);
    eprintln!("{at}: warning: op `{key}` of provided crate `{krate}` is compiled from source, not bound to the loader's shim: {why}");
}

/// Lowers slot `id`. An unverified-mode twin is its base slot's body lowered again as unverified code.
pub(super) unsafe fn build_rir_lowered(up: *mut Unit, id: u32) -> Result<relax_backend::rir::Func, String> {
    let f = if let FnKey::Plain(base) = *(&*up).fns[id as usize].key() {
        // lowered off the owner for a background build's take (prefront_twin)
        if !GATE_LOWER.with(|g| g.get()) {
            if let Some(f) = take_lowered_ahead(&mut *up, id) {
                return Ok(f);
            }
        }
        let prev = PLAIN_LOWER.with(|c| c.replace(Some((base, id))));
        let r = build_rir_lowered_as(up, base);
        PLAIN_LOWER.with(|c| c.set(prev));
        r
    } else {
        build_rir_lowered_as(up, id)
    }?;
    crate::lower::rt_check_notes(&*up, id, &f);
    Ok(f)
}

/// The body of `build_rir_lowered_as` (jit.rs).
pub(super) unsafe fn build_rir_lowered_as_body(up: *mut Unit, id: u32, slow_typeck: &'static std::sync::OnceLock<u64>, slow_lower: &'static std::sync::OnceLock<u64>) -> Result<relax_backend::rir::Func, String> {
    test_hot_build_error(up, id)?;
    let twin = PLAIN_LOWER.with(|c| c.get()).filter(|p| p.0 == id).map(|p| p.1);
    let plain = twin.is_some();
    // (the preparation's own lowering only, not lowerings nested in it)
    let prep_lower = PREP_LOWER.with(|p| p.replace(false));
    let _why = why_function(&*up, id, "lower-fn");
    let _cost_lower = relax_codegen::fncost::phase(3);
    let _mem = crate::memstat::tag(crate::memstat::Tag::Lower);
    if let Some(f) = (&*up).coro_rir.get(&id) {
        return Ok(f.clone());
    }
    let partial0 = partial_layouts();
    let _warm = relax_codegen::warm::Scope::slot(id, "lowering");
    let key = (&*up).fns[id as usize].key().clone();
    let fname = {
        let u = &*up;
        let mut n = u.fns[id as usize].name().to_string();
        if let FnKey::Inst(_, args) = &key {
            if !args.is_empty() && trace_on() {
                let a: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, &u.prog, &u.tcx, *t)).collect();
                n = format!("{}<{}>", n, a.join(", "));
            }
        }
        n
    };
    trace("typeck", &fname);
    // the slot of a startup image key that did not decode: nothing links to it (a whole-unit
    // walk may still come here), so this error's stub is never called
    if matches!(key, FnKey::Glue(GLUE_UNNAMED, _)) {
        return Err(format!("slot {} of the startup image has no identity (its key did not decode)", id));
    }
    if let FnKey::Shim(ref shim) = key {
        let t0 = cpu_ns();
        let result = crate::lower::shim_func(&*up, shim, id);
        (&mut *up).stats.lower_ns += cpu_ns() - t0;
        return result;
    }
    if let FnKey::Glue(kind, t) = key {
        if kind != GLUE_CLONE {
            let u = &mut *up;
            let t0 = cpu_ns();
            let f = crate::lower::glue_func(u, kind, t);
            u.stats.lower_ns += cpu_ns() - t0;
            return Ok(f);
        }
    }
    // a provided crate's bound fn (provided.rs): a bridge to its rustc-built code
    if let FnKey::Inst(d, args) = &key {
        if args.is_empty() {
            if let Some(f) = provided_bridge(&*up, *d)? {
                return Ok(f);
            }
        }
    }
    // Hash / Debug / Display of a provided crate's opaque type: rustc's impl (std helpers +
    // the loader's shims, provided_fmt_hash)
    if let FnKey::Inst(d, args) = &key {
        let u = &mut *up;
        if !u.provided_types.is_empty() {
            if let Some(f) = provided_fmt_hash(u, *d, args, id)? {
                return Ok(f);
            }
        }
    }
    // Builtin Clone shims. ADT derives have ordinary impl bodies.
    if let FnKey::Glue(GLUE_CLONE, ty) = &key {
        let u = &mut *up;
        let d = u.tcx.lang_items.get(LangItem::CloneFn).expect("clone lang item");
        let args = vec![*ty];
        {
            let t0 = cpu_ns();
            let body = Body::empty(d, args.clone(), u.prog.def(d).file, u.tcx.tys.unit);
            let name = u.fns[id as usize].name().to_string();
            let (func, errors) = {
                let mut lcx = Lcx::new(u, &body, name, id);
                lcx.lower_clone_shim(args[0]);
                lcx.finish();
                (lcx.f, lcx.errors)
            };
            (&mut *up).stats.lower_ns += cpu_ns() - t0;
            if !errors.is_empty() { return Err(errors[0].clone()); }
            if let Err(e) = func.verify() { return Err(format!("RIR verify: {}\n{}", e, func.dump())); }
            return Ok(func);
        }
    }
    // Bridge, virtual and derived bodies above always keep their usual selection. Ahead
    // helpers only supply the source-body lowering below.
    // (not for a constant-evaluation twin: the ahead lowering has no step counts)
    if let Some(f) = if plain || crate::ctfe_twin::lowering(id) { None } else { take_lowered_ahead(&mut *up, id) } {
        return Ok(f);
    }
    // the type check and lowering on the owner: never inside a publish (rule I-PUB; a background
    // build's take bails here and its thread fronts the slot itself, take_prefronted). An instance
    // built before and lowered again (SPEC-V's verified re-lowering, a settled body) is checked and
    // lowered ahead again too; an unverified-mode twin is lowered ahead as one (prefront_twin).
    // Both lazy calls and O3 takes can reach a previously consumed front after a
    // separate reclaimer dropped its RIR. Reopen the owner fallback on that edge.
    let again = if let FnKey::Inst(d, args) = &key {
        let u = &*up;
        let instance = (*d, args.clone());
        let built = u.front.is_built(&instance);
        // A caller may have consumed this slot's front just to test it for
        // inlining. LeafReadScope attributed its reads to this same slot.
        if built && !plain && cold_start_front(&u.front) && !u.session.options.live
            && u.fns[id as usize].meta().rir.is_none() && !crate::ctfe_twin::lowering(id)
            && !GATE_LOWER.with(|g| g.get()) && !crate::coverage::on() && !crate::boundary::on()
            && u.reload_rir.is_none() && !u.prog.has_edit_versions()
            && !crate::sandbox::is_wrapper_crate(u, u.prog.def(*d).krate) && !crate::sandbox::is_sandboxed_slot(u, id) {
            let epoch = u.tcx.collect_epoch.load(Ordering::SeqCst);
            if let Some((raw, d3)) = leaf_snapshot(u, id, patch_epoch(), epoch, u.key_file(&key), u.disjoint_checks(id).is_some()) {
                if !raw.baseline && !raw.plain_calls && raw.patch_flag.is_none() && raw.pending.is_empty() {
                    u.fns[id as usize].set_d3_lowered(d3, Ordering::Relaxed);
                    SPEC_OUTCOMES[33].fetch_add(1, Ordering::Relaxed);
                    return Ok((*raw).clone());
                }
            }
        }
        if built && !plain {
            if !u.aux && u.fns[id as usize].meta().rir.is_none() && owner::serving_request() {
                clear_left_out_owner_built(id);
            }
            if owner::bailing() { u.front.unbuild(&instance); }
        }
        built
    } else { false };
    if owner::bailing() {
        // a preparation's own lowering: noted, not unwound (the preparation that needed it bails
        // once with all of them)
        if prep_lower {
            owner::BAILS[0].fetch_add(1, Ordering::Relaxed);
            owner::note_needs(vec![twin.unwrap_or(id)]);
            return Err(NEEDS_FRONT.to_string());
        }
    }
    owner::forbid_in_publish("front", twin.unwrap_or(id));
    let t0 = cpu_ns();
    let n0 = nested_build_ns();
    // OWNER_LOWERS' row: checked ahead, checked by constant evaluation, checked here, a closure
    let mut owner_lower_kind = 3usize;
    let body = match &key {
        FnKey::Inst(d, args) => {
            // consts that lengths wait for are evaluated first (CTFE by running them), and a body
            // that requested more is checked again once they are
            // checked ahead (off the unit lock) when it could be; else here
            let body = match take_ahead(&*up, *d, args) {
                Ok(b) => { ahead_check_diag(&*up, id, "hit", 0); owner_lower_kind = 0; b }
                Err(reason) => {
                    let u = &mut *up;
                    if let Some(b) = ctfe_checked_body(u, *d, args) {
                        ahead_check_diag(u, id, "ctfe", 0);
                        owner_lower_kind = 1;
                        b
                    } else {
                        owner_lower_kind = 2;
                        let _o = crate::clock::origin(if again { "build-again" } else { "build" });
                        let start = cpu_ns();
                        let b = crate::typeck::codegen_body(&u.prog, &u.tcx, *d, args);
                        ahead_check_diag(u, id, reason, cpu_ns() - start);
                        b
                    }
                }
            };
            body
        }
        FnKey::Closure(cfile, _, parent) => {
            // a parent installed from the disk cache was never type-checked here: check it now
            // (a closure made by an older version of a hot-reloaded file is lowered from that
            // version's body: its expression ids mean that version's text)
            if !(&*up).has_body(*parent, *cfile) {
                ensure_parent_body(up, *parent, *cfile, 0)?;
            }
            let u = &mut *up;
            // the closure's expression is in this parse of its file: in a body the load skipped,
            // the file's skipped bodies are parsed now (the parent's own body may have been in
            // the load's tree, its closure's code named from elsewhere); an id this parse does
            // not have is refused, never read past the tree
            if let FnKey::Closure(_, ce, _) = &key {
                if !closure_in_parse(u, *cfile, *ce) {
                    u.prog.part_idents(*cfile);
                }
                if !closure_in_parse(u, *cfile, *ce) {
                    return Err(format!("{}: names expression {} of {}, which this parse of the file does not have (code made from another numbering of the file)",
                        u.fns[id as usize].name(), ce & !crate::tcx::ASYNC_FN_BODY, u.prog.file_paths.get(*cfile as usize).map_or("?", |p| p.as_str())));
                }
            }
            // a cache entry linked this run named this expression as a closure with another
            // identity (made from another parse of the file): refuse it rather than build
            // whatever the id names here
            if let FnKey::Closure(_, ce, _) = &key {
                if !crate::cache::closure_identity_ok(u, *cfile, *ce) {
                    return Err(format!("{}: a cached caller names expression {} of {} as another closure (stale code cache entry; `{tool} clean` repairs it)",
                        u.fns[id as usize].name(), ce & !crate::tcx::ASYNC_FN_BODY, u.prog.file_paths.get(*cfile as usize).map_or("?", |p| p.as_str()), tool = crate::tool_name()));
                }
            }
            match u.body_of(*parent, *cfile) {
                Some(b) => b.clone(),
                None => return Err(format!("internal compiler error: closure parent body missing: {}", missing_owner_facts(up, *parent, *cfile))),
            }
        }
        FnKey::Shim(_) | FnKey::Glue(..) => return Err("glue".to_string()),
        FnKey::Sandbox(_) => return Err("sandbox twins are built from their base slot's RIR".to_string()),
        FnKey::Ctfe(_) => return Err("constant-evaluation twins are built from their base slot's lowering".to_string()),
        FnKey::Plain(_) => return Err("unverified-mode twins are lowered as their base slot".to_string()),
    };
    if !body.errors.is_empty() {
        return Err(body.errors[0].clone());
    }
    let t1 = cpu_ns();
    let n1 = nested_build_ns();
    {
        let lim = *slow_typeck.get_or_init(|| std::env::var("RELAX_SLOW_TYPECK_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
        if lim > 0 && (t1 - t0 - (n1 - n0)) / 1000 >= lim {
            eprintln!("slow typeck {} us: {}", (t1 - t0 - (n1 - n0)) / 1000, (&*up).fns[id as usize].name());
        }
    }
    // This is a codegen-owned body, after type checking. Borrowck/typeck results
    // retain their regions; lowering, constants and the closure codegen cache do not.
    // evaluate constants used by the body before lowering (may run JIT code)
    let mut const_uses = Vec::new();
    for (k, r) in &body.res {
        if let Res::Def(d) = r {
            let kind = (&*up).prog.def(*d).kind;
            if matches!(kind, DefKind::Const | DefKind::AssocConst | DefKind::Static) {
                let args = body.res_args.get(k).map_or_else(Vec::new, |&l| (&*up).tcx.tys.list(l).to_vec());
                const_uses.push((*d, args, kind));
            }
        }
    }
    for (k, r) in &body.pat_res {
        if let Res::Def(d) = r {
            let kind = (&*up).prog.def(*d).kind;
            if matches!(kind, DefKind::Const | DefKind::AssocConst) {
                let args = body.res_args.get(&(k | crate::typeck::PAT_KEY)).map_or_else(Vec::new, |&l| (&*up).tcx.tys.list(l).to_vec());
                const_uses.push((*d, args, kind));
            }
        }
    }
    for r in body.fmt_named.values() {
        if let Res::Def(d) = r {
            let kind = (&*up).prog.def(*d).kind;
            if matches!(kind, DefKind::Const | DefKind::AssocConst) {
                const_uses.push((*d, Vec::new(), kind));
            }
        }
    }
    // (a check evaluates a constant where the lowering reaches its use: one named only in a branch
    // that is never taken is not collected, as in rustc's monomorphization)
    if (&*up).prog.session.options.const_fuel { const_uses.clear(); }
    for (d, args, kind) in const_uses {
        // a const used inside its own initializer is an error rustc already reports
        if let FnKey::Inst(me, _) = &key {
            if *me == d {
                continue;
            }
        }
        if kind == DefKind::Static {
            if !(&*up).static_is_shared(d) {
                (&mut *up).static_addr(d);
            }
        } else {
            (&mut *up).const_addr(d, args);
        }
    }
    let u = &mut *up;
    let goals0 = crate::solver_work::get(crate::solver_work::SEARCH_GOALS);
    let (func, closures, d3) = lower_checked_body(u, id, &key, &body)?;
    u.fns[twin.unwrap_or(id) as usize].set_d3_lowered(d3, Ordering::Relaxed);
    let u = &mut *up;
    u.stats.typeck_ns += (t1 - t0).saturating_sub(n1 - n0);
    let lower_ns = (cpu_ns() - t1).saturating_sub(nested_build_ns() - n1);
    u.stats.lower_ns += lower_ns;
    if owner::is_owner() && !FIRST_PRESENT.load(Ordering::Relaxed) {
        // (a body checked ahead: the request's own slot, row 4, or a slot its preparation needs)
        let own = owner_lower_kind == 0 && BUILD_STACK.try_with(|s| s.borrow().first().copied()).ok().flatten() == Some((up as usize, id));
        if ahead_trace() {
            eprintln!("owner-lower row{} #{} {} us {}", if own { 4 } else { owner_lower_kind }, id, (cpu_ns() - t0).saturating_sub(nested_build_ns() - n0) / 1000, u.fns[id as usize].name());
        }
        if owner_lower_kind == 2 && cold_start_front(&u.front) {
            let root = BUILD_STACK.try_with(|s| s.borrow().first().copied()).ok().flatten() == Some((up as usize, id));
            SPEC_OUTCOMES[12 + usize::from(root) * 2 + usize::from(again)].fetch_add(1, Ordering::Relaxed);
        }
        let row = &OWNER_LOWERS[if own { 4 } else { owner_lower_kind }];
        row[0].fetch_add(1, Ordering::Relaxed);
        row[1].fetch_add((cpu_ns() - t0).saturating_sub(nested_build_ns() - n0), Ordering::Relaxed);
    }
    {
        let lim = *slow_lower.get_or_init(|| std::env::var("RELAX_SLOW_TYPECK_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
        if lim > 0 && lower_ns / 1000 >= lim {
            eprintln!("slow lower {} us ({} solver goals, nested included): {}", lower_ns / 1000, crate::solver_work::get(crate::solver_work::SEARCH_GOALS) - goals0, u.fns[id as usize].name());
        }
    }
    // closures are lowered from their parent's body (looked up by the parent slot)
    if closures {
        u.put_body(id, body);
    }
    // a coroutine's poll function: its state layout was recorded from this RIR (every later
    // build of the slot takes it again), unless the lowering met a layout so far (coro_frame
    // lowers it again)
    if let FnKey::Closure(file, ce, _) = &key {
        if u.tcx.coroutines.contains(&(*file, *ce)) && partial_layouts() == partial0 {
            u.coro_rir.insert(id, func.clone());
        }
    }
    Ok(func)
}

/// Closure slot `ce` (an expression id, or an async body's block with ASYNC_FN_BODY) is in the
/// parse of `file` this program has, its lazily parsed part included.
pub(super) fn closure_in_parse(u: &Unit, file: u32, ce: u32) -> bool {
    let Some(pf) = u.prog.files.get(file as usize) else { return false };
    if ce & crate::tcx::ASYNC_FN_BODY != 0 {
        pf.ast.has_block(crate::ast::BlockId(ce & !crate::tcx::ASYNC_FN_BODY))
    } else {
        pf.ast.has_expr(crate::ast::ExprId(ce))
    }
}

/// The same unoptimised RIR on the locked path and the ahead helpers. Publishing a helper's
/// result does not optimise it: prepare_rir still applies the caller's normal inline policy.
pub(super) fn lower_checked_body(u: &Unit, id: u32, key: &FnKey, body: &Body) -> Result<(relax_backend::rir::Func, bool, bool), String> {
    let name = u.fns[id as usize].name().to_string();
    trace("lower", &name);
    let mut lcx = Lcx::new(u, body, name.clone(), id);
    match key {
        FnKey::Inst(d, _) => lcx.lower_fn_body(*d),
        FnKey::Closure(_, ce, _) => lcx.lower_closure_body(*ce),
        FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => {}
    }
    lcx.finish();
    // A branch on a known constant was folded (check only) on the strength of registers written
    // once so far; registers are not SSA, so a later write (a loop assigning the variable) voids
    // the proof: the body is lowered again as written.
    if lcx.fold && lcx.fold_regs.borrow().iter().any(|v| crate::lower::rir_writes(&lcx.f, &[], *v) != 1) {
        lcx = Lcx::new(u, body, name, id);
        lcx.fold = false;
        match key {
            FnKey::Inst(d, _) => lcx.lower_fn_body(*d),
            FnKey::Closure(_, ce, _) => lcx.lower_closure_body(*ce),
            FnKey::Shim(_) | FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => {}
        }
        lcx.finish();
    }
    // Either pass can reach a missing value, including the fallback's
    // previously folded branch. Never publish its placeholder.
    if lowering_ahead_active() && LOWER_AHEAD_IDS.with(|a| a.borrow().wanted) {
        lower_ahead_needs_unit();
    }
    // a body that cannot unwind (C-family ABIs without `-unwind`): a panic aborts
    // at its edge (rustc AbortUnwindingCalls)
    if let FnKey::Inst(d, _) = key {
        let nounwind_abi = u.tcx.fn_sig(&u.prog, *d).is_some_and(|s| matches!(s.header.abi,
            relax_types::types::Abi::C | relax_types::types::Abi::System | relax_types::types::Abi::SysV64 | relax_types::types::Abi::Win64));
        if nounwind_abi && lcx.f.cabi.is_some() && u.prog.session.options.unwind && lcx.errors.is_empty() {
            let t = u.syms.intern(crate::syms::SymKind::Rt("cannot_unwind"), crate::lower::cannot_unwind_addr());
            crate::lower::abort_unwinding_calls(&mut lcx.f, t);
        }
    }
    if let Some(e) = lcx.errors.first() {
        return Err(e.clone());
    }
    if let Err(e) = lcx.f.verify() {
        return Err(format!("RIR verify: {}\n{}", e, lcx.f.dump()));
    }
    let d3 = lcx.lowers_disjoint_checks();
    Ok((lcx.f, !lcx.new_closures.is_empty(), d3))
}

/// Finds `#[test]` functions of a crate.
/// Targets whose rustc build combines a sin and a cos of one value into one libm call
/// (`note_sincos`): Darwin arm64 and x86-64 glibc.
pub(super) const SINCOS_TARGET: bool = cfg!(any(all(target_vendor = "apple", target_arch = "aarch64"), all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")));

/// The combined sin/cos routine `name` (note_sincos's names: Darwin's libm `__sincos_stret` /
/// `__sincosf_stret`, else the pair wrappers here), for its runtime symbol (cache links too).
pub(crate) fn sincos_addr(name: &str) -> Option<u64> {
    let p = match name {
        "__sincos_stret" | "__sincosf_stret" if cfg!(target_vendor = "apple") => unsafe { os::proc::find(format!("{}\0", name).as_ptr()) },
        "relax_sincos_pair" if !cfg!(target_vendor = "apple") => sincos_pair as *mut u8,
        "relax_sincosf_pair" if !cfg!(target_vendor = "apple") => sincosf_pair as *mut u8,
        _ => return None,
    };
    (!p.is_null()).then_some(p as u64)
}

/// glibc's `sincos` with both results returned in registers: a struct of two doubles comes back
/// in xmm0 and xmm1 (SysV), where the optimiser's combined call reads them.
#[repr(C)]
pub(super) struct SinCos(pub(super) f64, pub(super) f64);

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
extern "C" {
    pub(super) fn sincos(x: f64, s: *mut f64, c: *mut f64);
    pub(super) fn sincosf(x: f32, s: *mut f32, c: *mut f32);
}

#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
pub(super) extern "C" fn sincos_pair(x: f64) -> SinCos {
    let (mut s, mut c) = (0.0, 0.0);
    unsafe { sincos(x, &mut s, &mut c) };
    SinCos(s, c)
}

/// `sincosf`: each f32 result in the low 32 bits of its register (the bits an f32 value reads)
#[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
pub(super) extern "C" fn sincosf_pair(x: f32) -> SinCos {
    let (mut s, mut c) = (0.0f32, 0.0f32);
    unsafe { sincosf(x, &mut s, &mut c) };
    SinCos(f64::from_bits(s.to_bits() as u64), f64::from_bits(c.to_bits() as u64))
}

#[cfg(not(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")))]
pub(super) extern "C" fn sincos_pair(_: f64) -> SinCos {
    unreachable!()
}

#[cfg(not(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")))]
pub(super) extern "C" fn sincosf_pair(_: f32) -> SinCos {
    unreachable!()
}

pub fn find_tests(prog: &Program, krate: u32) -> Vec<DefId> {
    let mut out = Vec::new();
    for (i, d) in prog.defs.iter().enumerate() {
        if d.krate != krate || d.kind != DefKind::Fn {
            continue;
        }
        let it = prog.files[d.file as usize].ast.item(d.item);
        let mut is_test = false;
        let mut ignored = false;
        for a in prog.files[d.file as usize].ast.list(it.attrs) {
            if a.toks.hi > a.toks.lo {
                let n = prog.files[d.file as usize].tok_text(a.toks.lo);
                if n == "test" && a.toks.hi == a.toks.lo + 1 {
                    is_test = true;
                }
                if n == "ignore" {
                    ignored = true;
                }
            }
        }
        if is_test && !ignored {
            out.push(DefId(i as u32));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn o3_only_demand_splits_candidates_and_respects_cold_overrides() {
        isolated_test!(o3_only_demand_splits_candidates_and_respects_cold_overrides, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        let mut session = crate::Session::default();
        // Keep these callees for the O3 snapshot, past the O1 source filter.
        session.options.inline_src = Some(0);
        let (mut u, ids) = crate::jit::tests::unit_of_session("o3_demand", r#"#![no_std]
            fn a(x: u64) -> u64 { x ^ 1 }
            fn b(x: u64) -> u64 { x ^ 2 }
            fn c(x: u64) -> u64 { x ^ 3 }
            fn d(x: u64) -> u64 { x ^ 4 }
            fn e(x: u64) -> u64 { x ^ 5 }
            fn f(x: u64) -> u64 { x ^ 6 }
            fn g(x: u64) -> u64 { x ^ 7 }
            fn h(x: u64) -> u64 { x ^ 8 }
            pub fn root(x: &mut u64) { *x = a(b(c(d(e(f(g(h(*x)))))))); }
            #[cold] pub fn rare(x: &mut u64) { *x = 17; }
            #[cold] #[relax(O3)] pub fn marked(x: &mut u64) { *x = 41; }
        "#, &["root", "rare", "marked"], session);
        let up = &mut *u as *mut Unit;
        // SAFETY: this isolated test owns the unit through installation and execution.
        unsafe { UNIT = up; }
        set_o3_only(true);
        STARTUP_PHASE.store(1, Ordering::Release);
        let mut value = 5u64;
        for (&id, expected) in ids.iter().zip([13, 17, 41]) {
            // SAFETY: all three functions have the same single output-pointer ABI.
            unsafe {
                let at = compile_slot(up, id);
                call_jit(up, at, &mut value as *mut u64 as u64).unwrap_or_else(|e| panic!("{}", e.message));
            }
            assert_eq!(value, expected);
            assert!(!demand_claimed(up as usize, id));
        }
        assert!(TIER1_SNAP_FRONTS[0].load(Ordering::Relaxed) >= 8);
        assert!(TIER1_SNAP_OFF[0].load(Ordering::Relaxed) >= 8);
        assert!(O3_INPUT_JOBS.load(Ordering::Relaxed) > 0);
        owner::call(owner::Class::Program, || {
            let code = u.code.read().unwrap();
            for (&id, expected) in ids.iter().zip([tier::O3, tier::BASELINE, tier::O3]) {
                let f = &u.fns[id as usize];
                assert!(f.is_compiled() && f.meta().build_err.is_none());
                assert_eq!(code.kind_of(f.code).tier, expected, "{}", f.name());
            }
        });
    }

    #[test]
    fn o3_only_demand_rechecks_on_owner_after_a_bailed_take() {
        isolated_test!(o3_only_demand_rechecks_on_owner_after_a_bailed_take);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("o3_retry", r#"#![no_std]
            #[cold] #[relax(O3, always)] pub fn retry(x: &mut u64) { *x = 7; }
            #[relax(O3, always)] pub fn background() {}
        "#, &["retry", "background"], false);
        let up = &mut *u as *mut Unit;
        let id = ids[0];
        // SAFETY: only this test and its synchronous owner requests use the unit.
        unsafe { UNIT = up; }
        TAKE_GIVES_WAY.store(id, Ordering::Relaxed);
        // SAFETY: the unit remains pinned through both requests.
        let entry = unsafe { compile_slot(up, id) };
        TAKE_GIVES_WAY.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(LAZY_FRONT_REQUESTS.load(Ordering::Relaxed), 2);
        assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), 1);
        assert!(!demand_claimed(up as usize, id));
        assert_eq!(DEMAND_COMPILES.load(Ordering::Relaxed), 0);
        assert!(!o3_first() && o3_input_workers() == 0);
        owner::call(owner::Class::Program, || {
            let f = &u.fns[id as usize];
            assert!(f.is_compiled() && f.is_o3(Ordering::Acquire));
            assert_eq!(entry, f.code);
        });

        let bg = ids[1];
        TAKE_GIVES_WAY.store(bg, Ordering::Relaxed);
        let unit = up as usize;
        let entry = std::thread::Builder::new().name("run-jit-test".into()).spawn(move || {
            assert!(owner::background_thread());
            // SAFETY: the isolated test owns the unit until this worker has joined.
            unsafe { compile_slot(unit as *mut Unit, bg) }
        }).unwrap().join().unwrap();
        TAKE_GIVES_WAY.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(LAZY_FRONT_REQUESTS.load(Ordering::Relaxed), 4);
        assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), 2);
        assert!(!demand_claimed(unit, bg));
        owner::call(owner::Class::Program, || {
            let f = &u.fns[bg as usize];
            assert!(f.is_compiled() && f.is_o3(Ordering::Acquire));
            assert_eq!(entry, f.code);
        });
    }

    #[test]
    fn non_main_domain_miss_counts_demand_until_install() {
        isolated_test!(non_main_domain_miss_counts_demand_until_install);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = super::super::tests::unit_of("domain_miss", "#![no_std] pub fn leaf() {}", &["leaf"], false);
        let up = &mut *u as *mut Unit as usize;
        let base = u.syms.dom0();
        let (send, received) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("domain-main".into()).spawn(move || {
            crate::domain::register_boot("domain_miss", base);
            assert_ne!(me(), MAIN_TID.load(Ordering::Acquire));
            *owner::PICKED_TEST.lock().unwrap() = Some((me(), Box::new(move || {
                send.send((DEMAND_COMPILES.load(Ordering::SeqCst), crate::postframe::ui_in_episode(),
                    crate::domain::compile_state(0))).unwrap();
            })));
            // SAFETY: the live unit remains owned by the test through thread exit.
            assert_ne!(unsafe { compile_slot_on_stack_inner(up as *mut Unit, ids[0]) }, 0);
        }).unwrap().join().unwrap();
        let (demand, waiting, (active, since, total)) = received.try_recv().unwrap();
        assert_eq!((demand, waiting, active, total), (1, true, 1, 1));
        assert_ne!(since, 0);
        assert_eq!(DEMAND_COMPILES.load(Ordering::SeqCst), 0);
        assert_eq!(crate::domain::compile_state(0), (0, 0, 1));
    }

    #[test]
    fn startup_reservation_releases_its_prefix_when_demand_claims_a_child() {
        isolated_test!(startup_reservation_releases_its_prefix_when_demand_claims_a_child);
        let (mut u, ids) = crate::jit::tests::unit_of("startup_claim", "#![no_std] pub fn a() {} pub fn b() {}", &["a", "b"], false);
        let up = &mut *u as *mut Unit;
        // SAFETY: this test owns the live unit until both reservations have ended.
        let claim = unsafe { ClaimGuard::acquire(up, ids[1]) }.unwrap().unwrap();
        owner::call(owner::Class::Program, || {
            // SAFETY: only the owner inspects the unit and changes its flights.
            assert_eq!(unsafe { ahead_o3_step_known(up, ids[1], 0, false, false) }, AheadStep::Later);
            for kind in [SplitKind::Startup, SplitKind::Spec] {
                assert!(!unsafe { reserve_flight(up, ids[1], owner::owner_tid(), &ids[1..], kind) });
                assert!(!unsafe { reserve_flight(up, ids[0], owner::owner_tid(), &ids, kind) });
            }
            assert!(u.flights.is_empty());
            for &id in &ids { assert!(!u.fns[id as usize].is_inflight(Ordering::Acquire)); }
            assert!(demand_claimed(up as usize, ids[1]));
        });
        drop(claim);
        assert!(!demand_claimed(up as usize, ids[1]));
    }

    #[test]
    fn restart_clears_boot_compile_counters_and_slot_names() {
        isolated_test!(restart_clears_boot_compile_counters_and_slot_names);
        let fresh = boot_compile_prof_summary();
        for i in 0..10 {
            boot_slot_done(1_000_000, i % 2 == 0, i % 4 < 2, i, "old_slot");
        }
        assert!(boot_compile_prof_summary().contains("old_slot"));
        assert_eq!(SLOWEST_MIN_NS.load(Ordering::Relaxed), 1_000_000);
        assert!(reserve_startup_spec(1));
        assert!(reserve_startup_spec(2));
        assert!(!reserve_startup_spec(2));
        assert!(!startup_demand(2));
        startup_spec_staged(1);
        startup_spec_staged(2);
        assert!(startup_demand(1));
        assert!(startup_demand(2), "second caller finds the code ready");
        assert!(!startup_spec_used(0));
        assert!(startup_spec_used(1));
        assert!(!startup_spec_used(1));
        assert!(startup_spec_used(2));
        assert_eq!(STARTUP_SPEC_HITS.load(Ordering::Relaxed), 1);
        assert_eq!(STARTUP_SPEC_LATE.load(Ordering::Relaxed), 1);
        assert!(reserve_startup_spec(3));
        FIRST_PRESENT.store(true, Ordering::Release);
        startup_spec_report();
        startup_spec_staged(3);
        assert!(STARTUP_SLOTS.lock().unwrap().is_empty());
        assert_eq!(STARTUP_SPEC_BUILT.load(Ordering::Relaxed), 2);
        super::reset_statics();
        assert!(STARTUP_SLOTS.lock().unwrap().is_empty());
        assert_eq!(STARTUP_SPEC_HITS.load(Ordering::Relaxed), 0);
        assert_eq!(STARTUP_SPEC_LATE.load(Ordering::Relaxed), 0);
        assert_eq!(boot_compile_prof_summary(), fresh);
        assert_eq!(SLOWEST_MIN_NS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reclaimed_owner_body_can_be_built_again_on_demand() {
        isolated_test!(reclaimed_owner_body_can_be_built_again_on_demand);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = super::super::tests::unit_of("owner_reclaim", "#![no_std] pub fn leaf() {}", &["leaf"], false);
        let id = ids[0];
        let up = &mut *u as *mut Unit;
        // SAFETY: the owner has exclusive access to this live unit throughout the sweep and call.
        let mut drops = owner::call(owner::Class::Program, || unsafe {
            build_rir_mode(up, id, RirMode::Normal).unwrap();
            let mark = || crate::zone_alloc::kept_with(|| {
                LEFT_OUTS.lock().unwrap().owner_built.get_or_insert_with(Default::default).insert(id)
            });
            assert!(mark());
            assert!(u.fns[id as usize].meta().rir.is_some());
            let drops = settle_drop(up);
            assert!(u.fns[id as usize].meta().rir.is_none());
            assert!(mark(), "the sweep must remove the old owner marker");
            // The marker is now deliberately stale, as after an independent reclaim.
            assert_ne!(compile_slot_on_stack_inner(up, id), 0);
            let f = &u.fns[id as usize];
            assert!(f.is_compiled() && f.meta().build_err.is_none());
            assert!(!LEFT_OUTS.lock().unwrap().owner_built.as_ref().unwrap().contains(&id));
            drops
        });
        drops.release();
    }

    #[test]
    fn giant_drop_glue_still_freed_by_settle_drop() {
        isolated_test!(giant_drop_glue_still_freed_by_settle_drop);
        use relax_backend::rir::{Cls, Func, Inst};
        std::env::set_var("RELAX_SETTLE_DROP", "1");
        let (mut u, ids) = super::super::tests::unit_of("glue_cap", "#![no_std]\npub fn method(_: bool) {}", &["method"], false);
        let FnKey::Inst(method, _) = *u.fns[ids[0] as usize].key() else { unreachable!() };
        let ty = u.tcx.tys.intern(TyKind::Bool);
        let mut body = Func::new("cap".into(), 0);
        body.block();
        let val = body.vreg(Cls::I);
        body.blocks[0].insts.resize(SYNTHETIC_INLINE_MAX_INSTS - 1, Inst::Iconst(val, 0));
        let small = std::sync::Arc::new(body.clone());
        body.blocks[0].insts.push(Inst::Iconst(val, 1));
        let giant = std::sync::Arc::new(body);
        assert!(rir_insts_le(&small, SYNTHETIC_INLINE_MAX_INSTS), "the 250th instruction fits");
        assert!(!rir_insts_le(&giant, SYNTHETIC_INLINE_MAX_INSTS), "the 251st instruction exceeds the cap");
        let mut many_blocks = Func::new("blocks".into(), 0);
        for _ in 0..=SYNTHETIC_INLINE_MAX_INSTS { many_blocks.block(); }
        assert!(!rir_insts_le(&many_blocks, SYNTHETIC_INLINE_MAX_INSTS), "each terminator counts");

        owner::call(owner::Class::Program, || {
            let unnamed = u.fn_id(FnKey::Glue(GLUE_UNNAMED, ty));
            assert!(!inline_source_wanted(&u, unnamed, false), "unnamed startup slots have no body");
            let shim = FnKey::Shim(ShimInstance { kind: relax_types::instance::ShimKind::VTable(method), args: vec![] });
            for key in [FnKey::Glue(GLUE_DROP, ty), shim] {
                let id = u.fn_id(key);
                u.fns[id as usize].set_compiled(true);
                assert!(u.fns[id as usize].meta().rir.is_none() && inline_source_wanted(&u, id, false));
                u.fns[id as usize].meta_mut().rir = Some(giant.clone());
                assert!(inline_source_wanted(&u, id, false), "O1 eligibility is independent of the installed body");
                drop_completed_body(&mut u, id);
                assert!(u.fns[id as usize].meta().rir.is_none(), "installation releases the oversized body");
                u.fns[id as usize].meta_mut().rir = Some(small.clone());
                drop_completed_body(&mut u, id);
                assert!(u.fns[id as usize].meta().rir.is_some(), "installation retains the body at the cap");
            }
        });
    }

    /// The settle sweep keeps the RIR of what tiers up now (queued slots and every callee their
    /// RIR names) whatever it weighs, and of the slots that only count their calls hottest first
    /// while it fits the cap: past it the coldest of them, and callees only they name, let their
    /// RIR go (lowered again if they turn hot). Under the default cap every near-threshold
    /// counting slot keeps its RIR, as before. Its last phase lets go of the digests of code no
    /// slot runs or comes back to, once they outnumber the code in use.
    #[test]
    fn sweep_counting_rir_cap_evicts_cold_counting_keeps_queued() {
        isolated_test!(sweep_counting_rir_cap_evicts_cold_counting_keeps_queued);
        const COUNTING: usize = 100;
        let names: Vec<String> = (0..COUNTING + 8).map(|i| format!("f{i}")).collect();
        let mut source = String::from("#![no_std]\n");
        for n in &names {
            source.push_str(&format!("pub fn {n}() {{}}\n"));
        }
        let (mut u, ids) = tests_unit(&source, &names);
        let up = &mut *u as *mut Unit;
        // f0..f99 count (f99 the hottest), f100 and f101 are queued for O3, f102 and f103 are
        // their callees, f104 the hottest counting slot's, f105 the coldest's, f106 counts far
        // under the threshold, f107 is untouched
        let (counting, queued) = (&ids[..COUNTING], [ids[COUNTING], ids[COUNTING + 1]]);
        let (queued_callees, hot_callee, cold_callee, lukewarm, idle) = ([ids[COUNTING + 2], ids[COUNTING + 3]], ids[COUNTING + 4], ids[COUNTING + 5], ids[COUNTING + 6], ids[COUNTING + 7]);
        let threshold = u.tier1.as_ref().expect("the fixture tiers up").threshold;
        let fill = |u: &mut Unit| {
            for &id in &ids {
                if u.fns[id as usize].meta().rir.is_none() {
                    u.fns[id as usize].meta_mut().rir = Some(std::sync::Arc::new(relax_backend::rir::Func::new(format!("f{id}"), 0)));
                }
            }
        };
        let has = |u: &Unit, id: u32| u.fns[id as usize].meta().rir.is_some();
        let sweep = |cap: Option<usize>| crate::owner::call(crate::owner::Class::Program, || unsafe {
            let mut s = SettleSweep { counting_rir_cap: cap, ..Default::default() };
            while !s.step(up, 16) {}
            s.drops.release();
        });
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let now = tier_clock();
            let set = |id: u32, state: u64, cost: u64| {
                let rec = tier_rec(&(*up).slots, id);
                (*rec.add(9)).store(cost, Ordering::Release);
                (*rec.add(4)).store(now, Ordering::Relaxed);
                (*rec).store(tier_refill(threshold, cost), Ordering::Relaxed);
                (*rec.add(3)).store(state, Ordering::Release);
            };
            for (k, &id) in counting.iter().enumerate() {
                set(id, T_COUNTING, threshold / REFILL_DIV * 2 + (k as u64 + 1) * (threshold / 1000).max(1));
            }
            set(lukewarm, T_COUNTING, threshold / REFILL_DIV / 4);
            for id in queued {
                set(id, T_QUEUED, threshold);
            }
            let u = &mut *up;
            u.fns[queued[0] as usize].meta_mut().rir_refs = vec![queued_callees[0]].into();
            u.fns[queued_callees[0] as usize].meta_mut().rir_refs = vec![queued_callees[1]].into();
            u.fns[counting[COUNTING - 1] as usize].meta_mut().rir_refs = vec![hot_callee].into();
            u.fns[counting[0] as usize].meta_mut().rir_refs = vec![cold_callee].into();
            fill(u);
        });
        // the default cap: far more than this RIR weighs
        sweep(None);
        assert!(counting.iter().all(|&id| has(&u, id)) && has(&u, hot_callee) && has(&u, cold_callee), "under the cap every near-threshold counting slot and its callees keep their RIR");
        assert!(queued.iter().chain(&queued_callees).all(|&id| has(&u, id)), "the queued slots and their callees keep theirs");
        assert!(!has(&u, lukewarm) && !has(&u, idle), "a slot far under the threshold never kept its RIR");
        // a cap of ten bodies of this size
        crate::owner::call(crate::owner::Class::Program, || fill(unsafe { &mut *up }));
        let one = rir_estimate(&u.fns[idle as usize]);
        assert!(one > 0);
        sweep(Some(10 * one));
        assert!(queued.iter().chain(&queued_callees).all(|&id| has(&u, id)), "the cap is not for what tiers up now: the queued slots and their callees keep their RIR");
        assert!(has(&u, counting[COUNTING - 1]) && has(&u, hot_callee), "the hottest counting slot and its callee are kept first");
        assert!(!has(&u, counting[0]) && !has(&u, cold_callee), "the coldest counting slot and its callee let theirs go");
        let kept: Vec<usize> = (0..COUNTING).filter(|&k| has(&u, counting[k])).collect();
        assert!(kept.len() >= 9 && kept.len() <= 11, "about a cap's worth is kept: {kept:?}");
        assert_eq!(kept, (COUNTING - kept.len()..COUNTING).collect::<Vec<_>>(), "and it is the hottest");
        assert!(!has(&u, lukewarm) && !has(&u, idle));

        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            fill(u);
            u.fns[queued[1] as usize].meta_mut().rir_refs = vec![queued_callees[1]].into();
            let mut s = SettleSweep { parked: [queued[0]].into(), counting_rir_cap: Some(0), ..Default::default() };
            while !s.step(up, 16) {}
            s.drops.release();
        });
        assert!(queued.iter().all(|&id| has(&u, id)), "parked profiles retain their own RIR");
        assert!(!has(&u, queued_callees[0]), "only a parked caller needs this callee");
        assert!(has(&u, queued_callees[1]), "a queued build shares this callee with the parked caller");
        assert!(!has(&u, hot_callee), "a zero speculative budget retains no counting subtree");

        // The digests: slot x runs the body at `now_at`, a rollback of its patch restores
        // `back_at` (made before the patch: the walk stops there), `gone_at` is older still;
        // slot y was never patched, so its replaced body `old_at` is not come back to.
        let (x, y) = (ids[0], ids[1]);
        let (gone_at, back_at, now_at, old_at, y_at) = (0x10_0000u64, 0x20_0000u64, 0x30_0000u64, 0x40_0000u64, 0x50_0000u64);
        let (saved_x, saved_y) = (u.fns[x as usize].code, u.fns[y as usize].code);
        crate::owner::call(crate::owner::Class::Program, || {
            let u = unsafe { &mut *up };
            let mut code = u.code.write().unwrap();
            for at in [gone_at, back_at, now_at, old_at, y_at] {
                code.set_digest(at, std::sync::Arc::new(crate::gate::CodeDigest { own: crate::gate::Dg::Resolved(at as u128), ctx: Vec::new().into() }), crate::gate::DigestOrigin::Built);
            }
            // (bodies of slots that are gone: only their install paths are left)
            for k in 0..(u.fns.len() as u64 + 1100) {
                code.store_digest(0x1000_0000 + k * 64, (None, crate::gate::DigestOrigin::Built));
            }
            drop(code);
            u.fns[x as usize].code = now_at;
            u.fns[x as usize].meta_mut().patch_gen = 1;
            let h = u.fns[x as usize].meta_mut().history.get_or_insert_with(Default::default);
            h.prev = vec![(gone_at, 64, PcMap::default(), 0), (back_at, 64, PcMap::default(), 0), (0, 0, PcMap::default(), 1)];
            u.fns[y as usize].code = y_at;
            u.fns[y as usize].meta_mut().history.get_or_insert_with(Default::default).prev = vec![(old_at, 64, PcMap::default(), 0)];
        });
        sweep(None);
        {
            let code = u.code.read().unwrap();
            let kept = |at: u64| (code.digest_at(at).is_some(), code.digest_origin_at(at).is_some());
            assert_eq!((kept(now_at), kept(y_at)), ((true, true), (true, true)), "the code a slot runs keeps its digests");
            assert_eq!(kept(back_at), (true, true), "and the body a rollback of its patch restores");
            assert_eq!((kept(gone_at), kept(old_at)), ((false, false), (false, false)), "the bodies nothing comes back to let theirs go");
            assert!(code.digest_counts().1 <= 5, "with the install paths of the bodies that are gone: {:?}", code.digest_counts());
        }
        // (the fixture's addresses are no code: the slots get their own back before the unit goes)
        crate::owner::call(crate::owner::Class::Program, || {
            let u = unsafe { &mut *up };
            (u.fns[x as usize].code, u.fns[y as usize].code) = (saved_x, saved_y);
            u.fns[x as usize].meta_mut().patch_gen = 0;
            for id in [x, y] {
                u.fns[id as usize].meta_mut().history.get_or_insert_with(Default::default).prev.clear();
            }
        });
        drop(u);
    }

    fn tests_unit(source: &str, names: &[String]) -> (Box<Unit>, Vec<u32>) {
        let names: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
        super::super::tests::unit_of("sweep_cap", source, &names, false)
    }
}
