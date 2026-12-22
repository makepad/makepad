//! O2 builds, settling and verified O1 rebuilds.

use super::*;

pub(super) fn export_o3_mode() -> bool {
    EXPORT_O3.try_with(|c| c.borrow().is_some()).unwrap_or(false)
}

/// The O3 RIR of slot `id` for a wasm export: the JIT's O3 build (its inline snapshot, PGO
/// counts, the whole pipeline) without speculation guards or probes and without native code.
/// None when O3 does not build it (no tier, refused, failed): the caller keeps normal RIR.
pub unsafe fn export_o3_rir(up: *mut Unit, id: u32) -> Option<relax_backend::rir::Func> {
    if (&*up).tier1.is_none() {
        return None;
    }
    EXPORT_O3.with(|c| *c.borrow_mut() = Some(None));
    let _ = compile_tier1(up, id);
    EXPORT_O3.with(|c| c.borrow_mut().take().flatten())
}

/// The trace ran slot `id` hot enough for O3 code (or its source asks for O3 always).
pub fn trace_o3(u: &Unit, id: u32) -> bool {
    u.fns[id as usize].is_o3(Ordering::Relaxed)
}

pub(super) fn o3_first() -> bool {
    O3_FIRST.try_with(|c| c.get()).unwrap_or(false)
}

/// O3_FIRST inside one of compile_tier1's publishes: they run on the owner in a frame of their
/// own (frame_enter clears it there), and an O3-always first build runs on the owner
/// (compile_o3_always) or off it (reach_o3). Restored after.
pub(super) struct O3FirstIn(pub(super) bool, pub(super) u64);

impl O3FirstIn {
    pub(super) fn set(first: bool) -> O3FirstIn {
        O3FirstIn(O3_FIRST.with(|c| c.replace(first)), O3_FIRST_AT.with(|c| c.get()))
    }
}

impl Drop for O3FirstIn {
    fn drop(&mut self) {
        let _ = O3_FIRST.try_with(|c| c.set(self.0));
        let _ = O3_FIRST_AT.try_with(|c| c.set(self.1));
    }
}

/// A nested build may belong to another first install. Preserve both its
/// flag and its result across this build, including an unwinding take.
pub(super) unsafe fn compile_first_o3(up: *mut Unit, id: u32) -> Option<u64> {
    let _first = O3FirstIn::set(true);
    O3_FIRST_AT.with(|c| c.set(0));
    let ok = compile_tier1(up, id);
    let at = O3_FIRST_AT.with(|c| c.get());
    (ok && at != 0).then_some(at)
}

/// First O3 entirely on the owner for a nested call or a root whose
/// preparation needed an initializer. A failed build uses the usual tier.
pub(super) unsafe fn compile_o3_always(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).tier1.is_none() {
        return None;
    }
    let w0 = wall_ns();
    if build_rir_mode(up, id, RirMode::Normal).is_err() {
        return None;
    }
    let at = compile_first_o3(up, id);
    let u = &*up;
    // the wait is a --verbose diagnostic; a failed build always shows
    let failed = at.is_none();
    if failed || crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax O3 always: {} waited {:.1} ms for its O3 build{}", u.fns[id as usize].name(), (wall_ns() - w0) as f64 / 1e6, if failed { " (failed: compiled as usual)" } else { "" });
    }
    at.filter(|_| u.fns[id as usize].is_compiled())
}

/// The first present released the O2 worker's full builds.
pub(super) fn o2_release_later() {
    let later = std::mem::take(&mut *O2_LATER.lock().unwrap_or_else(|e| e.into_inner()));
    for (unit, id) in later { queue::o2(unit, id, queue::O2Kind::Normal, wall_ns()); }
    // (also with nothing later: the verified O1 rebuilds queued before the present wait for it)
    queue::wake();
}

pub(super) fn o2_build() -> bool {
    O2_BUILD.try_with(|c| c.get()).unwrap_or(false)
}

/// The O2 flag for the builds one preparation makes (prepare_rir_from): set while the preparation
/// is full (an O2 build's root, or a hot candidate of one: their candidates get the same choice),
/// clear while it is not (its candidates are normal bodies, what it inlines). Restored after.
pub(super) struct O2Scope(pub(super) bool);

impl O2Scope {
    pub(super) fn set(full: bool) -> Self {
        O2Scope(O2_BUILD.try_with(|c| c.replace(full)).unwrap_or(false))
    }
}

impl Drop for O2Scope {
    fn drop(&mut self) {
        let _ = O2_BUILD.try_with(|c| c.set(self.0));
    }
}

/// Sets SIZE_FIRST_BUILD for a scope (restores the outer value).
pub(super) struct SizeFirstBuild(pub(super) bool);

impl SizeFirstBuild {
    pub(super) fn set(on: bool) -> SizeFirstBuild {
        SizeFirstBuild(SIZE_FIRST_BUILD.with(|c| c.replace(on)))
    }
}

impl Drop for SizeFirstBuild {
    fn drop(&mut self) {
        SIZE_FIRST_BUILD.with(|c| c.set(self.0));
    }
}

pub(super) fn export_full() -> bool {
    EXPORT_FULL.try_with(|c| c.get()).unwrap_or(false)
}

/// O2 and verified O1 builds queued, running, and finished (installed or dropped).
/// Reads the common queue counters without locking (postframe::activity).
pub(crate) fn o2_counts() -> (u64, u64, u64) {
    use crate::cache::warm_count as wc;
    let queued = queue::counts()[1];
    let done = O2_STATS[0].load(Ordering::Relaxed) + O2_STATS[2].load(Ordering::Relaxed) + wc::get(wc::O1V_BUILT) + wc::get(wc::O1V_DROPPED);
    (queued as u64, queue::running()[1] as u64, done)
}

pub(crate) fn queue_tier_busy() -> bool {
    queue::o2_non_verified_pending() > 0 || queue::counts()[2] > 0 || queue::running()[2] > 0
}

/// O2 builds installed so far (excluding O1v and drops).
pub(crate) fn o2_installed_count() -> u64 {
    O2_STATS[0].load(Ordering::Relaxed)
}

/// Why an O2 build was dropped (every drop counts once in O2_STATS[2] and once here: o2_drop)
pub(super) const D_PANIC: usize = 0;

pub(super) const D_VERDICT: usize = 1;

/// a build error, a twin or sandbox key, O3 code before the present
pub(super) const D_KEY: usize = 2;

pub(super) const D_BUILD_OPEN: usize = 3;

/// its front made no full RIR
pub(super) const D_FRONT: usize = 4;

/// the take bailed (take_prefronted; O2_TAKE_DROPS has the cause)
pub(super) const D_TAKE: usize = 5;

/// a live patch since its front, or its code failed the link check
pub(super) const D_STALE: usize = 6;

/// recorded as the slot's entry but not installed (O3 code, an O3 build or counted code runs)
pub(super) const D_KEPT: usize = 7;

pub(super) const D_INSTALL: usize = 8;

pub(super) const O2_DROP_NAMES: [&str; 9] = ["panic", "verdict wait", "error/key", "build open", "front", "take", "stale/link", "stored, not installed", "install"];

/// O2 jobs that built nothing and dropped nothing (N_*): the slot got code meanwhile, the job went
/// back to a queue, the process is ending
pub(super) const N_HAS_CODE: usize = 0;

pub(super) const N_REQUEUED: usize = 1;

pub(super) const N_ENDING: usize = 2;

pub(super) const O2_NOOP_NAMES: [&str; 3] = ["has code", "requeued", "process ending"];

pub(super) fn o2_noop(why: usize) {
    O2_NOOPS[why].fetch_add(1, Ordering::Relaxed);
}

/// Counts a dropped O2 build of slot `id` (`why`: D_*); RELAX_O2_TRACE names it. A unit
/// call (`up` null: none).
pub(super) fn o2_drop(why: usize, up: *mut Unit, id: u32) {
    O2_STATS[2].fetch_add(1, Ordering::Relaxed);
    O2_DROPS[why].fetch_add(1, Ordering::Relaxed);
    if o2_trace() {
        let name = if up.is_null() { String::new() } else { unsafe { let u = &*up; if (id as usize) < u.fns.len() { u.fns[id as usize].name().to_string() } else { String::new() } } };
        eprintln!("relax O2: #{} {} dropped: {}", id, name, O2_DROP_NAMES[why]);
    }
}

/// An O2 build whose take_prefronted gave up (this thread's TAKE_DROP has why).
pub(super) fn o2_take_dropped(up: *mut Unit, id: u32) {
    let (td, af, slot) = TAKE_DROP.try_with(|d| d.get()).unwrap_or((TD_ROUNDS, AF_OK, u32::MAX));
    O2_TAKE_DROPS[td as usize].fetch_add(1, Ordering::Relaxed);
    O2_STATS[2].fetch_add(1, Ordering::Relaxed);
    O2_DROPS[D_TAKE].fetch_add(1, Ordering::Relaxed);
    if o2_trace() {
        let (name, sname, skey) = if up.is_null() { Default::default() } else {
            owner::publish(|| unsafe {
                let u = &*up;
                let n = |x: u32| if (x as usize) < u.fns.len() { u.fns[x as usize].name().to_string() } else { String::new() };
                let k = if (slot as usize) < u.fns.len() { match *u.fns[slot as usize].key() { FnKey::Inst(..) => "inst", FnKey::Closure(..) => "closure", FnKey::Plain(_) => "twin", FnKey::Ctfe(_) => "ctfe", FnKey::Glue(..) => "glue", _ => "other" } } else { "" };
                (n(id), n(slot), k)
            })
        };
        let at = if af == AF_NEEDS_UNIT { NEEDS_UNIT_AT.try_with(|a| a.get()).ok().flatten().map(|l| format!(" at {}:{}", l.file(), l.line())).unwrap_or_default() } else { String::new() };
        eprintln!("relax O2: #{} {} dropped: take {} {}{} (slot #{} {} {})", id, name, TD_NAMES[td as usize], if td == TD_FRONT { PREFRONT_FAIL_NAMES[af as usize] } else { "" }, at, slot, skey, sname);
    }
}

/// The O2 drop census line (run summary, settle trace).
pub fn o2_drop_census() -> String {
    let mut fail_names = PREFRONT_FAIL_NAMES;
    fail_names[AF_OK as usize] = "fronted 3 times";
    let n = |a: &[AtomicU64], names: &[&str]| -> String { a.iter().zip(names).filter_map(|(x, nm)| { let v = x.load(Ordering::Relaxed); (v > 0).then(|| format!("{} {}", nm, v)) }).collect::<Vec<_>>().join(", ") };
    format!("O2 builds: {} jobs, {} installed, {} dropped ({}), {} not built ({}); takes dropped by cause ({}); fronts not made off the owner, own slot ({}), candidates left out ({})",
        O2_TAKEN.load(Ordering::Relaxed), O2_STATS[0].load(Ordering::Relaxed), O2_STATS[2].load(Ordering::Relaxed), n(&O2_DROPS, &O2_DROP_NAMES), O2_NOOPS.iter().map(|x| x.load(Ordering::Relaxed)).sum::<u64>(), n(&O2_NOOPS, &O2_NOOP_NAMES), n(&O2_TAKE_DROPS, &TD_NAMES),
        n(&O2_FRONT_FAILS[0], &fail_names), n(&O2_FRONT_FAILS[1], &fail_names))
}

pub(super) fn installed_o2(u: &Unit, id: u32) -> bool {
    if !queue::takes_jobs() { return u.fns[id as usize].is_cached_o2(Ordering::Relaxed); }
    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains(&(u as *const Unit as usize, id)))
}

/// Slot `id`'s code came from an O2 cache entry: no O2 build for it this run.
pub(crate) unsafe fn o2_cached(up: *mut Unit, id: u32) {
    (&*up).fns[id as usize].set_cached_o2(true, Ordering::Relaxed);
    if !queue::takes_jobs() { return; }
    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id));
}

/// Record the startup image's O2 installs under one queue lock.
pub(crate) unsafe fn o2_cached_batch(up: *mut Unit, ids: &[u32]) {
    for &id in ids {
        (&*up).fns[id as usize].set_cached_o2(true, Ordering::Relaxed);
    }
    if !queue::takes_jobs() || ids.is_empty() { return; }
    let mut seen = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    seen.reserve(ids.len());
    seen.extend(ids.iter().map(|&id| (up as usize, id)));
}

/// Slot `id` ran hot: it gets an O2 build, the slot's cache entry, so later launches link
/// optimised code for it from the first call instead of the O1 code their start runs until O3
/// replaces it. On the owner thread.
pub(super) unsafe fn o2_hot(up: *mut Unit, id: u32) {
    if o2_takes(up, id) && !has_o3_code(&*up, id) {
        mark_hot(up, id);
        o2_enqueue_front(up, id);
    }
}

