use super::*;

/// A slot driven at `per_s` cost units per second in calls of `w` (the stub's budget, rt_hot's
/// checks) for `secs`: the time it is queued at, if it is. The rate it is queued at is never
/// above the rate it was driven at (the gap's rounding aside).
fn drive(per_s: u64, w: u64, secs: u64) -> Option<f64> {
    let th = tier_threshold(2000);
    let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
    let r = rec.as_ptr();
    let gap = (w * 1_000_000_000 / per_s).max(1);
    unsafe {
        tier_count_fresh(r, th, 1, 1);
        let mut t = 1u64;
        while t < secs * 1_000_000_000 {
            t += gap;
            if ((*r).fetch_sub(w, Ordering::Relaxed) as i64) - (w as i64) <= 0 {
                if let Some(rate) = tier_check(r, th, t, t) {
                    assert!(rate <= per_s + per_s / 1000 + 1, "queued at {rate} units/s, driven at {per_s}");
                    return Some(t as f64 / 1e9);
                }
            }
        }
    }
    None
}

/// The queue's rate is the cost a slot spent over the wall time that took. The tier clock
/// stands while any thread has a demand compile open (most of a cold load), and on it the same
/// spending came out as the cost times 1e9.
#[test]
fn the_queued_rate_is_cost_over_wall_time() {
    let th = tier_threshold(2000);
    let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
    let r = rec.as_ptr();
    unsafe {
        tier_count_fresh(r, th, 1, 1);
        // twice the threshold's cost over two seconds of wall time, the tier clock held
        tier_charge(r, 2 * th);
        // a check that read its clocks before the record's last check is a racing one: skipped,
        // the record left for the next check (against the record, the cost came in no time)
        assert_eq!(tier_check(r, th, 1, 1), None, "a stale check is skipped");
        assert_eq!(tier_check(r, th, 1, 1 + 2_000_000_000), Some(th), "the cost spent over the wall time it took");
    }
    // one unit in the queue's key: a rate is worth the cost it converges on, and a counted
    // window's instructions are cost units at WORK_PER_UNIT
    let steady = (th as f64 * std::f64::consts::LN_2 / (COST_HALF_LIFE_NS / 1e9)) as u64;
    assert!(rate_cost(Q_CALLS, steady).abs_diff(th) <= th / 1000, "the threshold's rate is worth the threshold");
    assert_eq!(rate_cost(Q_PROFILED, steady * WORK_PER_UNIT), rate_cost(Q_CALLS, steady), "a profiled rate is in instructions");
}

/// A queued slot's O3 pick builds it only on evidence from after its queueing. A calls entry's
/// count stub is out of the slot while it waits, so its pick counts it again: one whose code
/// runs on queues itself again within a second or two and is built at its next pick, one whose
/// code stopped does not queue again. A loop entry's record is charged by its loop while it
/// waits: one whose loop runs on is built at its first pick, one whose loop stopped leaves.
/// Counts and order only (the test's clocks).
#[test]
fn a_queued_slot_is_built_only_while_its_code_runs() {
    const S: u64 = 1_000_000_000;
    let th = tier_threshold(2000);
    let w = th / 64;
    // `per_s` cost units a second for `ns` from `t` charged to the record, a check wherever its
    // budget runs out while it counts (rt_hot); a queued record is only charged (a loop's
    // chunks). Returns when it was queued (the run stops there)
    unsafe fn run(r: *const AtomicU64, th: u64, w: u64, per_s: u64, t: &mut u64, ns: u64) -> Option<u64> {
        let (gap, end) = (w * S / per_s, *t + ns);
        while *t < end {
            *t += gap;
            if ((*r).fetch_sub(w, Ordering::Relaxed) as i64) - (w as i64) <= 0
                && (*r.add(3)).load(Ordering::Relaxed) == T_COUNTING
                && tier_check(r, th, *t, *t).is_some()
            {
                (*r.add(3)).store(T_QUEUED, Ordering::Relaxed);
                return Some(*t);
            }
        }
        None
    }
    let hot = 4 * (th as f64 * std::f64::consts::LN_2 / (COST_HALF_LIFE_NS / 1e9)) as u64;
    for (why, runs_on) in [(Q_CALLS, true), (Q_CALLS, false), (Q_LOOP, true), (Q_LOOP, false)] {
        let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
        let r = rec.as_ptr();
        unsafe {
            tier_count_fresh(r, th, 1, 1);
            (*r.add(3)).store(T_COUNTING, Ordering::Relaxed);
            let mut t = 1;
            assert!(run(r, th, w, hot, &mut t, 10 * S).is_some(), "code at four times the threshold's rate is queued");
            // the wait for a worker: a calls entry's calls charge nothing (its stub is out of
            // the slot), a loop's chunks charge on while it runs
            if why == Q_LOOP && runs_on { run(r, th, w, hot, &mut t, 20 * S); } else { t += 20 * S; }
            match (why, runs_on, pick_decision(r, why, th, t, 20 * S)) {
                (Q_LOOP, true, Pick::Build) => {}
                (Q_LOOP, false, Pick::Cold(cost)) => {
                    count_again(r, th, cost, t, t, false);
                    assert_eq!((*r.add(3)).load(Ordering::Relaxed), T_COUNTING, "a loop entry whose loop stopped counts again");
                    assert_eq!((*r.add(5)).load(Ordering::Relaxed) & PICK_RECOUNTED, 0, "and its next pick decides again");
                }
                (Q_CALLS, _, Pick::Recount(cost)) => {
                    count_again(r, th, cost, t, t, true);
                    assert_eq!((*r.add(3)).load(Ordering::Relaxed), T_COUNTING, "a calls entry counts again at its pick");
                    let picked = t;
                    let again = if runs_on { run(r, th, w, hot, &mut t, 10 * S) } else { None };
                    if !runs_on {
                        assert!(again.is_none(), "one whose code stopped does not queue again");
                        continue;
                    }
                    let at = again.expect("one whose code runs on queues again");
                    assert!(at - picked < 2 * S, "within a second or two: {} ms", (at - picked) / 1_000_000);
                    assert_eq!(pick_decision(r, why, th, at + 20 * S, 20 * S), Pick::Build, "and is built at its next pick, however long it waits");
                    assert_eq!((*r.add(5)).load(Ordering::Relaxed) & PICK_RECOUNTED, 0, "the mark goes with that pick");
                }
                (why, runs_on, d) => panic!("queued for {why}, code running on {runs_on}: {d:?}"),
            }
        }
    }
}

/// A calls entry's cost decays while its count stub is out of the slot: its pick holds that
/// decay against it only past a wait of CALLS_WAIT_GRACE_NS. One queued at the threshold and
/// picked soon is built, not counted again.
#[test]
fn a_calls_entry_keeps_its_cost_through_a_short_wait() {
    const S: u64 = 1_000_000_000;
    let th = tier_threshold(2000);
    for (wait, want_build) in [(S / 20, true), (S, true), (2 * S, true), (3 * S, false), (20 * S, false)] {
        let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
        let r = rec.as_ptr();
        unsafe {
            tier_count_fresh(r, th, 1, 1);
            // the threshold's cost in one burst: queued by the check that finds it
            tier_charge(r, th);
            assert!(tier_check(r, th, 2, 2).is_some(), "the cost is at the threshold");
            (*r.add(3)).store(T_QUEUED, Ordering::Relaxed);
            record_queued_cost(r, th, 2, 2);
            let d = pick_decision(r, Q_CALLS, th, 2 + wait, wait);
            assert_eq!(d == Pick::Build, want_build, "after {} ms: {d:?}", wait / 1_000_000);
            if !want_build {
                assert!(matches!(d, Pick::Recount(_)), "a stale calls entry counts again: {d:?}");
            }
        }
    }
    // a rebuild's pick forgives no wait: only code that still runs is built again
    assert!(!calls_wait_forgiven(th / 2, 0, th), "no wait, nothing forgiven");
    assert!(!calls_wait_forgiven(th / 8, 20 * S, th), "at most the grace is forgiven");
}

/// A rebuild (retier) of O3 code is built at its pick only while that code runs, as a calls
/// entry is: O3 code has no count stub, so its record only decays while the rebuild waits.
/// Under the threshold it counts again (RETIER_WAIT): code that runs on queues itself again as
/// that rebuild within a second or two and is built at that pick, code that stopped is not
/// built. One asked for correctness (RETIER_FIX) is built at its first pick, cold or not.
/// Counts and order only (the test's clocks).
#[test]
fn a_rebuild_is_built_only_while_its_code_runs() {
    const S: u64 = 1_000_000_000;
    let th = tier_threshold(2000);
    let w = th / 64;
    // `per_s` cost units a second for `ns` from `t` charged to a counting record, a check
    // wherever its budget runs out (rt_hot); queued: when, and the reason it is queued for
    unsafe fn run(r: *const AtomicU64, th: u64, w: u64, per_s: u64, t: &mut u64, ns: u64) -> Option<(u64, u8)> {
        let (gap, end) = (w * S / per_s, *t + ns);
        while *t < end {
            *t += gap;
            if ((*r).fetch_sub(w, Ordering::Relaxed) as i64) - (w as i64) <= 0
                && (*r.add(3)).load(Ordering::Relaxed) == T_COUNTING
                && tier_check(r, th, *t, *t).is_some()
            {
                (*r.add(3)).store(T_QUEUED, Ordering::Relaxed);
                return Some((*t, queued_as(r, Q_CALLS)));
            }
        }
        None
    }
    let hot = 4 * (th as f64 * std::f64::consts::LN_2 / (COST_HALF_LIFE_NS / 1e9)) as u64;
    for (fix, runs_on) in [(true, false), (false, true), (false, false)] {
        let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
        let r = rec.as_ptr();
        unsafe {
            tier_count_fresh(r, th, 1, 1);
            (*r.add(3)).store(T_COUNTING, Ordering::Relaxed);
            let mut t = 1;
            assert_eq!(run(r, th, w, hot, &mut t, 10 * S).map(|q| q.1), Some(Q_CALLS), "hot code is queued for its calls");
            // built at O3 (the record stays queued, nothing charges it), its rebuild asked
            // for 20 s later
            t += 20 * S;
            if fix {
                (*r.add(5)).fetch_or(RETIER_FIX, Ordering::Relaxed);
            }
            match (fix, retier_decision(r, th, t)) {
                (true, Pick::Build) => {
                    assert_eq!((*r.add(5)).load(Ordering::Relaxed) & RETIER_FIX, 0, "a rebuild for correctness is built, its mark gone with the pick");
                }
                (false, Pick::Recount(cost)) => {
                    // retier_recount's record: a count stub in front of the O3 code
                    (*r.add(5)).fetch_or(RETIER_WAIT, Ordering::Relaxed);
                    count_again(r, th, cost, t, t, true);
                    assert!(retier_waiting(r), "another ask for the rebuild while it counts again is not queued: its count stub queues it");
                    let picked = t;
                    let again = if runs_on { run(r, th, w, hot, &mut t, 10 * S) } else { None };
                    if !runs_on {
                        assert!(again.is_none(), "code that stopped is not queued again: no rebuild");
                        continue;
                    }
                    let (at, why) = again.expect("code that runs on queues itself again");
                    assert_eq!(why, Q_RETIER, "as the rebuild it waits to be");
                    assert!(!retier_waiting(r), "queued, an ask for it no longer waits");
                    assert!(at - picked < 2 * S, "within a second or two: {} ms", (at - picked) / 1_000_000);
                    assert_eq!(retier_decision(r, th, at + 20 * S), Pick::Build, "and is built at that pick, however long it waits");
                    assert_eq!((*r.add(5)).load(Ordering::Relaxed) & (RETIER_WAIT | PICK_RECOUNTED), 0, "the marks go with the queueing and the pick");
                }
                (fix, d) => panic!("a rebuild (for correctness {fix}), code running on {runs_on}: {d:?}"),
            }
        }
    }
}

