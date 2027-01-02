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
fn a_build_for_the_pool_never_loads_or_walks_the_running_app() {
    let boot = include_str!("../../src/app_boot/pool_boot.rs");
    let unit = boot.split_once("impl AuxUnit {").unwrap().1.split_once("\n}\n").unwrap().0;
    assert!(unit.contains("Unit::new_aux(") && !unit.contains("ctx") && !unit.contains("owner::call("));
    assert_eq!(boot.matches(".record_aux_o3(").count(), 1, "one walk for the boot app and its children");
    assert!(!boot.contains("precompile_o3") && !boot.contains("ResidentRecording"));
}

#[test]
fn a_wm_hands_its_receiver_and_source_fence_to_installed_children() {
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
fn the_desktop_alone_is_answered_in_every_block_it_runs_in() {
    use crate::{domain::{CURRENT, UNIT}, wm_authority::{register, retire, BOOT}};
    const OTHER: u64 = 0x5000_0000;
    let answered = || [0, UNIT, OTHER].map(|base| { CURRENT.set(base); caller_authorized() });
    assert_eq!(answered(), [false; 3], "no desktop runs");
    register(BOOT);
    assert_eq!(answered(), [true, true, false], "the boot WM");
    retire(BOOT);
    register(OTHER);
    assert_eq!(answered(), [false, false, true], "a WM beside the boot app");
    retire(OTHER);
}

#[test]
fn the_first_report_offers_the_desktop_a_prewarm_and_a_clear() {
    let mut st = CoordinatorState::default();
    st.installed("makepad-wm", 4);
    // The WM's `the_hosts_first_report_offers_both_actions` reads this same text.
    assert_eq!(read_status(&Mutex::new(st)).to_json(), r#"{"state":"idle","app":"","done":0,"total":0,"already_compiled":0,"linked_from_cache":0,"compiled_o3":0,"compiled_fallback":0,"elapsed_ms":0,"paused":false,"workers":4,"queued":[],"completed":[],"last_error":null,"pause_reason":null,"apps_ready":0,"apps_total":0,"cache_clear":"idle","cache_clear_error":""}"#);
    let mut scope = CoordinatorState::default();
    scope.installed("makepad-dso", 4);
    assert_eq!(read_status(&Mutex::new(scope)).cache_clear, None);
}

#[test]
fn the_desktops_calls_keep_their_numbers_and_signatures() {
    use makepad_os_core::jit_manifest::{APPLE_WM_HOST_C_ABI_EXPORTS, DHO900_WM_HOST_C_ABI_EXPORTS, X86_WM_HOST_C_ABI_EXPORTS};
    use makepad_os_core::jit_prewarm::{PREWARM_OP_CANCEL, PREWARM_OP_CLEAR_CACHE, PREWARM_OP_PAUSE, PREWARM_OP_RESUME};
    assert_eq!([PREWARM_OP_RESUME, PREWARM_OP_PAUSE, PREWARM_OP_CANCEL, PREWARM_OP_CLEAR_CACHE], [0, 1, 2, 3]);
    for exports in [APPLE_WM_HOST_C_ABI_EXPORTS, DHO900_WM_HOST_C_ABI_EXPORTS, X86_WM_HOST_C_ABI_EXPORTS] {
        let calls: Vec<_> = exports.iter().copied().filter(|(name, _)| name.starts_with("mkp_jit_prewarm_")).collect();
        assert_eq!(calls, [
            ("mkp_jit_prewarm_control", "extern \"C\" fn(u32) -> i32"),
            ("mkp_jit_prewarm_request", "extern \"C\" fn(*const u8, usize) -> i32"),
            ("mkp_jit_prewarm_status", "extern \"C\" fn(*mut u8, usize) -> i64"),
        ]);
    }
    // What the resident exports under those names (it needs the compiler to build).
    let source = include_str!("../../src/o3_prewarm.rs");
    for call in ["mkp_jit_prewarm_control(op: u32) -> i32", "mkp_jit_prewarm_request(app_ptr: *const u8, app_len: usize) -> i32",
        "mkp_jit_prewarm_status(out_buf: *mut u8, out_cap: usize) -> i64"] {
        assert!(source.contains(&format!("extern \"C\" fn {call} {{")), "{call}");
    }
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

#[test]
fn pool_priorities_and_coverage_are_app_specific() {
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
    let coverage = |seal| pool_o3_coverage(&index, seal, &NeverCancel);
    let done = coverage(&dso).unwrap();
    assert!(done.complete());
    assert_eq!(done.compile_only_cold, 1);
    st.finish_pool(first, Instant::now(), Ok(done), false);
    assert_eq!(st.begin(), Some(app("wm")));
    assert_eq!(coverage(&wm).unwrap().o3, 0, "the scope's O3 body of a shared function is not the desktop's");
    assert!(coverage(&AppSeal { source_seal: Digest32([99; 32]), ..wm }).is_err());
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
fn a_new_source_observed_by_the_upkeep_invalidates_an_in_flight_coverage_result() {
    let mut st = CoordinatorState::default();
    let primary = app("wm");
    st.restore(vec![primary], primary.app_id);
    st.invalidate_pool(Some((4, 5)));
    assert_eq!(st.begin(), Some(primary));
    // The upkeep observes an edit after the last coverage check, before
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

#[test]
fn a_clear_waits_for_no_compile_and_forgets_every_ready_app() {
    let gate = JitLifecycle::new();
    fn clear<'a>(st: &mut CoordinatorState, gate: &'a JitLifecycle, busy: bool) -> Result<ClearTurn<'a>, i32> {
        let mut turn = None;
        st.start_clear(gate, busy, |t| { turn = Some(t); Ok(()) })?;
        Ok(turn.unwrap())
    }
    let mut st = CoordinatorState::default();
    st.restore(vec![app("wm"), app("browser"), app("code")], "makepad-wm");
    assert_eq!(clear(&mut st, &gate, false).err(), Some(-ENODEV), "a host that cannot clear");
    st.clear = Some(CacheClear::Idle);
    let wm = st.begin().unwrap();
    assert_eq!(clear(&mut st, &gate, false).err(), Some(-EBUSY), "an app of the pre-warm compiles");
    assert_eq!((ids(&st), st.active_app), (vec!["browser", "code"], Some("makepad-wm")), "a refusal changes nothing");
    ready(&mut st, wm);
    let browser = st.begin().unwrap();
    ready(&mut st, browser);
    assert_eq!(clear(&mut st, &gate, true).err(), Some(-EBUSY), "an app is starting");
    st.status.already_compiled = 7;
    assert_eq!(st.start_clear(&gate, false, |_| Err(std::io::ErrorKind::OutOfMemory.into())), Err(-ENOMEM));
    assert_eq!((ids(&st), &st.clear, st.status.already_compiled), (vec!["code"], &Some(CacheClear::Idle), 7), "no thread, no change");
    assert!(!st.archive_skipped(PoolApp::Child("browser")));

    let turn = clear(&mut st, &gate, false).expect("the failed start holds nothing");
    assert!(st.queue.is_empty() && st.history.values().all(|p| p.state == AppState::Pending));
    assert_eq!(clear(&mut st, &gate, false).err(), Some(-EBUSY), "one clear at a time");
    st.forget_clear();
    assert!(st.clearing() && !st.archive_skipped(PoolApp::Child("browser")), "nothing is cleared yet");
    st.promote(app("browser"), 1, true);
    assert!(st.begin().is_none(), "nothing compiles into a cache being cleared");
    let st = Mutex::new(st);
    let mut snap = read_status(&st);
    assert_eq!((snap.apps_ready, snap.done, snap.total, snap.already_compiled), (0, 0, 0, 0));
    assert!(snap.to_json().ends_with(r#","cache_clear":"running","cache_clear_error":""}"#));
    snap.cache_clear = Some(CacheClear::Failed("no \"store\"".into()));
    assert!(snap.to_json().ends_with(r#""cache_clear":"failed","cache_clear_error":"no  store "}"#));
    snap.cache_clear = None;
    assert!(!snap.to_json().contains("cache_clear"));

    let mut st = st.into_inner().unwrap();
    st.finish_clear(Ok(false));
    drop(turn);
    assert_eq!(st.clear, Some(CacheClear::Idle), "the pre-warm asked for meanwhile is the news");
    st.swept_clean();
    assert_eq!(st.clear, Some(CacheClear::Idle));
    let [browser, code] = ["browser", "code"].map(PoolApp::Child);
    assert_eq!(st.begin(), Some(app("browser")), "what was asked meanwhile compiles after it");
    st.finish_pool(app("browser"), Instant::now(), Err(PoolStop::Retry("busy".into())), false);
    assert!(st.archive_skipped(browser) && st.archive_skipped(code), "asking for warm apps warms none yet");
    st.pool_retry.clear();
    let again = st.begin().unwrap();
    ready(&mut st, again);
    assert!(!st.archive_skipped(browser) && st.archive_skipped(code), "each app once it is warm");
    st.forget_clear();
    assert_eq!(st.clear, Some(CacheClear::Idle));

    // Again: every app skips the archive anew, and every lease store is checked anew. A clear that
    // failed leaves the archive as it is.
    st.seeded = [Some((1, 3)); 2];
    drop(clear(&mut st, &gate, false).unwrap());
    assert_eq!(st.seeded, [None; 2]);
    st.finish_clear(Ok(false));
    assert_eq!(st.clear, Some(CacheClear::Reclaiming));
    st.swept_clean();
    assert_eq!(st.clear, Some(CacheClear::Done));
    assert!(st.archive_skipped(browser));
    st.archive_only = None;
    drop(clear(&mut st, &gate, false).unwrap());
    st.finish_clear(Err("no store".into()));
    assert!(!st.archive_skipped(browser) && st.clear == Some(CacheClear::Failed("no store".into())));
}

fn owed(l: &JitLifecycle, leases_ended: u64) -> bool { l.lock().sweep_owed(leases_ended) }

#[test]
fn a_clear_and_what_uses_the_cache_exclude_each_other() {
    let l = std::sync::Arc::new(JitLifecycle::new());
    // First come, and the clear is refused.
    let launch = l.begin_launch(|| false).unwrap();
    assert!(l.begin_clear().is_none(), "a launch");
    drop(launch);
    let hold = l.hold();
    assert!(l.begin_clear().is_none(), "a hold");
    drop(hold);
    l.set_leased(true);
    assert!(l.begin_clear().is_none(), "a DevHub lease");
    l.set_leased(false);
    assert!(l.begin_hydration() && l.begin_clear().is_none(), "a front restore");
    assert!(l.front_attached());
    let turn = l.try_publish().unwrap();
    assert!(l.begin_clear().is_none(), "a publication");
    drop(turn);
    let sweeps = |l: &JitLifecycle| {
        let mut ran = false;
        l.request_sweep();
        l.sweep_if_owed(0, || { ran = true; assert!(l.begin_clear().is_none(), "a sweep"); Ok::<_, ()>(()) }).unwrap();
        ran
    };
    assert!(sweeps(&l));
    let hold = l.hold();
    assert!(!sweeps(&l), "no sweep beside a launch");
    drop(hold);
    let turn = l.try_publish().unwrap();
    assert!(!sweeps(&l), "nor beside a publication");
    drop(turn);

    // The clear first, and each of them waits it out or does without.
    let waits = |l: &std::sync::Arc<JitLifecycle>, wait: fn(&JitLifecycle)| {
        let clear = l.begin_clear().expect("nothing is at work");
        assert!(l.begin_clear().is_none() && l.try_publish().is_none());
        let (send, done) = std::sync::mpsc::channel();
        let waiter = { let l = l.clone(); std::thread::spawn(move || { wait(&l); send.send(()).unwrap(); }) };
        assert!(done.recv_timeout(Duration::from_millis(20)).is_err(), "it began beside the clear");
        drop(clear);
        waiter.join().unwrap();
    };
    waits(&l, |l| drop(l.begin_launch(|| false).unwrap()));
    waits(&l, |l| drop(l.hold()));
    waits(&l, |l| { l.set_leased(true); l.set_leased(false); });
    let fresh = std::sync::Arc::new(JitLifecycle::new());
    waits(&fresh, |l| assert!(l.begin_hydration()));

    // A sweep comes back later, and leaves the files the clear removes alone.
    let clear = l.begin_clear().unwrap();
    assert!(!sweeps(&l), "a sweep beside the clear");
    drop(clear);
    assert!(owed(&l, 0) && sweeps(&l) && !owed(&l, 0));

    // A stopped launch, and one of a run that exits, wait for nothing and never start: not even
    // when the clear is over by the time they look.
    assert!(l.begin_launch(|| true).is_none());
    let clear = l.begin_clear().expect("a stopped launch holds nothing");
    assert!(l.begin_launch(|| true).is_none());
    l.exit();
    assert!(l.begin_launch(|| false).is_none());
    drop(clear);
    assert!(l.begin_clear().is_none() && l.begin_launch(|| false).is_none(), "the run exits");
    assert!(!sweeps(&l) && !l.wait_upkeep(Duration::from_secs(9)));
}

#[test]
fn an_exit_during_a_clear_lets_nothing_in_before_the_clear_is_over() {
    let l = JitLifecycle::new();
    let clear = l.begin_clear().unwrap();
    let cleared = std::sync::atomic::AtomicBool::new(false);
    let over = || assert!(cleared.load(Ordering::SeqCst), "it began beside the clear");
    let used = || { let s = l.lock(); s.held() || s.leased };
    std::thread::scope(|s| {
        // One set of them waits when the exit comes, the other comes after it.
        for late in [false, true] {
            if late { l.exit(); }
            let waiters = [
                s.spawn(|| { let hold = l.hold(); over(); drop(hold); }),
                s.spawn(|| { l.set_leased(true); over(); }),
            ];
            std::thread::sleep(Duration::from_millis(20));
            assert!(!used() && waiters.iter().all(|w| !w.is_finished()));
        }
        // What can do without the cache does not wait.
        assert!(l.begin_launch(|| false).is_none() && l.try_publish().is_none() && !l.wait_upkeep(Duration::from_secs(9)));
        cleared.store(true, Ordering::SeqCst);
        drop(clear);
    });
    assert!(l.lock().leased);
    assert!(!l.begin_hydration());
}

#[test]
fn the_last_lease_to_end_finishes_what_a_clear_left() {
    use std::sync::atomic::AtomicU64;
    let l = JitLifecycle::new();
    let mut st = CoordinatorState { clear: Some(CacheClear::Idle), ..Default::default() };
    let turn = l.begin_clear().unwrap();
    st.clear = Some(CacheClear::Running);
    let st = Mutex::new(st);
    // Two leases read files the clear dropped. The front end is not loaded: nothing else is going on.
    let (ended, sweeps) = (AtomicU64::new(5), AtomicU64::new(0));
    let state = || st.lock().unwrap().clear.clone();
    let until = |what: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !what() { assert!(start.elapsed() < Duration::from_secs(10)); std::thread::sleep(Duration::from_millis(1)); }
    };
    std::thread::scope(|s| {
        let upkeep = s.spawn(|| while l.wait_upkeep(Duration::from_millis(2)) {
            let _ = l.sweep_if_owed(ended.load(Ordering::SeqCst), || {
                let now = ended.load(Ordering::SeqCst);
                // The first one fails.
                if sweeps.fetch_add(1, Ordering::SeqCst) == 0 { return Err(()); }
                l.swept(if now == 7 { Unswept::Nothing } else { Unswept::Leased(now) });
                if now == 7 { st.lock().unwrap().swept_clean(); }
                Ok(())
            });
        });
        l.swept(Unswept::All);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(sweeps.load(Ordering::SeqCst), 0, "no sweep beside the clear");
        st.lock().unwrap().finish_clear(Ok(false));
        drop(turn);
        until(&|| sweeps.load(Ordering::SeqCst) == 2);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!((sweeps.load(Ordering::SeqCst), state()), (2, Some(CacheClear::Reclaiming)), "none while no lease ends");
        ended.store(6, Ordering::SeqCst);
        until(&|| sweeps.load(Ordering::SeqCst) == 3);
        assert_eq!(state(), Some(CacheClear::Reclaiming), "one lease is left");
        ended.store(7, Ordering::SeqCst);
        until(&|| state() == Some(CacheClear::Done));
        assert!(!owed(&l, 8), "nothing is left to sweep");
        l.exit();
        upkeep.join().unwrap();
    });
    assert_eq!(sweeps.load(Ordering::SeqCst), 4);
    l.swept(Unswept::Leased(7));
    assert!(!owed(&l, 7) && owed(&l, 8));
}

#[test]
fn a_sweep_neither_needs_the_front_nor_asks_for_it() {
    for failed in [false, true] {
        let l = JitLifecycle::new();
        l.on_front_request(|| panic!("a sweep started the front"));
        assert!(l.begin_pool_boot() && l.code_running());
        if failed { assert!(l.front_failed("no recipe")); }
        let mut sweeps = 0;
        for _ in 0..2 {
            l.request_sweep();
            assert!(l.wait_upkeep(Duration::ZERO));
            l.sweep_if_owed(0, || { sweeps += 1; l.swept(Unswept::Nothing); Ok::<_, ()>(()) }).unwrap();
            l.sweep_if_owed(0, || -> Result<(), ()> { panic!("nothing is owed") }).unwrap();
        }
        assert_eq!((sweeps, l.phase()), (2, JitPhase::Deferred));
        assert!(!l.is_attached() && !l.lock().front_requested);
    }
}

#[test]
fn a_clear_drops_the_slabs_of_every_app_but_the_desktop() {
    use makepad_os_core::{jit_cache_pack::wire_sha, pool_wire::slab::SlabLaunchHead};
    let root = std::env::temp_dir().join(format!("mkp-clear-slabs-{}", std::process::id()));
    let (pool, system) = (root.join("cache/pool/slabs"), root.join("cache/slabs"));
    let hex = |id: Digest32| id.0.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let record = |app: &str| format!("launch-{}", hex(pool_app_digest(app)));
    let slabs = |n: u8| ["base", "app"].map(|kind| format!("{kind}-{}", hex(Digest32([n + u8::from(kind == "app"); 32]))));
    // The desktop runs by slabs 1 and 2, the browser by 3 and 4.
    let install = |dir: &std::path::Path| {
        std::fs::create_dir_all(dir).unwrap();
        for (app, n) in [("wm", 1), ("browser", 3)] {
            let head = SlabLaunchHead { seal: Digest32([7; 32]), image: Digest32([8; 32]), keys: [Digest32([n; 32]), Digest32([n + 1; 32])],
                files: [Digest32([9; 32]); 2], statics_end: 0 };
            std::fs::write(dir.join(record(app)), head.encode([&[]; 13], &wire_sha).unwrap()).unwrap();
            for name in slabs(n) {
                for kind in ["slab", "side"] { std::fs::write(dir.join(format!("{name}.{kind}")), b"x").unwrap(); }
            }
        }
        for other in ["slabs.lock", ".tmp-1"] { std::fs::write(dir.join(other), b"x").unwrap(); }
    };
    let names = |dir: &std::path::Path| std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect::<BTreeSet<_>>();
    let of = |n| slabs(n).into_iter().flat_map(|name| [format!("{name}.slab"), format!("{name}.side")]);
    install(&pool);
    install(&system);
    let installed = names(&system);

    remove_derived_caches(&root.join("cache")).unwrap();
    remove_pool_slabs(&pool, DesktopSlabs::None).unwrap();
    let desktop: BTreeSet<_> = of(1).chain([record("wm"), "slabs.lock".into()]).collect();
    let (left, untouched) = (names(&pool), names(&system) == installed);

    // What a clear leaves of a fresh folder with `wm` for the desktop's record, or without one.
    let left_of = |running, wm: Option<&[u8]>| {
        install(&pool);
        let path = pool.join(record("wm"));
        match wm { Some(bytes) => std::fs::write(path, bytes).unwrap(), None => std::fs::remove_file(path).unwrap() }
        remove_pool_slabs(&pool, running).unwrap();
        names(&pool)
    };
    let running = DesktopSlabs::Keys([1, 2].map(|n| Digest32([n; 32])));
    assert_eq!(desktop_slab_keys(&system).unwrap(), Some([1, 2].map(|n| Digest32([n; 32]))));
    let stale = std::fs::read(system.join(record("browser"))).unwrap();
    // A record nobody can read names no slab to keep, and neither does a launch that could not read its own.
    let torn = left_of(running, Some(b"torn"));
    let unknown = left_of(DesktopSlabs::Unknown, None);
    // The desktop keeps what it launched by, whatever its record says now.
    let missing = left_of(running, None);
    let replaced = left_of(running, Some(&stale));
    // A desktop from packs, or from the image's archive, has none here.
    let packs = left_of(DesktopSlabs::None, None);
    std::fs::remove_dir_all(&root).unwrap();
    remove_pool_slabs(&pool, DesktopSlabs::None).unwrap();

    let with = |files: &[&BTreeSet<String>]| files.iter().flat_map(|f| f.iter().cloned()).collect::<BTreeSet<_>>();
    let [lock, wm, browser] = [BTreeSet::from(["slabs.lock".to_string()]), of(1).collect(), of(3).collect()];
    assert!(untouched, "the image's own slabs are no cache");
    assert_eq!(left, desktop);
    assert_eq!(torn, with(&[&desktop, &browser]));
    assert_eq!(unknown, with(&[&lock, &wm, &browser]));
    assert_eq!(missing, with(&[&lock, &wm]));
    assert_eq!(replaced, with(&[&desktop, &browser]));
    assert_eq!(packs, lock);
}

#[test]
fn only_a_record_of_this_image_with_both_slabs_is_current() {
    use makepad_os_core::{jit_cache_pack::wire_sha, pool_wire::{page::seal_digest, slab::SlabLaunchHead}};
    let dir = std::env::temp_dir().join(format!("mkp-slabs-current-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (seal, image) = (crate::pool::seal("browser"), Digest32([8; 32]));
    let current = || pool_slabs_current(&dir, &seal, &image);
    let record = dir.join(launch_record(&seal.key.app_id_digest));
    let write = |seal: &AppSeal, image| {
        let head = SlabLaunchHead { seal: seal_digest(seal, &wire_sha).unwrap(), image, keys: [1, 2].map(|n| Digest32([n; 32])), files: [Digest32([9; 32]); 2], statics_end: 0 };
        std::fs::write(&record, head.encode([&[]; 13], &wire_sha).unwrap()).unwrap();
    };
    let slabs = [("base", 1), ("app", 2)].map(|(kind, n)| dir.join(format!("{kind}-{}.slab", hex(&Digest32([n; 32])))));
    for slab in &slabs { std::fs::write(slab, b"x").unwrap(); }
    let unrecorded = current();
    write(&seal, image);
    let whole = current();
    let lost = slabs.each_ref().map(|slab| {
        std::fs::remove_file(slab).unwrap();
        let without = current();
        std::fs::write(slab, b"x").unwrap();
        without
    });
    write(&seal, Digest32([7; 32]));
    let other_image = current();
    write(&AppSeal { source_seal: Digest32([6; 32]), ..seal }, image);
    let other_build = current();
    std::fs::write(&record, b"launch").unwrap();
    let torn = current();
    write(&seal, image);
    // (the record of one app says nothing of another)
    let (again, other_app) = (current(), pool_slabs_current(&dir, &crate::pool::seal("code"), &image));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(whole && again);
    assert_eq!((unrecorded, lost, other_image, other_build, torn, other_app), (false, [false; 2], false, false, false, false));
}

#[test]
fn slabs_are_repaired_without_the_front_and_never_beside_a_clear() {
    let l = JitLifecycle::new();
    l.on_front_request(|| panic!("a repair started the front"));
    assert!(l.begin_pool_boot() && l.code_running());
    let mut built = 0;
    for missing in [true, false] {
        // (with nothing missing it waits for no budget)
        assert!(l.repair_slabs([()], || false, |_| missing, || { assert!(missing); true }, |_| {
            built += 1;
            assert!(l.begin_clear().is_none(), "a clear beside the repair");
            Ok(())
        }));
    }
    assert_eq!((built, l.phase()), (1, JitPhase::Deferred));
    assert!(!l.is_attached() && !l.lock().front_requested);

    // It looks again after the clear it waited for, which can take the image with the slabs.
    let clear = l.begin_clear().expect("the repair is over");
    let cleared = AtomicBool::new(false);
    std::thread::scope(|s| {
        let repair = s.spawn(|| l.repair_slabs([()], || false, |_| { assert!(cleared.load(Ordering::SeqCst)); false }, || true, |_| panic!("nothing is missing")));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!repair.is_finished());
        cleared.store(true, Ordering::SeqCst);
        drop(clear);
        assert!(repair.join().unwrap());
    });
    let never = |l: &JitLifecycle, stopped| !l.repair_slabs([()], || stopped, |_| panic!("it looked"), || panic!("it waited"), |_| panic!("it built"));
    assert!(never(&l, true), "cancelled");

    // A front that is lost ends the wait for a foreground that will not get ready.
    assert!(!l.front_lost() && l.front_failed("no recipe") && l.front_lost());
    assert!(l.repair_slabs([()], || false, |_| false, || true, |_| Ok(())), "a look needs no front");
    l.exit();
    assert!(never(&l, false), "the run exits");
}

#[test]
fn a_repair_that_a_pause_cut_short_is_done_again_without_the_front() {
    let l = JitLifecycle::new();
    l.on_front_request(|| panic!("a repair started the front"));
    assert!(l.begin_pool_boot() && l.code_running());
    let (paused, built, builds) = (AtomicBool::new(false), AtomicBool::new(false), AtomicU64::new(0));
    let (waits, waiting) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let (l, paused, built, builds) = (&l, &paused, &built, &builds);
        let repair = s.spawn(move || l.repair_slabs([()], || false, |_| !built.load(Ordering::SeqCst),
            || l.wait_budget(|| false, || paused.load(Ordering::SeqCst).then(|| { waits.send(()).unwrap(); None })).is_ok(),
            |_| {
                let first = builds.fetch_add(1, Ordering::SeqCst) == 0;
                // The user pauses in the middle of the first build.
                if first { paused.store(true, Ordering::SeqCst); } else { built.store(true, Ordering::SeqCst); }
                if first { Err(Cut::Paused) } else { Ok(()) }
            }));
        waiting.recv().unwrap();
        let (clear, tried) = (l.begin_clear().is_some(), builds.load(Ordering::SeqCst));
        paused.store(false, Ordering::SeqCst);
        l.pause.changed();
        assert!(repair.join().unwrap());
        assert!(clear, "a repair that waits keeps no clear out");
        assert_eq!((tried, builds.load(Ordering::SeqCst), built.load(Ordering::SeqCst)), (1, 2, true));
    });
    assert!(!l.is_attached() && !l.lock().front_requested && l.phase() == JitPhase::Deferred);
}

#[test]
fn a_repair_that_does_not_fit_in_memory_holds_up_no_other_and_makes_way_for_the_front() {
    use PrewarmPauseReason::*;
    assert_eq!([Some(MemoryPressure), Some(UserPaused), Some(DevhubLease), Some(UiBusy), None].map(|why| Cut::of(false, why)),
        [Some(Cut::LowRam), Some(Cut::Paused), Some(Cut::Paused), None, None]);
    assert_eq!(Cut::of(true, Some(MemoryPressure)), Some(Cut::Paused));

    let l = std::sync::Arc::new(JitLifecycle::new());
    assert!(l.begin_pool_boot() && l.code_running());
    let ((builds, built), (ended, over)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
    let repair = l.clone();
    std::thread::spawn(move || {
        let small = std::cell::Cell::new(false);
        ended.send(repair.repair_slabs(["large", "small"], || false, |&app| app == "large" || !small.get(), || true, |&app| {
            builds.send((app, Instant::now())).unwrap();
            if app == "large" { return Err(Cut::LowRam); }
            small.set(true);
            Ok(())
        }))
    });
    let next = || built.recv_timeout(Duration::from_secs(10)).unwrap();
    let (mut large, small) = (next(), next());
    assert_eq!((large.0, small.0), ("large", "small"), "the small one does not wait for the large one");
    // Without a request for the front the large one is tried again and again, after longer rests.
    for rest in [100, 200, 400].map(Duration::from_millis) {
        let again = next();
        assert!(again.0 == "large" && again.1 - large.1 >= rest);
        large = again;
    }
    assert!(over.try_recv().is_err());

    // It rests for 800 ms now. The request ends that, with no build in between.
    assert!(l.request_front());
    assert_eq!(over.recv_timeout(Duration::from_secs(10)), Ok(false));
    assert!(large.1.elapsed() < Duration::from_millis(800), "it slept on");
    assert!(built.try_recv().is_err());
}

#[test]
fn a_lost_front_and_an_exit_wake_a_wait_that_a_pause_holds() {
    let ends: [(fn(&JitLifecycle), _); 2] = [(|l| assert!(l.front_failed("no recipe")), "no front"), (JitLifecycle::exit, "the run exits")];
    for (end, why) in ends {
        let l = std::sync::Arc::new(JitLifecycle::new());
        assert!(l.code_running());
        let ((looks, looked), (ended, over)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let waiter = l.clone();
        std::thread::spawn(move || ended.send(waiter.wait_budget(|| false, || {
            looks.send(()).unwrap();
            Some(pause_limit(Some(PrewarmPauseReason::UserPaused), 0, 0))
        })));
        looked.recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(over.try_recv().is_err(), "the pause holds it");
        end(&l);
        assert_eq!(over.recv_timeout(Duration::from_secs(10)), Ok(Err(why)));
        assert!(looked.try_recv().is_err(), "it slept until then");
    }
}

#[test]
fn only_an_image_the_store_lacks_is_compiled_ahead() {
    use makepad_os_core::jit_manifest::{SealError, SealField};
    use PoolBootRefusal::*;
    for why in [NoGeneration, NoApp, SealMismatch(SealField::Source), SealMismatch(SealField::HostAbi)] { assert!(lacks_image(&why), "{why}"); }
    for why in [Disabled, PalVersion { kernel: 1, host: 2, compiler: 2 }, Seal(SealError::CpuFeatures), SourceUnsealed,
        Manifest(SealField::HostAbi), Wire(WireError::Invalid { field: "root" })] { assert!(!lacks_image(&why), "{why}"); }
}

#[test]
fn a_full_store_asks_for_one_sweep_and_is_looked_at_less_and_less() {
    let l = JitLifecycle::new();
    assert!(!owed(&l, 0), "a fresh boot owes none");
    let mut wait = StoreWait::default();
    assert_eq!(wait.next(&l), Duration::from_secs(10));
    l.sweep_if_owed(0, || { l.swept(Unswept::Nothing); Ok::<_, ()>(()) }).unwrap();
    assert_eq!([(); 6].map(|()| wait.next(&l).as_secs()), [20, 40, 80, 160, 300, 300]);
    assert!(!owed(&l, 0), "one sweep for one admission");
    StoreWait::default().next(&l);
    assert!(owed(&l, 0), "the next admission asks again");
}

#[test]
fn a_clear_keeps_the_running_desktop_and_everything_that_is_no_cache() {
    let keys = ["wm", "browser", "code"].map(|id| seal(id).key);
    assert_eq!(cleared_apps(keys), BTreeSet::from([keys[1], keys[2]]));

    let root = std::env::temp_dir().join(format!("mkp-clear-{}", std::process::id()));
    let kept = ["cache/code/selector.bin", "cache/release/selector.bin", "cache/launch/makepad-wm", "cache/etc/tz", "cache/ota/kernel",
        "etc/ota.key", "home/notes.txt", "secrets/vault", "vm/disk.img", "firmware/blob.bin"];
    for file in kept.iter().copied().chain(["cache/codedb/ab/root", "cache/startup/browser.order"]) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }
    remove_derived_caches(&root.join("cache")).unwrap();
    remove_derived_caches(&root.join("cache")).unwrap();
    let left = kept.iter().all(|file| root.join(file).is_file());
    let gone = !root.join("cache/codedb").exists() && !root.join("cache/startup").exists();
    std::fs::remove_dir_all(&root).unwrap();
    assert!(left && gone);
}
