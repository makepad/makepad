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
    u.fns[id as usize].o3.load(Ordering::Relaxed)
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

/// `#[relax(O3, always)]`: the first call of slot `id` builds its O3 code on the calling thread
/// (on the owner thread) and runs nothing lower; the wait is logged. None: the O3 build failed (the
/// caller compiles it as usual). The code is the slot's cache entry (record_o3), so the wait
/// happens cold or after an edit only.
pub(super) unsafe fn compile_o3_always(up: *mut Unit, id: u32) -> Option<u64> {
    if (&*up).tier1.is_none() {
        return None;
    }
    let w0 = wall_ns();
    if build_rir_mode(up, id, RirMode::Normal).is_err() {
        return None;
    }
    O3_FIRST.with(|c| c.set(true));
    O3_FIRST_AT.with(|c| c.set(0));
    let ok = compile_tier1(up, id);
    O3_FIRST.with(|c| c.set(false));
    let at = O3_FIRST_AT.with(|c| c.get());
    let u = &*up;
    // the wait is a --verbose diagnostic; a failed build always shows
    let failed = !(ok && at != 0);
    if failed || crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("relax O3 always: {} waited {:.1} ms for its O3 build{}", u.fns[id as usize].name, (wall_ns() - w0) as f64 / 1e6, if failed { " (failed: compiled as usual)" } else { "" });
    }
    (ok && at != 0 && u.fns[id as usize].compiled).then_some(at)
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
        let name = if up.is_null() { String::new() } else { unsafe { let u = &*up; if (id as usize) < u.fns.len() { u.fns[id as usize].name.to_string() } else { String::new() } } };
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
                let n = |x: u32| if (x as usize) < u.fns.len() { u.fns[x as usize].name.to_string() } else { String::new() };
                let k = if (slot as usize) < u.fns.len() { match u.fns[slot as usize].key { FnKey::Inst(..) => "inst", FnKey::Closure(..) => "closure", FnKey::Plain(_) => "twin", FnKey::Ctfe(_) => "ctfe", FnKey::Glue(..) => "glue", _ => "other" } } else { "" };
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
    if !queue::takes_jobs() { return u.fns[id as usize].cached_o2.load(Ordering::Relaxed); }
    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains(&(u as *const Unit as usize, id)))
}

/// Slot `id`'s code came from an O2 cache entry: no O2 build for it this run.
pub(crate) unsafe fn o2_cached(up: *mut Unit, id: u32) {
    (&*up).fns[id as usize].cached_o2.store(true, Ordering::Relaxed);
    if !queue::takes_jobs() { return; }
    O2_SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((up as usize, id));
}

/// Slot `id` ran hot: it gets an O2 build, the slot's cache entry, so later launches link
/// optimised code for it from the first call instead of the O1 code their start runs until O3
/// replaces it. On the owner thread.
pub(super) unsafe fn o2_hot(up: *mut Unit, id: u32) {
    if o2_takes(up, id) {
        mark_hot(up, id);
        o2_enqueue_front(up, id);
    }
}

/// Whether slot `id` can have an O2 build as its cache entry. On the owner thread.
pub(super) unsafe fn o2_takes(up: *mut Unit, id: u32) -> bool {
    let u = &*up;
    (id as usize) < u.fns.len() && !matches!(u.fns[id as usize].key, FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) && u.cache.is_some()
}

/// Slot `id` ran hot: builds that compile it take it as marked hot. On the owner thread.
pub(super) unsafe fn mark_hot(up: *mut Unit, id: u32) {
    if o2_takes(up, id) {
        (&*up).fns[id as usize].hot_hint.store(true, Ordering::Relaxed);
    }
}

/// A hot slot whose O3 build will not come soon (parked in its counted code): its O2 build, the
/// cache entry a later launch links. On the owner thread.
pub(super) unsafe fn o2_for_cache(up: *mut Unit, id: u32) {
    if o2_takes(up, id) {
        mark_hot(up, id);
        o2_enqueue(up, id);
    }
}

/// An O2 build of slot `id` would be wasted: its O3 code is installed (no O2 entry goes below
/// it), its O3 build is running (the O2 install would be refused and its entry replaced), or it
/// runs its counted code on the way to O3.
pub(super) unsafe fn o2_superseded(up: *mut Unit, id: u32) -> bool {
    let u = &*up;
    if (id as usize) >= u.fns.len() {
        return false;
    }
    u.fns[id as usize].o3.load(Ordering::Relaxed)
        || TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
        || COUNTING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|e| e.id == id && !e.parked)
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
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) { return; }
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

