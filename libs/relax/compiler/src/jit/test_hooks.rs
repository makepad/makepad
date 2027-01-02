//! Functions only the unit tests call.

use super::*;

/// Builds every function the code at `addr` can reach, on the calling thread during a test's
/// warm-up: afterwards no lazy compile of that program's code grows the process heap.
/// Its hot calls can start the process's tier workers, so settle their native thread
/// setup too before the teardown test measures the heap (Linux only).
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn precompile_reachable(up: *mut Unit, addr: u64) -> u64 {
    let prev = CUR_UNIT.with(|c| c.replace(up));
    let root = owner::publish(|| unsafe {
        let u = &*up;
        u.find_fn(addr).or_else(|| (0..2).find_map(|k| u.slots.find(k, addr).map(|x| x.0))).filter(|&id| (id as usize) < u.fns.len())
    });
    let built = root.map_or(0, |r| precompile_from(&[r], false));
    queue::warm_workers_for_test();
    CUR_UNIT.with(|c| c.set(prev));
    built
}

/// (tests) constant `d`'s native run ended: its steps beside the interpreter's (CONST_STEPS)
#[cfg(test)]
pub(super) fn note_native_steps(prog: &Program, d: DefId) {
    if let Some((_, interp)) = INTERP_STEPS.with(|c| c.get()).filter(|x| x.0 == d) {
        INTERP_STEPS.with(|c| c.set(None));
        let native = CONST_FUEL.with(|c| c.get().0);
        CONST_STEPS.lock().unwrap_or_else(|e| e.into_inner()).push((prog.def_path(d), interp, native));
    }
}

/// (tests) the upgrade of slot `id`'s baseline RIR to normal RIR that O3 starts from
#[cfg(test)]
pub(crate) unsafe fn build_normal(up: *mut Unit, id: u32) -> Result<(), String> {
    build_rir_mode(up, id, RirMode::Normal)
}

/// Tests: a disk cache for the unit, as a run has one.
#[cfg(test)]
pub(crate) unsafe fn test_open_cache(up: *mut Unit) {
    let u = &mut *up;
    let mut cache = crate::cache::Cache::open(u, crate::cache::Mode::ReadOnly).unwrap();
    cache.mode = crate::cache::Mode::On;
    u.cache = Some(Box::new(crate::cache::CacheCell::new(cache)));
}

/// Tests: what the run recorded is written, as its end writes it (the entries written).
#[cfg(test)]
pub(crate) unsafe fn test_write_cache(up: *mut Unit) -> usize {
    let u = &mut *up;
    u.flush_cache_records();
    let mut cache = u.cache.take().unwrap();
    let spill = cache.spill_take();
    u.cache = Some(cache);
    spill.map_or(0, |s| s.write().unwrap() as usize)
}

/// DEVIRT_STATS, for tests.
#[cfg(test)]
pub(crate) fn devirt_stats() -> [u64; 5] {
    std::array::from_fn(|k| DEVIRT_STATS[k].load(Ordering::Relaxed))
}

/// SPEC-V (tests): whether slot `id` of `u` waits for the next sweep as verified outside one.
#[cfg(test)]
pub(crate) fn verified_since_sweep(u: &Unit, id: u32) -> bool {
    SWEEP_STATE.lock().unwrap_or_else(|e| e.into_inner()).cleared.contains(&(u as *const Unit as usize, id))
}

#[cfg(test)]
pub(super) fn front_read_between(step: u32) {
    if let Some(f) = FRONT_READ_BETWEEN.try_with(|h| h.get()).ok().flatten() {
        f(step);
    }
}

#[cfg(test)]
pub(super) fn stored_owner_verdict_hook() {
    if owner::is_owner() { return; }
    let hook = STORED_OWNER_VERDICT_HOOK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(hook) = hook { hook(); }
}