/// Its O3 code (baseline or profiled) is installed: no O2 build goes below it.
fn has_o3_code(u: &Unit, id: u32) -> bool {
    let f = &u.fns[id as usize];
    f.is_o3(Ordering::Acquire) || f.is_o3_baseline(Ordering::Acquire)
}

/// Whether slot `id` can have an O2 build as its cache entry. On the owner thread.
pub(super) unsafe fn o2_takes(up: *mut Unit, id: u32) -> bool {
    let u = &*up;
    (id as usize) < u.fns.len() && !matches!(*u.fns[id as usize].key(), FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) && u.cache.is_some()
}

/// Slot `id` ran hot: builds that compile it take it as marked hot. On the owner thread.
pub(super) unsafe fn mark_hot(up: *mut Unit, id: u32) {
    if o2_takes(up, id) {
        (&*up).fns[id as usize].set_hot_hint(true, Ordering::Relaxed);
    }
}

/// A hot slot whose O3 build will not come soon (parked in its counted code): its O2 build, the
/// cache entry a later launch links. On the owner thread.
pub(super) unsafe fn o2_for_cache(up: *mut Unit, id: u32) {
    if o2_takes(up, id) && !has_o3_code(&*up, id) {
        mark_hot(up, id);
        o2_enqueue(up, id);
    }
}

/// An O2 build of slot `id` would be wasted: its O3 code is installed (no O2 entry goes below
/// it), its O3 build is running (the O2 install would be refused and its entry replaced), it
/// runs its counted code on the way to O3 (counting, or queued from its window), or its O3 build
/// is queued and will be taken soon (has_fresh_o3: one waiting o2_offer_wait_ns() or more gets its
/// O2 build meanwhile, o2_offer_hottest). A parked slot's O2 build (o2_for_cache) is not. (Each
/// lock taken and dropped in turn.)
pub(super) unsafe fn o2_superseded(up: *mut Unit, id: u32) -> bool {
    o2_superseded_at(up, id, o2_offer_wait_ns())
}

/// `o2_superseded`, a queued O3 entry starved after `offer_wait_ns`.
pub(super) unsafe fn o2_superseded_at(up: *mut Unit, id: u32, offer_wait_ns: u64) -> bool {
    let u = &*up;
    if (id as usize) >= u.fns.len() {
        return false;
    }
    has_o3_code(u, id)
        || TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
        || COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.id == id && !e.parked)
        || PROFILED_HEAT.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.id == id)
        || queue::has_fresh_o3(up as usize, id, offer_wait_ns)
}

/// Slot `id`'s queued or taken O2 build is dropped as superseded: it may be asked for again.
pub(super) fn o2_forget(up: *mut Unit, id: u32) {
    if let Some(s) = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        s.remove(&(up as usize, id));
    }
}

/// Slot `id` goes to its counted or O3 build: its queued O2 build is dropped.
pub(super) fn o2_cancel(up: *mut Unit, id: u32) {
    if queue::cancel_o2(up as usize, id) {
        o2_forget(up, id);
        O2_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
    }
}

/// `o2_enqueue` at the front of the queue: a hot slot's O2 build goes before the marked fns'
/// builds queued at their first calls (a game start queues a thousand of those; on a headset's
/// starved worker a hot audio loop waited minutes behind them in baseline code).
pub(super) unsafe fn o2_enqueue_front(up: *mut Unit, id: u32) {
    if !queue::takes_jobs() { return; }
    if matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_)) { return; }
    {
        let mut seen = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_with(Default::default).insert((up as usize, id)) {
            return;
        }
    }
    queue::o2(up as usize, id, queue::O2Kind::Normal, O2_FRONT_AT);
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O2_QUEUED, 1, 0, 0);
}

/// How long a slot waits in the O3 queue before it is offered an O2 build meanwhile: a worker
/// takes most within this, and an O2 build started beside the O3 build is wasted. A starved
/// device (3 cores, a game starting: the hottest slot waited 136 s) gets its O2 code after it.
pub(super) const O2_OFFER_WAIT_NS: u64 = 1_000_000_000;

/// `O2_OFFER_WAIT_NS` on a machine of O2_OFFER_WIDE_CORES or more: its O3 workers drain the hot
/// slots themselves, and an O2 build offered after a second was mostly built beside the O3 build
/// (a large app's cold start: tens of thousands of O2 jobs).
pub(super) const O2_OFFER_WAIT_WIDE_NS: u64 = 4_000_000_000;

pub(super) const O2_OFFER_WIDE_CORES: u32 = 8;

/// The offer wait for a machine of `cores`.
pub(super) fn o2_offer_wait_for(cores: u32) -> u64 {
    if cores >= O2_OFFER_WIDE_CORES { O2_OFFER_WAIT_WIDE_NS } else { O2_OFFER_WAIT_NS }
}

/// Short test runs get the bridge after one second. Apps use the machine's budget.
pub(super) fn o2_offer_wait_ns() -> u64 {
    if test_harness_mode() { O2_OFFER_WAIT_NS } else { o2_offer_wait_for(makepad_cpu_budget::cores()) }
}

/// The hottest slot queued for O3 by its calls or a loop that has waited o2_offer_wait_ns() and has
/// no O2 build yet: the O2 worker builds it first (`o2_hot`), so hot code leaves baseline/O1
/// while its O3 build is far off. `offered` takes the slots found to have their O2 build already
/// (each is passed over once).
pub(super) fn o2_hottest_queued(offered: &mut std::collections::HashSet<(usize, u32)>) -> Option<(*mut Unit, u32)> {
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() { return None; }
    let wait = o2_offer_wait_ns();
    loop {
        let now = HeatNow::take();
        let best = queue::tier_best(
            |e| queued_hot(e.1) && now.wall.saturating_sub(e.2) >= wait && !offered.contains(&(up as usize, e.0)),
            |e| (now.tier_key(e), std::cmp::Reverse(e.2)),
        )?;
        // (the queue's lock is not held while O2_SEEN is taken)
        if !O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&(up as usize, best.0))) {
            return Some((up, best.0));
        }
        crate::zone_alloc::kept_with(|| offered.insert((up as usize, best.0)));
    }
}

/// Before every O2 build (and at a tick, for a queue with no O2 build to run) the hottest slot
/// `o2_hottest_queued` finds is offered to `o2_hot` once, on the owner: one offer per build, as
/// the O2 worker offered one before each of its builds, keeps the hot code's O2 builds coming
/// as fast as they run (through a cold start the snapshot builds take the hot slots out of
/// baseline / O1 code before the first frame).
pub(super) fn o2_offer_hottest() {
    if !queue::takes_jobs() { return; }
    let offered = crate::zone_alloc::kept_with(|| OFFERED.get_or_init(Default::default));
    let next = { let mut offered = offered.lock().unwrap_or_else(|e| e.into_inner()); o2_hottest_queued(&mut offered) };
    if let Some((up, id)) = next {
        crate::zone_alloc::kept_with(|| offered.lock().unwrap_or_else(|e| e.into_inner()).insert((up as usize, id)));
        owner::publish(|| unsafe { o2_hot(up, id) });
    }
}

/// Queues slot `id` (marked O2 or higher) for its O2 build on the O2 worker, once.
pub(super) unsafe fn o2_enqueue(up: *mut Unit, id: u32) {
    if !queue::takes_jobs() { return; }
    // (a lean code window takes no O2 code: Unit::code_lean)
    if matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_)) || (&*up).lean_now() { return; }
    // (its O3 build comes first: no O2 build queued beside it, none marked seen)
    if o2_superseded(up, id) {
        O2_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    {
        let mut seen = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_with(Default::default).insert((up as usize, id)) {
            return;
        }
    }
    queue::o2(up as usize, id, queue::O2Kind::Normal, wall_ns());
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O2_QUEUED, 1, 0, 0);
}

/// Baseline slots that keep running (a cost check under the threshold found a quarter of it: rt_hot): their
/// O2 builds -- `hit` until the startup releases its workers after the first present
/// (startup_main), at once after. (Hot ones get theirs first, from the O3 queue: o2_hottest_queued.)
/// `twins`: the links of twins' stored code before then (twin_stored), whose bases are asked for
/// at the release: (unit, twin, stored O3 code).
pub(super) struct BaseSlots {
    pub(super) released: bool,
    pub(super) hit: Vec<(usize, u32)>,
    pub(super) twins: Vec<(usize, u32, bool)>,
}

/// Slot `id` runs baseline code -- built so the cold start compiles fast, but every launch that
/// links it from the cache runs it again (unoptimised RIR, no inlining of user fns: a warm
/// Calculator's first frame ran ~2x native in it). Baseline code that keeps running gets
/// an O2 build that replaces the code and the cache entry (record_o2); the rest (most startup
/// code runs for microseconds) stays as it is. Unit lock held.
pub(super) unsafe fn note_base(up: *mut Unit, id: u32) {
    (&*up).fns[id as usize].set_base_code(true, Ordering::Relaxed);
}

