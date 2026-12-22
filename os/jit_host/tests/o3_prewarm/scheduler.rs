use super::*;

fn app(id: &str) -> App {
    find_prewarm_app(id).unwrap()
}

fn queue() -> CoordinatorState {
    let mut st = CoordinatorState::default();
    let catalog = ["wm", "dso", "browser", "code", "terminal", "files"].map(app);
    st.restore(catalog.to_vec(), "makepad-dso");
    st
}

/// A pool turn that leaves `app` with complete O3 coverage.
fn ready(st: &mut CoordinatorState, app: App) {
    let covered = O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() };
    st.finish_pool(app, Instant::now(), Ok(covered), false);
}

fn ids(st: &CoordinatorState) -> Vec<&'static str> {
    st.queue.iter().map(|a| a.app_id).collect()
}

#[test]
fn warm_wm_requests_the_front_for_an_unwarmed_browser() {
    let apps = ["wm", "browser", "terminal"].map(app);
    let warm = Some(O3Coverage { selected: 1, slots: 1, o3: 1, ..Default::default() });
    assert!(boot_wants_o3(false, warm, &apps, |child| {
        assert_eq!(child, PoolApp::Child("browser"));
        false
    }));
    assert!(!boot_wants_o3(false, warm, &apps, |_| true));
    assert!(boot_wants_o3(true, warm, &apps, |_| panic!()));
}

#[test]
fn boot_walks_wm_then_unopened_browser_and_installed_children() {
    let mut st = CoordinatorState::default();
    let wm = app("wm");
    let mail = PoolApp::child("mail").unwrap().child_spec().unwrap();
    let installed = [wm, app("browser"), app("terminal"), app("code"), app("files"), app("settings"), mail];
    let resolve = |plan| CoordinatorState::available(wm.app_id, PoolTarget::Aarch64LinuxLse, &plan,
        |path| installed.iter().any(|a| a.manifest_path == path));
    st.restore(resolve(boot_plan(None).unwrap()), wm.app_id);
    assert_eq!(ids(&st), ["makepad-wm", "browser", "terminal", "code", "files", "settings", "mail"]);
    assert_eq!(st.begin(), Some(wm));
    ready(&mut st, wm);
    assert_eq!(st.begin(), Some(app("browser")));
    ready(&mut st, app("browser"));
    assert_eq!(st.begin(), Some(app("terminal")));

    let mut explicit = CoordinatorState::default();
    explicit.restore(resolve(boot_plan(Some("code,browser,notes,wm")).unwrap()), wm.app_id);
    assert_eq!(ids(&explicit), ["makepad-wm", "browser", "code"]);
}

// This harness deliberately excludes the resident binary and its PAL allocator.
// Guard the boundary between the host and Relax's private recording and launch tests.
#[test]
fn child_recording_never_loads_or_walks_the_wm() {
    let boot = include_str!("../../src/app_boot/pool_boot.rs");
    let (batch, recording) = boot.split_once("fn child_front(").unwrap();
    let recording = recording.split_once("impl PoolPrewarmBatch").unwrap().0;
    assert!(!boot.contains("load_package_for_prewarm"));
    assert!(!recording.contains("PrewarmRuntimeContext") && !recording.contains("ctx.up"));
    assert!(batch.contains("record_child(&launch.session,") && !batch.contains("try_precompile_o3_parallel("));
    assert_eq!(recording.matches("try_precompile_o3_parallel(").count(), 1);
    // A child's image keeps its cold bodies cold: its launch links them on demand.
    assert!(recording.contains("snapshot_child(") && !recording.contains("prelink_child("));
}