/// Marks slots `roots` as real-time code (what std::relax::realtime does for the slots of a value);
/// returns the mark's ticket. Owner only. (The unit tests' mark: std's goes through a value.)
#[cfg(test)]
pub(crate) unsafe fn realtime_mark_slots(up: *mut Unit, roots: Vec<u32>) -> u64 {
    let ticket = RT_TICKET.fetch_add(1, Ordering::AcqRel) + 1;
    realtime_cross_sources(&*up, &roots, &[]);
    realtime_reach_queued(up, roots, "mark");
    with_rt(|rt| {
        rt.added = rt.added.max(ticket);
    });
    ticket
}

/// Whether the reach took slot `id` into the real-time set. (Unit tests.)
#[cfg(test)]
pub(crate) fn realtime_reached(id: u32) -> bool {
    with_rt(|rt| rt.seen.contains(&id))
}

/// Whether reached slot `id`'s build is out, off the owner (reach_build). (Unit tests.)
#[cfg(test)]
pub(crate) fn realtime_out(id: u32) -> bool {
    with_rt(|rt| rt.out.contains_key(&id))
}

/// (unit tests) On: the reach builds queued from now stay out of the queue, as the pool's reserve
/// holds them; off: the held ones are queued.
#[cfg(test)]
pub(crate) fn hold_reach_builds(on: bool) {
    let held = std::mem::replace(&mut *REACH_HELD.lock().unwrap_or_else(|e| e.into_inner()), on.then(Vec::new));
    for (up, id) in held.unwrap_or_default() {
        unsafe { reach_queue(up as *mut Unit, id) };
    }
}

/// (unit tests, owner) realtime_split of slot `id`, as the owner's step splits a given-back slot
/// (whose reach build was sent first: realtime_send named the unit the reach builds run for).
#[cfg(test)]
pub(crate) unsafe fn realtime_split_now(up: *mut Unit, id: u32) -> bool {
    SPEC_UNIT.store(up, Ordering::Release);
    let origin = with_rt(|rt| rt.origin("test"));
    realtime_split(up, id, RtWay::Direct, origin)
}

/// (unit tests) RT_SPLIT's counts: slots split, back ends run by their reach builds, back ends run
/// by a thread that waited for their flight.
#[cfg(test)]
pub(crate) fn realtime_split_counts() -> [u64; 3] {
    [0, 2, 3].map(|i| RT_SPLIT[i].load(Ordering::Relaxed))
}

/// (unit tests) No build is queued or running: the next back end is the one a test starts.
#[cfg(test)]
pub(crate) fn builds_idle() -> bool {
    queue::counts().iter().chain(queue::running().iter()).all(|&n| n == 0)
}

/// (unit tests) On: the next back end stops at its start until it is off (BACK_END_GATE); the
/// call with `on` returns at once, `wait_back_end_held` waits for the stop.
#[cfg(test)]
pub(crate) fn hold_back_ends(on: bool) {
    BACK_END_GATE.store(on as u32, Ordering::SeqCst);
}

/// (unit tests) Blocks until a back end stopped at the gate `hold_back_ends` set.
#[cfg(test)]
pub(crate) fn wait_back_end_held() {
    let mut seen = BACK_END_STOPPED.0.lock().unwrap_or_else(|e| e.into_inner());
    while BACK_END_GATE.load(Ordering::SeqCst) != 2 {
        seen = BACK_END_STOPPED.1.wait(seen).unwrap_or_else(|e| e.into_inner());
    }
}

/// (tests) Slot `id`'s first code, built ahead of any call as a speculative job builds it: staged in
/// its `spec`, the cache record held for the first call.
#[cfg(all(test, unix))]
pub(crate) unsafe fn stage_first_code(up: *mut Unit, id: u32) {
    let begin = owner::call(owner::Class::Program, || split_begin_as(up, id, SplitKind::Held));
    let work = match begin {
        Begin::Back(work) => work,
        Begin::Done(Split::Failed(e)) => panic!("slot {id}: {e}"),
        Begin::Done(_) => panic!("slot {id} needs no first build"),
    };
    let mut guard = FlightGuard::new(up, work.slots.clone());
    let done = work.run();
    assert!(matches!(owner::publish(|| split_finish(up, done, &mut guard)), Split::Spec));
}