/// A rebuild asked within CALLS_WAIT_GRACE_NS of the record's last check (a verdict that came
/// right after the O3 build installed) is built on the record's evidence as its first pick was:
/// the decay of that short wait is forgiven, as a calls entry's is. Counting again instead, a
/// loop-hot slot with few calls never queued itself again and kept its unverified build. Asked
/// far later, the cost decayed past the grace: it counts again.
#[test]
fn retier_within_grace_window_builds_without_recount() {
    const S: u64 = 1_000_000_000;
    let th = tier_threshold(2000);
    let w = th / 64;
    let hot = 4 * (th as f64 * std::f64::consts::LN_2 / (COST_HALF_LIFE_NS / 1e9)) as u64;
    let rec: Vec<AtomicU64> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
    let r = rec.as_ptr();
    unsafe {
        tier_count_fresh(r, th, 1, 1);
        (*r.add(3)).store(T_COUNTING, Ordering::Relaxed);
        let (gap, mut t, mut queued) = (w * S / hot, 1u64, false);
        while t < 10 * S {
            t += gap;
            if ((*r).fetch_sub(w, Ordering::Relaxed) as i64) - (w as i64) <= 0 && tier_check(r, th, t, t).is_some() {
                (*r.add(3)).store(T_QUEUED, Ordering::Relaxed);
                record_queued_cost(r, th, t, t);
                queued = true;
                break;
            }
        }
        assert!(queued, "hot code is queued for its calls");
        t += S / 2;
        assert!(S / 2 <= CALLS_WAIT_GRACE_NS);
        assert!(queued_cold(r, th, t).is_some(), "the test's premise: 500 ms of decay took the cost under the threshold");
        assert_eq!(retier_decision(r, th, t), Pick::Build, "a rebuild asked 500 ms after the check is built without a recount");
        t += 20 * S;
        assert!(matches!(retier_decision(r, th, t), Pick::Recount(_)), "a rebuild asked 20 s later counts again");
    }
}

/// A final slot counts again for its loop only at the rate its O3 decision needs: without PGO
/// the threshold's rate, under PGO the counted window's bar (PGO_MIN_WORK RIR insts/s at
/// WORK_PER_UNIT per back edge), ~3x over it. A loop between the two used to count again and be
/// parked again after a counted build, on every warm launch.
#[test]
fn a_final_loop_counts_again_at_the_o3_bar() {
    let chunk = tier_threshold(2000) / LOOP_CHUNK_DIV;
    let at_threshold = (COST_HALF_LIFE_NS / std::f64::consts::LN_2 / LOOP_CHUNK_DIV as f64) as u64;
    assert_eq!(final_chunk_gap_of(chunk, false), at_threshold);
    let gap = final_chunk_gap_of(chunk, true);
    let insts_per_s = chunk as f64 * WORK_PER_UNIT as f64 * 1e9 / gap as f64;
    assert!((insts_per_s / PGO_MIN_WORK as f64 - 1.0).abs() < 0.01, "a chunk per gap is the PGO bar: {insts_per_s} insts/s");
    assert!(at_threshold / 2 > gap, "a loop at twice the threshold's rate stays final under PGO (gap {gap} ns)");
    assert!(at_threshold / 4 < gap, "one at four times it counts again (gap {gap} ns)");
}

/// Under PGO a final slot counts again only for a run of close chunks that lasts PGO_WORK_NS (a
/// burst ends before its counted build installs, and would be parked again); without PGO two
/// close chunks do. A slow chunk starts the run again.
#[test]
fn a_final_loop_counts_again_after_a_lasting_run() {
    let chunk = tier_threshold(2000) / LOOP_CHUNK_DIV;
    let gap = final_chunk_gap_of(chunk, true);
    let step = gap / 2;
    // a run of chunks at twice the bar from t0
    let t0 = 10_000_000_000u64;
    let (mut last, mut start) = (t0, t0);
    let mut t = t0;
    let mut counted_at = None;
    while t < t0 + 2 * PGO_WORK_NS {
        t += step;
        let (hot, run) = final_loop_chunk(last, start, t, chunk, true);
        (last, start) = (t, run);
        if hot {
            counted_at = Some(t);
            break;
        }
    }
    let at = counted_at.expect("a lasting run counts again");
    assert!(at - t0 >= PGO_WORK_NS && at - t0 < PGO_WORK_NS + gap, "it counts again once the run lasted PGO_WORK_NS ({} ns)", at - t0);
    // a burst: the run restarts at a slow chunk
    let (hot, run) = final_loop_chunk(t0 + PGO_WORK_NS / 2, t0, t0 + PGO_WORK_NS / 2 + gap, chunk, true);
    assert!(!hot && run == t0 + PGO_WORK_NS / 2 + gap, "a slow chunk starts the run again");
    // no PGO: two close chunks
    let (hot, _) = final_loop_chunk(t0, t0, t0 + final_chunk_gap_of(chunk, false) / 2, chunk, false);
    assert!(hot, "without PGO two close chunks count again");
}

/// The threshold is a rate: a steady rate over threshold x ln 2 / half-life tiers up, one under it
/// never does however long it runs (the old windowless counts reached any total), and a burst of
/// the threshold's cost tiers up at once.
#[test]
fn decayed_cost_is_a_rate_threshold() {
    let rate = (2000 * O3_CALL_UNITS) as f64;
    assert!(drive((rate * 0.85) as u64, 30, 120).is_none(), "under the rate: never");
    assert!(drive((rate * 1.25) as u64, 30, 120).is_some(), "over the rate: tiers up");
    // the race HUD: one call per frame of a big body
    assert!(drive(60 * MAX_WEIGHT, MAX_WEIGHT, 30).is_some(), "a 60 Hz fn of max weight tiers up");
    assert!(drive(10 * MAX_WEIGHT, MAX_WEIGHT, 120).is_none(), "a 10 Hz fn of max weight does not");
    assert!(drive(60 * MAX_WEIGHT, MAX_WEIGHT, 2).is_none(), "two seconds of a 60 Hz fn are not enough");
    assert!(drive(60 * 894, 894, 10).is_some(), "the race's Hud::draw_walk (weight 894) tiers up within 10 s");
    let t = drive(1_000_000_000, 20, 10).unwrap();
    assert!(t < 0.01, "a burst tiers up at once ({t} s)");
}

/// Why: every UI handler on a hot loop's stack went to O3 (rt_loop_hot credits each lukewarm
/// frame it walks past, and a credited window skipped the work test): in a slicing session 94%
/// of the compile CPU went to code no sample saw. A credited window is looked at at once, on
/// its own work: with too little it stays parked, with enough it goes to O3.
#[test]
fn a_lukewarm_slot_a_hot_loop_ran_under_needs_work_of_its_own() {
    isolated_test!(a_lukewarm_slot_a_hot_loop_ran_under_needs_work_of_its_own);
    let now = 100 * PGO_WORK_NS;
    let weights: &'static [u32] = Box::leak(vec![8u32; 4].into_boxed_slice());
    // its own code over the window since its last look: 4 blocks of 8 instructions, `runs` times
    let window = |id: u32, runs: u64| {
        let counters: &'static [AtomicU64] = Box::leak((0..4).map(|_| AtomicU64::new(runs)).collect());
        Counting { id, counters, weights, at: now - 10 * PGO_WORK_NS, lukewarm: true, mark: (0, now - 2 * PGO_MS * 1_000_000), mark_body: 0, parked: true, credited: false, last: 0 }
    };
    // a handler: a few calls a second; a loop driver: the bar's work over the window, twice over
    let per_window = (2 * PGO_MIN_WORK * 2 * PGO_MS / 1000).div_ceil(4 * 8);
    let (handler, driver, untouched) = (u32::MAX - 1, u32::MAX - 2, u32::MAX - 3);
    // a parked slot whose PGO_WORK_NS window lands just over the bar (5% over)
    let edge = u32::MAX - 6;
    let edge_window = Counting { mark: (0, now - PGO_WORK_NS), ..window(edge, (PGO_MIN_WORK + PGO_MIN_WORK / 20).div_ceil(4 * 8)) };
    // a slot parked again at its pick (pgo_park_profiled): its window starts at the park, its
    // counters at what they counted before it (ten windows' worth); credited, looked at now
    let reparked = u32::MAX - 7;
    let pre = 10 * per_window;
    let (pre_body, pre_eff) = (4 * pre * 8, 4 * pre * 8 + pre * PGO_ENTRY_OVERHEAD);
    let reparked_window = Counting { at: now - 2 * PGO_MS * 1_000_000, mark: (pre_eff, now - 2 * PGO_MS * 1_000_000), mark_body: pre_body, credited: true, ..window(reparked, pre + per_window) };
    COUNTING.lock().unwrap().extend([window(handler, 3), window(driver, per_window), window(untouched, per_window), edge_window, reparked_window]);
    assert!(pgo_credit(handler, true) && pgo_credit(driver, true), "both are lukewarm counting slots");
    pgo_poll_at(now);
    let left = |id: u32| COUNTING.lock().unwrap().iter().find(|e| e.id == id).map(|e| (e.parked, e.credited));
    assert_eq!(left(handler), Some((true, false)), "the handler stays parked in its counted code: a loop under it is not its work");
    assert_eq!(left(driver), None, "the driver's own work takes it to O3");
    assert_eq!(left(reparked), None, "so does the reparked slot's, over its window");
    // the rate each was queued at (tier_push): its record keeps its work less a window's worth at
    // that rate. Its blocks' own work over its window: 2x the bar, not diluted by the 10 s since
    // the driver's install, nor inflated by the counts before the reparked slot's park
    let queued_rate = |id: u32| {
        let g = PROFILED_HEAT.lock().unwrap();
        let e = g.iter().find(|e| e.id == id).unwrap();
        (body_work(e.counters, e.weights) - e.work) * 1000 / PGO_MS
    };
    assert_eq!(queued_rate(driver), 2 * PGO_MIN_WORK, "the driver's queue rate: its window's body work a second");
    assert_eq!(queued_rate(reparked), 2 * PGO_MIN_WORK, "the reparked slot's queue rate: its window's body work a second");
    assert_eq!(left(untouched), Some((true, false)), "a parked window no loop ran under waits for its PGO_WORK_NS look");
    // Why: the pick read the record against the O3 threshold, which a window at the bar fills
    // to about a quarter: the slot left at its pick, parked, and its next window queued it
    // again (a CAD session's slot went round 106 times in 200 s, never at O3). The pick reads
    // its counts: the window's promise holds in one round trip, and a slot whose code went
    // cold while it waited leaves for good
    assert_eq!(left(edge), None, "a window just over the bar queues the slot");
    assert_eq!(profiled_pick_cold(edge, now + 1_000_000), None, "its pick builds what its window queued");
    assert_eq!(profiled_pick_cold(driver, now + 1_000_000), None, "so does the driver's");
    assert_eq!(profiled_pick_cold(edge, now + PGO_WORK_NS), Some(0), "a pick a window later, its code idle since: cold, it leaves");
    {
        let g = PROFILED_HEAT.lock().unwrap();
        let e = g.iter().find(|e| e.id == edge).unwrap();
        for c in e.counters { c.fetch_add(PGO_MIN_WORK.div_ceil(4 * 8), Ordering::Relaxed); }
    }
    assert_eq!(profiled_pick_cold(edge, now + PGO_WORK_NS), None, "its code still working at the bar: built");
    // `why-tier parked`: the parked slots with the work of their last look and of their window so far
    let parked = tier_parked(now);
    let row = |id: u32| parked.iter().find(|p| p.0 == id).copied();
    // (its 3 entries each count PGO_ENTRY_OVERHEAD besides its blocks' 4 x 8 instructions)
    let handler_rate = (3 * (4 * 8 + PGO_ENTRY_OVERHEAD)) * 1_000_000_000 / (2 * PGO_MS * 1_000_000);
    assert_eq!(row(handler).map(|p| (p.1, p.2)), Some((handler_rate, handler_rate)), "the handler's last look and its window so far: its own work a second");
    assert_eq!(row(untouched).map(|p| p.1), Some(0), "a parked slot not looked at since it parked has no last look");
    assert!(row(untouched).is_some_and(|p| p.2 >= PGO_MIN_WORK), "its window so far shows the work its next look takes to O3");
    assert_eq!(row(driver), None, "the driver is not parked");
}