#[test]
fn cold_wm_hands_its_receiver_and_source_fence_to_installed_children() {
    use makepad_os_core::jit_manifest::{pool_app_seal, pristine_pool_source_seal, receiver_cpu_features,
        PackIdentity, SourcePacks, PoolSealInputs, POOL_PROFILE};
    use makepad_os_core::pool_wire::image::LaunchHead;
    let target = PoolTarget::Aarch64LinuxLse;
    let inputs = PoolSealInputs {
        app: "wm", target, profile: POOL_PROFILE, cpu_features: receiver_cpu_features(target),
        packs: SourcePacks { base: PackIdentity { head: [1; 20], root: [2; 20], idx_trailer: [3; 40] }, commercial: None, apps: None },
        std_digest: "std", cfgs: &["makepad_os"], binary: [4; 32], codegen_id: [5; 16], front_id: [6; 16],
        codegen_opts_hash: 7, host_abi: [8; 32], overlay_diff_sha256: [0; 32],
    };
    let source = pristine_pool_source_seal(&inputs).unwrap();
    let wm = pool_app_seal(&inputs, &source).unwrap();
    let mut st = CoordinatorState::default();
    let versions = (17, 8);
    st.invalidate_pool(Some(versions));
    st.restore(vec![app("wm"), app("browser")], "makepad-wm");
    let primary = st.begin().unwrap();
    ready(&mut st, primary);
    let browser = st.begin().unwrap();
    let child = PoolApp::child(browser.app_id).unwrap().child_seal(target, &wm).unwrap();
    let id = PoolApp::child(browser.package_name).unwrap().id();
    let receiver = pool_app_seal(&PoolSealInputs { app: id, ..inputs }, &source).unwrap();
    let coverage = publish_checked(versions, &child, Some(versions), |fence, overlay| {
        assert_eq!((fence.sequence, overlay), versions);
        assert_eq!(fence.seal, wm.source_seal);
        assert_eq!(child, receiver);
        let head = LaunchHead { seal: child, sealed_inputs: child.build_env_digest, root_crate: Digest32([9; 32]),
            ro_len: 0, rw_len: 0, exec_len: 64, mapped_o1: 2, mapped_o3_baseline: 0, mapped_o3_pgo: 0, startup_slot_count: 2 };
        // (a launch links all of a child's mapped bodies before entry: Pack 0's prefix may be shorter)
        assert_eq!(image_coverage(&LaunchHead { startup_slot_count: 1, ..head }, 2, 0), image_coverage(&head, 2, 0));
        Ok(image_coverage(&head, 2, 0).unwrap())
    }).unwrap();
    st.finish_pool(browser, Instant::now(), Ok(coverage), false);
    assert_eq!(st.history["browser"].state, AppState::Prelinked);
    assert!(!st.promote(browser, 1, true));
    assert_eq!(st.begin(), None);
}

#[test]
fn boot_primary_then_launch_mru_then_catalog() {
    let mut st = CoordinatorState::default();
    for (id, now_ms) in [("files", 10), ("code", 30), ("terminal", 10)] {
        st.promote(app(id), now_ms, false);
    }
    let catalog = ["wm", "dso", "browser", "code", "terminal", "files"].map(app);
    st.restore(catalog.to_vec(), "makepad-dso");
    assert_eq!(ids(&st), ["terminal", "code", "files", "makepad-dso", "makepad-wm", "browser"]);
}

#[test]
fn launch_and_request_promote_without_restarting_active_or_ready() {
    let mut st = queue();
    let primary = st.begin().unwrap();
    ready(&mut st, primary);
    let active = st.begin().unwrap();
    st.promote(app("makepad-app-terminal"), 10, false);
    assert_eq!(ids(&st), ["terminal", "browser", "code", "files"]);
    assert!(!st.promote(app("files"), 10, true));
    assert!(!st.promote(primary, 11, true));
    assert!(!st.promote(active, 12, true));
    assert_eq!(ids(&st), ["files", "terminal", "browser", "code"]);
    assert!(st.history["files"].last_used_ms > st.history["terminal"].last_used_ms);
    assert_eq!(st.history[primary.app_id].state, AppState::ReadyBaselineO3);
    assert_eq!(st.history[active.app_id].state, AppState::InProgress);
}

#[test]
fn early_launch_beats_catalog_order_after_wm_even_on_clock_reset() {
    let mut st = CoordinatorState::default();
    st.promote(app("code"), 5000, false);
    st.promote(app("terminal"), 1, false);
    st.restore(vec![app("wm"), app("browser"), app("code"), app("terminal")], "makepad-wm");
    assert_eq!(ids(&st), ["makepad-wm", "terminal", "code", "browser"]);
    assert!(st.history["terminal"].last_used_ms > st.history["code"].last_used_ms);
}