/// Baseline slot `id` keeps running (unit lock held): its O2 build.
pub(super) unsafe fn base_running(up: *mut Unit, id: u32) {
    if matches!(*(&*up).fns[id as usize].key(), FnKey::Ctfe(_)) { return; }
    // (its O3 build comes first; still baseline code, so an O3 entry that leaves cold at its pick
    // leaves the settle sweep its O2 build)
    if !(&*up).fns[id as usize].is_base_code(Ordering::Relaxed) {
        return;
    }
    if o2_superseded(up, id) {
        O2_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if !(&*up).fns[id as usize].swap_base_code(false, Ordering::Relaxed) {
        return;
    }
    {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        if !g.released {
            crate::zone_alloc::kept_with(|| g.hit.push((up as usize, id)));
            return;
        }
    }
    o2_base(up, id);
}

/// The share of the O3 threshold's (decayed) cost at which running baseline code gets its O2 build
/// (rt_hot): 1/16. (At 1/64 a startup function's one burst reached it, and those flooded
/// release_base with O2 builds; baseline code that runs on in the steady state gets its O2 build
/// from the settle sweep.)
pub(super) const BASE_O2_DIV: u64 = 16;

pub(super) fn note_slow_base(_u: &Unit, id: u32) {
    // a program thread (rt_hot) never waits on the lock (rule I-CALL): busy, the slot is noted at
    // its next cost check
    if let Ok(mut g) = SLOW_BASE.try_lock() {
        if !g.contains(&id) {
            crate::zone_alloc::kept_with(|| g.push(id));
            drop(g);
            // an idle first worker polls once a second: it builds this now
            w0_wake();
        }
    }
    queue::start();
}

pub(super) fn note_pending_stub_unfinal(u: &Unit, id: u32) {
    if let Ok(mut pending) = PENDING_STUB_ARMS.try_lock() {
        let request = (u as *const Unit as usize, id);
        if !pending.contains(&request) {
            crate::zone_alloc::kept_with(|| pending.push(request));
        }
        drop(pending);
        w0_wake();
    }
    queue::start();
}

pub(super) fn drain_pending_stub_arms() {
    let pending = std::mem::take(&mut *PENDING_STUB_ARMS.lock().unwrap_or_else(|e| e.into_inner()));
    if pending.is_empty() { return; }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() { return; }
    let ids: Vec<_> = pending.into_iter().filter_map(|(unit, id)| (unit == up as usize).then_some(id)).collect();
    if ids.is_empty() { return; }
    let retry = owner::publish(|| unsafe {
        if TIER_UNIT.load(Ordering::Acquire) == up { (&mut *up).materialize_unfinal_stubs(&ids) } else { Vec::new() }
    });
    if !retry.is_empty() {
        let mut pending = PENDING_STUB_ARMS.lock().unwrap_or_else(|e| e.into_inner());
        for id in retry {
            let request = (up as usize, id);
            if !pending.contains(&request) {
                crate::zone_alloc::kept_with(|| pending.push(request));
            }
        }
    }
}

impl Unit {
    pub(super) unsafe fn materialize_unfinal_stubs(&mut self, ids: &[u32]) -> Vec<u32> {
        let Some(threshold) = self.tier1.as_ref().map(|t| t.threshold) else { return Vec::new() };
        let mut retry = Vec::new();
        for &id in ids {
            if id as usize >= self.fns.len() { continue; }
            let rec = tier_rec(&self.slots, id);
            if (*rec.add(5)).load(Ordering::Acquire) & STORED_PARKED != 0 {
                continue;
            }
            if self.ensure_count_stub_for_final(id, false) && settle_unfinal(self, id, threshold) {
                self.propagate_aliases(id, SlotWord::of(&self.slots, id).load(Ordering::SeqCst));
                PGO_LOOP_UNFINALS.fetch_add(1, Ordering::Relaxed);
                tier_charge(rec, (threshold / LOOP_CHUNK_DIV).max(1));
                continue;
            }
            let f = &self.fns[id as usize];
            let st = (*rec.add(3)).load(Ordering::Acquire);
            if f.is_compiled() && f.code != 0 && f.alias_of().is_none()
                && !matches!(*f.key(), FnKey::Ctfe(_)) && self.forward_of(id).is_none()
                && SlotWord::of(&self.slots, id).load(Ordering::SeqCst) == f.code
                && (st == T_FINAL || is_unfinal_tok(st))
                && ((*rec.add(2)).load(Ordering::Acquire) == 0 || (*rec.add(1)).load(Ordering::Acquire) != f.code)
            {
                retry.push(id);
            }
        }
        retry
    }
}

/// SETTLE-TIER (GAPX7): the settled state of lukewarm code. Code that runs every frame but under
/// the O3 threshold stayed in baseline code behind its count stub forever: the settled x64 race ran
/// ~7% of its UI cycles in baseline code and ~5% in count stubs (~20% of its front-end stalls;
/// GAPX6). Once tiering is quiet (no O3 push or install for SETTLE_QUIET_NS, no queued O3 / O2
/// build, no open counted window; a game's trickle of first compiles does not count), the first O3
/// worker opens a SETTLE_WINDOW_NS counting window (settle_checkpoint) and at its end sweeps the
/// counting slots: every slot whose cost rate in the window shows it running regularly (at least
/// the O3 threshold's rate / settle_div()) gets its O2 build when it runs baseline code (stored like
/// every O2 build: record_o2), and once at its final code its tier decision is final (T_FINAL): the
/// count stub goes out of the slot, its calls go straight to the code and pay no counting. Rounds
/// repeat until one has nothing to build ("final": time to final performance, `--verbose`). No
/// timer runs afterwards; the first O3 worker's idle poll only reads counters. Phase changes:
/// SETTLE_NEW_CODE first compiles since the settle or a live patch re-arm every final slot (a new
/// window, then a sweep), and so does SETTLE_REARM_NS of program time for the slots this run made
/// final; a decision an earlier run stored (STORED_FINAL) counts again then at a raised bar
/// (STORED_RECOUNT: only a real rise reopens it) and is final again at the sweep; a final slot's
/// own loop that reaches the O3 threshold's rate re-arms that slot at once (rt_loop_hot). Nothing
/// here is stored:
/// a warm start links the O2 entries and settles again, without builds.
/// RELAX_SETTLE_DIV=<n>: the running bar (default 256).
pub(super) const T_FINAL: u64 = 4;

pub(super) const SETTLE_QUIET_NS: u64 = 350_000_000;

/// a counting window's length before the sweep reads its costs: long enough for a rate
/// (SETTLE_RATE_MIN_NS, settle_sweep), a half-life of the cost's decay
pub(super) const SETTLE_WINDOW_NS: u64 = 1_000_000_000;

/// the first window of a periodic re-arm (SETTLE_REARM_NS): two half-lives, which a stored
/// decision's recount (STORED_RISE) reads its rise over
pub(super) const SETTLE_PERIODIC_WINDOW_NS: u64 = 4_000_000_000;

/// the first settle window opens this long after the first present (its checkpoint at once, not
/// after SETTLE_QUIET_NS): by the time the startup's O3 and PGO work drains, it has run its length
pub(super) const SETTLE_EAGER_DELAY_NS: u64 = 250_000_000;

/// the eager window's longest span to its sweep: a longer one ran through the startup's burst,
/// whose one-off calls read as running; the window opens again on the quiet program (settle_step)
/// (above SETTLE_WINDOW_NS + the queue's W0 idle: a clean window that ends just as the workers
/// idle is not opened again)
pub(super) const SETTLE_EAGER_SPAN_NS: u64 = 2_500_000_000;

/// a slot's span since its last cost check that the sweep reads as a rate (spent / span); a
/// shorter one is read by its decayed cost (settle_sweep)
pub(super) const SETTLE_RATE_MIN_NS: u64 = 500_000_000;

pub(super) const SETTLE_REARM_NS: u64 = 64_000_000_000;

/// first compiles (new code reached) since the settle that re-arm the final slots
pub(super) const SETTLE_NEW_CODE: u64 = 64;

/// sweep rounds per epoch (each O2 round normally needs one more round to make its slots final)
pub(super) const SETTLE_ROUNDS: u32 = 4;

/// baseline code this short (bytes) is a trivial leaf, near what O2 makes of it: the sweep makes it
/// final with no O2 build
pub(super) const SETTLE_TRIVIAL_CODE_LEN: u32 = 48;

pub(super) struct SettleTier {
    pub(super) seen: [u64; 2],
    /// first compiles and the patch epoch when the epoch went final
    pub(super) at_final: [u64; 2],
    pub(super) quiet_since: u64,
    /// the open counting window's start (settle_checkpoint), 0: none open
    pub(super) window_at: u64,
    /// final since (tier_clock), 0 while counting
    pub(super) final_at: u64,
    pub(super) rounds: u32,
    pub(super) epoch: u32,
}

/// What a settle waits out: O3 queue pushes and installs (O2 builds are the settle's own work).
pub(super) fn settle_activity() -> [u64; 2] {
    [TIER_PUSHES.load(Ordering::Relaxed), TIER1_INSTALLS.load(Ordering::Relaxed)]
}

/// What a settle tick does (settle_step).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettleStep {
    Wait,
    /// a window opens: every counting slot's cost is checked in (settle_checkpoint). `eager`: the
    /// run's first, opened before the startup's tiering drained
    Checkpoint { eager: bool },
    /// the window is over: the sweep's round (rounds counted, the window closed)
    Sweep,
}

/// One tick of an epoch not final yet, at `now` (tier_clock): `drained`, no O3 / O2 build pending
/// or running and no counted window open; `eager_due`, SETTLE_EAGER_DELAY_NS past the first
/// present (or none will come). The run's first window (epoch 0, round 0) opens eagerly, while the
/// startup's O3 and PGO work still runs, and is kept through that drain: the sweep follows the
/// quiet (SETTLE_QUIET_NS) at once -- unless the drain took longer than SETTLE_EAGER_SPAN_NS: then
/// the eager window spanned the startup's burst (every slot that ran once in it read as running,
/// a large app's cold start: 14k slots), and a window opens again on the quiet program, the
/// sweep a SETTLE_WINDOW_NS after it. Every later window opens on a quiet, drained program (the
/// rates are measured over it: a burst long ago is no rate now) and closes when tiering moves;
/// it lasts SETTLE_WINDOW_NS (a periodic epoch's first, SETTLE_PERIODIC_WINDOW_NS).
pub(super) fn settle_step(st: &mut SettleTier, now: u64, drained: bool, eager_due: bool) -> SettleStep {
    let first_round = st.epoch == 0 && st.rounds == 0;
    if first_round && st.window_at == 0 && eager_due {
        st.window_at = now.max(1);
        return SettleStep::Checkpoint { eager: true };
    }
    if now.saturating_sub(st.quiet_since) < SETTLE_QUIET_NS || !drained {
        if !first_round {
            st.window_at = 0;
        }
        return SettleStep::Wait;
    }
    // (the run's first window, a burst long: opened again on the quiet program, its span
    // SETTLE_WINDOW_NS from here, under SETTLE_EAGER_SPAN_NS: never opened again unless a burst
    // after it holds the sweep back that long again)
    if st.window_at == 0 || first_round && now.saturating_sub(st.window_at) > SETTLE_EAGER_SPAN_NS {
        st.window_at = now.max(1);
        return SettleStep::Checkpoint { eager: false };
    }
    // (at_final[0] while not final: the epoch is a periodic look's)
    let window_ns = if st.rounds == 0 && st.at_final[0] != 0 { SETTLE_PERIODIC_WINDOW_NS } else { SETTLE_WINDOW_NS };
    if now.saturating_sub(st.window_at) < window_ns {
        return SettleStep::Wait;
    }
    st.window_at = 0;
    st.rounds += 1;
    SettleStep::Sweep
}

/// The first O3 worker's poll (no lock held): the settle state machine (SETTLE-TIER above).
pub(super) fn settle_tier_tick() {
    if TIER_STOP.load(Ordering::SeqCst) {
        return;
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() || !BASE.lock().unwrap_or_else(|e| e.into_inner()).released {
        return;
    }
    let (now, wall) = tier_clocks();
    let mut st = SETTLE_TIER.lock().unwrap_or_else(|e| e.into_inner());
    let act = settle_activity();
    let moved = act != st.seen;
    if moved {
        st.seen = act;
        st.quiet_since = now;
    }
    if st.final_at != 0 {
        // a phase change (much new code reached, a patch) or the periodic look: the final slots
        // count again
        let (code, patch) = (demand_compiled(), PATCH_EPOCH.load(Ordering::Relaxed));
        let why = if patch != st.at_final[1] {
            Some("patch")
        } else if code >= st.at_final[0] + SETTLE_NEW_CODE {
            Some("new code")
        } else if now.saturating_sub(st.final_at) >= SETTLE_REARM_NS {
            Some("periodic")
        } else {
            None
        };
        if let Some(why) = why {
            st.final_at = 0;
            st.rounds = 0;
            st.window_at = 0;
            st.epoch += 1;
            // (unused while not final, `at_final[0]` says the epoch is a periodic look: its first
            // window is SETTLE_PERIODIC_WINDOW_NS; set again when it goes final)
            st.at_final = [u64::from(why == "periodic"), 0];
            drop(st);
            if FINAL_SLOTS.load(Ordering::Relaxed) != 0 {
                let (n, recounted, kept) = owner::publish(|| unsafe { settle_rearm_all(up, why != "patch") });
                if settle_trace() {
                    eprintln!("relax settle-tier: re-armed {} final slots ({}) at t={:.1} s, {} final by a stored verdict recounted, {} kept", n, why, wall_ns() as f64 / 1e9, recounted, kept);
                }
            }
        }
        return;
    }
    // quiet, and the queues drained: no O3 / O2 build pending or running, no counted window open
    // (read only once quiet: settle_step waits either way before). Verified O1 rebuilds are not
    // waited for: they trickle on in the background, and they change no slot's tier.
    let drained = now.saturating_sub(st.quiet_since) >= SETTLE_QUIET_NS && {
        queue::o2_non_verified_pending() == 0 && TIER_INBOX.is_empty() && !pgo_counting() && queue::counts()[2] == 0
            && TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    };
    let eager_due = settle_eager_due(wall);
    match settle_step(&mut st, now, drained, eager_due) {
        SettleStep::Wait => return,
        SettleStep::Checkpoint { eager } => {
            drop(st);
            let ckpt = owner::publish(|| unsafe { settle_checkpoint(up) });
            // (the window measured from its checkpoint's own time)
            let mut st = SETTLE_TIER.lock().unwrap_or_else(|e| e.into_inner());
            if ckpt != 0 && st.window_at != 0 && (!eager || st.epoch == 0 && st.rounds == 0) {
                st.window_at = ckpt.max(1);
            }
            return;
        }
        SettleStep::Sweep => {}
    }
    let (round, epoch) = (st.rounds, st.epoch);
    drop(st);
    let (running, queued, finalized) = owner::publish(|| unsafe { settle_sweep(up) });
    let mut st = SETTLE_TIER.lock().unwrap_or_else(|e| e.into_inner());
    if queued == 0 || st.rounds >= SETTLE_ROUNDS {
        st.final_at = tier_clock().max(1);
        st.at_final = [demand_compiled(), PATCH_EPOCH.load(Ordering::Relaxed)];
    }
    if settle_trace() {
        eprintln!("relax settle-tier: epoch {} round {} at t={:.1} s: {} running slots, {} O2 builds queued, {} made final ({} final in all){}", epoch, round, wall_ns() as f64 / 1e9, running, queued, finalized, FINAL_SLOTS.load(Ordering::Relaxed), if st.final_at != 0 { " -- final" } else { "" });
        let r: Vec<u64> = SETTLE_ENTRY_RANKS.iter().map(|x| x.load(Ordering::Relaxed)).collect();
        eprintln!("relax settle-tier: O2 builds so far by stored entry (no key/none/baseline/O1/O2/O3): {:?}; {}", r, o2_drop_census());
        let c: Vec<u64> = RECOUNTS.iter().map(|x| x.load(Ordering::Relaxed)).collect();
        eprintln!("relax settle-tier: stored decisions recounted {}, reopened {}, final again {}", c[0], c[1], c[2]);
    }
}

/// A settle window opens (owner, unit lock): every counting slot's cost so far is checked in (its
/// decayed cost and the time recorded, the budget refilled, as a cost check under the threshold
/// does), so what it spends next is its rate in the window. A slot over the threshold is left to
/// its next call (rt_hot queues it). The tier_clock time it checked them in at (0: no tiering).
pub(super) unsafe fn settle_checkpoint(up: *mut Unit) -> u64 {
    let u = &*up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return 0 };
    let (now, wall) = tier_clocks();
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) == T_COUNTING {
            let _ = tier_check(rec, threshold, now, wall);
        }
    }
    now
}