/// The hottest slot queued for O3 by its calls or a loop that has waited O2_OFFER_WAIT_NS and has
/// no O2 build yet: the O2 worker builds it first (`o2_hot`), so hot code leaves baseline/O1
/// while its O3 build is far off. `offered` takes the slots found to have their O2 build already
/// (each is passed over once).
pub(super) fn o2_hottest_queued(offered: &mut std::collections::HashSet<(usize, u32)>) -> Option<(*mut Unit, u32)> {
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() { return None; }
    loop {
        let now = HeatNow::take();
        let best = queue::tier_best(
            |e| queued_hot(e.1) && now.wall.saturating_sub(e.2) >= O2_OFFER_WAIT_NS && !offered.contains(&(up as usize, e.0)),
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
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) || (&*up).lean_now() { return; }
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
    (&*up).fns[id as usize].base_code.store(true, Ordering::Relaxed);
}

/// Baseline slot `id` keeps running (unit lock held): its O2 build.
pub(super) unsafe fn base_running(up: *mut Unit, id: u32) {
    if matches!((&*up).fns[id as usize].key, FnKey::Ctfe(_)) { return; }
    if !(&*up).fns[id as usize].base_code.swap(false, Ordering::Relaxed) {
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
/// (rt_hot): 1/64.
pub(super) const BASE_O2_DIV: u64 = 64;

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

pub(super) const SETTLE_QUIET_NS: u64 = 3_000_000_000;

/// a re-armed counting window's length before the sweep reads its costs (two half-lives)
pub(super) const SETTLE_WINDOW_NS: u64 = 4_000_000_000;

pub(super) const SETTLE_REARM_NS: u64 = 64_000_000_000;

/// first compiles (new code reached) since the settle that re-arm the final slots
pub(super) const SETTLE_NEW_CODE: u64 = 64;

/// sweep rounds per epoch (each O2 round normally needs one more round to make its slots final)
pub(super) const SETTLE_ROUNDS: u32 = 4;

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

/// The first O3 worker's poll (no lock held): the settle state machine (SETTLE-TIER above).
pub(super) fn settle_tier_tick() {
    if TIER_STOP.load(Ordering::SeqCst) {
        return;
    }
    let up = TIER_UNIT.load(Ordering::Acquire);
    if up.is_null() || !BASE.lock().unwrap_or_else(|e| e.into_inner()).released {
        return;
    }
    let now = tier_clock();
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
            drop(st);
            if FINAL_SLOTS.load(Ordering::Relaxed) != 0 {
                let periodic = why == "periodic";
                let (n, recounted, kept) = owner::publish(|| unsafe { settle_rearm_all(up, periodic) });
                if settle_trace() {
                    eprintln!("relax settle-tier: re-armed {} final slots ({}) at t={:.1} s, {} final by a stored verdict recounted, {} kept", n, why, wall_ns() as f64 / 1e9, recounted, kept);
                }
            }
        }
        return;
    }
    // quiet, and the queues drained: no O3 / O2 build pending or running, no counted window open
    let (o2q, o2run, _) = o2_counts();
    if now.saturating_sub(st.quiet_since) < SETTLE_QUIET_NS || o2q != 0 || o2run != 0 || !TIER_INBOX.is_empty() || pgo_counting()
        || queue::counts()[2] != 0 || !TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    {
        st.window_at = 0;
        return;
    }
    // the rates are measured over a window of this quiet program: every counting slot's cost is
    // checked in at its start (a startup burst long ago is no rate now)
    if st.window_at == 0 {
        st.window_at = now.max(1);
        drop(st);
        owner::publish(|| unsafe { settle_checkpoint(up) });
        return;
    }
    if now.saturating_sub(st.window_at) < SETTLE_WINDOW_NS {
        return;
    }
    st.window_at = 0;
    st.rounds += 1;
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
/// its next call (rt_hot queues it).
pub(super) unsafe fn settle_checkpoint(up: *mut Unit) {
    let u = &*up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return };
    let (now, wall) = tier_clocks();
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) == T_COUNTING {
            let _ = tier_check(rec, threshold, now, wall);
        }
    }
}