#[test]
fn pool_failure_is_final_until_the_sources_change() {
    let mut st = queue();
    st.invalidate_pool(Some((1, 1)));
    let primary = st.begin().unwrap();
    st.finish_pool(primary, Instant::now(), Err(PoolStop::Failed("compile failed".into())), false);
    assert_eq!(st.history[primary.app_id].state, AppState::Failed);
    assert_eq!(st.status.last_error.as_deref(), Some("compile failed"));
    assert!(!st.promote(primary, 1, true));
    assert!(!st.queue.contains(&primary));
    st.invalidate_pool(Some((1, 1)));
    assert!(!st.queue.contains(&primary));
    st.invalidate_pool(Some((2, 1)));
    assert_eq!(st.history[primary.app_id].state, AppState::Pending);
    assert!(st.queue.contains(&primary));
}

#[test]
fn cancelled_or_partial_walk_is_never_ready() {
    let mut st = queue();
    let primary = st.begin().unwrap();
    st.cancel();
    let partial = O3Coverage { slots: 3, selected: 2, o3: 1, ..Default::default() };
    st.finish_pool(primary, Instant::now(), Ok(partial), true);
    assert!(st.queue.is_empty());
    assert_eq!(st.status.state, PrewarmState::Idle);
    assert_eq!(st.history[primary.app_id].state, AppState::Pending);
    assert!(!partial.complete());
}

#[test]
fn a_source_change_cannot_revive_a_cancelled_selection() {
    let mut st = queue();
    st.invalidate_pool(Some((1, 2)));
    let primary = st.begin().unwrap();
    ready(&mut st, primary);
    st.cancel();
    st.invalidate_pool(None);
    st.invalidate_pool(Some((2, 2)));
    assert!(st.begin().is_none());
    assert!(st.promote(primary, 1, true));
    assert_eq!(st.begin(), Some(primary));
    ready(&mut st, primary);
    assert!(st.begin().is_none());
}