#[test]
fn pgo_idle_parks_at_one_second() {
    isolated_test!(pgo_idle_parks_at_one_second);
    let at = 1_000_000_000;
    let counters = Box::leak(Box::new([AtomicU64::new(0)]));
    COUNTING.lock().unwrap().push(Counting {
        id: 0, counters, weights: &[1], at, lukewarm: false, mark: (0, at),
        mark_body: 0, parked: false, credited: false, last: 0,
    });
    pgo_poll_at(at + 900_000_000);
    assert!(!COUNTING.lock().unwrap()[0].parked, "the zero-count window is still active at 900 ms");
    pgo_poll_at(at + 1_000_000_000);
    assert!(COUNTING.lock().unwrap()[0].parked, "the idle slot parks at one second");
}

/// Why: a small fn's counts leave out its call, frame and return, so one called 50k times a second
/// whose 5 instructions show 250k of work a second was parked, though its entries cost more than
/// the bar. PGO_ENTRY_OVERHEAD per entry takes it over the bar (PGO_MIN_WORK), and only there: its
/// place in the O3 queue stays its blocks' own work, below a loop kernel doing more.
#[test]
fn pgo_overhead_does_not_invert_queue_priority() {
    isolated_test!(pgo_overhead_does_not_invert_queue_priority);
    let now = 100 * PGO_WORK_NS;
    // a window of one second, closed by its entries (PGO_ENTRIES)
    let window = |id: u32, counts: &[u64], weights: &[u32]| {
        let counters: &'static [AtomicU64] = Box::leak(counts.iter().map(|&c| AtomicU64::new(c)).collect());
        let weights: &'static [u32] = Box::leak(weights.to_vec().into_boxed_slice());
        Counting { id, counters, weights, at: now - 1_000_000_000, lukewarm: false, mark: (0, now - 1_000_000_000), mark_body: 0, parked: false, credited: false, last: 0 }
    };
    let (helper, kernel) = (u32::MAX - 11, u32::MAX - 12);
    // the helper: 50k calls of 5 instructions; the kernel: 25k entries of 4, its loop block 50k
    // iterations of 8 (500k of its own work)
    let (h, k) = (window(helper, &[50_000], &[5]), window(kernel, &[25_000, 50_000], &[4, 8]));
    assert!(body_work(h.counters, h.weights) < PGO_MIN_WORK && effective_work(h.counters, h.weights) >= PGO_MIN_WORK, "the helper is over the bar only with its entries' overhead");
    assert!(effective_work(k.counters, k.weights) >= PGO_MIN_WORK, "the kernel is over the bar");
    assert!(effective_work(h.counters, h.weights) > effective_work(k.counters, k.weights), "in effective work the helper would rank first");
    COUNTING.lock().unwrap().extend([h, k]);
    pgo_poll_at(now);
    let left = |id: u32| COUNTING.lock().unwrap().iter().any(|e| e.id == id);
    assert!(!left(helper), "the helper is queued for O3, not parked");
    assert!(!left(kernel), "the kernel is queued for O3");
    // the rate it was pushed at (tier_push): its record keeps its work less a window's worth at
    // that rate (a worker may already have taken the entry off the queue)
    let heat = |id: u32| PROFILED_HEAT.lock().unwrap().iter().find(|e| e.id == id).map(|e| (body_work(e.counters, e.weights), e.work, e.queued.0)).unwrap();
    let rate = |id: u32| { let (total, work, _) = heat(id); (total - work) * 1000 / PGO_MS };
    assert_eq!(rate(helper), 50_000 * 5, "the helper's queue rate: its blocks' own work a second");
    assert_eq!(rate(kernel), 25_000 * 4 + 50_000 * 8, "the kernel's queue rate: its blocks' own work a second");
    assert!(rate(helper) < rate(kernel), "the kernel ranks above the helper");
    assert_eq!(heat(helper).2, 50_000 * (5 + PGO_ENTRY_OVERHEAD), "its pick measures from its effective work");
}

/// Why: a hot loop charged every JIT frame under it, up to 64 of them, and the counted builds
/// of the callers far down were waste (LOOP_CALLERS). The two callers right under the loop are
/// charged, or credited if lukewarm; the walk goes on past the rest for SPEC-V's twin callers.
#[test]
fn a_hot_loop_charges_the_two_callers_right_under_it() {
    isolated_test!(a_hot_loop_charges_the_two_callers_right_under_it);
    let threshold = tier_threshold(2000);
    // the loop's slot 0 (a recursion of it first), counting callers 1, 3 and 5, lukewarm 2 and 4
    // in their counted windows, 7 queued for O3 (6 under it is never reached)
    let recs: Vec<Vec<AtomicU64>> = (0..8).map(|_| (0..10).map(|_| AtomicU64::new(threshold)).collect()).collect();
    for (c, r) in recs.iter().enumerate() {
        r[3].store(if [2, 4, 7].contains(&c) { T_QUEUED } else { T_COUNTING }, Ordering::Relaxed);
        r[5].store(0, Ordering::Relaxed);
    }
    let window = |id: u32| Counting { id, counters: &[], weights: &[], at: 0, lukewarm: true, mark: (0, 0), mark_body: 0, parked: true, credited: false, last: 0 };
    COUNTING.lock().unwrap().extend([window(2), window(4)]);
    let mut seen = Vec::new();
    unsafe { loop_walk(0, threshold, [0, 1, 2, 3, 4, 5, 7, 6].into_iter(), |c| recs[c as usize].as_ptr(), |c, at| seen.push((c, at))) };
    let charged = |c: usize| (recs[c][0].load(Ordering::Relaxed) == 0, recs[c][5].load(Ordering::Relaxed) & LOOP_CHARGED != 0);
    assert_eq!(charged(1), (true, true), "the caller right under the loop is charged");
    let credited = |id: u32| COUNTING.lock().unwrap().iter().find(|e| e.id == id).map(|e| e.credited);
    assert_eq!(credited(2), Some(true), "the second, lukewarm, is credited");
    assert_eq!([charged(3), charged(5)], [(false, false); 2], "the callers further down are not charged");
    assert_eq!(credited(4), Some(false), "nor credited");
    assert_eq!(charged(6), (false, false));
    assert_eq!(seen, [(1, 0), (2, 1), (3, 2), (4, 3), (5, 4), (7, 5)], "the twin callers: every frame down to the one queued for O3");
}