pub(super) fn settle_eager_due(wall: u64) -> bool {
    let fp = FIRST_PRESENT_NS.load(Ordering::Acquire);
    fp == 0 || !crate::postframe::image_window_open() && wall.saturating_sub(fp) >= SETTLE_EAGER_DELAY_NS
}

/// One settle round at the end of its window (owner, unit lock): (running slots, O2 builds
/// queued, slots made final). Running: a cost rate since the window's checkpoint (or the slot's
/// last cost check in it) of at least the O3 threshold's rate / settle_div().
pub(super) unsafe fn settle_sweep(up: *mut Unit) -> (u64, u64, u64) {
    let _active = SettleSweepGuard::enter();
    let u = &*up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return (0, 0, 0) };
    let bar = (threshold / settle_div()).max(1);
    // units per second at the bar (a steady rate r converges on r x half-life / ln 2)
    let bar_rate = bar as f64 * std::f64::consts::LN_2 / (COST_HALF_LIFE_NS / 1e9);
    let now = tier_clock();
    let running_now = |rec: *const AtomicU64| -> bool {
        let (cost, spent) = tier_cost_now(rec, threshold, now);
        let dt = now.saturating_sub((*rec.add(4)).load(Ordering::Relaxed));
        // (a check in the window's first second refilled the budget: too short a span for a rate)
        if dt >= SETTLE_RATE_MIN_NS { spent as f64 * 1e9 / dt as f64 >= bar_rate } else { cost >= bar }
    };
    let (mut running, mut queued, mut finalized) = (0, 0, 0);
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_COUNTING || u.frequency_profiles.contains_key(&id) {
            continue;
        }
        // a stored decision's recount that did not rise to its bar: final again, its marks kept
        if (*rec.add(5)).load(Ordering::Relaxed) & STORED_RECOUNT != 0 {
            settle_recount_end(u, id);
            continue;
        }
        if !running_now(rec) {
            continue;
        }
        running += 1;
        // baseline code that keeps running: its O2 build first (its install re-arms the count
        // stub for the O2 code: rearm_counter); the next round makes it final. A trivial leaf
        // or a warm baseline still confirming its heat is final at once. Keep the latter's
        // baseline flag so it can tier up when rearmed.
        let unconfirmed_warm = (*rec.add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK != 0;
        if !unconfirmed_warm && u.fns[id as usize].code_len > SETTLE_TRIVIAL_CODE_LEN
            && u.fns[id as usize].swap_base_code(false, Ordering::Relaxed) && o2_base(up, id)
        {
            queued += 1;
            // (trace: the stored entry of a slot that ran baseline code -- an O2 entry here means
            // an earlier session's O2 build was stored but not linked)
            if settle_trace() {
                if let Some(mut c) = (&mut *up).cache.take() {
                    let r = c.slot_entry_rank(&*up, id);
                    (&mut *up).cache = Some(c);
                    let k = match r { None => 0, Some(None) => 1, Some(Some(t)) => 2 + (t / 2).min(3) as usize };
                    SETTLE_ENTRY_RANKS[k].fetch_add(1, Ordering::Relaxed);
                }
            }
            continue;
        }
        if settle_final(u, id) {
            finalized += 1;
        }
    }
    (running, queued, finalized)
}

/// Slot `id` (counting) gets final: its count stub out of the slot (calls go to its code), and
/// its SPCS aliases' words go straight to that code (they ran through its thunk while it counted:
/// Unit::alias_word). Unit lock held (owner): the alias index is the owner's.
pub(super) unsafe fn settle_final(u: &Unit, id: u32) -> bool {
    if u.immutable_dispatch() && u.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return false; }
    let rec = tier_rec(&u.slots, id);
    if (*rec.add(3)).compare_exchange(T_COUNTING, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    let now = tier_clock();
    (*rec.add(4)).store(now, Ordering::Relaxed);
    (*rec.add(7)).store(now, Ordering::Relaxed);
    let code = (*rec.add(1)).load(Ordering::Acquire);
    let stub = (*rec.add(2)).load(Ordering::Acquire);
    let s = SlotWord::of(&u.slots, id);
    let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
    (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
    u.propagate_aliases(id, s.load(Ordering::SeqCst));
    true
}

/// Slot `id` (counting) runs code linked from the cache: its tier starts from the decision an
/// earlier run stored for that code (Cache::tier_verdict), not one made again from this run's
/// start -- a warm launch's faster code crossed the O3 bar where the run that stored it had not,
/// and its counted builds parked them again (a large app's warm start: ~150 slots, the launch never settled).
/// Parked: final, its loops included (STORED_PARKED). Neither queued nor parked (it counted and
/// never turned hot): final. Queued (and no verdict since): it counts as this run's code does,
/// and this run's counts queue it. (Queued at link, every slot an earlier run had queued was built
/// whether this run ran it or not: a short process -- a test -- ends before that backlog is built,
/// so each launch queued the backlogs of all before it, and the compiler's test children waited
/// behind them for their own builds, 11-07.) Baseline code without a parked verdict counts on: it
/// gets its O2 build by running (base_running, the settle sweep), and that install applies the
/// verdict. Final code counts again when the settled state re-arms for a patch or new code
/// (settle_tier_tick; its periodic look recounts it at a raised bar, parked leaves it final:
/// STORED_FINAL), and without a parked verdict when one of its loops turns hot (rt_loop_hot).
/// Unit lock held.
pub(super) unsafe fn stored_tier_verdict(u: &Unit, id: u32, v: crate::cache::TierVerdict, base: bool) {
    use crate::cache::TierVerdict;
    if u.immutable_dispatch() { return; }
    let is_twin = matches!(*u.fns[id as usize].key(), FnKey::Plain(_));
    let marks = match v {
        TierVerdict::Parked => STORED_PARKED | STORED_FINAL,
        TierVerdict::None if !base || is_twin => STORED_FINAL,
        // Queued baseline and optimised code confirm this run's heat.
        _ => return,
    };
    let w5 = &*tier_rec(&u.slots, id).add(5);
    w5.fetch_or(marks, Ordering::Relaxed);
    if !settle_final(u, id) {
        w5.fetch_and(!marks, Ordering::Relaxed);
    }
}

/// A final slot counts again from nothing (no lock: atomics only, rt_loop_hot too). False: it was
/// not final. A slot whose word is not its counted code (other code installed while final) is
/// left to settle_rearm_all, which makes it a stub.
pub(super) unsafe fn settle_unfinal(u: &Unit, id: u32, threshold: u64) -> bool {
    let rec = tier_rec(&u.slots, id);
    let stub = (*rec.add(2)).load(Ordering::SeqCst);
    if stub == 0 { return false; }
    let tok = next_unfinal_tok();
    debug_assert!(is_unfinal_tok(tok));
    if (*rec.add(3)).compare_exchange(T_FINAL, tok, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    // Re-verify `rec[2]` after claiming `T_FINAL -> tok` (Ruling 3 O3Baseline T_FINAL handoff
    // and live-patch stale-stub invalidation).
    if (*rec.add(2)).load(Ordering::SeqCst) != stub {
        let _ = (*rec.add(3)).compare_exchange(tok, T_FINAL, Ordering::SeqCst, Ordering::SeqCst);
        return false;
    }
    let code = (*rec.add(1)).load(Ordering::Acquire);
    let s = SlotWord::of(&u.slots, id);
    if s.load(Ordering::SeqCst) != code || (*rec.add(3)).load(Ordering::SeqCst) != tok {
        let _ = (*rec.add(3)).compare_exchange(tok, T_FINAL, Ordering::SeqCst, Ordering::SeqCst);
        return false;
    }
    let (now, wall) = tier_clocks();
    tier_count_fresh(rec, threshold, now, wall);
    if s.compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        let _ = (*rec.add(3)).compare_exchange(tok, T_FINAL, Ordering::SeqCst, Ordering::SeqCst);
        return false;
    }
    (*rec.add(5)).fetch_and(!(STORED_PARKED | STORED_FINAL), Ordering::Relaxed);
    if (*rec.add(3)).compare_exchange(tok, T_COUNTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        // Owner path (`arm_after_patch` / `rearm_sandbox_counter`) invalidated `tok` after
        // `s.CAS(code, stub)`; strip our stale `stub` if still present (no-op if overwritten).
        let _ = s.compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
        return false;
    }
    FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
    true
}

/// A slot final by a stored verdict counts again for the periodic look (settle_rearm_all), its
/// marks kept and its bar raised (STORED_RECOUNT). False, and it stays final: not final, or other
/// code is in its slot than the code it counted.
pub(super) unsafe fn settle_recount(u: &Unit, id: u32, threshold: u64, now: u64, wall: u64) -> bool {
    let rec = tier_rec(&u.slots, id);
    let code = (*rec.add(1)).load(Ordering::Acquire);
    let stub = (*rec.add(2)).load(Ordering::Acquire);
    if stub == 0 || SlotWord::of(&u.slots, id).load(Ordering::SeqCst) != code {
        return false;
    }
    if (*rec.add(3)).compare_exchange(T_FINAL, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    (*rec.add(5)).fetch_or(STORED_RECOUNT, Ordering::Relaxed);
    tier_count_fresh(rec, threshold, now, wall);
    let _ = SlotWord::of(&u.slots, id).compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst);
    (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
    FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
    RECOUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// A stored decision's recount ends under its bar (settle_sweep): final again, its marks kept.
pub(super) unsafe fn settle_recount_end(u: &Unit, id: u32) -> bool {
    if !settle_final(u, id) {
        return false;
    }
    (*tier_rec(&u.slots, id).add(5)).fetch_and(!STORED_RECOUNT, Ordering::Relaxed);
    RECOUNTS[2].fetch_add(1, Ordering::Relaxed);
    true
}

/// Every final slot is reconsidered (owner, unit lock). Unless a patch invalidated it, one final
/// by a verdict an earlier run stored (STORED_FINAL) counts again at a raised bar instead
/// (settle_recount), and one parked by it stays final: time alone does not reopen a stored
/// decision, which made a warm session re-decide its tiers at the same second every launch and
/// build a few dozen O3s with their cascades then (a heard run's sound fell to x0.91); a rise in
/// its rate does. The numbers re-armed, recounted and kept.
pub(super) unsafe fn settle_rearm_all(up: *mut Unit, keep_stored: bool) -> (u64, u64, u64) {
    let u = &mut *up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return (0, 0, 0) };
    let (mut n, mut recounted, mut kept) = (0, 0, 0);
    let mut missing_stored = Vec::new();
    let mut missing_unfinal = Vec::new();
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_FINAL {
            continue;
        }
        let w5 = (*rec.add(5)).load(Ordering::Relaxed);
        let stub = (*rec.add(2)).load(Ordering::Acquire);
        if keep_stored && w5 & STORED_FINAL != 0 {
            if w5 & STORED_PARKED == 0 && stub == 0 {
                missing_stored.push(id);
            }
        } else if stub == 0 || (*rec.add(1)).load(Ordering::Acquire) != SlotWord::of(&u.slots, id).load(Ordering::SeqCst) {
            missing_unfinal.push(id);
        }
    }
    if !missing_stored.is_empty() {
        u.materialize_final_stubs_batch(&missing_stored, true);
    }
    if !missing_unfinal.is_empty() {
        u.materialize_final_stubs_batch(&missing_unfinal, false);
    }
    let (now, wall) = tier_clocks();
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_FINAL {
            continue;
        }
        let w5 = (*rec.add(5)).load(Ordering::Relaxed);
        if keep_stored && w5 & STORED_FINAL != 0 {
            if w5 & STORED_PARKED == 0 && settle_recount(u, id, threshold, now, wall) {
                // (its aliases count with it again, through its thunk)
                u.propagate_aliases(id, SlotWord::of(&u.slots, id).load(Ordering::SeqCst));
                recounted += 1;
            } else {
                kept += 1;
            }
            continue;
        }
        if !settle_unfinal(u, id, threshold) {
            continue;
        }
        n += 1;
        u.propagate_aliases(id, SlotWord::of(&u.slots, id).load(Ordering::SeqCst));
    }
    (n, recounted, kept)
}

/// The startup released its workers (after the first present): the baseline slots sampled so far
/// get their O2 builds, and the twins linked so far ask for their bases. Unit lock held.
pub(super) unsafe fn release_base(up: *mut Unit) {
    if !(*up).hydrate.is_ready() { return; }
    let (hit, twins) = {
        let mut g = BASE.lock().unwrap_or_else(|e| e.into_inner());
        g.released = true;
        (std::mem::take(&mut g.hit), std::mem::take(&mut g.twins))
    };
    for (unit, id) in hit {
        if unit == up as usize {
            o2_base(up, id);
        }
    }
    for (unit, t, o3) in twins {
        if unit == up as usize {
            twin_stored(up, t, o3);
        }
    }
}