#[test]
fn status_reports_pool_readiness_and_preserves_wire_fields() {
    let mut st = queue();
    let first = st.begin().unwrap();
    ready(&mut st, first);
    let current = st.begin().unwrap();
    st.set_pause(Some(PrewarmPauseReason::StorageHeadroom));
    let status = read_status(&Mutex::new(st));
    assert_eq!(status.app, current.app_id);
    assert_eq!((status.apps_ready, status.apps_total), (1, 6));
    assert_eq!(status.completed, ["makepad-dso"]);
    assert_eq!(status.queued, ["browser", "code", "terminal", "files"]);
    let json = status.to_json();
    assert!(json.starts_with(status.progress.to_json().trim_end_matches('}')));
    assert!(json.ends_with(r#""pause_reason":"storage_headroom","apps_ready":1,"apps_total":6}"#));
}

#[test]
fn slot_budget_never_reads_the_store_bitmap() {
    use PrewarmPauseReason::*;
    let store_reads = std::cell::Cell::new(0);
    let probe = || {
        store_reads.set(store_reads.get() + 1);
        Some(STORE_RESERVE - 1)
    };
    let none = Holds::default();
    for _ in 0..4096 {
        assert_eq!(BudgetCheck::Walk.pause_reason(none, probe), None);
    }
    assert_eq!(BudgetCheck::Walk.pause_reason(Holds { low_ram: true, ..none }, probe), Some(MemoryPressure));
    assert_eq!(BudgetCheck::Batch.pause_reason(Holds { busy: true, ..none }, probe), Some(UiBusy));
    assert_eq!(store_reads.get(), 0);
    assert_eq!(BudgetCheck::Batch.pause_reason(none, probe), Some(StorageHeadroom));
    assert_eq!(store_reads.get(), 1);
}

#[test]
fn post_miss_precedes_routine_collection_but_respects_pressure() {
    use PrewarmPauseReason::*;
    use WriterTurn::{Sweep, Write};
    for active in [true, false] {
        let mut collection = Collection::Idle;
        for pause in [ForegroundStartup, UiBusy, MemoryPressure, UserPaused, DevhubLease] {
            assert!(collection.next(Some(pause), true, true, active).is_none());
        }
        assert!(matches!(collection.next(None, true, false, active), Some(Write(PoolTask::PostMiss))));
        assert!(collection.next(Some(UiBusy), true, true, active).is_none());
        assert!(matches!(collection.next(None, true, true, active), Some(Sweep)));
        collection.finish_sweep(false);
        assert!(matches!(collection.next(None, true, false, active), Some(Write(PoolTask::PostMiss))));
        assert!(matches!(collection.next(None, true, false, active), Some(Sweep)));
        collection.finish_sweep(false);
        assert!(matches!(collection.next(Some(StorageHeadroom), true, false, active), Some(Sweep)));
        collection.finish_sweep(true);
        assert!(matches!(collection.next(None, true, false, active), Some(Write(PoolTask::PostMiss))));
        let mut fresh = Collection::Idle;
        assert!(matches!(fresh.next(Some(StorageHeadroom), true, false, active), Some(Sweep)));
        assert!(matches!(fresh.next(None, true, false, active), Some(Sweep)));
    }
    let mut collection = Collection::Idle;
    assert!(matches!(collection.next(None, false, false, false), Some(Write(PoolTask::Pending))));
    assert!(collection.next(None, false, false, true).is_none());
    assert!(matches!(collection.next(None, false, true, true), Some(Sweep)));
}

#[test]
fn foreground_and_pressure_pause_then_resume() {
    use PrewarmPauseReason::*;
    let mut st = queue();
    let before = ids(&st);
    let reserve = 256 << 20;
    let ram = RamGate::new();
    ram.set_reserve(reserve);
    let mut step = |holds: Holds, free, store, expected| {
        let holds = Holds { low_ram: ram.observe(free, |_, _| {}), ..holds };
        st.set_pause(BudgetCheck::Batch.pause_reason(holds, || store));
        assert_eq!(st.pause_reason, expected);
        assert_eq!(st.status.paused, expected.is_some());
        assert_eq!(st.status.state, if expected.is_some() { PrewarmState::Paused } else { PrewarmState::Running });
        if expected.is_some() { assert!(st.begin().is_none()); }
        assert_eq!(ids(&st), before);
    };
    let (none, plenty) = (Holds::default(), u64::MAX);
    step(Holds { starting: true, ..none }, plenty, None, Some(ForegroundStartup));
    step(Holds { busy: true, ..none }, plenty, None, Some(UiBusy));
    step(none, reserve - 1, None, Some(MemoryPressure));
    // Pressure outranks the user's own pause and holds until the band above the reserve is free.
    step(Holds { manual: true, busy: true, ..none }, reserve, Some(0), Some(MemoryPressure));
    step(none, 2 * reserve, Some(STORE_RESERVE - 1), Some(StorageHeadroom));
    step(Holds { manual: true, busy: true, ..none }, 2 * reserve, Some(0), Some(UserPaused));
    step(none, 2 * reserve, Some(STORE_RESERVE), None);
    step(none, plenty, None, None);
}

#[test]
fn env_default_disable_and_explicit_selection() {
    for raw in [None, Some(""), Some("   ")] {
        assert_eq!(boot_plan(raw).unwrap(), PrewarmTargetPlan::All);
    }
    for raw in ["off", " 0 ", "NONE"] {
        assert_eq!(boot_plan(Some(raw)).unwrap(), PrewarmTargetPlan::Disabled);
    }
    let plan = boot_plan(Some("code, browser, code, terminal")).unwrap();
    let apps = resolve_prewarm_apps(&plan, |path| path != app("terminal").manifest_path);
    let mut st = CoordinatorState::default();
    st.restore(apps, "makepad-wm");
    st.promote(app("wm"), 123, false);
    assert_eq!(ids(&st), ["code", "browser"]);
    assert!(st.promote(app("wm"), 124, true));
    assert_eq!(ids(&st), ["makepad-wm", "code", "browser"]);
    assert!(boot_plan(Some("unknown-app")).is_err());
}

use crate::pool::{generation, seal, verdict};
use makepad_os_core::pool_wire::{NeverCancel, TierRank::*};
use makepad_os_core::jit_prewarm::O3RuntimeTuning;

#[test]
fn pool_priorities_and_shared_winners_are_app_specific() {
    let (dso, wm) = (seal("dso"), seal("wm"));
    let target = PoolTarget::Aarch64LinuxLlsc;
    assert_eq!(pool_app(target, app("wm")), Some(wm.key.app_id_digest));
    assert_eq!(pool_app(target, app("dso")), Some(dso.key.app_id_digest));
    assert_eq!(pool_app(PoolTarget::X86_64Linux, app("dso")), None);
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("dso")], "makepad-dso");
    let first = st.begin().unwrap();
    assert_eq!(first, app("dso"));
    let baseline = verdict(O3Baseline);
    let (root, tuple) = generation(vec![(dso, [baseline, verdict(O3Pgo)]), (wm, [verdict(O1), verdict(O2)])]);
    let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
    let done = PoolPlan::read(&index, &dso, 2, &NeverCancel, |_| panic!()).unwrap();
    assert!(done.coverage.complete());
    assert_eq!(done.coverage.compile_only_cold, 1);
    assert!(done.missing.is_empty());
    st.finish_pool(first, Instant::now(), Ok(done.coverage), false);
    assert_eq!(st.begin(), Some(app("wm")));
    let next = PoolPlan::read(&index, &wm, 2, &NeverCancel, |_| Ok(true)).unwrap();
    assert_eq!(next.coverage.o3, 0);
    assert_eq!(next.reuse, BTreeSet::from([Digest32([1; 32])]));
    assert_eq!(next.missing.len(), 1);
    assert_ne!(next.missing[0].fn_code_key, Digest32([1; 32]));
    assert_eq!(next.incumbent[&next.missing[0].fn_code_key].1.rank, O2);
    let unproved = PoolPlan::read(&index, &wm, 2, &NeverCancel, |_| Ok(false)).unwrap();
    assert_eq!(unproved.missing.len(), 2);
    let shared = index.lookup_function(Digest32([1; 32]), Digest32([10 + O3Baseline as u8; 32])).unwrap();
    assert!(next.accepts(&wm, &wm, &shared, || Ok(true)).unwrap());
    assert!(!next.accepts(&wm, &wm, &shared, || Ok(false)).unwrap());
    assert!(!next.accepts(&wm, &dso, &shared, || Ok(false)).unwrap());
    let wrong = AppSeal { source_seal: Digest32([99; 32]), ..wm };
    assert!(PoolPlan::read(&index, &wrong, 2, &NeverCancel, |_| Ok(true)).is_err());
    assert!(next.accepts(&wm, &wrong, &shared, || panic!()).is_err());
}