/// Why: a live session froze for good. Its owner held the code tables' read lock across a type
/// query, whose const evaluation compiled lazily and asked for the write lock to index the code
/// (`index_code`); the app's thread, walking the callers under its hot loop (`rt_loop_hot`),
/// asked for a read behind that queued writer, and so waited on the owner, which waited on
/// itself. An app thread's walk never waits on the tables: with a reader holding them and an
/// install queued it returns at once, and once the install is done it finds the caller.
#[test]
fn a_hot_loop_s_caller_walk_never_waits_behind_a_queued_install() {
    let path = std::env::temp_dir().join(format!("relax-loop-callers-{}.rs", std::process::id()));
    std::fs::write(&path, "#![no_std] pub fn caller() {}").unwrap();
    let session = std::sync::Arc::new(crate::Session::default());
    let mut prog = crate::program::Program::new(&session);
    prog.load_crate("loop_callers", path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
    std::fs::remove_file(&path).unwrap();
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut u = Unit::new(prog, tcx, 0);
    let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == "caller").unwrap();
    let id = u.fn_id(FnKey::Inst(d, vec![]));
    // a caller's body (its addresses alone: nothing runs it) and a frame record returning into it
    let body = vec![0u8; 64];
    let at = body.as_ptr() as u64;
    let frame: [u64; 2] = [0, at + 16];
    let fp = frame.as_ptr() as u64;
    let up = &mut *u as *mut Unit as usize;

    let held = u.code.read().unwrap();
    // the install, as the owner's compile makes it: its write lock waits for the reader
    let install = std::thread::spawn(move || unsafe { (*(up as *mut Unit)).index_code(at, 64, id, None, None) });
    let queued = std::time::Instant::now();
    while u.code.try_read().is_ok() {
        assert!(queued.elapsed().as_secs() < 20, "the install's write lock never queued");
        std::thread::yield_now();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let walk = std::thread::spawn(move || {
        let mut out = [0u32; LOOP_FRAMES];
        tx.send(unsafe { loop_callers(&*(up as *const Unit), fp, &mut out) }).unwrap();
    });
    let busy = rx.recv_timeout(std::time::Duration::from_secs(10));
    drop(held);
    install.join().unwrap();
    walk.join().unwrap();
    assert_eq!(busy, Ok(None), "the walk returns at once, its callers uncharged, while a reader holds the tables and an install waits");
    let mut out = [0u32; LOOP_FRAMES];
    assert_eq!(unsafe { loop_callers(&u, fp, &mut out) }, Some(1), "with the tables free, the walk finds the caller");
    assert_eq!(out[0], id, "the caller is the installed body's slot");
    drop(body);
}

/// Idle code decays to nothing (no work while it is idle: the decay is applied at its next check).
#[test]
fn idle_cost_decays() {
    assert_eq!(cost_decay(40_000, 120_000_000_000), 0);
    assert_eq!(cost_decay(40_000, 0), 40_000);
    assert!((19_999..=20_000).contains(&cost_decay(40_000, COST_HALF_LIFE_NS as u64)));
    assert_eq!(cost_spread(1000, 0), 1000);
    assert!(call_weight(0) == CALL_COST as u32 && call_weight(1 << 30) == MAX_WEIGHT as u32);
}

#[test]
fn warm_confirm_two_step_loop_and_verdict() {
    isolated_test!(warm_confirm_two_step_loop_and_verdict);
    HEADLESS.store(true, Ordering::Release);
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("warm_confirm", "#![no_std] pub fn calls() {} pub fn loops() {} pub fn rebuilt() {} pub fn cold() {}", &["calls", "loops", "rebuilt", "cold"], false);
    owner::call(owner::Class::Program, || unsafe {
        let threshold = u.tier1.as_ref().unwrap().threshold;
        let code = u.slots.stub(ids[0]);
        u.arm_counters_with_verdicts(&[(ids[0], code, crate::cache::TierVerdict::None, true, false),
            (ids[1], u.slots.stub(ids[1]), crate::cache::TierVerdict::Queued(1), false, false)]);
        let rec = tier_rec(&u.slots, ids[0]);
        let loops = tier_rec(&u.slots, ids[1]);
        let flags = |r: *const AtomicU64| (*r.add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK;
        assert_eq!(flags(rec), WARM_CONFIRM_INIT, "an unhinted image starts with one confirmation");
        u.rearm_counter(ids[0], code);
        assert_eq!(flags(rec), WARM_CONFIRM_INIT, "rearm preserves image heat");
        stored_tier_verdict(&u, ids[0], crate::cache::TierVerdict::Queued(1), true);
        assert_eq!(flags(rec), WARM_CONFIRM_INIT, "queued baseline still confirms");
        for r in [rec, loops] { tier_count_fresh(r, threshold, 1, 1); }
        let second = 1_000_000_000;
        (*rec.add(5)).fetch_or(LOOP_CHARGED, Ordering::Relaxed);
        tier_charge(rec, threshold);
        assert_eq!(tier_check(rec, threshold, 1, 1 + second), None);
        assert_eq!(flags(rec), 0);
        assert_eq!((*rec.add(5)).load(Ordering::Relaxed) & LOOP_CHARGED, 0, "call clears stale loop charge");
        assert_eq!((*rec.add(9)).load(Ordering::Relaxed), 0, "next window starts from zero");
        tier_charge(rec, threshold);
        assert_eq!(tier_check(rec, threshold, 1, 1 + 2 * second), Some(threshold), "second same-rate crossing graduates");
        tier_charge(loops, threshold);
        assert_eq!(tier_check_from(loops, threshold, 1, 1 + second, true), Some(threshold), "one sustained loop graduates immediately");
        assert_eq!(flags(loops), WARM_CONFIRM_INIT);
        stored_tier_verdict(&u, ids[1], crate::cache::TierVerdict::Queued(1), false);
        assert_eq!(flags(loops), WARM_CONFIRM_INIT, "queued optimised code still confirms this run's heat");

        let rebuilt = ids[2];
        let rebuilt_rec = tier_rec(&u.slots, rebuilt);
        let rebuilt_code = u.slots.stub(rebuilt);
        u.arm_counter_linked(rebuilt, rebuilt_code);
        assert_eq!(flags(rebuilt_rec), WARM_CONFIRM_INIT, "lazy cache links confirm heat");
        let cold = ids[3];
        u.arm_counter(cold, u.slots.stub(cold));
        assert_eq!(flags(tier_rec(&u.slots, cold)), 0, "cold compiles count immediately");
        build_rir_mode(&mut *u, rebuilt, RirMode::Normal).unwrap();
        assert!(u.fns[rebuilt as usize].meta().rir.is_some());
        assert_eq!(u.fns[rebuilt as usize].patch_gen(), 0);
        u.rearm_counter(rebuilt, rebuilt_code);
        assert_eq!(flags(rebuilt_rec), WARM_CONFIRM_INIT, "an unpatched rebuild preserves confirmation");
        u.fns[rebuilt as usize].meta_mut().patch_gen = 1;
        u.rearm_counter(rebuilt, rebuilt_code);
        assert_eq!(flags(rebuilt_rec), 0, "a live edit clears image confirmation");
    });
}

#[test]
fn warm_confirm_gates_startup_and_graduates_rapid_post_present_crossings() {
    isolated_test!(warm_confirm_gates_startup_and_graduates_rapid_post_present_crossings);
    const SECOND: u64 = 1_000_000_000;
    let threshold = tier_threshold(2000);
    let words: Vec<_> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
    let rec = words.as_ptr();
    let remaining = || (words[5].load(Ordering::Acquire) & WARM_CONFIRM_MASK) >> WARM_CONFIRM_SHIFT;
    HEADLESS.store(false, Ordering::Release);
    FIRST_PRESENT.store(false, Ordering::Release);
    unsafe {
        words[5].store(WARM_CONFIRM_INIT, Ordering::Release);
        tier_count_fresh(rec, threshold, 1, 1);
        for wall in [1 + SECOND, 1 + 2 * SECOND] {
            words[5].fetch_or(LOOP_CHARGED, Ordering::Relaxed);
            tier_charge(rec, threshold);
            assert_eq!(tier_check(rec, threshold, 1, wall), None);
            assert_eq!(remaining(), 1);
            assert_eq!(words[5].load(Ordering::Relaxed) & LOOP_CHARGED, 0);
            assert_eq!(words[9].load(Ordering::Relaxed), 0);
        }

        let present = 1 + 3 * SECOND;
        FIRST_PRESENT_NS.store(present, Ordering::Release);
        FIRST_PRESENT.store(true, Ordering::Release);
        for tick in 1..=5 {
            tier_charge(rec, threshold);
            let rate = tier_check(rec, threshold, 1, present + tick * SECOND / 10);
            assert_eq!(rate, (tick == 5).then_some(threshold * 10), "crossing {tick}");
            assert_eq!(remaining(), u64::from(tick < 4), "crossing {tick}");
            if tick <= 4 {
                assert_eq!(words[9].load(Ordering::Relaxed), if tick < 4 { threshold - 1 } else { 0 }, "crossing {tick}");
            }
        }

        // Two times the steady threshold rate. Check as soon as the real stub budget expires.
        words[5].store(WARM_CONFIRM_INIT, Ordering::Release);
        tier_count_fresh(rec, threshold, present, present);
        let per_second = 2 * 2000 * O3_CALL_UNITS;
        let mut rapid_refills = 0;
        let mut accepted = 0;
        for tick in 1..=8000 {
            let wall = present + tick * SECOND / 1000;
            tier_charge(rec, per_second / 1000);
            if words[0].load(Ordering::Relaxed) as i64 > 0 { continue; }
            let last = words[12].load(Ordering::Acquire);
            let before = remaining();
            if tier_check(rec, threshold, wall, wall).is_some() {
                assert_eq!(accepted, 1);
                assert!(rapid_refills > 0, "sub-threshold checks within a confirmation window");
                assert!(wall - present < 4_500_000_000);
                return;
            }
            accepted += before - remaining();
            if words[9].load(Ordering::Relaxed) != 0 && wall - last < 360_000_000 { rapid_refills += 1; }
        }
        panic!("steady heat did not graduate after {accepted} confirmations");
    }
}

#[test]
fn warm_confirm_sub_window_preserves_heat_for_fast_sustained_caller() {
    isolated_test!(warm_confirm_sub_window_preserves_heat_for_fast_sustained_caller);
    let threshold = tier_threshold(2000);
    let words: Vec<_> = (0..TIER_REC / 8).map(|_| AtomicU64::new(0)).collect();
    let rec = words.as_ptr();
    let present = 1_000_000_000;
    HEADLESS.store(false, Ordering::Release);
    FIRST_PRESENT_NS.store(present, Ordering::Release);
    FIRST_PRESENT.store(true, Ordering::Release);
    words[5].store(WARM_CONFIRM_INIT, Ordering::Release);
    unsafe { tier_count_fresh(rec, threshold, present, present) };
    let per_second = 10 * 2000 * O3_CALL_UNITS;
    let mut accepted = 0;
    let mut sub_window_hits = 0;
    for ms in 1..900 {
        let wall = present + ms * 1_000_000;
        unsafe { tier_charge(rec, per_second / 1000) };
        if words[0].load(Ordering::Relaxed) as i64 > 0 { continue; }
        let confirming = words[5].load(Ordering::Acquire) & WARM_CONFIRM_MASK != 0;
        if unsafe { tier_check(rec, threshold, wall, wall) }.is_some() {
            assert_eq!(accepted, 1);
            assert!(sub_window_hits >= 1);
            return;
        }
        let cost = words[9].load(Ordering::Relaxed);
        if confirming && words[5].load(Ordering::Acquire) & WARM_CONFIRM_MASK == 0 {
            assert!((WARM_CONFIRM_WINDOW_NS..=450_000_000).contains(&(wall - present)));
            assert_eq!(cost, 0);
            accepted += 1;
        } else if ms < 350 && cost == threshold - 1 {
            sub_window_hits += 1;
        }
    }
    panic!("sustained heat did not graduate in under 900 ms");
}

/// The addresses belong to an actual unit's executable window. These tests exercise its
/// dispatch and tier records without executing the synthetic prelinked bodies.
fn prelinked_test_body(u: &mut Unit, id: u32) -> u64 {
    let code = u.slots.stub(id);
    u.fns[id as usize].set_compiled(true);
    u.fns[id as usize].code = code;
    u.fns[id as usize].code_len = 8;
    SlotWord::of(&u.slots, id).store(code, Ordering::SeqCst);
    code
}

/// Seed the earlier queued decision on disk before exercising its replacement.
fn attach_queued_test_cache(u: &mut Unit, root: &std::path::Path, id: u32) -> u128 {
    use crate::cache::{tests::open_test_cache, CacheCell, TierVerdict};
    let mut cache = open_test_cache(u, root);
    let key = cache.inspect_key(u, id).unwrap();
    cache.record_tier_queued(u, id, 1234);
    cache.flush().unwrap();
    let reopened = open_test_cache(u, root);
    assert_eq!(reopened.tier_verdict_key(key), TierVerdict::Queued(1234));
    u.cache = Some(Box::new(CacheCell::new(reopened)));
    key
}

#[test]
fn profiled_pick_cold_persists_parked_verdict_over_queued() {
    isolated_test!(profiled_pick_cold_persists_parked_verdict_over_queued);
    use crate::cache::{tests::open_test_cache, TierVerdict};
    let at = wall_ns();
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("profiled_cold", "#![no_std] pub fn profiled() {}", &["profiled"], false);
    let id = ids[0];
    let root = std::env::temp_dir().join(format!("relax-profiled-cold-{}", std::process::id()));
    queue::stop_workers(std::time::Duration::from_secs(1));
    set_ahead_level(crate::options::AheadLevel::Balanced);
    let key = owner::call(owner::Class::Program, || unsafe {
        let key = attach_queued_test_cache(&mut u, &root, id);
        let code = prelinked_test_body(&mut u, id);
        u.arm_counter(id, code);
        (*tier_rec(&u.slots, id).add(3)).store(T_QUEUED, Ordering::Release);
        key
    });
    TIER_UNIT.store(&mut *u, Ordering::Release);
    PROFILED_HEAT.lock().unwrap().push(ProfiledHeat {
        id, counters: Box::leak(Box::new([AtomicU64::new(0)])), weights: Box::leak(Box::new([1])),
        work: 0, queued: (0, at),
    });
    // The production pick reads wall_ns itself. Let just the remainder of its idle window elapse.
    std::thread::sleep(std::time::Duration::from_nanos(PGO_WORK_NS.saturating_sub(wall_ns() - at)));
    assert!(o3_pick_cold((id, Q_PROFILED, at, 0)));
    owner::call(owner::Class::Program, || u.cache.as_mut().unwrap().flush().unwrap());
    assert_eq!(open_test_cache(&u, &root).tier_verdict_key(key), TierVerdict::Parked);
    TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn queued_leaf_finalization_persists_parked_verdict() {
    isolated_test!(queued_leaf_finalization_persists_parked_verdict);
    use crate::cache::{tests::open_test_cache, TierVerdict};
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("parked_leaf", "#![no_std] pub fn leaf() {}", &["leaf"], false);
    let id = ids[0];
    let root = std::env::temp_dir().join(format!("relax-parked-leaf-{}", std::process::id()));
    queue::stop_workers(std::time::Duration::from_secs(1));
    set_ahead_level(crate::options::AheadLevel::AotMax);
    let key = owner::call(owner::Class::Program, || unsafe {
        let key = attach_queued_test_cache(&mut u, &root, id);
        let code = prelinked_test_body(&mut u, id);
        let mut rir = relax_backend::rir::Func::new("leaf".into(), 0);
        rir.block();
        rir.blocks[0].term = relax_backend::rir::Term::Ret(Vec::new());
        u.fns[id as usize].meta_mut().rir = Some(std::sync::Arc::new(rir));
        u.fns[id as usize].code_len = 32;
        note_frame(id, 0, 0, false);
        u.arm_counter(id, code);
        (*tier_rec(&u.slots, id).add(3)).store(T_QUEUED, Ordering::Release);
        key
    });
    TIER_UNIT.store(&mut *u, Ordering::Release);
    run_o3((id, Q_CALLS, wall_ns(), 1234));
    assert_eq!(unsafe { (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) }, T_FINAL);
    owner::call(owner::Class::Program, || u.cache.as_mut().unwrap().flush().unwrap());
    assert_eq!(open_test_cache(&u, &root).tier_verdict_key(key), TierVerdict::Parked);
    TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}

/// The cap bounds what inlining adds to a recursive frame. A body's own
/// locals are needed at every tier, so its O3 build is cached as it is.
#[test]
fn o3_recursive_frame_cap_retries_inlined_overflow_and_caches_own_huge_frame() {
    isolated_test!(o3_recursive_frame_cap_retries_inlined_overflow_and_caches_own_huge_frame);
    use crate::cache::{tests::open_test_cache, warm_count as wc, TierVerdict};
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("recursive_frames", "#![no_std]
        #[inline(always)] pub fn helper(n: u32) -> u64 {
            let mut buf = [0u64; 2200];
            buf[(n as usize) & 2047] = n as u64;
            buf[((n >> 1) as usize) & 2047]
        }
        pub fn rec_inlined(n: u32) -> u64 {
            if n == 0 { return 1; }
            helper(n) ^ rec_inlined(n - 1)
        }
        pub fn rec_own_huge(n: u32) -> u64 {
            if n == 0 { return 1; }
            let mut buf = [0u64; 2200];
            buf[(n as usize) & 2047] = n as u64;
            rec_own_huge(n - 1) ^ buf[((n >> 1) as usize) & 2047]
        }", &["helper", "rec_inlined", "rec_own_huge"], false);
    let [helper, rec_inlined, rec_own_huge] = ids[..] else { unreachable!() };
    let up: *mut Unit = &mut *u;
    let root = std::env::temp_dir().join(format!("relax-recursive-frames-{}", std::process::id()));
    queue::stop_workers(std::time::Duration::from_secs(1));
    let key = owner::call(owner::Class::Program, || unsafe {
        // Keep the helper call in the starting RIR. O3 gets its own normal inline policy.
        let opt = u.opt;
        u.opt.inline = false;
        u.opt.inline_all = false;
        for id in [helper, rec_inlined, rec_own_huge] {
            let (code, pc, relocs) = compile_fn(up, id).unwrap();
            u.install(id, &code, &relocs, pc, 0).unwrap();
        }
        u.opt = opt;
        attach_queued_test_cache(&mut u, &root, rec_own_huge)
    });
    let frame = wc::get(wc::O3_FRAME);
    let written = wc::get(wc::O3_WRITTEN);
    assert!(unsafe { compile_tier1(up, rec_inlined) });
    owner::call(owner::Class::Program, || {
        u.flush_cache_records();
        u.cache.as_mut().unwrap().flush().unwrap();
    });
    assert!(u.fns[rec_inlined as usize].is_o3(Ordering::Acquire));
    assert_eq!(wc::get(wc::O3_FRAME), frame);
    assert_eq!(wc::get(wc::O3_WRITTEN), written + 1);
    assert_eq!(open_test_cache(&u, &root).slot_entry_rank(&u, rec_inlined), Some(Some(7)));
    assert!(unsafe { compile_tier1(up, rec_own_huge) });
    owner::call(owner::Class::Program, || {
        u.flush_cache_records();
        u.cache.as_mut().unwrap().flush().unwrap();
    });
    assert!(u.fns[rec_own_huge as usize].is_o3(Ordering::Acquire));
    assert_eq!(wc::get(wc::O3_FRAME), frame);
    assert_eq!(wc::get(wc::O3_WRITTEN), written + 2);
    let mut cache = open_test_cache(&u, &root);
    assert_eq!(cache.slot_entry_rank(&u, rec_own_huge), Some(Some(7)));
    assert_eq!(cache.tier_verdict_key(key), TierVerdict::Queued(1234));
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn settle_sweep_finalizes_unconfirmed_warm_baseline_without_o2_and_promotes_cold() {
    isolated_test!(settle_sweep_finalizes_unconfirmed_warm_baseline_without_o2_and_promotes_cold);
    use crate::cache::{tests::open_test_cache, CacheCell, TierVerdict};
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("settle_warm_base", "#![no_std] pub fn warm() {} pub fn cold() {}", &["warm", "cold"], false);
    let [warm, cold] = ids[..] else { unreachable!() };
    let root = std::env::temp_dir().join(format!("relax-settle-warm-base-{}", std::process::id()));
    queue::stop_workers(std::time::Duration::from_secs(1));
    owner::call(owner::Class::Program, || unsafe {
        u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
        let threshold = u.tier1.as_ref().unwrap().threshold;
        for id in [warm, cold] {
            let code = prelinked_test_body(&mut u, id);
            u.fns[id as usize].code_len = 256;
            u.fns[id as usize].set_base_code(true, Ordering::Relaxed);
            if id == warm { u.arm_counters_with_verdicts(&[(id, code, TierVerdict::None, true, false)]); }
            else { u.arm_counter(id, code); }
            tier_charge(tier_rec(&u.slots, id), 2 * threshold);
        }
        let rec = tier_rec(&u.slots, warm);
        assert_eq!((*rec.add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK, WARM_CONFIRM_INIT);
        assert_eq!((*tier_rec(&u.slots, cold).add(5)).load(Ordering::Relaxed) & WARM_CONFIRM_MASK, 0);
        assert_eq!(settle_sweep(&mut *u), (2, 1, 1));
        assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL);
        assert!(!installed_o2(&u, warm) && u.fns[warm as usize].is_base_code(Ordering::Relaxed));
        assert!(installed_o2(&u, cold));
    });
    let present = wall_ns().max(1);
    FIRST_PRESENT_NS.store(present, Ordering::Release);
    assert!(crate::postframe::image_window_open());
    assert!(!settle_eager_due(present + SETTLE_EAGER_DELAY_NS), "the startup window defers the eager checkpoint");
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn direct_stored_final_verdicts_and_lazy_rearm() {
    isolated_test!(direct_stored_final_verdicts_and_lazy_rearm);
    use crate::cache::TierVerdict::*;
    crate::borrowck::lazy::disable_gandalf();
    let names = ["plain", "park", "base", "queue", "standin", "o3", "twin", "patched"];
    let source = format!("#![no_std] {}", names.iter().map(|s| format!("pub fn {s}() {{}}")).collect::<Vec<_>>().join(" "));
    let (mut u, ids) = crate::jit::tests::unit_of("prelink_verdicts", &source, &names, false);
    owner::call(owner::Class::Program, || unsafe {
        let codes: Vec<_> = ids.iter().map(|&id| prelinked_test_body(&mut u, id)).collect();
        let recs: Vec<_> = ids.iter().map(|&id| tier_rec(&u.slots, id)).collect();
        let word = |i: usize, k| (*recs[i].add(k)).load(Ordering::Acquire);
        let batch = |i: usize, v, base, o3| (ids[i], codes[i], v, base, o3);
        (*recs[5].add(3)).store(T_QUEUED, Ordering::Release);
        PGO_DECIDES.store(!pgo_on(&u.prog.session.options), Ordering::Relaxed);
        arm_prelinked(&mut u, &[batch(0, None, false, false), batch(1, Parked, true, false),
            batch(6, None, false, false), batch(7, None, false, false)]);
        assert_eq!(TIER_UNIT.load(Ordering::Acquire), &mut *u as *mut Unit);
        assert_eq!(PGO_DECIDES.load(Ordering::Relaxed), pgo_on(&u.prog.session.options));
        for i in [0, 1, 6, 7] {
            assert_eq!((word(i, 2), word(i, 3), slot_word(&u, ids[i])), (0, T_FINAL, codes[i]));
            assert_eq!(word(i, 5) & WARM_CONFIRM_MASK, WARM_CONFIRM_INIT, "arming a direct final retains image confirmation");
            assert_eq!(word(i, 5) & (STORED_FINAL | STORED_PARKED), if i == 1 { STORED_FINAL | STORED_PARKED } else { STORED_FINAL });
        }
        let (_, rows) = tier_explain_at(&u, ids[0], Option::None);
        assert!(rows.iter().any(|(label, value)| label == "count stub" && value.contains("deferred (direct final")));
        arm_prelinked(&mut u, &[batch(2, None, true, false), batch(3, Queued(357), false, false),
            batch(4, Queued(0), false, false), batch(5, None, false, true)]);
        for i in [2, 3, 4] {
            assert_eq!(word(i, 3), T_COUNTING);
            assert_eq!(word(i, 5) & WARM_CONFIRM_MASK, WARM_CONFIRM_INIT);
            assert_ne!(word(i, 2), 0);
            assert_eq!(slot_word(&u, ids[i]), word(i, 2));
        }
        assert_eq!((word(5, 2), word(5, 3)), (0, T_QUEUED));
        assert!(ids.iter().all(|id| PRELINKED_AHEAD.lock().unwrap().contains(id)));
        assert!(ready_twin(&mut *u, ids[6]).is_some());
        assert_ne!(word(6, 2), 0);
        assert_eq!((word(6, 3), slot_word(&u, ids[6])), (T_COUNTING, word(6, 2)));
        let replacement = codes[6];
        u.fns[ids[7] as usize].code = replacement;
        u.fns[ids[7] as usize].meta_mut().patch_gen = 1;
        SlotWord::of(&u.slots, ids[7]).store(replacement, Ordering::SeqCst);
        assert_eq!(settle_rearm_all(&mut *u, true), (0, 1, 2));
        assert_eq!((word(0, 3), slot_word(&u, ids[0])), (T_COUNTING, word(0, 2)));
        assert_ne!(word(0, 2), 0);
        assert_eq!(word(1, 2), 0, "parked until a non-periodic rearm");
        assert_eq!(word(7, 2), 0, "the periodic recount cannot use a replaced body");
        assert_eq!(settle_rearm_all(&mut *u, false), (2, 0, 0));
        assert_eq!(word(7, 1), replacement);
        assert_eq!(word(1, 5) & WARM_CONFIRM_MASK, WARM_CONFIRM_INIT, "materializing an unchanged body preserves confirmation");
        assert_eq!(word(7, 5) & WARM_CONFIRM_MASK, 0, "materializing a live-edited body clears confirmation");
        for i in [1, 7] {
            assert_ne!(word(i, 2), 0);
            assert_eq!((word(i, 3), slot_word(&u, ids[i])), (T_COUNTING, word(i, 2)));
        }
    });
}

#[test]
fn loop_unfinal_queued_cold_pick_never_publishes_null() {
    isolated_test!(loop_unfinal_queued_cold_pick_never_publishes_null);
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("prelink_loop", "#![no_std] pub fn hot() {} pub fn queued() {}", &["hot", "queued"], false);
    // Drive both the owner and the pick explicitly in this isolated process.
    queue::stop_workers(std::time::Duration::from_secs(1));
    owner::call(owner::Class::Program, || unsafe {
        let id = ids[0];
        let code = prelinked_test_body(&mut u, id);
        let cold = prelinked_test_body(&mut u, ids[1]);
        u.arm_counters_with_verdicts(&[(id, code, crate::cache::TierVerdict::None, false, false)]);
        let rec = tier_rec(&u.slots, id);
        let threshold = u.tier1.as_ref().unwrap().threshold;
        assert!(!settle_unfinal(&u, id, threshold));
        PGO_DECIDES.store(false, Ordering::Relaxed);
        (*rec.add(4)).store(tier_clock(), Ordering::Relaxed);
        rt_loop_hot(u.slots.tier(id) + TIER_LOOP, 0);
        assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_FINAL, "the owner has not emitted the stub");
        assert_eq!(slot_word(&u, id), code);
        assert!(PENDING_STUB_ARMS.lock().unwrap().contains(&(&*u as *const Unit as usize, id)));
        let other = tier_rec(&u.slots, ids[1]);
        tier_count_fresh(other, threshold, tier_clock(), wall_ns());
        (*other.add(1)).store(cold, Ordering::Relaxed);
        (*other.add(3)).store(T_QUEUED, Ordering::Release);
        assert!(!o3_pick_cold((ids[1], Q_LOOP, 0, 0)));
        assert_eq!(slot_word(&u, ids[1]), cold);
        drain_pending_stub_arms();
        let stub = (*rec.add(2)).load(Ordering::Acquire);
        assert_ne!(stub, 0);
        assert_eq!(((*rec.add(3)).load(Ordering::Acquire), slot_word(&u, id)), (T_COUNTING, stub));
        assert!(queue_counting(&u, id, rec, Q_LOOP, 1));
        assert_eq!(tier_why(rec).load(Ordering::Acquire) & INBOX_WHY_MASK, Q_LOOP as u32);
        assert_eq!(slot_word(&u, id), code);
        assert!(o3_pick_cold((id, Q_LOOP, 0, 0)));
        assert_eq!(slot_word(&u, id), stub);
    });
}

/// Why: a lukewarm slot's counted window ran PGO_MS (250 ms) however much work it showed, so a
/// startup kernel that did its bar's worth in 15 ms waited out the rest in counted code. A window
/// that shows PGO_BURST_WORK of its own work with a closed count goes at once (over the bar
/// whatever the rest would bring); one short of either, or parked and not credited, waits as
/// before. A first window under the bar parks at PGO_FIRST_PARK_NS, not PGO_WORK_NS.
#[test]
fn pgo_burst_early_graduates_lukewarm_without_250ms_wait() {
    isolated_test!(pgo_burst_early_graduates_lukewarm_without_250ms_wait);
    let now = 100 * PGO_WORK_NS;
    let since = |ns: u64| now - ns;
    // an entry block of 10 instructions and a loop block of 10: `entries` and `loops` runs
    let window = |id: u32, entries: u64, loops: u64, ago: u64| {
        let counters: &'static [AtomicU64] = Box::leak(vec![AtomicU64::new(entries), AtomicU64::new(loops)].into_boxed_slice());
        let weights: &'static [u32] = Box::leak(vec![10u32, 10].into_boxed_slice());
        Counting { id, counters, weights, at: since(ago), lukewarm: true, mark: (0, since(ago)), mark_body: 0, parked: false, credited: false, last: 0 }
    };
    let ms15 = 15_000_000;
    let (burst, short, open, parked, credited, first_park, first_look) = (u32::MAX - 21, u32::MAX - 22, u32::MAX - 23, u32::MAX - 24, u32::MAX - 25, u32::MAX - 26, u32::MAX - 27);
    let b = window(burst, PGO_ENTRIES, 25_000, ms15);
    assert!(effective_work(b.counters, b.weights) >= PGO_BURST_WORK, "the burst window shows the burst's work");
    COUNTING.lock().unwrap().extend([
        b,
        window(short, PGO_ENTRIES, 12_000, ms15),
        window(open, PGO_ENTRIES - 1, 25_000, ms15),
        Counting { parked: true, ..window(parked, PGO_ENTRIES, 25_000, ms15) },
        Counting { parked: true, credited: true, ..window(credited, PGO_ENTRIES, 25_000, ms15) },
        window(first_park, 3, 10, 600_000_000),
        window(first_look, 3, 10, 300_000_000),
    ]);
    pgo_poll_at(now);
    let left = |id: u32| COUNTING.lock().unwrap().iter().find(|e| e.id == id).map(|e| e.parked);
    let queued = |id: u32| PROFILED_HEAT.lock().unwrap().iter().any(|e| e.id == id);
    let ready: Vec<u32> = [burst, short, open, parked, credited].into_iter().filter(|&id| queued(id)).collect();
    assert_eq!(ready, vec![burst, credited], "the burst and the credited burst go to O3 15 ms into their windows");
    assert_eq!(left(burst), None, "the burst left counting");
    assert_eq!(left(short), Some(false), "half the burst's work waits for its PGO_MS window");
    assert_eq!(left(open), Some(false), "the burst's work with its count still open waits");
    assert_eq!(left(parked), Some(true), "a parked slot no loop ran under waits for its PGO_WORK_NS look");
    assert_eq!(left(first_park), Some(true), "a first window under the bar parks at PGO_FIRST_PARK_NS");
    assert_eq!(left(first_look), Some(false), "and not before it");
}

/// A RIR body of the given blocks (terms) whose block `call.0` ends its instructions with `call.1`.
fn shaped_func(terms: Vec<relax_backend::rir::Term>, calls: Vec<(usize, relax_backend::rir::Callee)>) -> relax_backend::rir::Func {
    use relax_backend::rir::{Block, Func, Inst};
    let mut f = Func::new("shaped".into(), 0);
    for term in terms {
        f.blocks.push(Block { insts: Vec::new(), pos: Vec::new(), term, term_pos: 0, count: -1.0 });
    }
    for (b, c) in calls {
        f.blocks[b].insts.push(Inst::Call(c, Vec::new(), Vec::new()));
        f.blocks[b].pos.push(0);
    }
    f
}

/// DIRECT-O3: a straight-line body or one small loop kernel with no indirect call skips its
/// counted build (StaticHeat::direct_o3), and its O3 build takes counts from its structure (entry
/// 1, loop 100, panic paths 0); a branchy body, a switch with several arms, an indirect call or a
/// large body keeps its counted build.
#[test]
fn static_heat_direct_o3_bypasses_single_loop_and_keeps_branchy_and_ic() {
    use relax_backend::rir::{Callee, Cls, Func, SwitchTable, Term};
    let mut v = Func::new("vregs".into(), 0);
    let c = v.vreg(Cls::I);
    // straight-line
    let straight = shaped_func(vec![Term::Ret(Vec::new())], Vec::new());
    let h = classify_static_heat(&straight);
    assert_eq!(h, StaticHeat { max_loop_depth: 0, branch_entropy: 0, indirect_calls: 0, non_cold_blocks: 1 });
    assert!(h.direct_o3(), "a straight-line body goes to O3 directly");
    // one loop (its latch a branch back to its header) with a panic path off it
    let looped = shaped_func(vec![Term::Jump(1), Term::Branch(c, 3, 2), Term::Ret(Vec::new()), Term::Branch(c, 1, 4), Term::Unreachable], Vec::new());
    let h = classify_static_heat(&looped);
    assert_eq!((h.max_loop_depth, h.branch_entropy, h.non_cold_blocks), (1, 1, 4), "the header's exit test is one branch, the latch none, the panic block cold");
    assert!(h.direct_o3(), "a single-loop kernel goes to O3 directly");
    assert_eq!(static_heat_counts(&looped), vec![1.0, 100.0, 1.0, 100.0, 0.0], "entry 1, loop blocks 100, the rest 1, the panic path 0");
    assert!(relax_backend::profile::has_counts(&{ let mut f = looped.clone(); for (b, n) in f.blocks.iter_mut().zip(static_heat_counts(&looped)) { b.count = n; } f }), "its build is a counted root");
    // branchy: two conditional branches
    let branchy = shaped_func(vec![Term::Branch(c, 1, 2), Term::Branch(c, 3, 4), Term::Ret(Vec::new()), Term::Ret(Vec::new()), Term::Ret(Vec::new())], Vec::new());
    assert_eq!(classify_static_heat(&branchy).branch_entropy, 2);
    assert!(!classify_static_heat(&branchy).direct_o3(), "a branchy body keeps its counted build (its branch bias)");
    // a switch with four arms
    let switch = shaped_func(vec![Term::Switch(c, std::sync::Arc::new(SwitchTable::new(0, vec![1, 2, 3], 4))), Term::Ret(Vec::new()), Term::Ret(Vec::new()), Term::Ret(Vec::new()), Term::Ret(Vec::new())], Vec::new());
    assert_eq!(classify_static_heat(&switch).branch_entropy, 3, "each arm past the first is a branch");
    assert!(!classify_static_heat(&switch).direct_o3(), "a multi-arm switch keeps its counted build");
    // an indirect call in a straight line
    let ic = shaped_func(vec![Term::Ret(Vec::new())], vec![(0, Callee::Indirect(c))]);
    assert_eq!(classify_static_heat(&ic).indirect_calls, 1);
    assert!(!classify_static_heat(&ic).direct_o3(), "an indirect call keeps its counted build (its inline cache)");
    // a long straight chain
    let mut chain: Vec<Term> = (1..20).map(Term::Jump).collect();
    chain.push(Term::Ret(Vec::new()));
    let h = classify_static_heat(&shaped_func(chain, Vec::new()));
    assert_eq!(h.non_cold_blocks, 20);
    assert!(!h.direct_o3(), "a large body keeps its counted build");
}

/// Why: an O2 build queued beside a slot's O3 build was dropped or replaced when the O3 code came
/// (O2 beat O3: its CPU wasted). It is not queued while the slot counts on its way to O3, waits
/// as a counted window's O3 entry (PROFILED_HEAT) or has an O3 entry queued less than
/// O2_OFFER_WAIT_NS; a parked slot's O2 build (its cache entry) and a starved O3 entry's are.
#[test]
fn o2_superseded_skips_profiled_and_fresh_o3_but_allows_parked_and_starved() {
    isolated_test!(o2_superseded_skips_profiled_and_fresh_o3_but_allows_parked_and_starved);
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("o2_superseded", "#![no_std] pub fn counting() {} pub fn profiled() {} pub fn parked() {} pub fn fresh() {} pub fn starved() {}", &["counting", "profiled", "parked", "fresh", "starved"], false);
    let up: *mut Unit = &mut *u;
    let counters: &'static [AtomicU64] = Box::leak(vec![AtomicU64::new(0)].into_boxed_slice());
    let weights: &'static [u32] = Box::leak(vec![1u32].into_boxed_slice());
    // (windows begun now: a background poll ends none of them during the test)
    let t = wall_ns();
    let counting = |id: u32, parked: bool| Counting { id, counters, weights, at: t, lukewarm: parked, mark: (0, t), mark_body: 0, parked, credited: false, last: 0 };
    COUNTING.lock().unwrap().extend([counting(ids[0], false), counting(ids[2], true)]);
    PROFILED_HEAT.lock().unwrap().push(ProfiledHeat { id: ids[1], counters, weights, work: 0, queued: (0, 0) });
    // O3 entries of the tiering unit, held in the queue (O3 stopped: no worker takes them)
    TIER_STOP.store(true, Ordering::SeqCst);
    TIER_UNIT.store(up, Ordering::SeqCst);
    let at = wall_ns();
    for id in [ids[3], ids[4]] {
        queue::push(queue::Job::O3((id, Q_CALLS, at, 1)), at);
    }
    while wall_ns() <= at + 1 {}
    unsafe {
        assert!(o2_superseded(up, ids[0]), "a slot counting on its way to O3");
        assert!(o2_superseded(up, ids[1]), "a counted window's queued O3 entry");
        assert!(!o2_superseded(up, ids[2]), "a parked slot: its O2 build is its cache entry");
        assert!(o2_superseded(up, ids[3]), "an O3 entry queued less than O2_OFFER_WAIT_NS ago");
        assert!(!o2_superseded_at(up, ids[4], 1), "a starved O3 entry (past its offer wait) gets its O2 build meanwhile");
    }
    TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
}

/// Why: the settled state waited SETTLE_QUIET_NS (3 s) after the startup's tiering drained, then
/// a SETTLE_WINDOW_NS (4 s) window: 7 s after the last O3 build before the first sweep. The run's
/// first window now opens SETTLE_EAGER_DELAY_NS after the first present and is kept through the
/// drain, so the sweep follows SETTLE_QUIET_NS (350 ms) of quiet. Later windows open on a quiet
/// program, close when tiering moves, and last SETTLE_WINDOW_NS (a periodic look's first, two
/// half-lives: SETTLE_PERIODIC_WINDOW_NS).
#[test]
fn settle_tier_continuous_checkpoint_completes_without_7s_wait() {
    let mut st = SettleTier { seen: [u64::MAX; 2], at_final: [0; 2], quiet_since: 0, window_at: 0, final_at: 0, rounds: 0, epoch: 0 };
    let s = 1_000_000_000u64;
    let t0 = 10 * s;
    assert_eq!(settle_step(&mut st, t0, false, false), SettleStep::Wait, "before SETTLE_EAGER_DELAY_NS past the present: no window");
    assert_eq!(settle_step(&mut st, t0, false, true), SettleStep::Checkpoint { eager: true }, "then the first window opens, the startup's O3 still running");
    assert_eq!(st.window_at, t0);
    st.quiet_since = t0 + s / 2;
    assert_eq!(settle_step(&mut st, t0 + s / 2, false, true), SettleStep::Wait, "O3 and PGO drain");
    assert_eq!(st.window_at, t0, "the first window is kept through the drain");
    // the last O3 install at t0 + 1.2 s
    let drained_at = t0 + 6 * s / 5;
    st.quiet_since = drained_at;
    assert_eq!(settle_step(&mut st, drained_at + SETTLE_QUIET_NS - 1, true, true), SettleStep::Wait, "the quiet first");
    assert_eq!(settle_step(&mut st, drained_at + SETTLE_QUIET_NS, true, true), SettleStep::Sweep, "then the sweep at once, its window run since the checkpoint");
    assert_eq!((st.rounds, st.window_at), (1, 0));
    // round 1: a window on a quiet program, closed when tiering moves
    let t1 = drained_at + SETTLE_QUIET_NS + 1;
    assert_eq!(settle_step(&mut st, t1, true, true), SettleStep::Checkpoint { eager: false });
    st.quiet_since = t1 + s / 4;
    assert_eq!(settle_step(&mut st, t1 + s / 4, false, true), SettleStep::Wait);
    assert_eq!(st.window_at, 0, "a later window closes when tiering moves");
    let t2 = t1 + s / 4 + SETTLE_QUIET_NS;
    assert_eq!(settle_step(&mut st, t2, true, true), SettleStep::Checkpoint { eager: false }, "and opens again on the quiet");
    assert_eq!(settle_step(&mut st, t2 + SETTLE_WINDOW_NS - 1, true, true), SettleStep::Wait);
    assert_eq!(settle_step(&mut st, t2 + SETTLE_WINDOW_NS, true, true), SettleStep::Sweep, "a round's window: SETTLE_WINDOW_NS");
    assert!(SETTLE_WINDOW_NS >= SETTLE_RATE_MIN_NS, "a window long enough for the sweep's rates");
    // a periodic look's epoch: its first window two half-lives (STORED_RISE reads it)
    let mut st = SettleTier { epoch: 3, at_final: [1, 0], ..st };
    st.rounds = 0;
    st.window_at = 0;
    let t3 = t2 + 100 * s;
    st.quiet_since = 0;
    assert_eq!(settle_step(&mut st, t3, true, true), SettleStep::Checkpoint { eager: false }, "no eager window outside the run's first round");
    assert_eq!(settle_step(&mut st, t3 + SETTLE_WINDOW_NS, true, true), SettleStep::Wait, "a periodic look's first window is longer");
    assert_eq!(settle_step(&mut st, t3 + SETTLE_PERIODIC_WINDOW_NS, true, true), SettleStep::Sweep);
    assert_eq!(SETTLE_PERIODIC_WINDOW_NS as f64, 2.0 * COST_HALF_LIFE_NS, "two half-lives");
}

/// Why: the settle waited for every O2 job, verified O1 rebuilds included, whose background
/// trickle kept a large app's settle from starting for 30 s after its O3 work drained; and its
/// first window, opened eagerly while a long cold O3 burst still ran, read every slot that ran
/// once in that burst as running (14k slots given O2 builds). The settle waits for O2 builds
/// other than verified rebuilds only (queued or running), and a first window that spanned a burst
/// longer than SETTLE_EAGER_SPAN_NS opens again on the quiet program: its sweep a
/// SETTLE_WINDOW_NS later.
#[test]
fn settle_tier_does_not_wait_on_o1v_and_recheckpoints_after_long_o3_burst() {
    let mut st = SettleTier { seen: [u64::MAX; 2], at_final: [0; 2], quiet_since: 0, window_at: 0, final_at: 0, rounds: 0, epoch: 0 };
    let s = 1_000_000_000u64;
    let t0 = 10 * s;
    assert_eq!(settle_step(&mut st, t0, false, true), SettleStep::Checkpoint { eager: true }, "the eager window opens");
    // a cold O3 burst of 5 s: the eager window stays open through it
    let drained_at = t0 + 5 * s;
    st.quiet_since = drained_at;
    assert_eq!(settle_step(&mut st, drained_at, false, true), SettleStep::Wait, "the burst runs");
    assert_eq!(st.window_at, t0, "the first window is kept through the drain");
    let t1 = drained_at + SETTLE_QUIET_NS;
    assert_eq!(settle_step(&mut st, t1, true, true), SettleStep::Checkpoint { eager: false }, "a window over a long burst opens again on the quiet program");
    assert_eq!((st.window_at, st.rounds), (t1, 0), "still the first round, its window from the quiet");
    assert_eq!(settle_step(&mut st, t1 + SETTLE_WINDOW_NS - 1, true, true), SettleStep::Wait, "the clean window runs its length");
    assert_eq!(settle_step(&mut st, t1 + SETTLE_WINDOW_NS, true, true), SettleStep::Sweep, "then the sweep, once, a SETTLE_WINDOW_NS after the quiet");
    assert_eq!((st.rounds, st.window_at), (1, 0));
    assert!(SETTLE_QUIET_NS + SETTLE_WINDOW_NS < 2 * s, "the settle sweeps within 2 s of the drain");
    // a short burst: the eager window's sweep at once (no second window)
    let mut st = SettleTier { seen: [u64::MAX; 2], at_final: [0; 2], quiet_since: 0, window_at: 0, final_at: 0, rounds: 0, epoch: 0 };
    assert_eq!(settle_step(&mut st, t0, false, true), SettleStep::Checkpoint { eager: true });
    st.quiet_since = t0 + s;
    assert_eq!(settle_step(&mut st, t0 + s + SETTLE_QUIET_NS, true, true), SettleStep::Sweep, "an eager window within SETTLE_EAGER_SPAN_NS sweeps at the quiet");

    // the queue's count the settle reads: O2 builds other than verified O1 rebuilds
    isolated_test!(settle_tier_does_not_wait_on_o1v_and_recheckpoints_after_long_o3_burst);
    // (no worker takes a job: the queue's counts are the pushes and removals alone)
    queue::stop_workers(std::time::Duration::from_secs(5));
    let unit = 1usize;
    assert_eq!(queue::o2_non_verified_pending(), 0);
    queue::o2(unit, 10, queue::O2Kind::Verified, wall_ns());
    queue::o2(unit, 11, queue::O2Kind::Verified, wall_ns());
    assert_eq!(queue::o2_non_verified_pending(), 0, "verified O1 rebuilds hold no settle back");
    assert_eq!(queue::counts()[1], 2, "they are O2 jobs (o2_counts, the activity's view)");
    queue::o2(unit, 12, queue::O2Kind::Normal, wall_ns());
    queue::o2(unit, 13, queue::O2Kind::Base, wall_ns());
    queue::o2(unit, 14, queue::O2Kind::TwinBase, wall_ns());
    assert_eq!(queue::o2_non_verified_pending(), 3, "O2 builds do");
    assert!(queue::cancel_o2(unit, 12), "a cancelled O2 build leaves the queue");
    assert_eq!(queue::o2_non_verified_pending(), 2, "... and the settle's count");
    assert!(queue::quit() >= 4, "the quit drops the queued O2 jobs");
    assert_eq!(queue::o2_non_verified_pending(), 0, "no count left behind by the removals");
    assert_eq!(queue::counts()[1], 0);
}

/// Why: every O2 and O3 install queued a standalone verified O1 build for each uncompiled slot its
/// code names, verified rebuilds' installs too, cold branches' calls included: a large app's cold
/// start ran 14.3k of those builds, ~60k fronts and ~80k owner publishes, for code no session ran.
/// Only a callee whose twin got code or whose caller previously inlined it qualifies.
#[test]
fn enqueue_uncompiled_callees_skips_unreached_cold_relocs_and_keeps_twin_and_inlined() {
    use relax_backend::rir::{Reloc, RelocAt, RelocKind};
    isolated_test!(enqueue_uncompiled_callees_skips_unreached_cold_relocs_and_keeps_twin_and_inlined);
    crate::borrowck::lazy::disable_gandalf();
    let names = ["host", "cold", "twinned", "inlined", "glue", "built", "inlined_other", "other_host", "borrowed", "helper"];
    let source = format!("#![no_std] {}", names.iter().map(|s| format!("pub fn {s}() {{}}")).collect::<Vec<_>>().join(" "));
    let (mut u, ids) = crate::jit::tests::unit_of("uncompiled_callees", &source, &names, false);
    let [host, cold, twinned, inlined, glue, built, inlined_other, other_host, borrowed, helper] = ids[..] else { unreachable!() };
    owner::call(owner::Class::Program, || {
        let twin = u.plain_twin(twinned);
        let borrowed_twin = u.plain_twin(borrowed);
        for id in [host, other_host, twin, borrowed_twin, built] {
            u.fns[id as usize].set_compiled(true);
        }
        u.fns[borrowed as usize].set_borrowed(true);
        insert_inlined_into(&mut *u, helper, borrowed_twin);
        insert_inlined_into(&mut *u, inlined, host);
        insert_inlined_into(&mut *u, inlined_other, other_host);
        u.fns[glue as usize].meta_mut().key = FnKey::Glue(GLUE_DROP, u.tcx.tys.unit);
    });
    let reached = |r: Reloc| uncompiled_replacement_callee_reached(&u, r, &[host], &Default::default());
    assert_eq!(reached(Reloc::Call(cold)), None, "a cold branch's callee nothing ran stays lazy");
    assert_eq!(reached(Reloc::Slot(cold)), None, "... a reference to it too");
    assert_eq!(reached(Reloc::Call(twinned)), Some(twinned), "a callee whose SPEC-V twin ran in its place");
    assert_eq!(reached(Reloc::Slot(twinned)), Some(twinned), "... however its code names it");
    assert_eq!(reached(Reloc::Call(inlined)), Some(inlined), "the caller had an inline copy");
    assert_eq!(reached(Reloc::Body(inlined)), Some(inlined), "a direct body call reaches the same copy");
    assert_eq!(reached(Reloc::Slot(inlined)), None, "a slot reference is insufficient");
    assert_eq!(reached(Reloc::Call(inlined_other)), None, "only an unrelated caller had a copy");
    assert_eq!(reached(Reloc::Call(glue)), None, "this host never inlined the glue");
    assert_eq!(reached(Reloc::Slot(glue)), None, "drop glue only a fn-pointer or vtable names stays lazy");
    assert_eq!(reached(Reloc::Call(built)), None, "a callee with code of its own needs no entry");
    assert_eq!(reached(Reloc::Call(u.fns.len() as u32)), None, "no slot");
    assert_eq!(reached(Reloc::Resume), None, "not a slot reference");
    owner::call(owner::Class::Program, || insert_inlined_into(&mut *u, glue, host));
    assert_eq!(uncompiled_replacement_callee_reached(&u, Reloc::Call(glue), &[host], &Default::default()), Some(glue), "the host inlined the glue");
    assert!(!u.fns[borrowed as usize].is_compiled());
    let relocs = [RelocAt { at: 0, kind: RelocKind::X64Branch32, target: Reloc::Call(helper) }];
    let callees = collect_uncompiled_replacement_callees(&u, borrowed, [], &relocs);
    assert_eq!(callees, vec![helper], "a Borrow build replaces its twin's inline copy");
    owner::call(owner::Class::Program, || unsafe {
        for callee in callees {
            assert!(!o1v_enqueue(&mut *u, callee, true), "a unit without a cache needs no standalone entry");
        }
    });
    assert_eq!(queue::counts()[1], 0, "a unit without a cache queues no builds");
    std::mem::forget(u);
}

#[test]
fn o1v_base_keeps_called_cold_slot_baseline_and_upgrades_warm_slot() {
    isolated_test!(o1v_base_keeps_called_cold_slot_baseline_and_upgrades_warm_slot);
    use crate::cache::{tests::open_test_cache, CacheCell, RANK_BASE};
    crate::borrowck::lazy::disable_gandalf();
    let (mut u, ids) = crate::jit::tests::unit_of("called_cold", "#![no_std] pub fn body(x: u32) -> u32 { x ^ 3 }", &["body"], false);
    let root = std::env::temp_dir().join(format!("relax-called-cold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let id = ids[0];
    let up: *mut Unit = &mut *u;
    owner::call(owner::Class::Program, || unsafe {
        u.cache = Some(Box::new(CacheCell::new(open_test_cache(&u, &root))));
        let threshold = u.tier1.as_ref().unwrap().threshold;
        let rec = tier_rec(&u.slots, id);
        let (now, wall) = tier_clocks();
        tier_count_fresh(rec, threshold, now, wall);
        (*rec.add(3)).store(T_COUNTING, Ordering::Release);
        tier_charge(rec, call_weight(64) as u64);
        assert!(slot_heat(&u, id, threshold, now, wall).0 > 0, "the counting slot recorded its call");
        assert!(o1v_base(up, id, false, false), "one cold call still qualifies for baseline");
        let work = o1v_begin(up, id).expect("a cold slot without an entry needs its verified build");
        assert!(work.prep.func.baseline);
        o2_finish(up, work.run(), false);
        u.flush_cache_records();
        let rank = u.cache.as_mut().unwrap().slot_entry_rank(&*up, id);
        assert_eq!(rank, Some(Some(RANK_BASE)), "the verified build recorded a complete baseline entry");
        assert!(o1v_begin(up, id).is_none(), "one cold call needs no rebuild over complete baseline code");

        let (now, wall) = tier_clocks();
        tier_count_fresh(rec, threshold, now, wall);
        let cost = 2 * (threshold / BASE_O2_DIV).max(1);
        tier_charge(rec, cost);
        (*rec.add(5)).fetch_or(WARM_CONFIRM_INIT, Ordering::Relaxed);
        assert!(slot_heat(&u, id, threshold, now, wall).0 >= cost, "the startup burst exceeds the baseline O2 bar");
        assert!(o1v_base(up, id, false, false), "unconfirmed warm heat keeps the late verdict at baseline");
        (*rec.add(5)).fetch_and(!WARM_CONFIRM_MASK, Ordering::Relaxed);
        assert!(!o1v_base(up, id, false, false), "confirmed heat at the same cost gets a normal O1 build");
    });
    drop(u);
    std::fs::remove_dir_all(root).unwrap();
}

/// Why: a late verdict's verified O1 rebuild of a cold slot (no heat, not marked hot) built a full
/// O1 inline tree, ~4.7 fronts each (a large app's cold start: 6.8k of them), for code that will
/// not run hot. It builds verified baseline code (the verdict's `noalias` facts and direct calls,
/// no inlining), recorded as a complete baseline entry. Standalone inlinees get an O1 entry.
/// A slot whose body a caller's
/// inlining upgraded to verified Normal RIR (split_upgrade) keeps it: no baseline build over it,
/// and one in flight is not stored or recorded (its record carried the Normal body's inline deps:
/// a RELAX_CACHE=verify diff) but built again at O1.
#[test]
fn o1v_cold_late_verdict_builds_verified_baseline_without_normal_inline_tree() {
    isolated_test!(o1v_cold_late_verdict_builds_verified_baseline_without_normal_inline_tree);
    crate::borrowck::lazy::disable_gandalf();
    let names = ["leaf", "cold", "hot", "upgraded", "standalone", "compiled"];
    let source = "#![no_std] pub fn leaf(x: u64) -> u64 { x.wrapping_mul(3) ^ 5 } pub fn cold(x: u64) -> u64 { leaf(x) + leaf(x + 1) } pub fn hot(x: u64) -> u64 { leaf(x) + leaf(x + 2) } pub fn upgraded(x: u64) -> u64 { leaf(x) ^ leaf(x + 3) } pub fn standalone(x: u64) -> u64 { x ^ 5 } pub fn compiled(x: u64) -> u64 { x ^ 9 }";
    let (mut u, ids) = crate::jit::tests::unit_of("o1v_cold_base", source, &names, false);
    let [leaf, cold, hot, upgraded, standalone, compiled] = ids[..] else { unreachable!() };
    queue::stop_workers(std::time::Duration::from_secs(1));
    let up: *mut Unit = &mut *u;
    let cdir = std::env::temp_dir().join(format!("relax-o1v-cold-base-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cdir);
    std::fs::create_dir_all(&cdir).unwrap();
    std::env::set_var("RELAX_CACHE_DIR", &cdir);
    crate::owner::call(crate::owner::Class::Program, || unsafe {
        let (code, pc, relocs) = compile_fn(up, compiled).unwrap();
        u.install(compiled, &code, &relocs, pc, 0).unwrap();
        test_open_cache(up);
        (&*up).fns[hot as usize].set_hot_hint(true, Ordering::Relaxed);
        assert!(o1v_base(up, cold, false, false), "a cold late verdict's slot: verified baseline");
        assert!(!o1v_base(up, cold, true, false), "a standalone inlinee needs a complete O1 entry");
        assert!(!o1v_base(up, cold, false, true), "a provisional body's completion: O1");
        assert!(!o1v_base(up, hot, false, false), "a slot marked hot: O1");
        // the cold slot's rebuild: a baseline preparation, no inline candidates
        let w = o1v_begin(up, cold).expect("a cold slot without an entry is rebuilt");
        assert!(w.o1 && w.prep.func.baseline, "verified baseline code");
        assert!(w.prep.deferred.is_empty() && w.prep.callees.is_empty(), "no inline tree");
        assert!(!(&*up).fns[cold as usize].is_unverified(Ordering::Relaxed), "built from its clean verdict");
        let done = w.run();
        o2_finish(up, done, false);
        (&mut *up).flush_cache_records();
        let rank = (&mut *up).cache.as_mut().unwrap().slot_entry_rank(&*up, cold);
        assert_eq!(rank, Some(Some(crate::cache::RANK_BASE)), "its entry: complete baseline code");
        // a complete baseline entry: nothing more to do for it
        assert!(o1v_begin(up, cold).is_none(), "a complete baseline entry is not rebuilt as baseline again");
        // the hot slot's rebuild: O1 code from a normal preparation
        let w = o1v_begin(up, hot).expect("a hot slot without an entry is rebuilt");
        assert!(!w.prep.func.baseline, "a hot slot's verified rebuild is O1 code");
        drop(w);
        // a cold slot's baseline rebuild in flight while a caller's inlining upgrades its body to
        // verified Normal RIR (the Normal body from a hot-marked build of the slot, stored as
        // split_upgrade stores it, its leaf inlined: no entry of its own)
        let w_base = o1v_begin(up, upgraded).expect("a cold slot without an entry is rebuilt");
        assert!(w_base.prep.func.baseline, "its rebuild: verified baseline code");
        (&*up).fns[upgraded as usize].set_hot_hint(true, Ordering::Relaxed);
        let w_norm = o1v_begin(up, upgraded).expect("a hot-marked slot without an entry is rebuilt");
        (&*up).fns[upgraded as usize].set_hot_hint(false, Ordering::Relaxed);
        let Ok(Ok((func, mut inlined, _))) = w_norm.run().built else { panic!("the Normal build of the slot failed") };
        assert!(!func.baseline && !upgradable(&func), "a verified Normal body");
        if !inlined.iter().any(|x| x.0 == leaf) {
            inlined.push((leaf, 0));
        }
        store_rir(up, upgraded, func, inlined, 0, RIR_TIER_UP);
        assert!(!o1v_base(up, upgraded, false, false), "an upgraded body: no baseline rebuild over it");
        o2_finish(up, w_base.run(), false);
        // The stale baseline build queued it again at O1.
        let _ = queue::cancel_o2(up as usize, upgraded);
        (&mut *up).flush_cache_records();
        let r = (&*up).fns[upgraded as usize].meta().rir.as_ref().expect("the slot keeps its RIR");
        assert!(!r.baseline && !upgradable(r), "the Normal body is not clobbered by the baseline build");
        assert!((&*up).direct_inlined_deps(upgraded).contains(&leaf), "its inline deps kept");
        let rank = (&mut *up).cache.as_mut().unwrap().slot_entry_rank(&*up, upgraded);
        assert_eq!(rank, Some(None), "no baseline entry recorded over the Normal body");
        assert!(o1v_enqueue(up, standalone, true));
        let work = o1v_begin(up, standalone).expect("a cold standalone inlinee needs a cache entry");
        assert!(!work.prep.func.baseline && !work.skip_opt, "a standalone slot without RIR builds Normal O1");
        drop(work);
        assert!(o1v_enqueue(up, compiled, false));
        for id in [standalone, compiled] {
            assert_eq!(u.fns[id as usize].is_compiled(), id == compiled);
            build_rir_mode(up, id, RirMode::Normal).unwrap();
            let original = u.fns[id as usize].meta().rir.clone().expect("the slot has a verified body");
            assert!(!original.full && !upgradable(&original) && original.pending.is_empty(), "a complete verified Normal body");
            let work = o1v_begin(up, id).expect("a slot with complete Normal RIR needs only codegen");
            assert!(work.skip_opt && work.prep.deferred.is_empty() && work.prep.callees.is_empty(), "slot {id} reuses its stored body");
            o2_finish(up, work.run(), false);
            u.flush_cache_records();
            let rank = u.cache.as_mut().unwrap().slot_entry_rank(&*up, id);
            assert_eq!(rank, Some(Some(crate::cache::RANK_O1)), "codegen records a complete O1 entry for slot {id}");
            assert!(std::sync::Arc::ptr_eq(&original, u.fns[id as usize].meta().rir.as_ref().unwrap()), "codegen preserves the original RIR for slot {id}");
        }
    });
    let _ = std::fs::remove_dir_all(&cdir);
    std::mem::forget(u);
}

/// Why: an O3-queued slot was offered an O2 build after 1 s; on a machine of 8 cores or more
/// the O3 workers take most hot slots within a few seconds, and the O2 build beside each was
/// wasted (a large app's cold start: 32.8k O2 jobs). Such a machine waits 4 s; a starved device
/// (3 to 4 cores) keeps the 1 s wait.
#[test]
fn o2_offer_wait_scales_for_high_core_count_machines() {
    assert_eq!(o2_offer_wait_for(3), O2_OFFER_WAIT_NS, "a headset's 3 cores: the short wait");
    assert_eq!(o2_offer_wait_for(O2_OFFER_WIDE_CORES - 1), O2_OFFER_WAIT_NS);
    assert_eq!(o2_offer_wait_for(O2_OFFER_WIDE_CORES), O2_OFFER_WAIT_WIDE_NS, "8 cores: the long wait");
    assert_eq!(o2_offer_wait_for(32), O2_OFFER_WAIT_WIDE_NS);
    assert!(O2_OFFER_WAIT_WIDE_NS > O2_OFFER_WAIT_NS);
    // (o2_superseded and o2_hottest_queued read it: o2_superseded_skips_profiled_and_fresh_o3_but_allows_parked_and_starved
    // covers a queued O3 entry on either side of the wait)
}

#[test]
fn o2_offer_wait_uses_short_wait_in_test_harness_mode() {
    isolated_test!(o2_offer_wait_uses_short_wait_in_test_harness_mode, cores = 14);
    crate::run::TEST_HARNESS_MODE.store(false, Ordering::Relaxed);
    assert_eq!(o2_offer_wait_ns(), O2_OFFER_WAIT_WIDE_NS);
    crate::run::TEST_HARNESS_MODE.store(true, Ordering::Relaxed);
    assert_eq!(o2_offer_wait_ns(), O2_OFFER_WAIT_NS);
}