/// Queues baseline slot `id` for its O2 build (once; not glue or sandbox twins, as o2_hot).
/// True: queued now.
pub(super) unsafe fn o2_base(up: *mut Unit, id: u32) -> bool {
    o2_base_as(up, id, queue::O2Kind::Base)
}

/// `o2_base` of a twin's base (`queue::O2Kind::TwinBase`: nothing calls it until it links).
pub(super) unsafe fn o2_twin_base(up: *mut Unit, id: u32) -> bool {
    o2_base_as(up, id, queue::O2Kind::TwinBase)
}

pub(super) unsafe fn o2_base_as(up: *mut Unit, id: u32, kind: queue::O2Kind) -> bool {
    if !queue::takes_jobs() { return false; }
    let u = &*up;
    if (id as usize) < u.fns.len() && u.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return false; }
    if (id as usize) >= u.fns.len() || matches!(*u.fns[id as usize].key(), FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || u.cache.is_none() {
        return false;
    }
    {
        let mut seen = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_with(Default::default).insert((up as usize, id)) {
            return false;
        }
    }
    u.fns[id as usize].set_hot_hint(true, Ordering::Relaxed);
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O2_QUEUED, 0, 0, 0);
    queue::o2(up as usize, id, kind, wall_ns());
    true
}

pub(super) unsafe fn o1v_enqueue(up: *mut Unit, id: u32, inlined: bool) -> bool {
    let u = &*up;
    if (id as usize) >= u.fns.len() || matches!(*u.fns[id as usize].key(), FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || u.cache.is_none() {
        return false;
    }
    if u.fns[id as usize].is_o3_baseline(Ordering::Acquire) { return false; }
    let provisional = inline_body(&u.fns[id as usize]).is_some_and(|r| !r.pending.is_empty());
    if !provisional && installed_o2(u, id) {
        return false;
    }
    if O1V_SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&(up as usize, id))) {
        return false;
    }
    if inlined && !provisional {
        let u = &mut *up;
        let skip = u.cache.take().is_some_and(|mut c| {
            let r = c.slot_entry_rank(u, id);
            u.cache = Some(c);
            r.is_none_or(|r| r.is_some())
        });
        if skip {
            return false;
        }
    }
    {
        let mut seen = O1V_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !crate::zone_alloc::kept_with(|| seen.get_or_insert_with(Default::default).insert((up as usize, id))) {
            return false;
        }
    }
    if inlined {
        crate::zone_alloc::kept_with(|| O1V_STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id)));
    }
    crate::cache::warm_count::add(if inlined { crate::cache::warm_count::O1V_INLINED } else { crate::cache::warm_count::O1V_LATE }, 1);
    queue::o2(up as usize, id, queue::O2Kind::Verified, wall_ns());
    true
}

/// The uncompiled base slot `target` names when its SPEC-V twin ran in its place this session.
pub(super) fn uncompiled_twin_callee_reached(u: &Unit, target: relax_backend::rir::Reloc) -> Option<u32> {
    use relax_backend::rir::Reloc;
    let c = match target {
        Reloc::Call(c) | Reloc::Body(c) | Reloc::Slot(c) => c,
        _ => return None,
    };
    if c as usize >= u.fns.len() || u.fns[c as usize].is_compiled() {
        return None;
    }
    let twin_ran = u.plain_twin_of(c).is_some_and(|t| {
        (t as usize) < u.fns.len()
            && (u.fns[t as usize].is_compiled() || u.fns[t as usize].meta().rir.is_some())
            && !u.cache.as_ref().is_some_and(|cache| cache.is_linked(t))
    });
    twin_ran.then_some(c)
}

/// The uncompiled slot `target` names for a background replacement (`O1v`, `O2`, or `O3`) of slot
/// `id`: either its SPEC-V twin ran in its place, or a direct call (`Call` / `Body`) names an
/// uncompiled callee (normal fn or drop glue) previously inlined into `hosts` (`id` itself if
/// compiled, `id`'s ran twin for `Borrow`, or a twin that ran for a wrapper newly inlined into
/// `id`). Never matches callees only inlined into unrelated slots (e.g. `prelink_startup`'s
/// startup image) or uninlined cold drop glue.
pub(super) fn uncompiled_replacement_callee_reached(
    u: &Unit,
    target: relax_backend::rir::Reloc,
    hosts: &[u32],
    stored: &std::cell::OnceCell<crate::fxhash::HashSet<u32>>,
) -> Option<u32> {
    if let Some(c) = uncompiled_twin_callee_reached(u, target) {
        return Some(c);
    }
    use relax_backend::rir::Reloc;
    let c = match target {
        Reloc::Call(c) | Reloc::Body(c) => c,
        _ => return None,
    };
    if c as usize >= u.fns.len() || u.fns[c as usize].is_compiled() {
        return None;
    }
    let copies = u.copies_of(c);
    if hosts.iter().any(|host| copies.binary_search(host).is_ok()) { return Some(c); }
    // A replacement may have just named an unbound identity in the old
    // body. Resolve the old hosts once on the first direct-call miss.
    if u.cache.is_none() { return None; }
    stored.get_or_init(|| {
        let identities = {
            let code = u.code.read().unwrap_or_else(|e| e.into_inner());
            hosts.iter().filter_map(|&host| code.inlined_at(u.fns[host as usize].code))
                .flatten().copied().filter(|c| c.as_ident().is_some()).collect::<Vec<_>>()
        };
        identities.into_iter().filter_map(|c| u.callee_slot(c)).collect()
    }).contains(&c).then_some(c)
}

/// Deduplicated uncompiled callees reached through a background replacement (`O1v`, `O2`, or `O3`)
/// of slot `id`. Collect before storing either the candidate RIRs or the replacement's own
/// inline edges, so only the code being replaced supplies reach evidence.
pub(super) fn collect_uncompiled_replacement_callees(
    u: &Unit,
    id: u32,
    inlined: impl IntoIterator<Item = u32>,
    relocs: &[relax_backend::rir::RelocAt],
) -> Vec<u32> {
    let mut hosts = Vec::new();
    let push_if_ran = |hosts: &mut Vec<u32>, s: u32, allow_rir: bool| {
        if (s as usize) < u.fns.len()
            && (u.fns[s as usize].is_compiled() || (allow_rir && u.fns[s as usize].meta().rir.is_some()))
            && !hosts.contains(&s)
        {
            hosts.push(s);
        }
    };
    push_if_ran(&mut hosts, id, false);
    if let Some(t) = u.plain_twin_of(id) {
        push_if_ran(&mut hosts, t, true);
    }
    for w in inlined {
        if let Some(tw) = u.plain_twin_of(w) {
            push_if_ran(&mut hosts, tw, true);
        }
    }
    let mut todo = Vec::new();
    let stored = std::cell::OnceCell::new();
    for r in relocs {
        let Some(c) = uncompiled_replacement_callee_reached(u, r.target, &hosts, &stored) else {
            continue;
        };
        if c == id || todo.contains(&c) {
            continue;
        }
        todo.push(c);
    }
    todo
}

/// SPEC-V: the own build of a base slot running its twin's code (borrow_build_enqueue; a unit
/// call, like o2_begin): the cache's entry linked when it has one (or code built ahead), else an
/// O2 build. None: linked, or nothing to do (it got code meanwhile).
pub(super) unsafe fn borrow_begin(up: *mut Unit, id: u32) -> Option<O2Work> {
    let u = &mut *up;
    let f = &u.fns[id as usize];
    if f.is_compiled() || !f.is_borrowed() {
        o2_noop(N_HAS_CODE);
        return None;
    }
    // A speculative link can predate the borrow and have linked the twin's entry.
    if f.meta().spec.as_ref().is_some_and(|s| !s.record) {
        let mut cache = u.cache.take();
        let own = cache.as_mut().is_some_and(|c| c.linked_from_own_entry(u, id));
        u.cache = cache;
        if !own {
            u.fns[id as usize].meta_mut().spec = None;
            u.reload_specs.remove(&id);
        }
    }
    let has_own = u.fns[id as usize].meta().spec.is_some() || {
        let mut cache = u.cache.take();
        let own = cache.as_mut().is_some_and(|c| c.has_stored_entry(u, id) || c.has_stored_alias(u, id));
        u.cache = cache;
        own
    };
    if has_own && ready_code_locked(up, id).is_some() {
        o2_noop(N_HAS_CODE);
        return None;
    }
    o2_begin(up, id)
}

/// A verified O1 rebuild's front (o1v_enqueue; a unit call, like o2_begin): None when it does not
/// apply (any more) -- the slot is not verified, has O3 code, an error, a build open, or its entry
/// is at O1 or above already.
pub(super) unsafe fn o1v_begin(up: *mut Unit, id: u32) -> Option<O2Work> {
    use crate::cache::warm_count as wc;
    let _census_context = (&*up).exec_context(false);
    let _cost = relax_codegen::fncost::Record::new(id, 0, "O1V");
    let t0 = cpu_ns();
    let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
    let dropped = || { wc::add(wc::O1V_DROPPED, 1); None };
    // (the repro hook holds the verdicts: the rebuild waits for their release, as a run whose
    // verdicts came in time builds it)
    if specv_held() {
        crate::zone_alloc::kept_with(|| O1V_HELD.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id)));
        return None;
    }
    if !(&*up).refresh_verified(id) {
        return dropped();
    }
    let f = &(&*up).fns[id as usize];
    // (an SPCS alias has no code of its own to rebuild: its exemplar's builds are its)
    if f.meta().build_err.is_some() || f.is_building() || matches!(*f.key(), FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || f.is_o3(Ordering::Relaxed) || f.alias_of().is_some() {
        return dropped();
    }
    // a lazy compile's back end for the slot is running: again later
    if f.is_inflight(Ordering::Acquire) {
        queue::o2(up as usize, id, queue::O2Kind::Verified, wall_ns());
        return None;
    }
    let provisional = inline_body(f).is_some_and(|r| !r.pending.is_empty());
    if !provisional && installed_o2(&*up, id) {
        return dropped();
    }
    let rank = {
        let u = &mut *up;
        let Some(mut cache) = u.cache.take() else { return dropped() };
        let r = cache.slot_entry_rank(u, id);
        u.cache = Some(cache);
        r
    };
    // no storable key, or the entry is verified code at O1 or above already, provisional or not
    // (a linked provisional entry starts nothing; a standalone entry's slot: any entry) -- unless
    // the slot's body is provisional (complete_provisional: its completion is what its callers'
    // completions wait for, whatever its entry)
    let standalone = O1V_STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&(up as usize, id)));
    // a cold slot's late verdict (o1v_base): verified baseline code, its entry at complete baseline
    // (a complete baseline entry or above: nothing to do)
    let base = o1v_base(up, id, standalone, provisional);
    if !provisional && rank.is_none_or(|r| r.is_some_and(|t| (t | 1) >= crate::cache::RANK_O1 || standalone || base && t >= crate::cache::RANK_BASE)) {
        return dropped();
    }
    let u = &*up;
    let f = &u.fns[id as usize];
    // Reuse an already-complete verified Normal body (standalone inlinee or upgraded slot).
    let ready_rir = (!base && !provisional).then(|| {
        f.meta().rir.as_ref().filter(|r| {
            !r.baseline
                && !r.full
                && !r.plain_calls
                && r.pending.is_empty()
                && r.withheld_noalias.is_empty()
                && !(!f.is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(id).is_some())
        }).cloned()
    }).flatten();
    let (prep, skip_opt) = if let Some(rir) = ready_rir {
        (Prep {
            func: (*rir).clone(),
            cfg: u.opt,
            callees: Vec::new(),
            ro: None,
            relayout: false,
            name: f.name().to_string(),
            deferred: Vec::new(),
            facts: Vec::new(),
        }, true)
    } else {
        // Reuse a baseline lowering only when it already reflects the slot's verdict.
        let lowered = f.meta().rir.as_ref().filter(|r| r.baseline && !r.plain_calls && !(!f.is_d3_lowered(Ordering::Relaxed) && u.disjoint_checks(id).is_some())).and_then(|_| f.meta().lowering.as_deref().cloned());
        if begin_build(up, id).is_err() {
            return dropped();
        }
        let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
        let mode = if base { RirMode::Baseline } else { RirMode::Normal };
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, lowered, mode)));
        if r.is_err() {
            let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
            for (unit, x) in open.into_iter().rev() {
                end_build(unit as *mut Unit, x);
            }
        }
        end_build(up, id);
        let prep = match r {
            Ok(Ok((p, _))) if base || !p.func.baseline => p,
            Ok(Err(e)) if e == YIELDED => return None,
            Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
            _ => return dropped(),
        };
        (prep, false)
    };
    let u = &*up;
    let session = (*std::ptr::addr_of!(u.prog.session)).clone();
    let e = &u.env;
    // (its code is O1 code, the slot's entry at O1: the register allocation of an O1 build, not
    // the O2 worker's)
    let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: !TIER1_ENABLED.load(Ordering::Relaxed), syms: e.syms, sym_class: e.sym_class, near: e.near };
    let (fold, layout) = (u.opt.fold, u.opt.layout);
    let lc = loop_syms(u, id);
    Some(O2Work { id, version: u.immutable_dispatch().then(|| u.fns[id as usize].version), capture_unit: u.wasm_export_id, prep, epoch, snapshot: false, o1: true, skip_opt, kind: queue::O2Kind::Verified, session, env, fold, layout, lc, t0 })
}