#[test]
fn pool_batches_follow_verified_tiers_and_leave_capped_slots_incomplete() {
    let mut tuning = O3RuntimeTuning::for_machine(8, 8 << 30, false);
    tuning.pool_batch_entries = 1;
    let wm = seal("wm");
    let (o1, o2, baseline, pgo) = (verdict(O1), verdict(O2), verdict(O3Baseline), verdict(O3Pgo));
    let capped = TierVerdict { capped: true, ..o1 };
    for (old, new) in [(o1, o2), (o2, baseline), (o1, baseline), (baseline, pgo)] {
        assert!(promotes(new, Some(old)));
        assert!(!promotes(old, Some(new)));
        assert!(!promotes(TierVerdict { provisional: true, ..new }, Some(old)));
        assert!(!promotes(TierVerdict { verified: false, ..new }, Some(old)));
    }
    assert!(!promotes(baseline, Some(capped)));
    assert!(!promotes(TierVerdict { profile_gen: 0, ..pgo }, Some(baseline)));
    assert!(promotes(TierVerdict { profile_gen: 2, ..pgo }, Some(pgo)));
    for (tiers, o3, builds) in [([o1, o2], 0, 1), ([baseline, o2], 1, 1), ([pgo, capped], 1, 0), ([pgo, baseline], 2, 0)] {
        let (root, tuple) = generation(vec![(wm, tiers)]);
        let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
        let plan = PoolPlan::read(&index, &wm, tuning.pool_batch_entries, &NeverCancel, |_| Ok(true)).unwrap();
        assert_eq!((plan.coverage.o3, plan.missing.len()), (o3, builds));
        assert_eq!(plan.coverage.complete(), o3 == 2);
    }
}