/// One settle round at the end of its window (owner, unit lock): (running slots, O2 builds
/// queued, slots made final). Running: a cost rate since the window's checkpoint (or the slot's
/// last cost check in it) of at least the O3 threshold's rate / settle_div().
pub(super) unsafe fn settle_sweep(up: *mut Unit) -> (u64, u64, u64) {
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
        if dt >= 1_000_000_000 { spent as f64 * 1e9 / dt as f64 >= bar_rate } else { cost >= bar }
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
        // stub for the O2 code: rearm_counter); the next round makes it final
        if u.fns[id as usize].base_code.swap(false, Ordering::Relaxed) && o2_base(up, id) {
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

/// Slot `id` (counting) gets final: its count stub out of the slot (calls go to its code).
pub(super) unsafe fn settle_final(u: &Unit, id: u32) -> bool {
    let rec = tier_rec(&u.slots, id);
    if (*rec.add(3)).compare_exchange(T_COUNTING, T_FINAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    // (word 4 is the time of the last loop chunk while final, word 7 the start of its run of close
    // chunks: rt_loop_hot)
    let now = tier_clock();
    (*rec.add(4)).store(now, Ordering::Relaxed);
    (*rec.add(7)).store(now, Ordering::Relaxed);
    let code = (*rec.add(1)).load(Ordering::Relaxed);
    let stub = (*rec.add(2)).load(Ordering::Relaxed);
    let _ = SlotWord::of(&u.slots, id).compare_exchange(stub, code, Ordering::SeqCst, Ordering::SeqCst);
    FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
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
    let marks = match v {
        TierVerdict::Parked => STORED_PARKED | STORED_FINAL,
        TierVerdict::None if !base => STORED_FINAL,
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
    if (*rec.add(3)).compare_exchange(T_FINAL, T_COUNTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return false;
    }
    let (now, wall) = tier_clocks();
    tier_count_fresh(rec, threshold, now, wall);
    (*rec.add(5)).fetch_and(!(STORED_PARKED | STORED_FINAL), Ordering::Relaxed);
    FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
    let code = (*rec.add(1)).load(Ordering::Relaxed);
    let stub = (*rec.add(2)).load(Ordering::Relaxed);
    let _ = SlotWord::of(&u.slots, id).compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst);
    true
}

/// A slot final by a stored verdict counts again for the periodic look (settle_rearm_all), its
/// marks kept and its bar raised (STORED_RECOUNT). False, and it stays final: not final, or other
/// code is in its slot than the code it counted.
pub(super) unsafe fn settle_recount(u: &Unit, id: u32, threshold: u64, now: u64, wall: u64) -> bool {
    let rec = tier_rec(&u.slots, id);
    let code = (*rec.add(1)).load(Ordering::Relaxed);
    let stub = (*rec.add(2)).load(Ordering::Relaxed);
    if stub == 0 || SlotWord::of(&u.slots, id).load(Ordering::SeqCst) != code {
        return false;
    }
    // (the raised bar before the count: a racing loop chunk never checks it at the threshold)
    (*rec.add(5)).fetch_or(STORED_RECOUNT, Ordering::Relaxed);
    if (*rec.add(3)).compare_exchange(T_FINAL, T_COUNTING, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        (*rec.add(5)).fetch_and(!STORED_RECOUNT, Ordering::Relaxed);
        return false;
    }
    tier_count_fresh(rec, threshold, now, wall);
    FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed);
    RECOUNTS[0].fetch_add(1, Ordering::Relaxed);
    let _ = SlotWord::of(&u.slots, id).compare_exchange(code, stub, Ordering::SeqCst, Ordering::SeqCst);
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

/// Every final slot counts again (owner, unit lock). For the periodic look (`periodic`) one final
/// by a verdict an earlier run stored (STORED_FINAL) counts again at a raised bar instead
/// (settle_recount), and one parked by it stays final: time alone does not reopen a stored
/// decision, which made a warm session re-decide its tiers at the same second every launch and
/// build a few dozen O3s with their cascades then (a heard run's sound fell to x0.91); a rise in
/// its rate does. The numbers re-armed, recounted and kept.
pub(super) unsafe fn settle_rearm_all(up: *mut Unit, periodic: bool) -> (u64, u64, u64) {
    let u = &mut *up;
    let Some(threshold) = u.tier1.as_ref().map(|t| t.threshold) else { return (0, 0, 0) };
    let (mut n, mut recounted, mut kept) = (0, 0, 0);
    let (now, wall) = tier_clocks();
    for id in 0..u.fns.len() as u32 {
        let rec = tier_rec(&u.slots, id);
        if (*rec.add(3)).load(Ordering::Acquire) != T_FINAL {
            continue;
        }
        let w5 = (*rec.add(5)).load(Ordering::Relaxed);
        if periodic && w5 & STORED_FINAL != 0 {
            if w5 & STORED_PARKED == 0 && settle_recount(u, id, threshold, now, wall) {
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
        // other code went into the slot while it was final (a patch, an O2 / O1v install): a count
        // stub for that code
        let word = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
        if word != (*rec.add(2)).load(Ordering::Relaxed) && u.fns[id as usize].compiled {
            u.rearm_counter(id, word);
        }
    }
    (n, recounted, kept)
}

/// The startup released its workers (after the first present): the baseline slots sampled so far
/// get their O2 builds, and the twins linked so far ask for their bases. Unit lock held.
pub(super) unsafe fn release_base(up: *mut Unit) {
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
    if (id as usize) >= u.fns.len() || matches!(u.fns[id as usize].key, FnKey::Glue(..) | FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || u.cache.is_none() {
        return false;
    }
    {
        let mut seen = O2_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.get_or_insert_with(Default::default).insert((up as usize, id)) {
            return false;
        }
    }
    u.fns[id as usize].hot_hint.store(true, Ordering::Relaxed);
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O2_QUEUED, 0, 0, 0);
    queue::o2(up as usize, id, kind, wall_ns());
    true
}

pub(super) unsafe fn o1v_enqueue(up: *mut Unit, id: u32, inlined: bool) -> bool {
    let u = &*up;
    if (id as usize) >= u.fns.len() || matches!(u.fns[id as usize].key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || u.cache.is_none() {
        return false;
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

/// A background build (O2, O3, a verified O1 rebuild) replaces the code that ran and becomes the
/// slot's entry: the slots it calls (`relocs`' slot and call targets) that have no code get a
/// standalone verified O1 build in the background, recorded as their entry (o1v_enqueue's
/// standalone path; o1v_begin drops a slot that has an entry). The code that ran reached them
/// another way (inlined, through a twin, an unverified lowering), so this session never called
/// them; the next one runs the replacement from its first frame and compiled each on the
/// program's thread. `glue_only`: from a standalone build itself only its drop glue (a dropped
/// value's whole drop runs; its other callees stay lazy: no walk of the call graph). Owner thread.
pub(super) unsafe fn enqueue_uncompiled_callees(up: *mut Unit, id: u32, relocs: &[relax_backend::rir::RelocAt], glue_only: bool) {
    use relax_backend::rir::Reloc;
    let mut todo = Vec::new();
    for r in relocs {
        let c = match r.target { Reloc::Slot(c) | Reloc::Call(c) | Reloc::Body(c) => c, _ => continue };
        let u = &*up;
        if c == id || (c as usize) >= u.fns.len() || u.fns[c as usize].compiled || todo.contains(&c) {
            continue;
        }
        if glue_only && !matches!(u.fns[c as usize].key, FnKey::Glue(..)) {
            continue;
        }
        todo.push(c);
    }
    for c in todo {
        o1v_enqueue(up, c, true);
    }
}

/// SPEC-V: the own build of a base slot running its twin's code (borrow_build_enqueue; a unit
/// call, like o2_begin): the cache's entry linked when it has one (or code built ahead), else an
/// O2 build. None: linked, or nothing to do (it got code meanwhile).
pub(super) unsafe fn borrow_begin(up: *mut Unit, id: u32) -> Option<O2Work> {
    let f = &(&*up).fns[id as usize];
    if f.compiled || !f.borrowed || ready_code_locked(up, id).is_some() {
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
    if f.build_err.is_some() || f.building || matches!(f.key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || f.o3.load(Ordering::Relaxed) {
        return dropped();
    }
    // a lazy compile's back end for the slot is running: again later
    if f.inflight {
        queue::o2(up as usize, id, queue::O2Kind::Verified, wall_ns());
        return None;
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
    let provisional = inline_body(&(&*up).fns[id as usize]).is_some_and(|r| !r.pending.is_empty());
    if !provisional && rank.is_none_or(|r| r.is_some_and(|t| (t | 1) >= crate::cache::RANK_O1 || standalone)) {
        return dropped();
    }
    let u = &*up;
    let f = &u.fns[id as usize];
    // a baseline body's kept lowering is reused unless it is lowered again for its verdict (calls
    // to twins, missing disjoint-index checks: split_upgrade's rule); any other body is lowered
    // again: the build is the slot's first build from the source, with every verdict in (an
    // optimised body optimised once more is other code from the same inputs)
    let lowered = f.rir.as_ref().filter(|r| r.baseline && !r.plain_calls && !(!f.d3_lowered.load(Ordering::Relaxed) && u.disjoint_checks(id).is_some())).and_then(|_| f.lowering.as_deref().cloned());
    if begin_build(up, id).is_err() {
        return dropped();
    }
    let depth0 = BUILD_STACK.try_with(|s| s.borrow().len()).unwrap_or(0);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare_rir_from(up, id, true, lowered, RirMode::Normal)));
    if r.is_err() {
        let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for x in open.into_iter().rev() {
            end_build(up, x);
        }
    }
    end_build(up, id);
    let prep = match r {
        Ok(Ok((p, _))) if !p.func.baseline => p,
        Ok(Err(e)) if e == YIELDED => return None,
        Err(p) if p.is::<crate::preempt::OwnerBusy>() || p.is::<crate::preempt::PublishBail>() => std::panic::resume_unwind(p),
        _ => return dropped(),
    };
    let u = &*up;
    let session = (*std::ptr::addr_of!(u.prog.session)).clone();
    let e = &u.env;
    // (its code is O1 code, the slot's entry at O1: the register allocation of an O1 build, not
    // the O2 worker's)
    let env = x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume, opt_regs: !TIER1_ENABLED.load(Ordering::Relaxed), syms: e.syms, sym_class: e.sym_class, near: e.near };
    let (fold, layout) = (u.opt.fold, u.opt.layout);
    let lc = loop_syms(u, id);
    Some(O2Work { id, capture_unit: u.wasm_export_id, prep, epoch, snapshot: false, o1: true, session, env, fold, layout, lc, t0 })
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
            let begin = match owner::publish(|| live().map(|up| ((&*up).fns[id as usize].inflight, (&*up).front.clone()))) {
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
                        while let Some(root) = owner::publish(|| live().and_then(|up| (&*up).fns[id as usize].inflight.then(|| (&*up).flights.get(&id).map_or(u32::MAX, |f| f.root)))) {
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
                    } else { o2_begin(up, id) }.map(|w| (up, w))));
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
        prebuild_callees(up, &c.relocs, &[]);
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
    if f.build_err.is_some() || matches!(f.key, FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_)) || (snapshot && f.o3.load(Ordering::Relaxed)) || (&*up).forward_of(id).is_some() {
        o2_drop(D_KEY, up, id);
        return None;
    }
    if snapshot && (f.building || f.inflight || f.rir.as_ref().map_or(true, |r| r.full || r.plain_calls)) {
        // no RIR to copy yet (or a build open, or SPEC-V: an unverified lowering that calls twins,
        // which is lowered again): its full build after the present
        crate::zone_alloc::kept_with(|| O2_LATER.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id)));
        o2_noop(N_REQUEUED);
        return None;
    }
    // a lazy compile's back end for the slot started since o2_thread looked: again later
    if (&*up).fns[id as usize].inflight {
        crate::zone_alloc::kept_with(|| queue::o2(up as usize, id, queue::O2Kind::Normal, wall_ns()));
        o2_noop(N_REQUEUED);
        return None;
    }
    let f = &(&*up).fns[id as usize];
    // (SPEC-V: an unverified lowering that calls twins is lowered again, as verified code)
    let lowered = f.rir.as_ref().filter(|r| !r.plain_calls).map(|r| (**r).clone());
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
        let open: Vec<u32> = BUILD_STACK.try_with(|s| s.borrow()[depth0.min(s.borrow().len())..].to_vec()).unwrap_or_default();
        for x in open.into_iter().rev() {
            end_build(up, x);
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
    Some(O2Work { id, capture_unit: u.wasm_export_id, prep, epoch, snapshot, o1: false, session, env, fold, layout, lc, t0 })
}

/// An O2 build's optimisation and code generation (no unit state).
pub(super) struct O2Work {
    pub(super) id: u32,
    pub(super) capture_unit: usize,
    pub(super) prep: Prep,
    pub(super) epoch: u64,
    pub(super) snapshot: bool,
    /// a verified O1 rebuild (o1v_begin), not an O2 build
    pub(super) o1: bool,
    pub(super) session: std::sync::Arc<crate::Session>,
    pub(super) env: x64::Env,
    pub(super) fold: bool,
    pub(super) layout: bool,
    /// the code counts its loops (loop_syms)
    pub(super) lc: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>,
    pub(super) t0: u64,
}

pub(super) struct O2Done {
    pub(super) id: u32,
    pub(super) epoch: u64,
    pub(super) snapshot: bool,
    pub(super) o1: bool,
    pub(super) t0: u64,
    pub(super) built: std::thread::Result<Result<(relax_backend::rir::Func, Vec<(u32, usize)>, x64::Compiled), String>>,
    pub(super) done: Vec<Deferred>,
}

impl O2Work {
    pub(super) fn run(self) -> O2Done {
        compile_checkpoint();
        let O2Work { id, capture_unit, prep, epoch, snapshot, o1, session, env, fold, layout, lc, t0 } = self;
        let options = &session.options;
        let mut done: Vec<Deferred> = Vec::new();
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (func, inlined) = optimize_tree(options, id, prep, &mut done)?;
            compile_checkpoint();
            let cg = tier0_codegen_rir(options, &func, fold, layout);
            crate::wasm_export::capture(capture_unit, id, &cg);
            let cg = with_loop_counters(cg, lc);
            let _arena = crate::zone_alloc::job("O2 codegen", session.runtime.burst_arena);
            let c = copied_out(relax_codegen::native::compile(options, &cg, &env)?);
            Ok::<_, String>((func, inlined, c))
        }));
        O2Done { id, epoch, snapshot, o1, t0, built, done }
    }
}

/// An O2 build's install (unit call): the inline candidates' RIR, the cache record, the code.
/// (`cut`: realtime_before_install did not finish the walk of the new code's references: dropped)
pub(super) unsafe fn o2_finish(up: *mut Unit, d: O2Done, cut: bool) {
    let O2Done { id, epoch, snapshot, o1, t0, built, done } = d;
    use crate::cache::warm_count as wc;
    let dropped = move |why: usize| if o1 { wc::add(wc::O1V_DROPPED, 1) } else { o2_drop(why, up, id) };
    let stale = PATCH_EPOCH.load(Ordering::SeqCst) != epoch;
    let completion = o1 && COMPLETING.lock().unwrap_or_else(|e| e.into_inner()).as_mut().is_some_and(|s| s.remove(&(up as usize, id)));
    if !stale {
        // the inline candidates' RIR, where no program thread built it meanwhile
        for (c, r) in done {
            if let Ok((f, inl)) = r {
                let x = &(&*up).fns[c as usize];
                if x.rir.as_ref().map_or(true, |r| upgrade_replaces(r, &f)) && !x.building && x.build_err.is_none() {
                    store_rir(up, c, f, inl, 0, RIR_TIER_UP);
                }
            }
        }
    }
    let u = &mut *up;
    let c = match built {
        Ok(Ok((func, inlined, c))) if !stale && !cut && {
            let n = if relax_codegen::interp::blob::is_blob(&c.code) { c.code.len() } else { relax_backend::rir::split_unwind_info(&c.code).code_len };
            u.link_check(&c.code[..n], &c.relocs)
        } => {
            // a completion build that came out provisional again changes nothing: not stored,
            // recorded or installed (its pending slots counted by their state: PEND_WHY)
            if completion && !func.pending.is_empty() {
                PROVISIONAL_COUNT[5].fetch_add(1, Ordering::Relaxed);
                for &m in &func.pending {
                    PEND_WHY[pend_why(&*up, m)].fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            // O3 starts from this RIR
            store_rir(up, id, func, inlined, 0, RIR_TIER_UP);
            c
        }
        _ => {
            dropped(D_STALE);
            return;
        }
    };
    busy::count(busy::O2);
    let u = &mut *up;
    if o1 {
        wc::add(wc::O1V_BUILT, 1);
        // (O3 code installed meanwhile: its own entry; record_o1_verified never goes below it)
        // (encoded in the record batches, as every install's record is)
        if let Some(cache) = u.cache.take() {
            let p = cache.defer_record_as(u, id, &c.code, &c.relocs, &c.pc_map, crate::cache::RecKind::O1Up, None);
            u.cache = Some(cache);
            if let Some(p) = p {
                u.defer_cache_record(p);
            }
        }
        let standalone = O1V_STANDALONE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.contains(&(up as usize, id)));
        enqueue_uncompiled_callees(up, id, &c.relocs, standalone);
        // a slot with no code of its own (only inlined so far) gets only the entry: its first call
        // links it
        if !u.fns[id as usize].compiled {
            return;
        }
    } else if snapshot {
        crate::zone_alloc::kept_with(|| O2_LATER.lock().unwrap_or_else(|e| e.into_inner()).push((up as usize, id)));
    } else if let Some(mut cache) = u.cache.take() {
        cache.note_retier_over(u, id, crate::cache::warm_count::RETIER_O2_OVER);
        let p = cache.defer_record_as(u, id, &c.code, &c.relocs, &c.pc_map, crate::cache::RecKind::O2, None);
        u.cache = Some(cache);
        if let Some(p) = p {
            u.defer_cache_record(p);
        }
        enqueue_uncompiled_callees(up, id, &c.relocs, false);
    }
    // an O3 build of the slot is running (queued with this one: tier1_thread's o2_hot): this install
    // would change the slot under it, and it would be dropped and built again (a large app's cold start:
    // 1.8k O3 builds dropped so) -- the O2 code stays the cache entry, the O3 code runs
    let o3_building = u.fns[id as usize].compiled && TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
    // (PGO: counted code runs until its O3 build: the counts are of that code)
    let counted = u.frequency_profiles.contains_key(&id);
    if u.fns[id as usize].o3.load(Ordering::Relaxed) || o3_building || counted || crate::inspect::instrument::active(id) {
        if !o1 { o2_drop(D_KEPT, up, id); }
        return;
    }
    let first = !u.fns[id as usize].compiled;
    let len = c.code.len();
    let _as = code_as(CodeKind::new(if o1 { tier::O1 } else { tier::O2 }, origin::FRESH));
    match u.install(id, &c.code, &c.relocs, c.pc_map, 0) {
        Ok(a) => {
            if first {
                u.arm_counter(id, a);
            } else {
                // a slot still counting keeps counting into its O2 code (its count stub replaced
                // by this install, a hot slot counted again ran O2 for minutes: a large app's
                // reconcile, lane SETTLE)
                u.rearm_counter(id, a);
                // code linked from the cache that counted on (baseline: stored_tier_verdict) until
                // this build replaced it: now the verdict stored for the slot's code
                if let Some(v) = u.cache.as_ref().and_then(|c| c.tier_verdict(id)) {
                    stored_tier_verdict(u, id, v, false);
                }
            }
            // SPEC-V: the base of a twin that reached O3 (twin_base_build) goes on to its own O3
            // build now that it has code, as hot as its twin ran
            if take_twin_o3_base(up, id) {
                if let Some(t) = u.plain_twin_of(id) {
                    take_twin_heat(u, id, t);
                }
                queue_now(u, id, Q_MARKED, 0);
            }
            if perf_map_on() {
                perf_map(a, len, &format!("{} [{}]", u.fns[id as usize].name, if o1 { "O1" } else { "O2" }));
            }
            if o1 {
                return;
            }
            O2_STATS[0].fetch_add(1, Ordering::Relaxed);
            let dt = cpu_ns() - t0;
            O2_STATS[1].fetch_add(dt, Ordering::Relaxed);
            if o2_trace() {
                eprintln!("relax O2: {} installed{} ({}, {} bytes, {:.2} ms cpu)", u.fns[id as usize].name, if first { " ahead of its first call" } else { " over O1" }, if snapshot { "snapshot" } else { "full, cached" }, len, dt as f64 / 1e6);
            }
        }
        Err(_) => dropped(D_INSTALL),
    }
}