/// A verified O1 rebuild of slot `id` builds verified baseline code (RirMode::Baseline: its
/// verdict's `noalias` facts and direct calls, no inline tree, no optimisation pipeline) when the
/// slot's late verdict is cold: no standalone request, provisional body, hot mark or upgrade,
/// and either unconfirmed warm heat or heat under the baseline O2 bar
/// (`slot_heat < threshold / BASE_O2_DIV`). Its entry is a complete baseline entry, which a warm
/// launch links as baseline code (note_base: an O2 build if it runs). Not over a body upgraded
/// already (o1v_upgraded). Unit lock held.
pub(super) unsafe fn o1v_base(up: *mut Unit, id: u32, standalone: bool, provisional: bool) -> bool {
    let u = &*up;
    if standalone || provisional || marked_hot(u, id) || o1v_upgraded(u, id) {
        return false;
    }
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return true };
    let rec = tier_rec(&u.slots, id);
    if (*rec.add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK != 0 {
        return true;
    }
    let (now, wall) = tier_clocks();
    slot_heat(u, id, threshold, now, wall).0 < (threshold / BASE_O2_DIV).max(1)
}

/// Slot `id`'s body is past baseline: its RIR is not upgradable (a caller's inlining upgraded it,
/// split_upgrade), or, its RIR evicted, a build of it inlined bodies (FactDeps, additive). Baseline
/// RIR stored over it would drop that body and its record would carry its inline deps.
fn o1v_upgraded(u: &Unit, id: u32) -> bool {
    u.fns[id as usize].meta().rir.as_ref().map_or(!u.direct_inlined_deps(id).is_empty(), |r| !upgradable(r))
}

/// The O2 worker: builds `#[relax(O2)]` fns at O2 at low priority, ahead of their first call
/// where it can (the marked callees of every O2 build are queued behind it) and over their O1
/// code otherwise. The program's threads never wait for it: a call before the O2 code is
/// installed runs O1 code compiled on demand as usual. Its code is the slot's ordinary cache
/// entry, so warm launches link O2 code at the first call.
pub(super) fn run_o2(unit: usize, id: u32, kind: queue::O2Kind) {
    let o1 = kind == queue::O2Kind::Verified;
    let borrowed = kind == queue::O2Kind::Borrow;
        let _job = compile_job();
        o2_offer_hottest();
        if !o1 {
            O2_TAKEN.fetch_add(1, Ordering::Relaxed);
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let live = || {
                let up = SPEC_UNIT.load(Ordering::Acquire);
                (!SPEC_STOP.load(Ordering::SeqCst) && !up.is_null() && up as usize == unit).then_some(up)
            };
            // a lazy compile's back end for the slot runs now: that build first (a wait here, off
            // the owner; the take never waits)
            let begin = match owner::publish(|| live().map(|up| ((&*up).fns[id as usize].is_inflight(Ordering::Acquire), (&*up).front.clone()))) {
                None => {
                    if !o1 {
                        o2_noop(N_ENDING);
                    }
                    None
                }
                Some((inflight, front)) => {
                    if inflight {
                        // (the flight's root: a back end the owner split off for the reach that no
                        // reach build took yet runs here, realtime_back_off_owner)
                        while let Some(root) = owner::publish(|| live().and_then(|up| (&*up).fns[id as usize].is_inflight(Ordering::Acquire).then(|| (&*up).flights.get(&id).map_or(u32::MAX, |f| f.root)))) {
                            if root != u32::MAX && live().is_some_and(|up| realtime_back_off_owner(up, root)) {
                                continue;
                            }
                            #[cfg(test)]
                            FLIGHT_SLEEPS.fetch_add(1, Ordering::SeqCst);
                            job_sleep(TIER1_POLL);
                        }
                    }
                    let _site = FrontSite::enter(if o1 { 2 } else if borrowed { 3 } else { 1 });
                    let hot = matches!(kind, queue::O2Kind::Normal | queue::O2Kind::Base);
                    let b = take_prefronted(&front, (!o1).then_some(id), || live().and_then(|up| if o1 { o1v_begin(up, id) } else if borrowed { borrow_begin(up, id) } else if hot && o2_superseded(up, id) {
                        o2_forget(up, id);
                        O2_SUPERSEDED.fetch_add(1, Ordering::Relaxed);
                        None
                    } else { o2_begin(up, id) }.map(|mut w| { w.kind = kind; (up, w) })));
                    if b.is_none() {
                        if o1 { crate::cache::warm_count::add(crate::cache::warm_count::O1V_DROPPED, 1) } else { o2_take_dropped(live().unwrap_or(std::ptr::null_mut()), id) }
                    }
                    b.flatten()
                }
            };
            if let Some((up, w)) = begin {
                o2_build_install(up, w);
            }
        }));
        if r.is_err() {
            if o1 { crate::cache::warm_count::add(crate::cache::warm_count::O1V_DROPPED, 1) } else { o2_drop(D_PANIC, std::ptr::null_mut(), id); }
        }
}

/// An O2 build's part on this thread: its code, then what that code calls that must have code
/// first (SPEC-V callees that ran inside twin code, a real-time slot's new callees), then the
/// install.
pub(super) unsafe fn o2_build_install(up: *mut Unit, w: O2Work) {
    count_linked_provisional_build(up, w.id, w.o1);
    let done = w.run();
    let mut rt = RtBuild::NONE;
    if let Ok(Ok((_, _, c))) = &done.built {
        if !matches!(done.kind, queue::O2Kind::TwinBase | queue::O2Kind::Verified) {
            prebuild_callees(up, &c.relocs, &[]);
        }
        rt = realtime_before_install(up, done.id, &c.relocs);
    }
    let cut = rt.cut;
    owner::publish(|| {
        let _rt = rt;
        o2_finish(up, done, cut)
    });
}

/// One O2 build, in three parts: its front (`o2_begin`, a unit call), the optimisation and code
/// generation off the unit (`O2Work::run`), the install (`o2_finish`, a unit call); nothing is marked in flight, so a program thread needing
/// one of these slots meanwhile builds it itself (O1) and never waits for this one.
/// Before the first present (snapshot): only slots whose front end a program thread already ran,
/// inlining only candidates that have RIR -- the lock is held just to copy RIR, never for type
/// checking or lowering -- installed but not recorded, and built again in full after the
/// present. After it (full): inline candidates' front ends run here, and the code is the slot's
/// cache entry, so warm launches link full O2 code at the first call.
pub(super) unsafe fn o2_begin(up: *mut Unit, id: u32) -> Option<O2Work> {
    let _census_context = (&*up).exec_context(false);
    let _cost = relax_codegen::fncost::Record::new(id, 0, "O2");
    let t0 = cpu_ns();
    let epoch = PATCH_EPOCH.load(Ordering::SeqCst);
    let snapshot = !past_startup();
    if !(&*up).refresh_verified(id) {
        await_verdict(id, Await::O2);
        o2_drop(D_VERDICT, up, id);
        return None;
    }
    let f = &(&*up).fns[id as usize];
    // O3 code installed: an O2 build after the present is still the slot's cache entry
    // (an SPCS alias has no code of its own to rebuild: its exemplar's builds are its)
    if f.meta().build_err.is_some() || matches!(*f.key(), FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || (snapshot && f.is_o3(Ordering::Relaxed)) || (&*up).forward_of(id).is_some() || f.alias_of().is_some() {
        o2_drop(D_KEY, up, id);
        return None;
    }
    if snapshot && (f.is_building() || f.is_inflight(Ordering::Acquire) || f.meta().rir.as_ref().map_or(true, |r| r.full || r.plain_calls)) {
        // no RIR to copy yet (or a build open, or SPEC-V: an unverified lowering that calls twins,
        // which is lowered again): its full build after the present
        crate::zone_alloc::kept_with(|| O2_LATER.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id)));
        o2_noop(N_REQUEUED);
        return None;
    }
    // a lazy compile's back end for the slot started since o2_thread looked: again later
    if (&*up).fns[id as usize].is_inflight(Ordering::Acquire) {
        crate::zone_alloc::kept_with(|| queue::o2(up as usize, id, queue::O2Kind::Normal, wall_ns()));
        o2_noop(N_REQUEUED);
        return None;
    }
    let f = &(&*up).fns[id as usize];
    // (SPEC-V: an unverified lowering that calls twins is lowered again, as verified code)
    let lowered = f.meta().rir.as_ref().filter(|r| !r.plain_calls).map(|r| (**r).clone());
    if begin_build(up, id).is_err() {
        o2_drop(D_BUILD_OPEN, up, id);
        return None;
    }
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    O2_BUILD.with(|c| c.set(true));
    O2_SNAPSHOT.with(|c| c.set(snapshot));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, lowered, RirMode::Normal)));
    O2_BUILD.with(|c| c.set(false));
    O2_SNAPSHOT.with(|c| c.set(false));
    if r.is_err() {
        let open: Vec<(usize, u32)> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for (unit, x) in open.into_iter().rev() {
            end_build(unit as *mut Unit, x);
        }
    }
    end_build(up, id);
    let prep = match r {
        Ok(Ok((p, _))) if p.func.full => p,
        // the process ends on another thread
        Ok(Err(e)) if e == YIELDED => {
            o2_noop(N_ENDING);
            return None;
        }
        Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
        _ => {
            o2_drop(D_FRONT, up, id);
            return None;
        }
    };
    let u = &*up;
    let session = u.session.clone();
    let e = &u.env;
    let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near };
    let (fold, layout) = (u.opt.fold, u.opt.layout);
    let lc = loop_syms(u, id);
    Some(O2Work { id, version: u.immutable_dispatch().then(|| u.fns[id as usize].version), capture_unit: u.wasm_export_id, prep, epoch, snapshot, o1: false, skip_opt: false, kind: queue::O2Kind::Normal, session, env, fold, layout, lc, t0 })
}

/// An O2 build's optimisation and code generation (no unit state).
pub(super) struct O2Work {
    pub(super) version: Option<u32>,
    pub(super) id: u32,
    pub(super) capture_unit: usize,
    pub(super) prep: Prep,
    pub(super) epoch: u64,
    pub(super) snapshot: bool,
    /// a verified O1 rebuild (o1v_begin), not an O2 build
    pub(super) o1: bool,
    /// The slot already holds this optimized, verified Normal RIR.
    pub(super) skip_opt: bool,
    pub(super) kind: queue::O2Kind,
    pub(super) session: std::sync::Arc<crate::Session>,
    pub(super) env: x64::Env,
    pub(super) fold: bool,
    pub(super) layout: bool,
    /// the code counts its loops (loop_syms)
    pub(super) lc: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>,
    pub(super) t0: u64,
}

pub(super) struct O2Done {
    pub(super) version: Option<u32>,
    pub(super) id: u32,
    pub(super) epoch: u64,
    pub(super) snapshot: bool,
    pub(super) o1: bool,
    pub(super) skip_store_rir: bool,
    pub(super) kind: queue::O2Kind,
    pub(super) t0: u64,
    pub(super) built: std::thread::Result<Result<(relax_backend::rir::Func, Vec<(u32, usize)>, x64::Compiled), String>>,
    pub(super) done: Vec<Deferred>,
}

impl O2Work {
    pub(super) fn run(self) -> O2Done {
        compile_checkpoint();
        let O2Work { id, version, capture_unit, prep, epoch, snapshot, o1, skip_opt, kind, session, env, fold, layout, lc, t0 } = self;
        let options = &session.options;
        let mut done: Vec<Deferred> = Vec::new();
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (func, inlined) = if skip_opt {
                (prep.func, Vec::new())
            } else {
                optimize_tree(options, id, prep, &mut done)?
            };
            compile_checkpoint();
            let cg = tier0_codegen_rir(options, &func, fold, layout);
            crate::wasm_export::capture(capture_unit, id, &cg);
            let cg = with_loop_counters(cg, lc);
            let _arena = crate::zone_alloc::job("O2 codegen", session.runtime.burst_arena);
            let c = copied_out(compile_for_slots(options, &cg, &env, None)?);
            Ok::<_, String>((func, inlined, c))
        }));
        O2Done { id, version, epoch, snapshot, o1, skip_store_rir: skip_opt, kind, t0, built, done }
    }
}