#[test]
fn pool_burst_looks_past_timeouts_and_fails_only_on_exhaustion() {
    let wm = seal("wm");
    let select = |tiers, burst: &mut PoolBurst| {
        let (root, tuple) = generation(vec![(wm, tiers)]);
        let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
        let plan = PoolPlan::read(&index, &wm, burst.scan_limit(), &NeverCancel, |_| Ok(false)).unwrap();
        // Resolve through the family, not the recipe ordinal.
        let mut roots = plan.missing.iter().map(|b| if b.fn_code_key == Digest32([1; 32]) { 41 } else { 77 }).collect();
        burst.select(&mut roots);
        roots
    };
    let mut burst = PoolBurst { limit: 1, skipped: BTreeSet::new(), blocked: None };
    let initial = [verdict(O1), verdict(O2)];
    assert_eq!(select(initial, &mut burst), [41]);
    // Neither a transient pause nor a timeout during the walk proves that
    // the rest of the selected image cannot advance.
    assert!(matches!(burst.no_progress(), PoolStop::Retry(_)));
    burst.skipped.insert(41);
    assert_eq!(select(initial, &mut burst), [77]);
    assert!(matches!(burst.no_progress(), PoolStop::Retry(_)));
    // A truncated list or a turn filled by pending records proves nothing.
    burst.select(&mut vec![41, 41]);
    assert!(matches!(burst.no_progress(), PoolStop::Retry(_)));
    burst.select(&mut Vec::new());
    assert!(matches!(burst.no_progress(), PoolStop::Retry(_)));

    // After slot 77 wins, every remaining candidate is permanently skipped.
    assert!(select([verdict(O1), verdict(O3Baseline)], &mut burst).is_empty());
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("files")], "makepad-wm");
    let primary = st.begin().unwrap();
    st.finish_pool(primary, Instant::now(), Err(burst.no_progress()), false);
    assert_eq!(st.history[primary.app_id].state, AppState::Failed);
    assert!(st.status.last_error.as_deref().unwrap().contains("slot 41"));
    assert_eq!(st.begin(), Some(app("files")));
}

#[test]
fn writer_keeps_the_primary_retry_and_only_retries_the_same_miss_after_its_deadline() {
    use WriterTurn::{Sweep, Write};
    let now = Instant::now();
    let mut st = CoordinatorState::default();
    let primary = app("wm");
    st.restore(vec![primary], primary.app_id);
    assert_eq!(st.begin(), Some(primary));
    assert!(st.owns_pending(primary.app_id));
    st.finish_pool(primary, now, Err(PoolStop::Retry("no space".into())), false);
    let mut collection = Collection::Idle;
    let active = st.owns_pending(primary.app_id);
    assert!(matches!(collection.next(None, false, true, active), Some(Sweep)));
    collection.finish_sweep(true);
    assert!(collection.next(None, false, false, active).is_none());
    assert!(matches!(collection.next(None, true, false, active), Some(Write(PoolTask::PostMiss))));

    let mut retry = WriterRetry::default();
    let first = Duration::from_secs(4);
    let key = ((9, 7), 12);
    assert_eq!(retry.failed(now, key, first), first);
    assert!(retry.waiting(now + first / 2, key));
    assert!(!retry.waiting(now + first, key));
    assert_eq!(retry.failed(now + first, key, first), first * 2);
    assert!(retry.waiting(now + first * 2, key));
    let demand = (key.0, key.1 + 1);
    assert!(!retry.waiting(now + first * 2, demand));
    assert_eq!(retry.failed(now + first * 2, demand, first), first);
    assert!(!retry.waiting(now + first * 2, ((9, 8), demand.1)));
    st.cancel();
    assert!(!st.owns_pending(primary.app_id));
}

