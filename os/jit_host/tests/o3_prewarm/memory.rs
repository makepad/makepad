//! Memory backpressure: speculative background work backs off below the host reserve, gives its
//! scratch back, and resumes only once the band above the reserve is free again.
use super::*;
use std::cell::Cell;

const MIB: u64 = 1 << 20;

fn gate(reserve: u64) -> RamGate {
    let gate = RamGate::new();
    gate.set_reserve(reserve);
    gate
}

#[test]
fn the_gate_closes_below_the_reserve_and_reopens_only_with_the_band_free() {
    let reserve = 512 * MIB;
    let gate = gate(reserve);
    let flips = std::cell::RefCell::new(Vec::new());
    for (free, closed) in [(4 << 30, false), (reserve, false), (reserve - 1, true), (0, true), (reserve, true),
        (2 * reserve - 1, true), (2 * reserve, false), (reserve, false), (reserve - 1, true)] {
        assert_eq!(gate.observe(free, |low, at| flips.borrow_mut().push((low, at))), closed, "{free} bytes free");
    }
    assert_eq!(*flips.borrow(), [(true, reserve - 1), (false, 2 * reserve), (true, reserve - 1)]);
    // While closed the background compiles count the band as taken, so their own check against
    // the reserve agrees with the gate.
    assert!(gate.spare(2 * reserve - 1, |_, _| {}) < reserve);
    assert_eq!(gate.spare(2 * reserve, |_, _| {}), 2 * reserve);
    assert_eq!(gate.spare(reserve, |_, _| {}), reserve);
    assert!(!RamGate::new().observe(0, |_, _| panic!("an unconfigured gate never closes")));
}

#[test]
fn each_transition_is_reported_once_across_racing_readers() {
    let gate = gate(256 * MIB);
    let reports = AtomicU64::new(0);
    for free in [0, 1 << 30, 0] {
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| for _ in 0..1000 {
                    gate.observe(free, |_, _| { reports.fetch_add(1, Ordering::Relaxed); });
                });
            }
        });
    }
    assert_eq!(reports.load(Ordering::Relaxed), 3);
}

#[test]
fn slot_yield_points_share_one_ram_reading_per_sample() {
    let reserve = 256 * MIB;
    let gate = gate(reserve);
    let (reads, free, reclaims) = (Cell::new(0), Cell::new(4u64 << 30), Cell::new(0));
    let probe = || { reads.set(reads.get() + 1); free.get() };
    let changed = |low: bool, _| if low { reclaims.set(reclaims.get() + 1) };
    let ms = |n: u64| n * 1_000_000;
    // A parked walk polls every few milliseconds on every worker. The kernel query, which also
    // trims its heap, runs once per sample for all of them.
    for t in 0..100 {
        for _worker in 0..8 { assert!(!gate.pressed(ms(t), false, probe, changed)); }
    }
    assert_eq!(reads.get(), 2);
    // The foreground grows: the next sample closes the gate, reclaims once, and every worker
    // then unwinds without asking the kernel again.
    free.set(reserve - 1);
    for t in 100..140 {
        for _worker in 0..8 { assert!(gate.pressed(ms(t), false, probe, changed)); }
    }
    assert_eq!((reads.get(), reclaims.get()), (3, 1));
    // A batch check always measures, and its reading serves the walk until the next sample.
    free.set(2 * reserve);
    assert!(!gate.pressed(ms(140), true, probe, changed));
    assert!(!gate.pressed(ms(189), false, probe, changed));
    assert_eq!((reads.get(), reclaims.get()), (4, 1));
}

#[test]
fn memory_pressure_outranks_every_parking_reason() {
    use PrewarmPauseReason::*;
    let store = || -> Option<u64> { panic!("the store is measured only when nothing else holds") };
    let parked = Holds { manual: true, lease: true, starting: true, busy: true, ..Holds::default() };
    for check in [BudgetCheck::Walk, BudgetCheck::Batch] {
        assert_eq!(check.pause_reason(Holds { low_ram: true, ..parked }, store), Some(MemoryPressure));
        assert_eq!(check.pause_reason(parked, store), Some(UserPaused));
        assert_eq!(check.pause_reason(Holds { manual: false, ..parked }, store), Some(DevhubLease));
        assert_eq!(check.pause_reason(Holds { manual: false, lease: false, ..parked }, store), Some(ForegroundStartup));
        assert_eq!(check.pause_reason(Holds { busy: true, ..Holds::default() }, store), Some(UiBusy));
    }
}

#[test]
fn a_walk_parked_by_a_busy_ui_unwinds_on_pressure_and_resumes_with_headroom() {
    use PrewarmPauseReason::*;
    let reserve = 512 * MIB;
    let gate = gate(reserve);
    let reclaims = Cell::new(0);
    let changed = |low: bool, _| if low { reclaims.set(reclaims.get() + 1) };
    let reason = |at: BudgetCheck, free, holds: Holds| at.pause_reason(Holds { low_ram: gate.observe(free, changed), ..holds }, || None);
    let busy = Holds { busy: true, ..Holds::default() };
    let browser = find_prewarm_app("browser").unwrap();
    let mut st = CoordinatorState::default();
    st.promote(browser, 1, true);
    assert_eq!(st.begin(), Some(browser));
    // The user types into the app that just opened: the walk parks on what it holds...
    assert_eq!(reason(BudgetCheck::Walk, 2 << 30, busy), Some(UiBusy));
    // ...until the foreground's growth crosses the reserve. Then it unwinds, busy UI or not.
    assert_eq!(reason(BudgetCheck::Walk, reserve - 1, busy), Some(MemoryPressure));
    assert_eq!(reclaims.get(), 1);
    let now = Instant::now();
    st.finish_pool(browser, now, Err(PoolStop::Retry("prewarm memory pressure".into())), false);
    assert_eq!(st.history[browser.app_id].state, AppState::Pending);
    assert_eq!(st.queue, [browser]);
    // Past its retry deadline the app still waits while the band above the reserve is short.
    assert!(st.pool_delay(now + Duration::from_secs(2)).is_none());
    for free in [reserve, 2 * reserve - 1] {
        st.set_pause(reason(BudgetCheck::Batch, free, Holds::default()));
        assert_eq!((st.pause_reason, st.status.state), (Some(MemoryPressure), PrewarmState::Paused));
        assert!(st.begin().is_none());
    }
    st.set_pause(reason(BudgetCheck::Batch, 2 * reserve, Holds::default()));
    assert_eq!(st.pause_reason, None);
    assert_eq!(st.begin(), Some(browser));
    assert_eq!(reclaims.get(), 1);
}