/// An O2 build's install (unit call): the inline candidates' RIR, the cache record, the code.
/// (`cut`: realtime_before_install did not finish the walk of the new code's references: dropped)
pub(super) unsafe fn o2_finish(up: *mut Unit, d: O2Done, cut: bool) {
    let O2Done { id, version, epoch, snapshot, o1, skip_store_rir, kind, t0, built, done } = d;
    use crate::cache::warm_count as wc;
    let dropped = move |why: usize| if o1 { wc::add(wc::O1V_DROPPED, 1) } else { o2_drop(why, up, id) };
    let stale = PATCH_EPOCH.load(Ordering::SeqCst) != epoch;
    let completion = o1 && COMPLETING.lock().unwrap_or_else(|e| e.into_inner()).as_mut().is_some_and(|s| s.remove(&(up as usize, id)));
    let store_done = move |done: Vec<Deferred>| {
        if !stale {
            // the inline candidates' RIR, where no program thread built it meanwhile
            for (c, r) in done {
                if let Ok((f, inl)) = r {
                    let x = &(&*up).fns[c as usize];
                    if x.meta().rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f)) && !x.is_building() && x.meta().build_err.is_none() {
                        store_rir(up, c, f, inl, 0, RIR_TIER_UP);
                    }
                }
            }
        }
    };
    let u = &*up;
    if u.fns[id as usize].is_o3_baseline(Ordering::Acquire)
        || version.is_some_and(|v| v != u.fns[id as usize].version
            || u.pool_incumbent(id).is_some_and(|old| old.capped || old.rank >= relax_pool_wire::TierRank::O2))
    {
        store_done(done);
        dropped(D_KEPT);
        return;
    }
    // (base: a cold slot's verified rebuild made baseline code, o1v_base)
    let (c, base, reached_callees) = match built {
        Ok(Ok((func, inlined, c))) if !stale && !cut && {
            let n = if relax_codegen::interp::blob::is_blob(&c.code) { c.code.len() } else { relax_backend::rir::split_unwind_info(&c.code).code_len };
            u.link_check(&c.code[..n], &c.relocs)
        } => {
            // a completion build that came out provisional again changes nothing: not stored,
            // recorded or installed (its pending slots counted by their state: PEND_WHY)
            if (completion || u.immutable_dispatch()) && !func.pending.is_empty() {
                store_done(done);
                PROVISIONAL_COUNT[5].fetch_add(1, Ordering::Relaxed);
                for &m in &func.pending {
                    PEND_WHY[pend_why(&*up, m)].fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            let base = o1 && func.baseline;
            // a verified baseline build (o1v_base) whose slot moved on while it built: O3 code
            // installed (its own entry), or its body upgraded (o1v_upgraded) -- built again, at O1
            if base {
                if u.fns[id as usize].is_o3(Ordering::Relaxed) {
                    store_done(done);
                    dropped(D_STALE);
                    return;
                }
                if o1v_upgraded(u, id) {
                    store_done(done);
                    queue::o2(up as usize, id, queue::O2Kind::Verified, wall_ns());
                    return;
                }
            }
            // Capture the old hosts before storing candidate RIRs or this slot's own inline edges.
            let wants_callees = if o1 {
                u.fns[id as usize].is_compiled()
            } else {
                !snapshot && kind != queue::O2Kind::TwinBase && u.cache.is_some()
            };
            let reached_callees = if wants_callees {
                let u = &mut *up;
                u.finish_link_walk();
                if skip_store_rir {
                    collect_uncompiled_replacement_callees(u, id, u.direct_inlined_deps(id).iter().copied(), &c.relocs)
                } else {
                    collect_uncompiled_replacement_callees(u, id, inlined.iter().map(|&(w, _)| w), &c.relocs)
                }
            } else {
                Vec::new()
            };
            store_done(done);
            if !skip_store_rir {
                // O3 starts from this RIR
                store_rir(up, id, func, inlined, 0, RIR_TIER_UP);
            }
            (c, base, reached_callees)
        }
        _ => {
            store_done(done);
            dropped(D_STALE);
            return;
        }
    };
    busy::count(busy::O2);
    let u = &mut *up;
    if u.immutable_dispatch() {
        // Immutable bodies never enter the legacy cache or its tier ledger.
        if o1 && !u.fns[id as usize].is_compiled() { return; }
    } else if o1 {
        wc::add(wc::O1V_BUILT, 1);
        // (O3 code installed meanwhile: its own entry; record_o1_verified never goes below it)
        // (encoded in the record batches, as every install's record is)
        if let Some(cache) = u.cache.take() {
            let p = cache.defer_record_as(u, id, &c.code, &c.relocs, &c.pc_map, c.used_features, crate::cache::RecKind::O1Up, None);
            u.cache = Some(cache);
            if let Some(p) = p {
                u.defer_cache_record(p);
            }
        }
        // A standalone build only supplies the entry. Its first call links it.
        if !u.fns[id as usize].is_compiled() {
            return;
        }
        // The replacement of live code may now call a reached helper directly.
        for callee in reached_callees {
            o1v_enqueue(up, callee, true);
        }
    } else if snapshot {
        crate::zone_alloc::kept_with(|| O2_LATER.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id)));
    } else if let Some(mut cache) = u.cache.take() {
        cache.note_retier_over(u, id, crate::cache::warm_count::RETIER_O2_OVER);
        let p = cache.defer_record_as(u, id, &c.code, &c.relocs, &c.pc_map, c.used_features, crate::cache::RecKind::O2, None);
        u.cache = Some(cache);
        if let Some(p) = p {
            u.defer_cache_record(p);
        }
        for callee in reached_callees {
            o1v_enqueue(up, callee, true);
        }
    }
    // an O3 build of the slot is running (queued with this one: tier1_thread's o2_hot): this install
    // would change the slot under it, and it would be dropped and built again (a large app's cold start:
    // 1.8k O3 builds dropped so) -- the O2 code stays the cache entry, the O3 code runs
    let o3_building = u.fns[id as usize].is_compiled() && TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
    // (PGO: counted code runs until its O3 build: the counts are of that code)
    let counted = u.frequency_profiles.contains_key(&id);
    if u.fns[id as usize].is_o3(Ordering::Relaxed) || o3_building || counted || u.fns[id as usize].is_instrumented(Ordering::Acquire) {
        if !o1 { o2_drop(D_KEPT, up, id); }
        return;
    }
    let first = !u.fns[id as usize].is_compiled();
    let len = c.code.len();
    let _as = code_as(CodeKind::new(if base { tier::BASELINE } else if o1 { tier::O1 } else { tier::O2 }, origin::FRESH));
    match u.install(id, &c.code, &c.relocs, c.pc_map, 0) {
        Ok(a) => {
            let twin_o3 = take_twin_o3_base(up, id);
            if first {
                u.arm_counter(id, a);
                if !twin_o3 && matches!(kind, queue::O2Kind::Borrow | queue::O2Kind::TwinBase) {
                    if let Some(v) = u.plain_twin_of(id)
                        .filter(|&t| !u.fns[t as usize].is_o3(Ordering::Relaxed))
                        .and_then(|t| u.cache.as_ref()?.tier_verdict(t))
                    {
                        stored_tier_verdict(u, id, v, base);
                    }
                }
            } else {
                // a slot still counting keeps counting into its O2 code (its count stub replaced
                // by this install, a hot slot counted again ran O2 for minutes: a large app's
                // reconcile, lane SETTLE)
                u.rearm_counter(id, a);
                // code linked from the cache that counted on (baseline: stored_tier_verdict) until
                // this build replaced it: now the verdict stored for the slot's code
                if !twin_o3 {
                    if let Some(v) = u.cache.as_ref().and_then(|c| c.tier_verdict(id)) {
                        stored_tier_verdict(u, id, v, base);
                    }
                }
            }
            // SPEC-V: the base of a twin that reached O3 (twin_base_build) goes on to its own O3
            // build now that it has code, as hot as its twin ran
            if twin_o3 {
                if let Some(t) = u.plain_twin_of(id) {
                    take_twin_heat(u, id, t);
                }
                queue_now(u, id, Q_MARKED, 0);
            }
            // (baseline code that keeps running gets its O2 build: base_running)
            if base {
                note_base(up, id);
            }
            if perf_map_on() {
                perf_map(a, len, &format!("{} [{}]", u.fns[id as usize].name(), if base { "base" } else if o1 { "O1" } else { "O2" }));
            }
            if o1 {
                return;
            }
            O2_STATS[0].fetch_add(1, Ordering::Relaxed);
            let dt = cpu_ns() - t0;
            O2_STATS[1].fetch_add(dt, Ordering::Relaxed);
            if o2_trace() {
                eprintln!("relax O2: {} installed{} ({}, {} bytes, {:.2} ms cpu)", u.fns[id as usize].name(), if first { " ahead of its first call" } else { " over O1" }, if snapshot { "snapshot" } else { "full, cached" }, len, dt as f64 / 1e6);
            }
        }
        Err(_) => dropped(D_INSTALL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_o1v_replacement_enqueues_only_twin_ran_bases_not_inlined_or_glue() {
        isolated_test!(base_o1v_replacement_enqueues_only_twin_ran_bases_not_inlined_or_glue);
        use crate::cache::{tests::open_test_cache, warm_count as wc, CacheCell};
        use relax_backend::rir::{Reloc, RelocAt, RelocKind};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("base_replacement", r#"#![no_std]
            #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
            struct S<'a>(&'a mut u32);
            impl Drop for S<'_> { fn drop(&mut self) { *self.0 = 7; } }
            struct BigDrop<'a>(S<'a>, S<'a>, S<'a>);
            #[inline(never)] pub fn other_host(x: u32) -> u32 { x ^ 1 }
            #[inline(never)] pub fn twinned(x: u32) -> u32 { x ^ 3 }
            #[inline(never)] pub fn inlined_into_caller(x: u32) -> u32 { x ^ 4 }
            #[inline(never)] pub fn inlined_elsewhere(x: u32) -> u32 { x ^ 5 }
            #[inline(never)] pub fn cold(x: u32) -> u32 { x ^ 9 }
            pub fn caller(x: u32) -> u32 {
                let (mut a, mut b, mut c) = (x, x + 1, x + 2);
                { let _d = BigDrop(S(&mut a), S(&mut b), S(&mut c)); }
                twinned(a) ^ inlined_into_caller(b) ^ inlined_elsewhere(c) ^ cold(x)
            }"#, &["caller", "other_host", "twinned", "inlined_into_caller", "inlined_elsewhere", "cold"], false);
        let [caller, other_host, twinned, inlined_into_caller, inlined_elsewhere, cold] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let root = std::env::temp_dir().join(format!("relax-base-replacement-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let up: *mut Unit = &mut *u;
        let (twin, work) = owner::call(owner::Class::Program, || unsafe {
            u.fns[caller as usize].set_compiled(true);
            u.fns[other_host as usize].set_compiled(true);
            u.fns[caller as usize].set_base_code(true, Ordering::Relaxed);
            let twin = u.plain_twin(twinned);
            build_rir_mode(up, twin, RirMode::Baseline).unwrap();
            insert_inlined_into(&mut *u, inlined_into_caller, caller);
            insert_inlined_into(&mut *u, inlined_elsewhere, other_host);
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(o1v_base(up, caller, false, false));
            (twin, o1v_begin(up, caller).expect("baseline verified build"))
        });
        assert!(work.o1 && work.prep.func.baseline);
        let done = work.run();
        let (func, _, code) = done.built.as_ref().unwrap().as_ref().unwrap();
        assert!(done.o1 && func.baseline);
        let calls: Vec<_> = code.relocs.iter().filter_map(|r| match r.target {
            Reloc::Call(c) | Reloc::Body(c) => Some(c),
            _ => None,
        }).collect();
        assert!([twinned, inlined_into_caller, inlined_elsewhere, cold].iter().all(|c| calls.contains(c)));
        let glue = calls.iter().copied().find(|&c| matches!(*u.fns[c as usize].key(), FnKey::Glue(..)) && !u.fns[c as usize].is_compiled())
            .expect("baseline emits direct call to non-trivial uncompiled drop glue");
        owner::call(owner::Class::Program, || unsafe { o2_finish(up, done, false) });
        let queued = O1V_STANDALONE.lock().unwrap();
        let slots = queued.as_ref().expect("the replacement queued its reached baseline callees");
        assert!(slots.contains(&(up as usize, twinned)));
        assert!(slots.contains(&(up as usize, inlined_into_caller)));
        assert!(!slots.contains(&(up as usize, inlined_elsewhere)) && !slots.contains(&(up as usize, cold)));
        assert!(!slots.contains(&(up as usize, glue)));
        drop(queued);
        // Full O1/O2 replacements use the same host evidence as baseline replacements.
        let relocs = [
            Reloc::Call(twinned), Reloc::Call(inlined_into_caller), Reloc::Call(inlined_elsewhere),
            Reloc::Call(glue), Reloc::Call(cold), Reloc::Slot(twinned),
        ].map(|target| RelocAt { at: 0, kind: RelocKind::X64Branch32, target });
        assert_eq!(collect_uncompiled_replacement_callees(&u, caller, [], &relocs), vec![twinned, inlined_into_caller]);
        assert_eq!(collect_uncompiled_replacement_callees(&u, caller, [other_host], &relocs), vec![twinned, inlined_into_caller], "a compiled non-twin wrapper supplies no reach evidence");
        assert_eq!(uncompiled_replacement_callee_reached(&u, Reloc::Slot(inlined_into_caller), &[caller], &Default::default()), None);
        // Dropped inline of drop glue into `caller` itself and depth-1 callee exposed through
        // an inlined wrapper whose twin ran are both soundly caught.
        owner::call(owner::Class::Program, || {
            insert_inlined_into(&mut *u, glue, caller);
            insert_inlined_into(&mut *u, cold, twin);
        });
        assert_eq!(collect_uncompiled_replacement_callees(&u, caller, [], &relocs), vec![twinned, inlined_into_caller, glue]);
        assert_eq!(collect_uncompiled_replacement_callees(&u, caller, [twinned], &relocs), vec![twinned, inlined_into_caller, glue, cold]);
        owner::call(owner::Class::Program, || unsafe {
            u.flush_cache_records();
            assert_eq!(u.cache.as_mut().unwrap().slot_entry_rank(&*up, caller), Some(Some(crate::cache::RANK_BASE)));
            let before = wc::get(wc::O1V_INLINED);
            assert!(!o1v_enqueue(up, caller, true), "a stored entry already satisfies the standalone build");
            assert_eq!(wc::get(wc::O1V_INLINED), before);
            assert!(o1v_enqueue(up, caller, false), "skipping a stored entry leaves the late verdict eligible");
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compiled_o1v_replacement_enqueues_reached_callees_without_standalone_recursion() {
        isolated_test!(compiled_o1v_replacement_enqueues_reached_callees_without_standalone_recursion);
        use crate::cache::{tests::open_test_cache, CacheCell};
        use relax_backend::rir::Reloc;
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("verified_replacement", "#![no_std]
            #[inline(never)] pub fn deeper(x: u32) -> u32 { x ^ 1 }
            #[inline(never)] pub fn twinned(x: u32) -> u32 { deeper(x) ^ 3 }
            #[inline(never)] pub fn cold(x: u32) -> u32 { x ^ 5 }
            pub fn caller(x: u32) -> u32 { twinned(x) + cold(x) }", &["caller", "twinned", "cold", "deeper"], false);
        let [caller, twinned, cold, deeper] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let root = std::env::temp_dir().join(format!("relax-verified-replacement-{}", std::process::id()));
        let up: *mut Unit = &mut *u;
        owner::call(owner::Class::Program, || unsafe {
            let (code, pc, relocs) = compile_fn(up, caller).unwrap();
            u.install(caller, &code, &relocs, pc, 0).unwrap();
            let twin = u.plain_twin(twinned);
            build_rir_mode(up, twin, RirMode::Baseline).unwrap();
            assert!(u.fns[twin as usize].meta().rir.is_some() && !u.fns[twin as usize].is_compiled());
            insert_inlined_into(&mut u, deeper, caller);
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            assert!(o1v_enqueue(up, caller, false));
        });
        let before = SPECV_PREBUILT.load(Ordering::Relaxed);
        for id in [caller, twinned] {
            let work = owner::call(owner::Class::Program, || unsafe { o1v_begin(up, id).expect("verified build") });
            let mut done = work.run();
            let (_, _, code) = done.built.as_ref().unwrap().as_ref().unwrap();
            let calls = |slot| code.relocs.iter().any(|r| matches!(r.target, Reloc::Call(c) | Reloc::Body(c) if c == slot));
            if id == caller { assert!(calls(twinned) && calls(cold)); } else { assert!(calls(deeper)); }
            owner::call(owner::Class::Program, || unsafe {
                if id == caller {
                    // This twin's first RIR arrives with this build, so it cannot prove an earlier call.
                    let twin = u.plain_twin(cold);
                    build_rir_mode(up, twin, RirMode::Baseline).unwrap();
                    let rir = u.fns[twin as usize].meta_mut().rir.take().unwrap();
                    done.done.push((twin, Ok((std::sync::Arc::unwrap_or_clone(rir), Vec::new()))));
                }
                o2_finish(up, done, false);
            });
            let queued = O1V_STANDALONE.lock().unwrap();
            let slots = queued.as_ref().expect("live replacement enqueued its reached callee");
            assert!(slots.contains(&(up as usize, twinned)));
            assert!(!slots.contains(&(up as usize, cold)) && !slots.contains(&(up as usize, deeper)));
            assert!(!u.fns[twinned as usize].is_compiled());
        }
        let cold_twin = u.plain_twin_of(cold).unwrap();
        assert!(u.fns[cold_twin as usize].meta().rir.is_some(), "the deferred twin RIR is stored after reach is collected");
        assert_eq!(SPECV_PREBUILT.load(Ordering::Relaxed), before);
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn o1v_build_does_not_prebuild_callees_and_skips_when_o2_seen() {
        isolated_test!(o1v_build_does_not_prebuild_callees_and_skips_when_o2_seen);
        use crate::cache::{tests::open_test_cache, warm_count as wc, CacheCell};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("verified_callees", "#![no_std]
            #[inline(never)] pub fn leaf(x: u32) -> u32 { x ^ 3 }
            pub fn caller(x: u32) -> u32 { leaf(x) ^ 7 }
            pub fn duplicate(x: u32) -> u32 { x ^ 1 }", &["caller", "leaf", "duplicate"], false);
        let [caller, leaf, duplicate] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        HEADLESS.store(true, Ordering::Release);
        let root = std::env::temp_dir().join(format!("relax-verified-callees-{}", std::process::id()));
        let up: *mut Unit = &mut *u;
        let work = owner::call(owner::Class::Program, || unsafe {
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            u.fns[leaf as usize].set_ran_before(true, Ordering::Relaxed);
            assert!(o1v_enqueue(up, caller, true));
            o1v_begin(up, caller).expect("a standalone verified build for the caller")
        });
        let before = SPECV_PREBUILT.load(Ordering::Relaxed);
        let built = wc::get(wc::O1V_BUILT);
        unsafe { o2_build_install(up, work) };
        owner::call(owner::Class::Program, || unsafe {
            assert_eq!(wc::get(wc::O1V_BUILT), built + 1);
            assert!(!u.fns[leaf as usize].is_compiled() && !u.fns[caller as usize].is_compiled());
            assert_eq!(SPECV_PREBUILT.load(Ordering::Relaxed), before);
            assert!(o2_base(up, duplicate));
            let late = wc::get(wc::O1V_LATE);
            assert!(!o1v_enqueue(up, duplicate, false));
            assert_eq!(wc::get(wc::O1V_LATE), late);
            assert!(o1v_begin(up, duplicate).is_none(), "also recheck O2 admission at take");
            let mut provisional = relax_backend::rir::Func::new("duplicate".into(), 0);
            provisional.pending.push(leaf);
            u.fns[duplicate as usize].meta_mut().rir = Some(std::sync::Arc::new(provisional));
            assert!(o1v_enqueue(up, duplicate, false), "a provisional completion stays eligible");
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn o3_code_takes_no_o2_build_or_hot_mark() {
        isolated_test!(o3_code_takes_no_o2_build_or_hot_mark);
        use crate::cache::{tests::open_test_cache, CacheCell};
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("o3_no_o2", "#![no_std]
            pub fn profiled(x: u32) -> u32 { x ^ 3 }
            pub fn baseline(x: u32) -> u32 { x ^ 5 }
            pub fn parked(x: u32) -> u32 { x ^ 7 }", &["profiled", "baseline", "parked"], false);
        let [profiled, baseline, parked] = ids[..] else { unreachable!() };
        queue::stop_workers(std::time::Duration::from_secs(1));
        let root = std::env::temp_dir().join(format!("relax-o3-no-o2-{}", std::process::id()));
        let up: *mut Unit = &mut *u;
        owner::call(owner::Class::Program, || unsafe {
            u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
            u.fns[profiled as usize].set_o3(true, Ordering::Release);
            u.fns[baseline as usize].set_o3_baseline(true, Ordering::Release);
            let before = queue::counts();
            for id in [profiled, baseline] {
                o2_hot(up, id);
                o2_for_cache(up, id);
                assert!(!u.fns[id as usize].is_hot_hint(Ordering::Relaxed) && !installed_o2(&u, id), "{}", u.fns[id as usize].name());
            }
            assert_eq!(queue::counts(), before, "no O2 build goes below O3 code");
            o2_for_cache(up, parked);
            assert!(u.fns[parked as usize].is_hot_hint(Ordering::Relaxed) && installed_o2(&u, parked), "a parked O1 slot keeps its O2 build");
        });
        drop(u);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod spcs_tier_tests {
    use super::*;
    use crate::lower::shape::tests::{push_slot, run_go, Fixture};

    /// An SPCS alias of a counting exemplar runs through the exemplar's thunk, never a copy of its
    /// count stub, so the lock-free moves of the exemplar's word reach it; and the exemplar's
    /// settle (final) sends the alias straight to its code. A copied count stub stayed in the
    /// alias's word after the exemplar settled: each call charged a record no longer counting,
    /// and once its budget ran out every call went into rt_hot, which never refills it.
    #[test]
    fn alias_follows_settled_exemplar_without_rt_hot_loop() {
        isolated_test!(alias_follows_settled_exemplar_without_rt_hot_loop);
        let mut x = Fixture::new("settle-alias");
        assert_eq!(run_go(&mut x)[0], 505, "both POD Vecs hold five elements");
        let (pa, pb) = (push_slot(&x, x.ty("PodA")), push_slot(&x, x.ty("PodB")));
        let up = &mut *x.u as *mut Unit;
        let (phys, logical) = {
            let u = unsafe { &*up };
            let phys = u.resolve_alias(pa);
            (phys, if phys == pa { pb } else { pa })
        };
        assert_eq!(x.u.fns[logical as usize].alias_of(), Some(phys), "one push runs the other's code");
        assert!(x.u.tier1.is_some(), "the fixture needs tier-up");
        let word = |id: u32| unsafe { SlotWord::of(&(*up).slots, id).load(Ordering::SeqCst) };
        let rec = tier_rec(&x.u.slots, phys);
        let (code, thunk) = crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            let code = u.fns[phys as usize].code;
            // the exemplar counts its calls (armed here unless its first install did)
            if (*rec.add(3)).load(Ordering::Acquire) != T_COUNTING {
                u.arm_counter_as(phys, code, true);
            }
            (code, u.slots.thunk(phys))
        });
        let stub = unsafe { (*rec.add(2)).load(Ordering::Relaxed) };
        assert_eq!(unsafe { (*rec.add(3)).load(Ordering::Acquire) }, T_COUNTING, "the exemplar counts");
        assert!(stub != 0 && word(phys) == stub, "the exemplar's count stub is in its word");
        assert_eq!(word(logical), thunk, "its alias runs through the exemplar's thunk, not its count stub");
        // attached while the exemplar counts: the thunk too
        crate::owner::call(crate::owner::Class::Program, || unsafe {
            let u = &mut *up;
            assert_eq!(u.detach_alias(logical), Some(phys));
            u.attach_alias(logical, phys);
        });
        assert_eq!(word(logical), thunk, "an alias attached to a counting exemplar takes its thunk");
        assert_eq!(x.u.fns[logical as usize].code, x.u.slots.stub(logical), "an alias's own code address is its lazy stub, never the exemplar's");
        // the exemplar settles: both words go straight to its code
        assert!(crate::owner::call(crate::owner::Class::Program, || unsafe { settle_final(&*up, phys) }), "the exemplar gets final from counting");
        assert_eq!(word(phys), code, "the final exemplar's word is its code");
        assert_eq!(word(logical), code, "the alias of a final exemplar calls its code with no extra jump");
        // its calls no longer charge the record: no count stub, no rt_hot
        let budget = unsafe { (*rec.add(0)).load(Ordering::Relaxed) };
        assert_eq!(run_go(&mut x)[0], 505, "both pushes run");
        assert_eq!(unsafe { (*rec.add(0)).load(Ordering::Relaxed) }, budget, "no call of the exemplar or its alias went through the count stub");
        assert_eq!(unsafe { (*rec.add(3)).load(Ordering::Acquire) }, T_FINAL, "the exemplar stays final");
        std::mem::forget(x.u);
    }
}
