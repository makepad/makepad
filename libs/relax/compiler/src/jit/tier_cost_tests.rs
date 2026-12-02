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
        Counting { id, counters, weights, at: now - 10 * PGO_WORK_NS, lukewarm: true, mark: (0, now - 2 * PGO_MS * 1_000_000), parked: true, credited: false, last: 0 }
    };
    // a handler: a few calls a second; a loop driver: the bar's work over the window, twice over
    let per_window = (2 * PGO_MIN_WORK * 2 * PGO_MS / 1000).div_ceil(4 * 8);
    let (handler, driver, untouched) = (u32::MAX - 1, u32::MAX - 2, u32::MAX - 3);
    // a parked slot whose PGO_WORK_NS window lands just over the bar (5% over)
    let edge = u32::MAX - 6;
    let edge_window = Counting { mark: (0, now - PGO_WORK_NS), ..window(edge, (PGO_MIN_WORK + PGO_MIN_WORK / 20).div_ceil(4 * 8)) };
    COUNTING.lock().unwrap().extend([window(handler, 3), window(driver, per_window), window(untouched, per_window), edge_window]);
    assert!(pgo_credit(handler, true) && pgo_credit(driver, true), "both are lukewarm counting slots");
    pgo_poll_at(now);
    let left = |id: u32| COUNTING.lock().unwrap().iter().find(|e| e.id == id).map(|e| (e.parked, e.credited));
    assert_eq!(left(handler), Some((true, false)), "the handler stays parked in its counted code: a loop under it is not its work");
    assert_eq!(left(driver), None, "the driver's own work takes it to O3");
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
    let handler_rate = (3 * 4 * 8) as u64 * 1_000_000_000 / (2 * PGO_MS * 1_000_000);
    assert_eq!(row(handler).map(|p| (p.1, p.2)), Some((handler_rate, handler_rate)), "the handler's last look and its window so far: its own work a second");
    assert_eq!(row(untouched).map(|p| p.1), Some(0), "a parked slot not looked at since it parked has no last look");
    assert!(row(untouched).is_some_and(|p| p.2 >= PGO_MIN_WORK), "its window so far shows the work its next look takes to O3");
    assert_eq!(row(driver), None, "the driver is not parked");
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
    let window = |id: u32| Counting { id, counters: &[], weights: &[], at: 0, lukewarm: true, mark: (0, 0), parked: true, credited: false, last: 0 };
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