#[test]
fn pool_lost_compare_backs_off_and_never_fails_the_app() {
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("dso")], "makepad-wm");
    let start = Instant::now();
    for second in [0, 1, 3, 7] {
        let now = start + Duration::from_secs(second);
        assert!(st.pool_delay(now).is_none());
        let next = st.begin().unwrap();
        assert_eq!(next, app("wm"));
        let result = publish_checked((4, 5), &seal("wm"), Some((4, 5)), |source, overlay| {
            assert_eq!((source.sequence, overlay), (4, 5));
            assert_eq!(source.seal, seal("wm").source_seal);
            Err(PoolStop::Retry("lost compare".into()))
        });
        st.finish_pool(next, now, result, false);
        if second == 0 {
            assert!(st.pool_delay(now).is_none());
            let other = st.begin().unwrap();
            assert_eq!(other, app("dso"));
            st.finish_pool(other, now, Ok(O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() }), false);
        }
        assert_eq!(st.pool_delay(now), Some(Duration::from_secs(second + 1)));
    }
    assert_eq!(st.history["makepad-wm"].state, AppState::Pending);
    let now = start + Duration::from_secs(15);
    assert!(st.pool_delay(now).is_none());
    let next = st.begin().unwrap();
    st.finish_pool(next, now, Ok(O3Coverage { slots: 2, selected: 2, o3: 2, ..Default::default() }), false);
    assert_eq!(st.status.state, PrewarmState::Done);
    assert_eq!((st.status.done, st.status.total), (2, 2));
    assert!(st.status.last_error.is_none());
}

#[test]
fn pool_edits_discard_compiled_work_and_invalidate_previous_coverage() {
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("dso")], "makepad-wm");
    st.invalidate_pool(Some((4, 5)));
    let wm = st.begin().unwrap();
    st.finish_pool(wm, Instant::now(), Ok(O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() }), false);
    let dso = st.begin().unwrap();
    for current in [Some((5, 5)), Some((4, 6)), None] {
        assert_eq!(publish_checked((4, 5), &seal("dso"), current, |_, _| panic!("stale publish")), Err::<(), _>(PoolStop::Edited));
    }
    st.finish_pool(dso, Instant::now(), Err(PoolStop::Edited), false);
    st.invalidate_pool(Some((4, 6)));
    assert_eq!(ids(&st), ["makepad-dso", "makepad-wm"]);
    let status = read_status(&Mutex::new(st));
    assert_eq!((status.apps_ready, status.done), (0, 0));
}

#[test]
fn a_new_source_observed_by_the_publisher_invalidates_an_in_flight_coverage_result() {
    let mut st = CoordinatorState::default();
    let primary = app("wm");
    st.restore(vec![primary], primary.app_id);
    st.invalidate_pool(Some((4, 5)));
    assert_eq!(st.begin(), Some(primary));
    // The writer observes an edit after the last coverage check, before
    // the coordinator can record its result under the same new clocks.
    st.invalidate_pool(Some((4, 6)));
    ready(&mut st, primary);
    st.invalidate_pool(Some((4, 6)));
    assert_eq!((st.status.done, st.status.total), (0, 0));
    assert_eq!(st.history[primary.app_id].state, AppState::Pending);
    assert_eq!(st.begin(), Some(primary));
    ready(&mut st, primary);
    assert!(st.begin().is_none());
    assert_eq!(st.status.state, PrewarmState::Done);
}

#[test]
fn pool_indeterminate_halts_all_apps_and_keeps_status_wire_compatible() {
    let mut st = queue();
    let primary = st.begin().unwrap();
    st.status.set_pool_coverage(1, 2, 1);
    st.finish_pool(primary, Instant::now(), Err(PoolStop::Frozen), false);
    st.set_pause(None);
    st.promote(app("wm"), 1, true);
    assert!(st.begin().is_none());
    let snap = read_status(&Mutex::new(st));
    assert_eq!(snap.state, PrewarmState::Failed);
    assert_eq!((snap.apps_ready, snap.done, snap.total), (0, 1, 3));
    let json = snap.to_json();
    assert!(json.starts_with(snap.progress.to_json().trim_end_matches('}')));
    assert!(json.contains(r#""state":"failed""#));
    assert!(json.contains("indeterminate"));
}

#[test]
fn pool_partial_turn_keeps_boot_priority_until_a_foreground_launch() {
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("dso")], "makepad-dso");
    let primary = st.begin().unwrap();
    let partial = O3Coverage { slots: 3, selected: 2, o3: 1, compile_only_required: 1, ..Default::default() };
    st.finish_pool(primary, Instant::now(), Ok(partial), false);
    assert_eq!(st.begin(), Some(primary));
    st.promote(app("wm"), 1, false);
    st.finish_pool(primary, Instant::now(), Ok(partial), false);
    assert_eq!(st.begin(), Some(app("wm")));
    assert_eq!(st.history[primary.app_id].state, AppState::Pending);
}
