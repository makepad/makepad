//! Per-app full-O3 pre-warming into the PoolV2 code pool, and WM host C-ABI control
//! (`mkp_jit_prewarm_*`) for MakepadOS.
//!
//! Scheduling state (MRU order, queue, status) lives in RAM only. Readiness comes from the
//! selected pool generation's O3 coverage. A child first loaded from source needs a full install.

use makepad_os_core::jit_manifest::{pool_app_digest, pool_o3_coverage, warm_apps, O3Coverage, PoolApp, PoolTarget};
use makepad_os_core::jit_prewarm::{
    find_prewarm_app, parse_prewarm_target_spec, resolve_prewarm_apps,
    PrewarmAppSpec, PrewarmState, PrewarmStatusSnapshot as AppStatus, PrewarmTargetPlan,
};
use makepad_os_core::pool_wire::{
    index::{Binding, FunctionEntry, Index, Section}, recipe::AppSeal, Cancel, Digest32,
    SourceFence, TierRank, TierVerdict, WireError,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
#[cfg(feature = "relax")]
use relax_compiler::cache::UpkeepHold;

#[cfg(test)]
#[path = "../tests/o3_prewarm/scheduler.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/o3_prewarm/memory.rs"]
mod memory_tests;

const STORE_RESERVE: u64 = 32 << 20;
type App = &'static PrewarmAppSpec;

pub type SourceVersions = (u64, u64);

/// Where the resident's JIT stands. Background work (O3 pre-warming, pool publication)
/// follows these phases instead of polling the front end. A PoolV2 launch whose image is
/// fully O3 runs with a deferred front until a domain load, genuine miss, edit or prewarm
/// request. Any other launch image asks for the front to build the rest in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitPhase {
    /// No app code runs yet.
    Cold,
    /// The app links from one PoolV2 generation lease.
    PoolV2Boot,
    /// Stored code runs without the front end.
    Deferred,
    /// The front end is being restored or built.
    Hydrating,
    /// The front end is attached; startup caches are still settling.
    Attached,
    /// A background turn publishes to the code pool.
    Publishing,
    /// Startup caches settled.
    Settled,
}

impl JitPhase {
    pub const fn name(self) -> &'static str {
        match self {
            JitPhase::Cold => "cold",
            JitPhase::PoolV2Boot => "pool_v2_boot",
            JitPhase::Deferred => "deferred",
            JitPhase::Hydrating => "hydrating",
            JitPhase::Attached => "attached",
            JitPhase::Publishing => "publishing",
            JitPhase::Settled => "settled",
        }
    }
}

/// Why a lifecycle wait ended without what it waited for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleStop {
    /// The front end did not attach; this run keeps its stored code only.
    FrontFailed(String),
    /// The run exits.
    Exiting,
}

impl std::fmt::Display for LifecycleStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LifecycleStop::FrontFailed(why) => write!(f, "JIT front end failed: {why}"),
            LifecycleStop::Exiting => f.write_str("the run exits"),
        }
    }
}

struct Lifecycle {
    phase: JitPhase,
    attached: bool,
    settled: bool,
    front_requested: bool,
    failed: Option<String>,
    exiting: bool,
    #[cfg(not(feature = "relax"))]
    holds: u32,
}

/// The run's lifecycle: one state behind a short lock, and one condition every waiter sleeps on.
/// No wait has a deadline and every one returns when the run exits.
pub struct JitLifecycle {
    state: Mutex<Lifecycle>,
    cv: Condvar,
}

impl Default for JitLifecycle {
    fn default() -> Self { Self::new() }
}

impl JitLifecycle {
    pub const fn new() -> Self {
        JitLifecycle {
            state: Mutex::new(Lifecycle { phase: JitPhase::Cold, attached: false, settled: false, front_requested: false, failed: None,
                exiting: false,
                #[cfg(not(feature = "relax"))]
                holds: 0 }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lifecycle> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies `step`; wakes every waiter when it changed something.
    fn change(&self, step: impl FnOnce(&mut Lifecycle) -> bool) -> bool {
        let mut st = self.lock();
        let changed = step(&mut st);
        drop(st);
        if changed { self.cv.notify_all(); }
        changed
    }

    pub fn phase(&self) -> JitPhase { self.lock().phase }

    pub fn is_attached(&self) -> bool { self.lock().attached }

    /// Cold -> PoolV2Boot: the launch links from a pinned generation.
    pub fn begin_pool_boot(&self) -> bool {
        self.change(|s| s.phase == JitPhase::Cold && { s.phase = JitPhase::PoolV2Boot; true })
    }

    /// PoolV2Boot -> Cold: the generation was refused before any of its code ran; the cold launch
    /// runs next.
    pub fn pool_boot_refused(&self) -> bool {
        self.change(|s| s.phase == JitPhase::PoolV2Boot && { s.phase = JitPhase::Cold; true })
    }

    /// Cold or PoolV2Boot -> Deferred: stored code runs and the front end stays unloaded.
    pub fn code_running(&self) -> bool {
        self.change(|s| matches!(s.phase, JitPhase::Cold | JitPhase::PoolV2Boot) && { s.phase = JitPhase::Deferred; true })
    }

    /// Asks for the front end. True for the first request of a run that has none, wants one and
    /// is not exiting.
    pub fn request_front(&self) -> bool {
        self.change(|s| !s.front_requested && !s.attached && s.failed.is_none() && !s.exiting && { s.front_requested = true; true })
    }

    /// Loads the front for an explicit request or missing boot selection coverage.
    fn request_prewarm(&self, apps: &[App]) -> bool {
        !apps.is_empty() && self.request_front()
    }

    /// Waits until the front end is requested. False when the run exits first.
    pub fn wait_front_request(&self) -> bool {
        let st = self.cv.wait_while(self.lock(), |s| !s.front_requested && !s.exiting).unwrap_or_else(|e| e.into_inner());
        st.front_requested && !st.exiting
    }

    /// -> Hydrating: from Cold (a cold boot or full restore builds the front before the app runs),
    /// or from Deferred or Settled while the front is absent.
    pub fn begin_hydration(&self) -> bool {
        self.change(|s| {
            let from = matches!(s.phase, JitPhase::Cold) || (matches!(s.phase, JitPhase::Deferred | JitPhase::Settled) && !s.attached);
            from && !s.exiting && s.failed.is_none() && { s.phase = JitPhase::Hydrating; true }
        })
    }

    /// Hydrating -> Attached, or Settled when startup settled meanwhile.
    pub fn front_attached(&self) -> bool {
        self.change(|s| s.phase == JitPhase::Hydrating && {
            s.attached = true;
            s.phase = if s.settled { JitPhase::Settled } else { JitPhase::Attached };
            true
        })
    }

    /// Hydrating -> Deferred, or Settled when startup settled meanwhile: the front end did not
    /// attach, and every waiter for it learns why.
    pub fn front_failed(&self, why: &str) -> bool {
        self.change(|s| !s.attached && s.failed.is_none() && matches!(s.phase, JitPhase::Hydrating | JitPhase::Deferred | JitPhase::Settled) && {
            s.failed = Some(why.into());
            s.phase = if s.settled { JitPhase::Settled } else { JitPhase::Deferred };
            true
        })
    }

    /// Startup caches settled: Deferred or Attached -> Settled. A restore or publication in flight
    /// settles when it ends.
    pub fn startup_settled(&self) -> bool {
        self.change(|s| !s.settled && {
            s.settled = true;
            if matches!(s.phase, JitPhase::Deferred | JitPhase::Attached) { s.phase = JitPhase::Settled; }
            true
        })
    }

    /// A launch or front restore defers both Relax upkeep and new publication turns.
    #[cfg(feature = "relax")]
    pub fn hold(&self) -> UpkeepHold { UpkeepHold::new() }

    // The standalone scheduler tests link without the resident compiler.
    #[cfg(not(feature = "relax"))]
    pub fn hold(&self) -> LifecycleHold<'_> {
        self.lock().holds += 1;
        LifecycleHold(self)
    }

    /// One background publication turn: only with the front attached, no hold and no exit.
    /// Dropping the turn returns to Attached, or Settled.
    pub fn try_publish(&self) -> Option<PublishTurn<'_>> {
        self.publish_turn(self.lock())
    }

    /// The post-miss writer has a frozen proposal. If the O3 worker
    /// holds the election, keep the proposal until that turn finishes.
    /// No foreground caller or compiler owner waits here.
    fn publish_after_current(&self) -> Option<PublishTurn<'_>> {
        let state = self.cv.wait_while(self.lock(), |s| s.phase == JitPhase::Publishing && !s.exiting)
            .unwrap_or_else(|e| e.into_inner());
        self.publish_turn(state)
    }

    fn publish_turn(&self, mut s: MutexGuard<'_, Lifecycle>) -> Option<PublishTurn<'_>> {
        #[cfg(feature = "relax")]
        let held = UpkeepHold::is_held();
        #[cfg(not(feature = "relax"))]
        let held = s.holds != 0;
        if !s.attached || held || s.exiting || !matches!(s.phase, JitPhase::Attached | JitPhase::Settled) { return None; }
        s.phase = JitPhase::Publishing;
        drop(s);
        self.cv.notify_all();
        Some(PublishTurn(self))
    }

    /// Waits, without a deadline, until the front end is attached. It never asks for it.
    pub fn wait_attached(&self) -> Result<(), LifecycleStop> {
        let st = self.cv.wait_while(self.lock(), |s| !s.attached && s.failed.is_none() && !s.exiting).unwrap_or_else(|e| e.into_inner());
        if st.exiting { return Err(LifecycleStop::Exiting); }
        match &st.failed {
            Some(why) if !st.attached => Err(LifecycleStop::FrontFailed(why.clone())),
            _ => Ok(()),
        }
    }

    #[cfg(feature = "relax")]
    fn is_exiting(&self) -> bool { self.lock().exiting }

    /// The run exits: every waiter returns and no turn starts.
    pub fn exit(&self) {
        self.change(|s| !s.exiting && { s.exiting = true; true });
    }
}

/// Holds background publication off while it lives ([`JitLifecycle::hold`]).
#[cfg(not(feature = "relax"))]
pub struct LifecycleHold<'a>(&'a JitLifecycle);

#[cfg(not(feature = "relax"))]
impl Drop for LifecycleHold<'_> {
    fn drop(&mut self) {
        self.0.change(|s| { s.holds -= 1; s.holds == 0 });
    }
}

/// A background publication turn in flight ([`JitLifecycle::try_publish`]).
pub struct PublishTurn<'a>(&'a JitLifecycle);

impl Drop for PublishTurn<'_> {
    fn drop(&mut self) {
        self.0.change(|s| { s.phase = if s.settled { JitPhase::Settled } else { JitPhase::Attached }; true });
    }
}

static LIFECYCLE: JitLifecycle = JitLifecycle::new();

/// The resident's lifecycle.
pub fn lifecycle() -> &'static JitLifecycle { &LIFECYCLE }

#[derive(Debug, PartialEq, Eq)]
pub enum PoolStop {
    Retry(String),
    Edited,
    Frozen,
    Failed(String),
}

impl From<WireError> for PoolStop {
    fn from(e: WireError) -> Self {
        match e {
            WireError::NoRoom { .. } => Self::Retry(e.to_string()),
            _ => Self::Failed(e.to_string()),
        }
    }
}

fn pool_app(target: PoolTarget, spec: &PrewarmAppSpec) -> Option<Digest32> {
    let app = PoolApp::parse(spec.app_id.strip_prefix("makepad-").unwrap_or(spec.app_id))?;
    let catalog = app.child_spec().or_else(|| find_prewarm_app(app.id()))?;
    (catalog == spec && warm_apps(target).contains(&app)).then(|| pool_app_digest(app.id()))
}

/// All child functions must be startup roots. Dictionary rows also count as
/// unselected cold bindings, but have no code to install.
fn child_coverage(index: &Index<'_>, seal: &AppSeal, cancel: &dyn Cancel) -> Result<Option<O3Coverage>, WireError> {
    let recipe = index.recipe(&index.app(seal.key)?)?;
    if recipe.seal != *seal || recipe.cold.iter().next().is_some() { return Ok(None); }
    let coverage = pool_o3_coverage(index, seal, cancel)?;
    Ok((coverage.selected > 0 && coverage.compile_only_required == 0).then_some(coverage))
}

fn child_prelinked(app: App, coverage: O3Coverage) -> bool {
    PoolApp::child(app.app_id).is_some() && coverage.compile_only_required == 0 && coverage.selected > 0
}

#[cfg(any(feature = "relax", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseProfile { Run, Test }

#[cfg(feature = "relax")]
impl LeaseProfile {
    pub fn test_profile(self) -> Option<&'static str> {
        match self {
            Self::Run => None,
            Self::Test => Some(makepad_devhub::lease::JIT_TEST_PROFILE[1]),
        }
    }
}

/// One ready application's live graph supplies shared libraries to all
/// packages. A checked build has a different core fingerprint. Commit one
/// profile at a time so an interruption only retries unfinished work.
#[cfg(any(feature = "relax", test))]
fn seed_store(seeded: &mut [Option<SourceVersions>; 2], versions: SourceVersions, app: App, coverage: O3Coverage,
    mut prepare: impl FnMut(LeaseProfile) -> Result<(), PoolStop>) -> Result<(), PoolStop> {
    if !(coverage.complete() || child_prelinked(app, coverage)) { return Ok(()); }
    for (profile, done) in [LeaseProfile::Run, LeaseProfile::Test].into_iter().zip(seeded) {
        if *done == Some(versions) { continue; }
        prepare(profile)?;
        *done = Some(versions);
    }
    Ok(())
}

/// Count physical winners. A closed baseline walk can leave cold O1 bodies,
/// which are outside the O3 target and must not be reported as optimized.
/// A child image counts as a primary one: every mapped body, Pack 0's and the
/// cold packs' alike, is linked from the pool (before entry, on the child's
/// demand or in its tail: pool_demand::child_demand), never compiled, so a
/// size-capped Pack 0 leaves nothing for the child to compile.
fn image_coverage(launch: &makepad_os_core::pool_wire::image::LaunchHead, slots: u32, optional: u64) -> Option<O3Coverage> {
    use makepad_os_core::pool_wire::image::OPT_BASELINE_O3_COMPLETE;
    let o3 = u64::from(launch.mapped_o3_baseline) + u64::from(launch.mapped_o3_pgo);
    let mapped = o3 + u64::from(launch.mapped_o1);
    if mapped == 0 { return None; }
    let selected = if optional & OPT_BASELINE_O3_COMPLETE != 0 { o3 } else { mapped };
    Some(O3Coverage { slots: u64::from(slots), selected, o3, ..Default::default() })
}

/// A warm WM can still have a cold child. Stop at the first missing image
/// and keep the front unloaded when the entire selection is ready.
fn boot_wants_o3(explicit: bool, coverage: Option<O3Coverage>, apps: &[App], mut ready: impl FnMut(PoolApp) -> bool) -> bool {
    explicit || coverage.is_some_and(|c| !c.complete()
        || apps.iter().filter_map(|a| PoolApp::child(a.app_id)).any(|child| !ready(child)))
}

fn promotes(candidate: TierVerdict, current: Option<TierVerdict>) -> bool {
    candidate.eligible() && !candidate.provisional
        && current.is_none_or(|v| !v.capped && candidate.better_than(&v))
}

/// One snapshot for both planning and slot resolution. A skip that occurs
/// during this walk can only exclude work on the next turn.
pub struct PoolBurst {
    pub limit: usize,
    skipped: BTreeSet<u32>,
    blocked: Option<u32>,
}

impl PoolBurst {
    fn scan_limit(&self) -> usize {
        // The plan deduplicates families, including aliases. Each skipped
        // physical body can therefore displace at most one candidate.
        self.limit.saturating_add(self.skipped.len())
    }

    pub fn select(&mut self, roots: &mut Vec<u32>) {
        let first = roots.first().copied();
        let complete = roots.len() < self.scan_limit();
        roots.retain(|id| !self.skipped.contains(id));
        roots.truncate(self.limit);
        self.blocked = if complete && roots.is_empty() { first } else { None };
    }

    fn no_progress(&self) -> PoolStop {
        match self.blocked {
            Some(id) => PoolStop::Failed(format!("remaining O3 candidates permanently skipped, including slot {id}")),
            None => PoolStop::Retry("no verified pool upgrade yet".into()),
        }
    }
}

struct PoolPlan {
    coverage: O3Coverage,
    missing: Vec<Binding>,
    reuse: BTreeSet<Digest32>,
    incumbent: BTreeMap<Digest32, (Digest32, TierVerdict)>,
}

impl PoolPlan {
    /// Only ask for a build after checking this app's selected bodies and other
    /// apps' compatible candidates. A family match alone never proves reuse.
    fn read(index: &Index<'_>, seal: &AppSeal, limit: usize, cancel: &dyn Cancel,
        prove: impl FnMut(&FunctionEntry) -> Result<bool, WireError>) -> Result<Self, WireError> {
        let coverage = pool_o3_coverage(index, seal, cancel)?;
        let app = index.app(seal.key)?;
        let recipe = index.recipe(&app)?;
        let roots = [Some(recipe.entry), Some(recipe.main), recipe.lang_item].into_iter().flatten();
        let required = roots.chain(recipe.startup.iter()).chain(recipe.ctors.iter());
        Self::scan(coverage, seal, limit, cancel, prove, required, |slot| index.binding(&app, slot),
            |family, cert| index.lookup_function(family, cert), (0..index.count(Section::Functions)).map(|n| index.function(n)))
    }

    fn scan(coverage: O3Coverage, seal: &AppSeal, limit: usize, cancel: &dyn Cancel,
        mut prove: impl FnMut(&FunctionEntry) -> Result<bool, WireError>, required: impl Iterator<Item = u64>,
        binding: impl Fn(u64) -> Result<Binding, WireError>,
        lookup: impl Fn(Digest32, Digest32) -> Result<FunctionEntry, WireError>,
        candidates: impl Iterator<Item = Result<FunctionEntry, WireError>>) -> Result<Self, WireError> {
        let mut incumbent = BTreeMap::new();
        let mut missing = Vec::new();
        // Just the post-commit coverage check. No new burst is being planned.
        if limit == 0 { return Ok(Self { coverage, missing, reuse: BTreeSet::new(), incumbent }); }
        let mut wanted = BTreeMap::new();
        for (slot, root) in required.map(|s| (s, true)).chain((0..coverage.slots).map(|s| (s, false))) {
            if cancel.cancelled() { return Err(WireError::Invalid { field: "cancelled" }); }
            let b = binding(slot)?;
            if let Some(selected) = b.selected {
                let f = lookup(b.fn_code_key, selected.cert_digest)?;
                if f.selection() != selected { return Err(WireError::Invalid { field: "prewarm selection" }); }
                if incumbent.insert(b.fn_code_key, (f.object_id, f.verdict))
                    .is_some_and(|(object, _)| object != f.object_id) {
                    return Err(WireError::Invalid { field: "ambiguous prewarm family" });
                }
                if f.verdict.capped || f.verdict.rank >= TierRank::O3Baseline { continue; }
            } else if !root {
                continue;
            }
            if missing.len() < limit {
                if let std::collections::btree_map::Entry::Vacant(family) = wanted.entry(b.fn_code_key) {
                    family.insert(b.mode);
                    missing.push(b);
                }
            }
        }
        let mut plan = Self { coverage, missing, reuse: BTreeSet::new(), incumbent };
        if !wanted.is_empty() {
            for f in candidates {
                if cancel.cancelled() { return Err(WireError::Invalid { field: "cancelled" }); }
                let f = f?;
                if f.verdict.rank >= TierRank::O3Baseline && wanted.get(&f.fn_code_key) == Some(&f.verdict.mode)
                    && plan.accepts(seal, seal, &f, || prove(&f))? {
                    plan.reuse.insert(f.fn_code_key);
                }
            }
            plan.missing.retain(|b| !plan.reuse.contains(&b.fn_code_key));
        }
        Ok(plan)
    }

    fn accepts(&self, seal: &AppSeal, env: &AppSeal, f: &FunctionEntry,
        prove: impl FnOnce() -> Result<bool, WireError>) -> Result<bool, WireError> {
        if env.key == seal.key {
            if env != seal { return Err(WireError::Invalid { field: "prewarm seal changed" }); }
            if let Some(&(object, verdict)) = self.incumbent.get(&f.fn_code_key) {
                if object == f.object_id { return Ok(true); }
                if !promotes(f.verdict, Some(verdict)) { return Ok(false); }
            }
        }
        prove()
    }
}

/// Keep the compile-time clocks through staging and CAS, including retries.
fn publish_checked<T>(versions: SourceVersions, seal: &AppSeal, current: Option<SourceVersions>,
    publish: impl FnOnce(SourceFence, u64) -> Result<T, PoolStop>) -> Result<T, PoolStop> {
    if current != Some(versions) { return Err(PoolStop::Edited); }
    publish(SourceFence { sequence: versions.0, seal: seal.source_seal }, versions.1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AppState {
    #[default]
    Pending,
    InProgress,
    Prelinked,
    ReadyBaselineO3,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Progress {
    state: AppState,
    last_used_ms: u64,
}

type History = BTreeMap<&'static str, Progress>;

fn boot_plan(raw: Option<&str>) -> Result<PrewarmTargetPlan, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(PrewarmTargetPlan::All),
        Some(raw) => parse_prewarm_target_spec(raw),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrewarmPauseReason {
    ForegroundStartup,
    UserPaused,
    UiBusy,
    MemoryPressure,
    StorageHeadroom,
    DevhubLease,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrewarmStatusSnapshot {
    pub progress: AppStatus,
    pub pause_reason: Option<PrewarmPauseReason>,
    pub apps_ready: usize,
    pub apps_total: usize,
}

impl std::ops::Deref for PrewarmStatusSnapshot {
    type Target = AppStatus;
    fn deref(&self) -> &AppStatus { &self.progress }
}

impl PrewarmStatusSnapshot {
    pub fn to_json(&self) -> String {
        let mut json = self.progress.to_json();
        json.pop();
        let reason = match self.pause_reason {
            Some(PrewarmPauseReason::ForegroundStartup) => "\"foreground_startup\"",
            Some(PrewarmPauseReason::UserPaused) => "\"user_paused\"",
            Some(PrewarmPauseReason::UiBusy) => "\"ui_busy\"",
            Some(PrewarmPauseReason::MemoryPressure) => "\"memory_pressure\"",
            Some(PrewarmPauseReason::StorageHeadroom) => "\"storage_headroom\"",
            Some(PrewarmPauseReason::DevhubLease) => "\"devhub_lease\"",
            None => "null",
        };
        json.push_str(&format!(",\"pause_reason\":{reason},\"apps_ready\":{},\"apps_total\":{}}}",
            self.apps_ready, self.apps_total));
        json
    }
}

#[derive(Default)]
struct CoordinatorState {
    history: History,
    selected: Vec<App>,
    queue: VecDeque<App>,
    active_app: Option<&'static str>,
    pause_reason: Option<PrewarmPauseReason>,
    status: AppStatus,
    pool_retry: BTreeMap<&'static str, Retry>,
    pool_frozen: bool,
    pool_versions: Option<SourceVersions>,
    promoted_during_batch: bool,
}

impl CoordinatorState {
    fn available(primary: &str, target: PoolTarget, plan: &PrewarmTargetPlan, manifest_exists: impl Fn(&str) -> bool) -> Vec<App> {
        let mut apps = resolve_prewarm_apps(plan, |_| true);
        if primary == "makepad-wm" && *plan == PrewarmTargetPlan::All {
            // The pool also knows about optional domains outside the shipped catalog.
            for child in warm_apps(target).iter().filter_map(|a| a.child_spec()) {
                if !apps.contains(&child) { apps.push(child); }
            }
        }
        apps.retain(|a| (a.app_id == primary || primary == "makepad-wm" && PoolApp::child(a.app_id).is_some())
            && pool_app(target, a).is_some() && manifest_exists(a.manifest_path));
        apps
    }

    /// Start the WM before even an early child launch. A child-only request
    /// retains its list order among unused apps.
    fn restore(&mut self, apps: Vec<App>, primary: &str) {
        for app in apps {
            if !self.selected.contains(&app) { self.selected.push(app); }
        }
        self.queue.clear();
        for &app in &self.selected {
            if self.history.entry(app.app_id).or_default().state == AppState::Pending {
                self.queue.push_back(app);
            }
        }
        let history = &self.history;
        let wm_boot = primary == "makepad-wm" && self.queue.iter().any(|a| a.is_primary_wm);
        self.queue.make_contiguous().sort_by_key(|app| {
            let priority = if wm_boot {
                match app.app_id {
                    "browser" => 0, "terminal" => 1, "code" => 2,
                    "files" => 3, "settings" => 4, "mail" => 5, _ => 6,
                }
            } else {
                u8::from(app.app_id != primary)
            };
            (wm_boot && !app.is_primary_wm, std::cmp::Reverse(history[app.app_id].last_used_ms), priority)
        });
        if self.queue.is_empty() { self.set_pause(None); } else { self.refresh_state(); }
    }

    fn note_used(&mut self, id: &'static str, now_ms: u64) {
        // A board clock can restart at zero. Keep MRU order across same-ms clicks.
        let latest = self.history.values().map(|p| p.last_used_ms).max().unwrap_or(0);
        self.history.entry(id).or_default().last_used_ms = now_ms.max(latest.saturating_add(1));
    }

    fn move_to_front(&mut self, id: &str) {
        if let Some(i) = self.queue.iter().position(|a| a.app_id == id) {
            self.queue.make_contiguous()[..=i].rotate_right(1);
        }
    }

    fn promote(&mut self, app: App, now_ms: u64, request: bool) -> bool {
        self.note_used(app.app_id, now_ms);
        let added = request && self.history[app.app_id].state == AppState::Pending
            && !self.queue.iter().any(|a| a.app_id == app.app_id);
        if added { self.queue.push_front(app); } else { self.move_to_front(app.app_id); }
        if self.active_app.is_some() && self.queue.front() == Some(&app) { self.promoted_during_batch = true; }
        if request {
            if !self.selected.contains(&app) { self.selected.push(app); }
            self.refresh_state();
        }
        added
    }

    fn cancel(&mut self) {
        // The worker still owns the cancelled turn until finish_pool.
        // A new request for that app may queue its successor now.
        if let Some(active) = self.active_app {
            self.history.get_mut(active).unwrap().state = AppState::Pending;
        }
        self.queue.clear();
        self.pool_retry.clear();
        // Keep completed results in history, but cancel the selection.
        // An edit may invalidate a result without requesting another walk.
        self.selected.clear();
        self.set_pause(None);
    }

    fn set_pause(&mut self, reason: Option<PrewarmPauseReason>) {
        self.pause_reason = reason;
        self.status.paused = reason.is_some();
        self.refresh_state();
    }

    fn refresh_state(&mut self) {
        self.status.state = if self.pool_frozen {
            PrewarmState::Failed
        } else if self.status.paused {
            PrewarmState::Paused
        } else if self.active_app.is_some() || !self.queue.is_empty() {
            PrewarmState::Running
        } else if self.selected.is_empty() {
            PrewarmState::Idle
        } else if self.selected.iter().any(|a| self.history[a.app_id].state == AppState::Failed) {
            PrewarmState::Failed
        } else {
            PrewarmState::Done
        };
    }

    fn begin(&mut self) -> Option<App> {
        if self.pause_reason.is_some() || self.pool_frozen { return None; }
        let app = self.queue.pop_front()?;
        self.promoted_during_batch = false;
        self.active_app = Some(app.app_id);
        self.history.get_mut(app.app_id).unwrap().state = AppState::InProgress;
        self.status = AppStatus {
            app: app.app_id.to_string(),
            state: PrewarmState::Running,
            workers: self.status.workers,
            last_error: self.status.last_error.take(),
            ..AppStatus::default()
        };
        Some(app)
    }

    fn invalidate_pool(&mut self, versions: Option<SourceVersions>) {
        if self.pool_versions == versions { return; }
        self.pool_versions = versions;
        self.pool_retry.clear();
        for &app in &self.selected {
            if !matches!(self.history[app.app_id].state, AppState::Pending | AppState::InProgress) {
                self.queue.push_back(app);
            }
        }
        // Invalidate even deselected results and any coverage read racing
        // this edit. finish_pool requeues the active app after its turn.
        for p in self.history.values_mut() { p.state = AppState::Pending; }
        self.status.set_pool_coverage(0, 0, 0);
        self.refresh_state();
    }

    /// A miss can append a lower-tier winner without a source edit.
    /// Pending on an active app invalidates the in-flight coverage read.
    fn primary_changed(&mut self, primary: &str) {
        let Some(progress) = self.history.get_mut(primary) else { return };
        if !matches!(progress.state, AppState::ReadyBaselineO3 | AppState::InProgress) { return; }
        progress.state = AppState::Pending;
        self.pool_retry.remove(primary);
        if let Some(&app) = self.selected.iter().find(|a| a.app_id == primary) {
            if self.active_app != Some(app.app_id) { self.queue.push_front(app); }
        }
        if self.status.app == primary { self.status.set_pool_coverage(0, 0, 0); }
        self.refresh_state();
    }

    // A queued primary still owns its captures, including while backing
    // off. A first call can always ask for its own writer turn.
    fn owns_pending(&self, primary: &str) -> bool {
        self.active_app.is_some() || self.queue.iter().any(|a| a.app_id == primary)
    }

    /// Delay just the contended app. Earlier requests retain their relative order.
    fn pool_delay(&mut self, now: Instant) -> Option<Duration> {
        let mut earliest = None;
        for (i, app) in self.queue.iter().enumerate() {
            if let Some(&Retry { until, .. }) = self.pool_retry.get(app.app_id) {
                if until > now {
                    earliest = Some(until.min(earliest.unwrap_or(until)));
                    continue;
                }
            }
            self.queue.make_contiguous()[..=i].rotate_right(1);
            return None;
        }
        earliest.map(|t| t.duration_since(now))
    }

    fn freeze_pool(&mut self) {
        self.pool_frozen = true;
        self.status.last_error = Some("pool publication indeterminate, remount required".into());
        self.set_pause(None);
    }

    fn finish_pool(&mut self, app: App, now: Instant, result: Result<O3Coverage, PoolStop>, cancelled: bool) {
        self.active_app = None;
        let p = self.history.get_mut(app.app_id).unwrap();
        let stale = p.state == AppState::Pending;
        p.state = AppState::Pending;
        if self.pool_frozen || result == Err(PoolStop::Frozen) {
            self.freeze_pool();
            return;
        }
        if !cancelled {
            match result {
                _ if stale => {
                    // An explicit request may already have promoted the next turn.
                    if !self.queue.contains(&app) { self.queue.push_back(app); }
                }
                Ok(c) => {
                    self.pool_retry.remove(app.app_id);
                    self.status.set_pool_coverage(c.o3, c.selected, c.compile_only_required);
                    if c.complete() {
                        p.state = AppState::ReadyBaselineO3;
                    } else if child_prelinked(app, c) {
                        // The resident walk tiers these functions, but the private
                        // image can only certify the baseline it actually built.
                        p.state = AppState::Prelinked;
                    } else if self.promoted_during_batch {
                        self.queue.push_back(app);
                    } else {
                        self.queue.push_front(app);
                    }
                }
                Err(PoolStop::Failed(e)) => {
                    p.state = AppState::Failed;
                    self.status.last_error = Some(e);
                }
                Err(e) => {
                    self.status.last_error = Some(match e {
                        PoolStop::Retry(message) => message,
                        _ => "prewarm sources changed".into(),
                    });
                    let retry = Retry::after(now, self.pool_retry.get(app.app_id).copied(), Duration::from_secs(1));
                    self.pool_retry.insert(app.app_id, retry);
                    self.queue.push_back(app);
                }
            }
        }
        self.set_pause(None);
        if self.status.state == PrewarmState::Done { self.status.last_error = None; }
    }
}

#[derive(Clone, Copy)]
struct Retry {
    until: Instant,
    delay: Duration,
}

impl Retry {
    fn after(now: Instant, previous: Option<Self>, first: Duration) -> Self {
        let delay = previous.map_or(first, |last| (last.delay * 2).min(Duration::from_secs(300)));
        Self { until: now + delay, delay }
    }
}

/// A failed write is retried only for the same source and first-call count.
/// Collection uses a separate schedule, even when it succeeds between writes.
#[derive(Default)]
struct WriterRetry(Option<((SourceVersions, u64), Retry)>);

impl WriterRetry {
    fn waiting(&mut self, now: Instant, key: (SourceVersions, u64)) -> bool {
        self.0 = self.0.filter(|(failed, _)| *failed == key);
        self.0.is_some_and(|(_, retry)| retry.until > now)
    }

    fn failed(&mut self, now: Instant, key: (SourceVersions, u64), first: Duration) -> Duration {
        let after = Retry::after(now, self.0.map(|(_, r)| r), first);
        self.0 = Some((key, after));
        after.delay
    }
}

#[derive(Clone, Copy)]
pub enum PoolTask {
    #[cfg(feature = "relax")]
    Prewarm(App),
    #[cfg(feature = "relax")]
    LeaseStore(App, LeaseProfile),
    PostMiss,
    Pending,
}

#[cfg(feature = "relax")]
impl PoolTask {
    pub fn app(self) -> Option<App> {
        match self {
            Self::Prewarm(spec) | Self::LeaseStore(spec, _) => Some(spec),
            Self::PostMiss | Self::Pending => None,
        }
    }
}

enum WriterTurn { Sweep, Write(PoolTask) }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Collection { Idle, Requested, Due }

impl Collection {
    fn next(&mut self, pause: Option<PrewarmPauseReason>, demand: bool, requested: bool, active: bool) -> Option<WriterTurn> {
        if requested && *self == Self::Idle { *self = Self::Requested; }
        // Every promotion requests collection. Let a new first call go
        // first, but still reclaim space between partial or refused writes.
        match pause {
            Some(PrewarmPauseReason::StorageHeadroom) => *self = Self::Due,
            Some(_) => return None,
            None => {}
        }
        if demand && *self != Self::Due {
            if *self == Self::Requested { *self = Self::Due; }
            return Some(WriterTurn::Write(PoolTask::PostMiss));
        }
        if *self != Self::Idle { return Some(WriterTurn::Sweep); }
        (!active).then_some(WriterTurn::Write(PoolTask::Pending))
    }

    fn finish_sweep(&mut self, succeeded: bool) {
        // A failed collection stays queued, but must let a pending miss
        // through on its next turn if storage has headroom.
        *self = if succeeded { Self::Idle } else { Self::Requested };
    }
}

/// How often the slot yield points read free RAM. The kernel's query also gives its heap's warm
/// blocks back, so a parked walk with every worker polling must not ask at its poll rate.
const RAM_SAMPLE_NS: u64 = 50_000_000;

/// Whether speculative background JIT work (O3 prewarm, the baseline sweep, pool staging) may
/// use free RAM. It closes below the reserve and opens again only with twice the reserve free,
/// so work does not restart at the edge it just left. Every reader shares it without a lock.
pub struct RamGate {
    reserve: AtomicU64,
    low: AtomicBool,
    next_sample_ns: AtomicU64,
}

impl Default for RamGate {
    fn default() -> Self { Self::new() }
}

impl RamGate {
    pub const fn new() -> Self {
        RamGate { reserve: AtomicU64::new(0), low: AtomicBool::new(false), next_sample_ns: AtomicU64::new(0) }
    }

    pub fn set_reserve(&self, bytes: u64) { self.reserve.store(bytes, Ordering::Relaxed); }

    pub fn reserve(&self) -> u64 { self.reserve.load(Ordering::Relaxed) }

    pub fn is_low(&self) -> bool { self.low.load(Ordering::Acquire) }

    /// Folds one reading into the gate and returns whether it is closed. Only the reader that
    /// flips it hears `changed`, so each transition is reported and acted on once.
    pub fn observe(&self, free: u64, changed: impl FnOnce(bool, u64)) -> bool {
        let reserve = self.reserve();
        let low = self.is_low();
        let now = free < if low { reserve.saturating_mul(2) } else { reserve };
        if now != low && self.low.compare_exchange(low, now, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            changed(now, free);
        }
        now
    }

    /// What of `free` the background compiles can count: all of it while the gate is open, all
    /// but the band above the reserve while it is closed, so a reserve check reopens at twice that.
    pub fn spare(&self, free: u64, changed: impl FnOnce(bool, u64)) -> u64 {
        if self.observe(free, changed) { free.saturating_sub(self.reserve()) } else { free }
    }

    /// Batch checks measure each time. The slot yield points share one reading per
    /// [`RAM_SAMPLE_NS`] and otherwise see the gate as it stands.
    pub fn pressed(&self, now_ns: u64, fresh: bool, free: impl FnOnce() -> u64, changed: impl FnOnce(bool, u64)) -> bool {
        let next = now_ns.saturating_add(RAM_SAMPLE_NS);
        if fresh {
            self.next_sample_ns.store(next, Ordering::Relaxed);
        } else {
            let due = self.next_sample_ns.load(Ordering::Relaxed);
            if now_ns < due || self.next_sample_ns.compare_exchange(due, next, Ordering::Relaxed, Ordering::Relaxed).is_err() {
                return self.is_low();
            }
        }
        self.observe(free(), changed)
    }
}

/// What holds speculative work back at one check. [`BudgetCheck::pause_reason`] ranks them.
#[derive(Clone, Copy, Debug, Default)]
struct Holds {
    /// The [`RamGate`] is closed.
    low_ram: bool,
    manual: bool,
    lease: bool,
    /// The foreground app is still starting, or a domain is loading.
    starting: bool,
    busy: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BudgetCheck { Walk, Batch }

impl BudgetCheck {
    /// Memory ranks first: every other reason parks a walk on what it already holds, and only
    /// memory pressure unwinds it, so its scratch goes back while the foreground keeps growing.
    fn pause_reason(self, holds: Holds, free_store: impl FnOnce() -> Option<u64>) -> Option<PrewarmPauseReason> {
        use PrewarmPauseReason::*;
        if holds.low_ram { Some(MemoryPressure) }
        else if holds.manual { Some(UserPaused) }
        else if holds.lease { Some(DevhubLease) }
        else if holds.starting { Some(ForegroundStartup) }
        else if holds.busy { Some(UiBusy) }
        // Measuring store space reads the volume bitmap. Do this at batch
        // admission and before publishing, never at the per-slot yield points.
        else if self == Self::Batch && free_store().is_some_and(|free| free < STORE_RESERVE) { Some(StorageHeadroom) }
        else { None }
    }
}

/// What a lease build does at one check.
#[cfg(any(feature = "relax", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseHold {
    Clear,
    /// The foreground is busy: keep everything built so far and go on when it is quiet.
    Wait(PrewarmPauseReason),
    /// The build has to give back what it holds.
    Unwind(&'static str),
}

#[cfg(any(feature = "relax", test))]
impl LeaseHold {
    /// `upkeep`: a launch or a front restore holds background work off.
    fn of(cancelled: bool, reason: Option<PrewarmPauseReason>, upkeep: bool) -> Self {
        use PrewarmPauseReason::*;
        if cancelled { return Self::Unwind("prewarm cancelled"); }
        match reason {
            Some(MemoryPressure) => Self::Unwind("prewarm memory pressure"),
            Some(StorageHeadroom) => Self::Unwind("lease prewarm needs store space"),
            Some(UserPaused | DevhubLease) => Self::Unwind("lease prewarm paused"),
            Some(why @ (ForegroundStartup | UiBusy)) => Self::Wait(why),
            None if upkeep => Self::Wait(ForegroundStartup),
            None => Self::Clear,
        }
    }

    /// The answer to the compiler's pause probe. Its walk workers park on `Ok(true)` and keep
    /// what they built. The coordinator's own checks give the build up on it instead, some of them
    /// with the compiler's locks held, where a foreground load would wait for a parked thread. So
    /// the coordinator rests for a moment and goes on.
    fn probe(self, coordinator: bool, rest: impl FnOnce()) -> Result<bool, &'static str> {
        match self {
            Self::Clear => Ok(false),
            Self::Wait(_) if coordinator => { rest(); Ok(false) }
            Self::Wait(_) => Ok(true),
            Self::Unwind(why) => Err(why),
        }
    }
}

/// Waits, with no lock held, until `hold` is clear and `turn` gives a publication turn that is
/// still clear, and returns it. What the caller built stays alive meanwhile, unless it has to be
/// given back or `current` says that its sources moved. `rest` hears why it waits.
#[cfg(any(feature = "relax", test))]
fn lease_turn<T>(mut hold: impl FnMut() -> LeaseHold, current: impl Fn() -> bool, mut turn: impl FnMut() -> Option<T>,
    mut rest: impl FnMut(Option<PrewarmPauseReason>)) -> Result<T, PoolStop> {
    loop {
        if !current() { return Err(PoolStop::Edited); }
        let why = match hold() {
            LeaseHold::Unwind(why) => return Err(PoolStop::Retry(why.into())),
            LeaseHold::Wait(why) => Some(why),
            LeaseHold::Clear => match turn() {
                None => None,
                // The UI can wake up while the turn is taken.
                Some(turn) => match hold() {
                    LeaseHold::Clear => return Ok(turn),
                    LeaseHold::Unwind(why) => return Err(PoolStop::Retry(why.into())),
                    LeaseHold::Wait(why) => Some(why),
                },
            },
        };
        rest(why);
    }
}

fn read_status(lock: &Mutex<CoordinatorState>) -> PrewarmStatusSnapshot {
    status_from_guard(lock.lock().unwrap_or_else(|e| e.into_inner()))
}

fn status_from_guard(st: std::sync::MutexGuard<'_, CoordinatorState>) -> PrewarmStatusSnapshot {
    let (progress, pause_reason, queue, completed, apps_total) = {
        let completed = st.selected.iter()
            .filter(|a| st.history[a.app_id].state == AppState::ReadyBaselineO3)
            .map(|a| a.app_id).collect::<Vec<_>>();
        (st.status.clone(), st.pause_reason, st.queue.clone(), completed, st.selected.len())
    };
    drop(st);
    let mut snap = PrewarmStatusSnapshot {
        progress, pause_reason, apps_ready: completed.len(), apps_total,
    };
    snap.progress.queued = queue.iter().map(|app| app.app_id.to_string()).collect();
    snap.progress.completed = completed.into_iter().map(str::to_string).collect();
    snap
}

// The host-side policy tests have no dependency on the resident allocator or thread runtime.
#[cfg(feature = "relax")]
pub use runtime::*;

#[cfg(feature = "relax")]
mod runtime {
    use super::*;
    use crate::jit_cache;
    use makepad_os_core::abi::KernelPalTable;
    use makepad_os_core::jit_prewarm::{
        O3RuntimeTuning, ENV_PREWARM_O3, PREWARM_OP_CANCEL, PREWARM_OP_PAUSE, PREWARM_OP_RESUME,
    };
    use makepad_os_std_shim as shim;
    use relax_compiler::{domain, jit, postframe, store};
    use relax_compiler::cache::{
        pool_gc::GcPolicy,
        pool_index::{Election, IndexBytes},
        pool_pack::PoolOpError,
        pool_runtime::{LiveWrite, PoolGenerationLease},
        pool_record::PoolRecorder,
        pool_publish::{PoolPublisher, PublishOutcome, PublishRequest},
    };
    use makepad_os_core::pool_wire::{NeverCancel, PoolError};
    use relax_compiler::jit::cache_target::TargetPool;
    use std::sync::{Condvar, Once, OnceLock};
    use std::time::SystemTime;

    const EPERM: i32 = 1;
    const EAGAIN: i32 = 11;
    const ENODEV: i32 = 19;
    const EINVAL: i32 = 22;
    const ENOSPC: i32 = 28;
    const QUIET_NS: u64 = 1_500_000_000;

    /// Live resident JIT unit registered after the primary app boots.
    pub struct PrewarmRuntimeContext {
        pub up: *mut jit::Unit,
        pub pal: &'static KernelPalTable,
        pub primary_app_id: &'static str,
        pub tuning: O3RuntimeTuning,
        pub ui_busy: fn() -> bool,
        pub foreground_ready: Option<fn() -> bool>,
        pub free_ram_bytes: Option<fn() -> u64>,
        pub free_store_bytes: Option<fn() -> Option<u64>>,
        /// The seal of the image the run linked from. A cold boot attaches
        /// its front before the coordinator starts and never reads it.
        pub boot_seal: Option<AppSeal>,
    }

    // SAFETY: `Unit` lives for the device's lifetime and all accesses go through Relax's thread-safe
    // owner/JIT APIs.
    unsafe impl Send for PrewarmRuntimeContext {}
    unsafe impl Sync for PrewarmRuntimeContext {}

    static RUNTIME_CTX: OnceLock<PrewarmRuntimeContext> = OnceLock::new();
    static MANUAL_PAUSED: AtomicBool = AtomicBool::new(false);
    static DEVHUB_LEASE: AtomicBool = AtomicBool::new(false);
    static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);
    static WORKER_STARTED: Once = Once::new();
    static BOOT_SELECTION: OnceLock<PrewarmTargetPlan> = OnceLock::new();
    static PUBLISHER_STARTED: Once = Once::new();
    static COORD: OnceLock<(Mutex<CoordinatorState>, Condvar)> = OnceLock::new();
    static RAM: RamGate = RamGate::new();

    /// The free RAM below which background compiles, prewarm and pool staging back off. Set
    /// before the first RAM probe runs.
    pub fn set_ram_reserve(bytes: u64) { RAM.set_reserve(bytes); }

    /// Each flip of the RAM gate is logged once. Closing it gives the allocators' idle pages back
    /// at once; a walk returns its scratch when it unwinds at its next yield point.
    fn ram_changed(low: bool, free: u64) {
        let reserve = RAM.reserve();
        if low {
            println!("[jit-prewarm] memory pressure: {} MiB free, under the {} MiB reserve; background O3 backs off",
                free >> 20, reserve >> 20);
            relax_compiler::memstat::release_unused_heap_pages();
        } else {
            println!("[jit-prewarm] memory headroom back: {} MiB free, at least {} MiB; background O3 may resume",
                free >> 20, reserve.saturating_mul(2) >> 20);
        }
    }

    /// What of the `free` bytes of RAM the background compiles can use ([`RamGate::spare`]).
    pub fn spare_ram(free: u64) -> u64 { RAM.spare(free, ram_changed) }

    /// One worker-owned view of captured, unlinked code. The producer retains
    /// pending upgrades until acknowledged and discards captures on an edit.
    /// Proofs must cover each app's actual reads, caps, profile lineage, imports
    /// and expanded closure. An unknown environment during rebase must abort.
    pub trait PoolPrewarmBatch {
        fn seal(&self) -> AppSeal;
        fn prepare(&self, missing: &[Binding], burst: &mut PoolBurst, promote: &dyn Fn(Digest32, TierVerdict) -> bool,
            pause: &(dyn Fn() -> Result<bool, &'static str> + Sync)) -> Result<Option<TargetPool>, PoolStop>;
        fn recorder(&self) -> &PoolRecorder;
    }

    pub type Pause<'a> = dyn Fn() -> Result<bool, &'static str> + Sync + 'a;

    pub enum PoolWork {
        Promote(Box<dyn PoolPrewarmBatch>),
        Child { seal: AppSeal, build: Box<dyn FnOnce(&Pause<'_>) -> Result<TargetPool, PoolStop>> },
        LeaseStore { seal: AppSeal, build: Box<dyn FnOnce(&Pause<'_>) -> Result<Option<LiveWrite<store::pool_pal::PoolStore>>, PoolStop>> },
    }

    /// Boot supplies the measured seal and capture source for this exact pair
    /// of clocks. The lease Store uses a separate, live auxiliary front.
    pub type OpenPoolBatch = fn(&'static PrewarmRuntimeContext, PoolTask, SourceVersions)
        -> Result<Option<PoolWork>, PoolStop>;
    static POOL_BATCH: OnceLock<OpenPoolBatch> = OnceLock::new();
    static POOL_SWEEP: AtomicBool = AtomicBool::new(false);

    pub fn install_pool_prewarm(open: OpenPoolBatch) -> Result<(), OpenPoolBatch> {
        POOL_BATCH.set(open)
    }

    fn pool_error(e: PoolOpError) -> PoolStop {
        match e {
            PoolOpError::Frozen => PoolStop::Frozen,
            PoolOpError::Wire(e) | PoolOpError::Pool(PoolError::Wire(e)) => e.into(),
            PoolOpError::SourceMoved => PoolStop::Edited,
            PoolOpError::Pool(PoolError::Io | PoolError::Exists | PoolError::NoSpace | PoolError::Cancelled)
            | PoolOpError::Contended { .. } => PoolStop::Retry(e.to_string()),
            _ => PoolStop::Failed(e.to_string()),
        }
    }

    fn publication<T>(outcome: PublishOutcome<T>) -> Result<T, PoolStop> {
        match outcome {
            PublishOutcome::Committed(value) => Ok(value),
            PublishOutcome::Contended { attempts } => Err(pool_error(PoolOpError::Contended { attempts })),
            PublishOutcome::Indeterminate { .. } => Err(PoolStop::Frozen),
            PublishOutcome::Failed { error, .. } => Err(pool_error(error)),
        }
    }

    fn selected_pool() -> Result<PoolGenerationLease<PoolPublisher<store::pool_pal::PoolStore>>, PoolStop> {
        PoolGenerationLease::pin(store::makepados_pool().clone()).map_err(|e| pool_error(e.into()))?
            .ok_or_else(|| PoolStop::Failed("no selected pool generation".into()))
    }

    fn selected_coverage(seal: &AppSeal, child: bool) -> Result<Option<O3Coverage>, PoolStop> {
        let pin = selected_pool()?;
        let mut bytes = IndexBytes::default();
        Ok(match bytes.open_selected(&pin, seal, &CANCEL_REQUESTED).map_err(pool_error)? {
            Some(Election::Image(image)) => image_coverage(&image.launch, image.slots, image.optional),
            Some(Election::Tables(index)) if child => child_coverage(&index, seal, &CANCEL_REQUESTED)?,
            Some(Election::Tables(index)) => Some(pool_o3_coverage(&index, seal, &CANCEL_REQUESTED)?),
            None => None,
        })
    }

    fn primary_plan(recorder: &PoolRecorder, seal: &AppSeal, limit: usize) -> Result<PoolPlan, PoolStop> {
        // A writer may have taken the retained model to merge a delta.
        // Defer this scan instead of inflating another copy on that path.
        let _turn = lifecycle().try_publish().ok_or_else(|| PoolStop::Retry("pool publication busy".into()))?;
        let pin = selected_pool()?;
        // A fresh lease proves the publisher's checked election still names
        // the selected image. A race or eviction falls back to the same pin.
        if let Some(plan) = recorder.with_selection(&pin, seal, |model, app| {
            // The plan reads only the family, mode and selection of a slot.
            let at = |slot: u64| usize::try_from(slot).ok().and_then(|i| app.bindings.get(i))
                .map(|b| Binding { symbol: b.symbol, identity_off: 0, identity_len: b.identity.len() as u64,
                    fn_code_key: b.fn_code_key, mode: b.mode, selected: b.selected })
                .ok_or(WireError::OutOfBounds { field: "slot ordinal" });
            let lookup = |family, cert| model.functions.get(&(family, cert)).copied()
                .ok_or(WireError::Invalid { field: "prewarm selection" });
            let coverage = O3Coverage::measure(app.bindings.len() as u64, app.recipe.startup_slots(), &CANCEL_REQUESTED, |slot| {
                let b = at(slot)?;
                b.selected.map(|s| lookup(b.fn_code_key, s.cert_digest).map(|f| f.verdict)).transpose()
            })?;
            PoolPlan::scan(coverage, seal, limit, &CANCEL_REQUESTED, |_| Ok(false), app.recipe.startup_slots(),
                at, lookup, model.functions.values().copied().map(Ok))
        }) { return Ok(plan?); }
        let mut bytes = IndexBytes::default();
        let selection = bytes.open_selected(&pin, seal, &CANCEL_REQUESTED).map_err(pool_error)?
            .ok_or_else(|| PoolStop::Failed("no matching pool image".into()))?;
        match selection {
            Election::Tables(index) => {
                // A different app's candidate has no proof in this resident.
                Ok(PoolPlan::read(&index, seal, limit, &CANCEL_REQUESTED, |_| Ok(false))?)
            }
            Election::Image(image) => {
                let coverage = image_coverage(&image.launch, image.slots, image.optional)
                    .ok_or_else(|| PoolStop::Failed("empty pool image".into()))?;
                let mut plan = PoolPlan { coverage, missing: Vec::new(), reuse: BTreeSet::new(), incumbent: BTreeMap::new() };
                if limit == 0 || coverage.complete() { return Ok(plan); }
                // The front is attached now. Resolve promotion candidates by
                // physical family, never by an ordinal from the launch image.
                image.visit_winners(&pin, &pin, &CANCEL_REQUESTED, |row| {
                    let verdict = row.verdict()?;
                    if plan.incumbent.insert(row.family, (row.object_id, verdict)).is_some() {
                        return Err(WireError::Invalid { field: "ambiguous prewarm family" });
                    }
                    if !verdict.capped && verdict.rank < TierRank::O3Baseline && plan.missing.len() < limit {
                        plan.missing.push(Binding { symbol: row.sym, identity_off: 0, identity_len: 0, fn_code_key: row.family,
                            mode: verdict.mode, selected: Some(makepad_os_core::pool_wire::index::Selection {
                                cert_digest: row.cert_digest, object_id: row.object_id }) });
                    }
                    Ok(())
                }).map_err(pool_error)?;
                Ok(plan)
            }
        }
    }

    enum Progress {
        Empty,
        StoreChecked,
        Coverage(O3Coverage),
        Burst { more: bool, below_o3: bool },
    }

    /// Also yield to a foreground lease arriving while the Store is staged.
    /// A publisher can hold its transaction gate here, so only read atomics.
    struct StoreCancel;

    impl Cancel for StoreCancel {
        fn cancelled(&self) -> bool {
            CANCEL_REQUESTED.load(Ordering::Acquire) || DEVHUB_LEASE.load(Ordering::Acquire)
                || MANUAL_PAUSED.load(Ordering::Acquire) || RAM.is_low()
        }
    }

    fn pool_turn(ctx: &'static PrewarmRuntimeContext, task: PoolTask, versions: SourceVersions)
        -> Result<Progress, PoolStop> {
        let app = task.app();
        // Nested codegen, hashing and install workers inherit the job.
        // Setting the coordinator's own thread class alone does not reach them.
        let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool prewarm");
        // A periodic check for pending captures must leave the idle sweep
        // alone. A first call or explicit batch owns the compiler first.
        let _idle = (!matches!(task, PoolTask::Pending)).then(jit::o3_baseline::pause_idle_sweep);
        let _kept = relax_compiler::zone_alloc::kept();
        let pool = store::makepados_pool();
        if pool.is_frozen() { return Err(PoolStop::Frozen); }
        let Some(open) = POOL_BATCH.get() else { return Ok(Progress::Empty) };
        let Some(work) = open(ctx, task, versions)? else { return Ok(Progress::Empty) };
        let seal = match &work {
            PoolWork::Promote(batch) => batch.seal(),
            PoolWork::Child { seal, .. } | PoolWork::LeaseStore { seal, .. } => *seal,
        };
        let target = PoolTarget::parse(&relax_compiler::codegen_id::target_tag())
            .ok_or_else(|| PoolStop::Failed("unknown prewarm target".into()))?;
        if !makepad_os_core::jit_manifest::warm_pairing_digest(target, &seal.key)
            || app.is_some_and(|a| pool_app(target, a) != Some(seal.key.app_id_digest)) {
            return Err(PoolStop::Failed("prewarm app or target mismatch".into()));
        }
        // Cancelling an explicit O3 request does not cancel the cache writer.
        let cancel: &(dyn Cancel + Sync) = match task {
            PoolTask::LeaseStore(..) => &StoreCancel,
            PoolTask::Prewarm(_) => &CANCEL_REQUESTED,
            PoolTask::PostMiss | PoolTask::Pending => &NeverCancel,
        };
        let paused = |check| {
            if cancel.cancelled() { return Err("prewarm cancelled"); }
            let reason = ctx.pause_reason(check, matches!(task, PoolTask::PostMiss));
            // A private front or the walk's scratch can be the missing
            // headroom. Unwind the burst so it can be reclaimed before retry.
            if reason == Some(PrewarmPauseReason::MemoryPressure) { return Err("prewarm memory pressure"); }
            Ok(reason.is_some() || UpkeepHold::is_held())
        };
        let pause = || paused(BudgetCheck::Walk);
        let work = match work {
            PoolWork::Promote(batch) => batch,
            PoolWork::LeaseStore { build, .. } => {
                let PoolTask::LeaseStore(app, profile) = task else { return Err(PoolStop::Failed("missing prewarm app".into())) };
                let hold = |check| LeaseHold::of(cancel.cancelled() || lifecycle().is_exiting(),
                    ctx.pause_reason(check, false), UpkeepHold::is_held());
                let ready = || hold(BudgetCheck::Batch);
                let current = || jit_cache::source_versions(ctx.pal) == Some(versions);
                let rest = |why| {
                    publish_pause(why);
                    std::thread::sleep(Duration::from_millis(100));
                };
                lease_turn(ready, current, || Some(()), rest)?;
                publish_pause(None);
                let coordinator = std::thread::current().id();
                let probe = || hold(BudgetCheck::Walk).probe(std::thread::current().id() == coordinator,
                    || std::thread::sleep(Duration::from_millis(10)));
                let Some(mut write) = build(&probe)? else { return Ok(Progress::StoreChecked) };
                // The private unit and its compile scratch have retired.
                // Only the unlinked, ledger-checked records survive this far.
                let o3 = write.o3_functions();
                let _turn = lease_turn(ready, current, || lifecycle().try_publish(), rest)?;
                publish_pause(None);
                let stored = publish_checked(versions, &seal, jit_cache::source_versions(ctx.pal), |_, _| {
                    write.store_until(cancel).map_err(|why| if pool.is_frozen() { PoolStop::Frozen } else { PoolStop::Retry(why) })
                });
                POOL_SWEEP.store(true, Ordering::Release);
                let stored = stored?;
                if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
                println!("[jit-prewarm] {}: submitted {stored} lease builds, {o3} at O3 ({})", app.app_id, profile.test_profile().unwrap_or("release"));
                return Ok(Progress::StoreChecked);
            }
            PoolWork::Child { build, .. } => {
                let app = app.ok_or_else(|| PoolStop::Failed("missing child app".into()))?;
                {
                    let _turn = lifecycle().try_publish().ok_or_else(|| PoolStop::Retry("child publication busy".into()))?;
                    if let Some(coverage) = selected_coverage(&seal, true)?.filter(|c| c.complete()) {
                        return Ok(Progress::Coverage(coverage));
                    }
                }
                let image = build(&pause)?;
                if paused(BudgetCheck::Batch).unwrap_or(true) { return Err(PoolStop::Retry("child publication paused".into())); }
                let turn = lifecycle().try_publish().ok_or_else(|| PoolStop::Retry("child publication busy".into()))?;
                let done = publish_checked(versions, &seal, jit_cache::source_versions(ctx.pal), |source, overlay_gen| {
                    image.publish(pool, PublishRequest { source, overlay_gen, attempts: 4, cancel: &CANCEL_REQUESTED })
                        .map_err(|why| if pool.is_frozen() { PoolStop::Frozen } else { PoolStop::Retry(why) })
                });
                POOL_SWEEP.store(true, Ordering::Release);
                let done = done?;
                let coverage = selected_coverage(&seal, true)?
                    .ok_or_else(|| PoolStop::Failed(format!("{}: incomplete child coverage", app.app_id)))?;
                drop(turn);
                if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
                println!("[jit-prewarm] {}: generation {}, {} prelinked, {} at O3", app.app_id,
                    done.selector.current.generation, coverage.selected, coverage.o3);
                return Ok(Progress::Coverage(coverage));
            }
        };
        let limit = ctx.tuning.pool_batch_entries.max(1);
        let skipped = if app.is_some() { jit::o3_baseline::prewarm_skipped_slots(ctx.up) } else { BTreeSet::new() };
        let mut burst = PoolBurst { limit, skipped, blocked: None };
        // A post-miss turn drains only the captured records. It needs no
        // coverage walk, and an empty turn opens no index at all.
        let plan = if let Some(app) = app {
            let plan = primary_plan(work.recorder(), &seal, burst.scan_limit())?;
            if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
            if let Ok(mut st) = coord().0.try_lock() {
                if st.active_app == Some(app.app_id) {
                    let c = plan.coverage;
                    st.status.set_pool_coverage(c.o3, c.selected, c.compile_only_required);
                    st.status.already_compiled = c.o3;
                }
            }
            if plan.coverage.complete() {
                work.recorder().release_publication();
                return Ok(Progress::Coverage(plan.coverage));
            }
            if plan.missing.is_empty() && plan.reuse.is_empty() {
                return Err(PoolStop::Failed("remaining pool slots capped below O3".into()));
            }
            Some(plan)
        } else { None };
        let promote = |family, verdict| promotes(verdict, plan.as_ref().and_then(|p| p.incumbent.get(&family).map(|c| c.1)));
        let missing = plan.as_ref().map_or(&[][..], |p| p.missing.as_slice());
        let proposal = if matches!(task, PoolTask::PostMiss) {
            // SAFETY: the publisher runs off-owner with the primary resident
            // pinned. The background coordinator owns any speculative work.
            unsafe { work.recorder().post_miss_snapshot(ctx.up, limit, &promote) }.map_err(PoolStop::Failed)?
        } else {
            work.prepare(missing, &mut burst, &promote, &pause)?
        };
        let Some(image) = proposal else {
            if matches!(task, PoolTask::Pending) { work.recorder().release_publication(); }
            let Some(plan) = plan else {
                // A first call can race an unfinished build. Keep its signal
                // until a later writer turn has actually drained the retry.
                return Ok(Progress::Burst { more: work.recorder().post_miss_pending(), below_o3: false });
            };
            if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
            if paused(BudgetCheck::Batch).map_err(|why| PoolStop::Retry(why.into()))? {
                return Err(PoolStop::Retry("pool prewarm paused".into()));
            }
            if !plan.reuse.is_empty() { return Err(PoolStop::Retry("waiting for pool reuse".into())); }
            return Err(burst.no_progress());
        };
        let reused = plan.map(|p| p.reuse.len() as u64);
        let verdicts = image.verdicts();
        if verdicts.len() > limit { return Err(PoolStop::Failed("pool producer exceeded requested burst".into())); }
        let count = verdicts.len();
        let mut built = 0u64;
        for v in verdicts { built += u64::from(v?.rank >= TierRank::O3Baseline); }
        // Keep the walk out of the publication turn. A demand burst can
        // advance the selector while the coordinator is compiling. The
        // writer repeats proof and election against the generation it pins.
        let turn = if matches!(task, PoolTask::PostMiss) {
            lifecycle().publish_after_current()
        } else { lifecycle().try_publish() }.ok_or_else(|| PoolStop::Retry("pool publication busy".into()))?;
        if paused(BudgetCheck::Batch).unwrap_or(true) { return Err(PoolStop::Retry("pool publication paused".into())); }
        let start = Instant::now();
        let published = publish_checked(versions, &seal, jit_cache::source_versions(ctx.pal), |source, overlay_gen| {
            let request = PublishRequest { source, overlay_gen, attempts: 2, cancel };
            publication(work.recorder().publish_delta(&image, pool, request))
        });
        // Even a refused write can leave staged files behind. Mark and
        // collect between bursts, including while more work is queued.
        POOL_SWEEP.store(true, Ordering::Release);
        drop(turn);
        let published = published?;
        let elapsed = start.elapsed();
        drop(image);
        jit::jit_obs().record_timing_ms(jit::ObsTiming::Publish, elapsed.as_secs_f64() * 1e3);
        println!("[jit-pool-publish] generation {}, {} winners changed, {built} O3 submitted, {} pack bytes, {} staged bytes in {} ms ({})",
            published.selector.current.generation, published.report.winners_changed, published.report.bytes_written, published.temporary_cow_bytes, elapsed.as_millis(),
            match task { PoolTask::Prewarm(_) | PoolTask::LeaseStore(..) => "prewarm", PoolTask::PostMiss => "post-miss", PoolTask::Pending => "delta" });
        // Post-miss and pending turns do no coverage scan. The O3 worker
        // reads the latest generation after releasing the proposal.
        let Some(reused) = reused else {
            return Ok(Progress::Burst {
                more: count == limit || !published.report.refused.is_empty() || work.recorder().post_miss_pending(),
                below_o3: built < count as u64 && published.report.winners_changed != 0,
            });
        };
        let coverage = primary_plan(work.recorder(), &seal, 0)?.coverage;
        if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
        if let Some(app) = app {
            if let Ok(mut st) = coord().0.try_lock() {
                if st.active_app == Some(app.app_id) {
                    st.status.linked_from_cache = reused;
                    st.status.compiled_o3 = built;
                }
            }
        }
        if coverage.complete() {
            work.recorder().release_publication();
        } else if published.report.winners_changed == 0 {
            return Err(PoolStop::Retry("no pool winner advanced".into()));
        }
        Ok(Progress::Coverage(coverage))
    }

    fn coord() -> &'static (Mutex<CoordinatorState>, Condvar) {
        COORD.get_or_init(|| (Mutex::new(CoordinatorState::default()), Condvar::new()))
    }

    /// Permits the privileged resident WM (`relax_domain_base() == 0`) to trigger O3 pre-warming
    /// via the `mkp_jit_prewarm_*` host C-ABI symbols; a WM launched as a domain registers its
    /// own base with `wm_authority`.
    pub fn allow_privileged_root(allowed: bool) {
        if allowed {
            crate::wm_authority::register(crate::wm_authority::BOOT);
        } else {
            crate::wm_authority::retire(crate::wm_authority::BOOT);
        }
    }

    /// While a DevHub lease runs jobs on this device, the background walk
    /// waits at its next pause point. The user's own pause stays as it is.
    pub fn hold_for_lease(held: bool) {
        DEVHUB_LEASE.store(held, Ordering::Release);
    }

    /// Installs the live booted `Unit` context so `MAKEPAD_OS_PREWARM_O3`, WM IPC pre-warm
    /// requests and the background pool publisher operate on it.
    pub fn install_runtime_context(mut ctx: PrewarmRuntimeContext) {
        let cores = ctx.pal.cpu_count as usize;
        let cap = makepad_os_core::jit_prewarm::multicore_o3_workers(cores);
        ctx.tuning.prewarm_workers = ctx.tuning.prewarm_workers.clamp(1, cap);
        let workers = ctx.tuning.prewarm_workers;
        let _ = RUNTIME_CTX.set(ctx);
        let (lock, _) = coord();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.status.workers = workers;
    }

    /// Starts the pool publisher and the coordinator. The coordinator selects apps by the boot
    /// selection; IPC stays available when that is off.
    pub fn start_post_boot_services() {
        spawn_pool_publisher();
        ensure_coordinator_started(false);
    }

    impl PrewarmRuntimeContext {
        fn pause_reason(&self, check: BudgetCheck, post_miss: bool) -> Option<PrewarmPauseReason> {
            let fresh = check == BudgetCheck::Batch;
            let holds = Holds {
                low_ram: self.free_ram_bytes.is_some_and(|probe| RAM.pressed((self.pal.monotonic_ns)(), fresh, probe, ram_changed)),
                manual: !post_miss && MANUAL_PAUSED.load(Ordering::Acquire),
                lease: !post_miss && DEVHUB_LEASE.load(Ordering::Acquire),
                // (an app the user started is the foreground's startup until its main runs)
                starting: self.foreground_ready.is_some_and(|ready| !ready()) || domain::loading(),
                busy: (self.ui_busy)() || postframe::ui_in_episode() || postframe::ui_idle_ns() < QUIET_NS,
            };
            check.pause_reason(holds, || self.free_store_bytes.and_then(|probe| probe()))
        }
    }

    fn publish_pause(reason: Option<PrewarmPauseReason>) -> bool {
        if let Ok(mut st) = coord().0.try_lock() {
            if st.pause_reason != reason && (st.active_app.is_some() || !st.queue.is_empty()) {
                st.set_pause(reason);
            }
        }
        reason.is_some()
    }

    fn wait_for_budget(ctx: &PrewarmRuntimeContext) -> Result<(), String> {
        while !CANCEL_REQUESTED.load(Ordering::Acquire) {
            let reason = ctx.pause_reason(BudgetCheck::Batch, false)
                .or_else(|| UpkeepHold::is_held().then_some(PrewarmPauseReason::ForegroundStartup));
            if !publish_pause(reason) { return Ok(()); }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("cancelled".into())
    }

    fn set_background_sched(pal: &KernelPalTable) {
        use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND};
        let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        if pal.version >= 10 {
            (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
        }
    }

    /// Idle services never wake the front themselves. A fully O3 launch can
    /// stay here until a request or shutdown.
    fn wait_for_front(up: *mut jit::Unit) -> Result<(), String> {
        if up.is_null() {
            return Err("null Unit pointer".into());
        }
        lifecycle().wait_attached().map_err(|stop| stop.to_string())
    }

    fn ensure_coordinator_started(requested: bool) {
        if WORKER_STARTED.is_completed() { return; }
        // Even when IPC wins the startup race, keep the configured boot selection.
        let configured = std::env::var(ENV_PREWARM_O3).ok();
        let explicit = configured.as_ref().is_some_and(|s| !s.trim().is_empty());
        let plan = boot_plan(configured.as_deref()).unwrap_or_else(|e| {
            println!("[jit-prewarm] invalid {ENV_PREWARM_O3}: {e}");
            PrewarmTargetPlan::Disabled
        });
        if !requested && plan == PrewarmTargetPlan::Disabled { return; }
        WORKER_STARTED.call_once(|| {
            let plan = BOOT_SELECTION.get_or_init(|| plan);
            let mut st = coord().0.lock().unwrap_or_else(|e| e.into_inner());
            st.set_pause(Some(PrewarmPauseReason::ForegroundStartup));
            drop(st);
            if let Err(e) = std::thread::Builder::new()
                .name("jit-o3-prewarm".into())
                .stack_size(64 << 20)
                .spawn(move || {
                    if let Err(e) = coordinator_loop(plan, explicit) { startup_failed(e); }
                })
            {
                startup_failed(e.to_string());
            }
        });
    }

    fn startup_failed(e: String) {
        println!("[jit-prewarm] cannot start: {e}");
        let mut st = coord().0.lock().unwrap_or_else(|e| e.into_inner());
        st.set_pause(None);
        st.status.state = PrewarmState::Failed;
        st.status.last_error = Some(e);
    }

    fn available_apps(plan: &PrewarmTargetPlan) -> Result<(PoolTarget, Vec<App>), String> {
        let Some(ctx) = RUNTIME_CTX.get() else { return Err("prewarm runtime context is not initialized".into()) };
        let target = PoolTarget::parse(&relax_compiler::codegen_id::target_tag()).ok_or("unknown pool target")?;
        Ok((target, CoordinatorState::available(ctx.primary_app_id, target, plan, |path| std::path::Path::new(path).is_file())))
    }

    /// The launch image's coverage, read on this background thread while the
    /// front is still unloaded. The status reports a complete image as idle.
    fn boot_coverage(ctx: &PrewarmRuntimeContext) -> Option<O3Coverage> {
        let seal = ctx.boot_seal.filter(|_| !lifecycle().is_attached())?;
        let coverage = selected_coverage(&seal, false)
            .and_then(|c| c.ok_or_else(|| PoolStop::Failed("no matching pool image".into())));
        match coverage {
            Ok(c) => {
                println!("[jit-prewarm] {}: launch image {} of {} selected at O3, {} required roots compile-only",
                    ctx.primary_app_id, c.o3, c.selected, c.compile_only_required);
                if c.complete() {
                    let mut st = coord().0.lock().unwrap_or_else(|e| e.into_inner());
                    st.status.set_pool_coverage(c.o3, c.selected, c.compile_only_required);
                    st.set_pause(None);
                }
                Some(c)
            }
            Err(why) => {
                println!("[jit-prewarm] {}: launch coverage unknown ({why:?}); the front stays unloaded", ctx.primary_app_id);
                None
            }
        }
    }

    fn coordinator_loop(plan: &PrewarmTargetPlan, explicit: bool) -> Result<(), String> {
        let ctx = RUNTIME_CTX.get().ok_or("prewarm runtime context is not initialized")?;
        set_background_sched(ctx.pal);
        let (target, mut apps) = available_apps(plan)?;
        if !CANCEL_REQUESTED.load(Ordering::Acquire) {
            let _job = relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool coverage");
            let wanted = boot_wants_o3(explicit, boot_coverage(ctx), &apps, |child| {
                let Some(wm) = ctx.boot_seal else { return false };
                let Ok(seal) = child.child_seal(target, &wm) else { return false };
                matches!(selected_coverage(&seal, true), Ok(Some(c)) if c.complete())
            });
            if wanted && !CANCEL_REQUESTED.load(Ordering::Acquire) { lifecycle().request_prewarm(&apps); }
        }
        wait_for_front(ctx.up)?;
        let (lock, cv) = coord();
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if CANCEL_REQUESTED.load(Ordering::Acquire) { apps.clear(); }
            st.restore(apps, ctx.primary_app_id);
        }
        let mut seeded = [None; 2];
        loop {
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                while st.queue.is_empty() && !st.pool_frozen {
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.pool_frozen { return Ok(()); }
                CANCEL_REQUESTED.store(false, Ordering::Release);
            }
            // Keep the entire queue promotable while waiting for the foreground or for headroom.
            if wait_for_budget(ctx).is_err() { continue; }
            let versions = jit_cache::source_versions(ctx.pal);
            let next = {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if CANCEL_REQUESTED.load(Ordering::Acquire) { continue; }
                if st.pool_frozen { return Ok(()); }
                st.invalidate_pool(versions);
                if let Some(delay) = st.pool_delay(Instant::now()) {
                    drop(cv.wait_timeout(st, delay).unwrap_or_else(|e| e.into_inner()));
                    continue;
                }
                let Some(app) = st.begin() else { continue };
                app
            };

            let start = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let versions = versions.ok_or_else(|| PoolStop::Failed("no source fence".into()))?;
                let Progress::Coverage(c) = pool_turn(ctx, PoolTask::Prewarm(next), versions)? else {
                    return Err(PoolStop::Retry("waiting for pool capture".into()));
                };
                let store = seed_store(&mut seeded, versions, next, c, |profile| {
                    match pool_turn(ctx, PoolTask::LeaseStore(next, profile), versions)? {
                        Progress::StoreChecked => Ok(()),
                        _ => Err(PoolStop::Failed("missing installed lease source".into())),
                    }
                });
                match store {
                    Ok(()) => {}
                    // A package-specific refusal leaves its sealed image valid.
                    Err(PoolStop::Failed(why)) => println!("[jit-prewarm] {}: lease prewarm refused ({why})", next.app_id),
                    Err(why) => return Err(why),
                }
                Ok(c)
            })).unwrap_or_else(|_| Err(PoolStop::Failed(format!("prewarm of {} panicked", next.app_id))));
            let current = jit_cache::source_versions(ctx.pal);
            let elapsed = start.elapsed().as_millis() as u64;
            if let Err(why) = &result {
                println!("[jit-prewarm] {} after {elapsed} ms: {why:?}", next.app_id);
            }
            // The turn dropped its scratch and any private child front. Return their
            // pages before admitting another app or parking the coordinator.
            relax_compiler::memstat::release_unused_heap_pages();
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.status.elapsed_ms = elapsed;
            st.finish_pool(next, Instant::now(), result, CANCEL_REQUESTED.load(Ordering::Acquire));
            st.invalidate_pool(current);
            if st.pool_frozen { return Ok(()); }
        }
    }


    fn now_ms() -> u64 {
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis() as u64
    }

    /// Record use even for a completed app. A launch never expands an explicit boot selection.
    pub fn promote_app(app_id: &str) {
        let Some(app) = find_prewarm_app(app_id) else { return };
        let now = now_ms();
        let mut st = coord().0.lock().unwrap_or_else(|e| e.into_inner());
        st.promote(app, now, false);
    }

    pub use promote_app as note_app_launched;

    /// A legacy domain reached main. Keep the catalog entry even if the primary
    /// cold commit hasn't installed the coordinator yet. Resolve roots off the loader.
    pub fn note_child_loaded(app: App) {
        let Some(child) = PoolApp::child(app.app_id) else { return };
        if child.child_spec() != Some(app) { return; }
        let _kept = relax_compiler::zone_alloc::kept();
        let (lock, cv) = coord();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let requested = !CANCEL_REQUESTED.load(Ordering::Acquire)
            && RUNTIME_CTX.get().is_some_and(|ctx| ctx.primary_app_id == "makepad-wm")
            && BOOT_SELECTION.get().is_some_and(|plan| match plan {
                PrewarmTargetPlan::All => true,
                PrewarmTargetPlan::Apps(apps) => apps.contains(&app),
                PrewarmTargetPlan::Disabled => false,
            });
        if st.promote(app, now_ms(), requested) { cv.notify_one(); }
    }

    /// Explicit requests promote queued apps in list order and never restart a completed walk.
    pub fn enqueue_prewarm_spec(raw: &str) -> Result<usize, String> {
        let plan = parse_prewarm_target_spec(raw)?;
        let (_, apps) = available_apps(&plan)?;
        if apps.is_empty() { return Ok(0); }
        ensure_coordinator_started(true);
        let now = now_ms();
        let (lock, cv) = coord();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut added = 0;
        for &app in apps.iter().rev() {
            added += usize::from(st.promote(app, now, true));
        }
        drop(st);
        // IPC can arrive after the ordinary idle coordinator went to sleep.
        lifecycle().request_prewarm(&apps);
        cv.notify_one();
        Ok(added)
    }

    /// Only copy the fixed catalog references and live counters under COORD. Allocate the WM's
    /// string lists and format its JSON after releasing it.
    pub fn status_snapshot() -> PrewarmStatusSnapshot {
        read_status(&coord().0)
    }

    /// Controls the background O3 pre-warm coordinator (`PREWARM_OP_RESUME`, `PAUSE`, `CANCEL`).
    pub fn control(op: u32) -> Result<(), i32> {
        let (lock, cv) = coord();
        let mut st = lock.try_lock().map_err(|_| -EAGAIN)?;
        match op {
            PREWARM_OP_RESUME => {
                MANUAL_PAUSED.store(false, Ordering::Release);
                st.set_pause(None);
            }
            PREWARM_OP_PAUSE => {
                MANUAL_PAUSED.store(true, Ordering::Release);
                st.set_pause(Some(PrewarmPauseReason::UserPaused));
            }
            PREWARM_OP_CANCEL => {
                CANCEL_REQUESTED.store(true, Ordering::Release);
                MANUAL_PAUSED.store(false, Ordering::Release);
                st.cancel();
            }
            _ => return Err(-EINVAL),
        }
        cv.notify_one();
        Ok(())
    }

    /// Starts the one background thread that publishes pool upgrades and compacts the pool while
    /// the UI is idle.
    fn spawn_pool_publisher() {
        PUBLISHER_STARTED.call_once(|| {
            if let Err(e) = std::thread::Builder::new()
                .name("pool-publish".into())
                .stack_size(4 << 20)
                .spawn(pool_publisher_loop)
            {
                println!("[jit-pool-publish] worker unavailable: {e}");
            }
        });
    }

    fn pool_publisher_loop() {
        let Some(ctx) = RUNTIME_CTX.get() else { return };
        set_background_sched(ctx.pal);
        if wait_for_front(ctx.up).is_err() {
            return;
        }
        // SAFETY: the resident is pinned until power-off. This worker
        // starts after first present and never requests the front itself.
        unsafe { jit::Unit::arm_restored_pool_counters(ctx.up); }
        let interval = Duration::from_secs(4);
        let mut delay = interval;
        let mut collection = Collection::Idle;
        let mut retry = WriterRetry::default();
        let Some(open) = POOL_BATCH.get() else { return };
        let (mut demand, mut drained) = (0, 0);
        loop {
            if (demand == drained || retry.0.is_some()) && delay == interval {
                // SAFETY: this is the only publisher of the pinned resident.
                unsafe { jit::wait_for_pool_call(ctx.up, demand, interval); }
            } else {
                // A waiting receipt or a failed write already owns the
                // next turn. Coalesce later calls without defeating backoff.
                std::thread::sleep(delay);
            }
            let pool = store::makepados_pool();
            let versions = jit_cache::source_versions(ctx.pal);
            let (lock, cv) = coord();
            // SAFETY: the primary is pinned until shutdown. Count successful
            // lazy calls, including calls that install a speculative build.
            demand = unsafe { jit::pool_call_count(ctx.up) };
            let active = {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if pool.is_frozen() {
                    st.freeze_pool();
                    cv.notify_one();
                    return;
                }
                if st.pool_versions != versions {
                    st.invalidate_pool(versions);
                    cv.notify_one();
                }
                st.owns_pending(ctx.primary_app_id)
            };
            let Some(versions) = versions else { continue };
            let key = (versions, demand);
            let waiting = retry.waiting(Instant::now(), key);
            let first_call = demand != drained && !waiting;
            let pause = ctx.pause_reason(BudgetCheck::Batch, first_call);
            let pressed = pause == Some(PrewarmPauseReason::MemoryPressure);
            if pressed || !active && pause.is_some() {
                if let Ok(Some(PoolWork::Promote(batch))) = open(ctx, PoolTask::Pending, versions) {
                    batch.recorder().release_publication();
                }
                if pressed { relax_compiler::memstat::release_unused_heap_pages(); }
            }
            let requested = POOL_SWEEP.swap(false, Ordering::AcqRel);
            delay = interval;
            let Some(turn) = collection.next(pause, first_call, requested, active || waiting) else {
                if first_call && pause == Some(PrewarmPauseReason::UiBusy) { delay = Duration::from_nanos(QUIET_NS); }
                continue;
            };
            let writing = matches!(turn, WriterTurn::Write(_));
            let result = if let WriterTurn::Write(task) = turn {
                pool_turn(ctx, task, versions).map(|progress| {
                    retry = WriterRetry::default();
                    // A burst can fill up before it reaches a newly compiled
                    // slot. Retain the demand signal across partial receipts.
                    if !matches!(progress, Progress::Burst { more: true, .. }) { drained = demand; }
                    if matches!(progress, Progress::Burst { below_o3: true, .. }) {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        st.primary_changed(ctx.primary_app_id);
                        cv.notify_one();
                    }
                })
            } else {
                let Some(_turn) = lifecycle().try_publish() else { continue };
                let request = PublishRequest {
                    source: SourceFence { sequence: versions.0, ..SourceFence::default() },
                    overlay_gen: versions.1, attempts: 1, cancel: &NeverCancel,
                };
                let result = publication(pool.run_gc_and_compact(request, &GcPolicy { sweep: true, measure_dead: false }, None));
                collection.finish_sweep(result.is_ok());
                result.map(|_| ())
            };
            match result {
                Ok(()) => {}
                Err(PoolStop::Frozen) => {
                    lock.lock().unwrap_or_else(|e| e.into_inner()).freeze_pool();
                    cv.notify_one();
                    return;
                }
                Err(e) => {
                    // A sweep must neither replay a failed proposal nor
                    // clear its backoff. New calls and edits start fresh.
                    let wait = if writing { retry.failed(Instant::now(), key, interval) } else { interval };
                    println!("[jit-pool-publish] {e:?}, retry in {} s", wait.as_secs());
                }
            }
        }
    }

    mod abi {
        use super::*;

        fn caller_authorized() -> bool {
            // The boot WM's root threads report 0; a launched WM's threads its own block.
            crate::wm_authority::is_caller(domain::relax_domain_base(), 0)
        }

        /// Enqueues an asynchronous per-app O3 pre-warm request (`all`, `wm`, `browser`, etc.).
        /// Returns `>= 0` (number of newly queued apps), or a negative errno (`-EPERM`, `-EINVAL`, `-ENODEV`).
        #[cfg_attr(not(test), no_mangle)]
        pub(super) extern "C" fn mkp_jit_prewarm_request(app_ptr: *const u8, app_len: usize) -> i32 {
            let _kept = relax_compiler::zone_alloc::kept();
            if !caller_authorized() {
                return -EPERM;
            }
            if RUNTIME_CTX.get().is_none() {
                return -ENODEV;
            }
            if app_ptr.is_null() || app_len == 0 || app_len > 1024 {
                return -EINVAL;
            }
            // SAFETY: caller owns `app_ptr[..app_len]` for the duration of this C-ABI call.
            let slice = unsafe { std::slice::from_raw_parts(app_ptr, app_len) };
            let Ok(spec) = std::str::from_utf8(slice) else {
                return -EINVAL;
            };
            match enqueue_prewarm_spec(spec) {
                Ok(n) => n.min(i32::MAX as usize) as i32,
                Err(_) => -EINVAL,
            }
        }

        /// Writes the current live JSON status snapshot into `out_buf[..out_cap]`.
        /// Returns bytes written or a negative errno. A busy pool reports `-EAGAIN` to the WM.
        #[cfg_attr(not(test), no_mangle)]
        pub(super) extern "C" fn mkp_jit_prewarm_status(out_buf: *mut u8, out_cap: usize) -> i64 {
            if !caller_authorized() {
                return i64::from(-EPERM);
            }
            if out_buf.is_null() || out_cap == 0 {
                return i64::from(-EINVAL);
            }
            let Ok(st) = coord().0.try_lock() else { return i64::from(-EAGAIN) };
            let snap = status_from_guard(st);
            let json = snap.to_json();
            let bytes = json.as_bytes();
            if bytes.len() > out_cap {
                return i64::from(-ENOSPC);
            }
            // SAFETY: caller owns `out_buf[..out_cap]` and `bytes.len() <= out_cap`.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
            }
            bytes.len() as i64
        }

        /// Controls background O3 pre-warming (`0` = resume, `1` = pause, `2` = cancel).
        #[cfg_attr(not(test), no_mangle)]
        pub(super) extern "C" fn mkp_jit_prewarm_control(op: u32) -> i32 {
            if !caller_authorized() {
                return -EPERM;
            }
            match control(op) {
                Ok(()) => 0,
                Err(e) => e,
            }
        }
    }

    /// Registers the `mkp_jit_prewarm_*` host C-ABI symbols with `makepad-os-std-shim`.
    pub fn register_symbols() -> Result<(), String> {
        let symbols: [(&'static str, usize); 3] = [
            ("mkp_jit_prewarm_request", abi::mkp_jit_prewarm_request as *const () as usize),
            ("mkp_jit_prewarm_status", abi::mkp_jit_prewarm_status as *const () as usize),
            ("mkp_jit_prewarm_control", abi::mkp_jit_prewarm_control as *const () as usize),
        ];
        for (name, addr) in symbols {
            if !shim::register_host_symbol(name, addr) {
                return Err(format!("no place left to register host function {name}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lease_store_follows_the_first_ready_app_and_retries_both_clocks() {
        use LeaseProfile::{Run, Test};
        let primary = find_prewarm_app("wm").unwrap();
        let child = find_prewarm_app("browser").unwrap();
        let baseline = O3Coverage { slots: 2, selected: 2, o3: 1, ..Default::default() };
        let complete = O3Coverage { o3: 2, ..baseline };
        let mut seeded = [None; 2];
        seed_store(&mut seeded, (1, 3), primary, baseline, |_| panic!("unfinished primary")).unwrap();
        assert_eq!(seeded, [None; 2]);
        for refusal in [PoolStop::Retry("pressure".into()), PoolStop::Edited, PoolStop::Failed("package".into())] {
            let mut refusal = Some(refusal);
            assert!(seed_store(&mut seeded, (1, 3), child, baseline, |profile| {
                assert_eq!(profile, Run);
                Err(refusal.take().unwrap())
            }).is_err());
            assert_eq!(seeded, [None; 2]);
        }
        let mut turns = Vec::new();
        let interrupted = seed_store(&mut seeded, (1, 3), child, baseline, |profile| {
            turns.push(profile);
            if profile == Test { return Err(PoolStop::Retry("pressure".into())); }
            Ok(())
        });
        assert_eq!(interrupted, Err(PoolStop::Retry("pressure".into())));
        assert_eq!(seeded, [Some((1, 3)), None]);
        seed_store(&mut seeded, (1, 3), child, baseline, |p| { turns.push(p); Ok(()) }).unwrap();
        assert_eq!(turns, [Run, Test, Test]);
        seed_store(&mut seeded, (1, 3), primary, complete, |_| panic!("second app")).unwrap();
        assert_eq!(seeded, [Some((1, 3)); 2]);
        for clocks in [(1, 4), (2, 4)] {
            turns.clear();
            seed_store(&mut seeded, clocks, primary, complete, |p| { turns.push(p); Ok(()) }).unwrap();
            assert_eq!(turns, [Run, Test]);
            assert_eq!(seeded, [Some(clocks); 2]);
        }
    }

    #[test]
    fn schema3_only_requests_the_front_for_unfinished_baseline_work() {
        use makepad_os_core::pool_wire::image::{LaunchHead, OPT_BASELINE_O3_COMPLETE};
        let launch = LaunchHead { seal: crate::pool::seal("dso"), sealed_inputs: Digest32([1; 32]), root_crate: Digest32([2; 32]),
            ro_len: 0, rw_len: 0, exec_len: 0, mapped_o1: 3, mapped_o3_baseline: 5, mapped_o3_pgo: 2, startup_slot_count: 4 };
        let cold = image_coverage(&launch, 10, 0).unwrap();
        assert_eq!((cold.selected, cold.o3), (10, 7));
        assert!(boot_wants_o3(false, Some(cold), &[], |_| panic!()));
        let warm = image_coverage(&launch, 10, OPT_BASELINE_O3_COMPLETE).unwrap();
        assert_eq!((warm.selected, warm.o3), (7, 7));
        assert!(!boot_wants_o3(false, Some(warm), &[], |_| panic!()));
        assert!(boot_wants_o3(true, Some(warm), &[], |_| panic!()));
        // A child bigger than a sealed Pack 0 leaves the rest of its bodies in cold packs, which
        // it links from the pool on demand: a short startup prefix is no unfinished child.
        let capped = LaunchHead { startup_slot_count: 1, ..launch };
        let child = image_coverage(&capped, 10, OPT_BASELINE_O3_COMPLETE).unwrap();
        assert!(child.complete() && child == warm);
        let browser = find_prewarm_app("browser").unwrap();
        let mut asked = Vec::new();
        assert!(!boot_wants_o3(false, Some(warm), &[browser], |app| { asked.push(app); child.complete() }));
        assert_eq!(asked, [PoolApp::child(browser.app_id).unwrap()]);
        // ... while bodies a capped child's walk left at O1 still ask for the front
        let unfinished = image_coverage(&capped, 10, 0).unwrap();
        assert!(boot_wants_o3(false, Some(warm), &[browser], |_| unfinished.complete()));
    }

    #[test]
    fn only_compatible_installed_domains_of_the_wm_are_eligible() {
        let wm = find_prewarm_app("wm").unwrap();
        let dso = find_prewarm_app("dso").unwrap();
        let browser = find_prewarm_app("browser").unwrap();
        let mail = PoolApp::child("mail").unwrap().child_spec().unwrap();
        let target = PoolTarget::X86_64Linux;
        let installed = |path: &str| [wm, browser, mail, dso].iter().any(|a| a.manifest_path == path);
        let all = PrewarmTargetPlan::All;
        assert_eq!(CoordinatorState::available(wm.app_id, target, &all, installed), [wm, browser, mail]);
        let llsc = PoolTarget::Aarch64LinuxLlsc;
        assert_eq!(CoordinatorState::available(dso.app_id, llsc, &all, installed), [dso]);
        assert_eq!(CoordinatorState::available(wm.app_id, llsc, &all, installed), [wm, browser, mail]);
        assert!(CoordinatorState::available(wm.app_id, target, &PrewarmTargetPlan::Disabled, installed).is_empty());
        let plan = boot_plan(Some("browser,dso")).unwrap();
        assert_eq!(CoordinatorState::available(wm.app_id, target, &plan, installed), [browser]);
        assert_eq!(pool_app(target, mail), Some(pool_app_digest("mail")));
    }

    #[test]
    fn late_winner_invalidates_ready_and_inflight_coverage_without_reviving_cancelled_work() {
        let app = find_prewarm_app("wm").unwrap();
        let mut st = CoordinatorState::default();
        let complete = O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() };
        st.promote(app, 1, true);
        assert_eq!(st.begin(), Some(app));
        st.primary_changed(app.app_id);
        st.finish_pool(app, Instant::now(), Ok(complete), false);
        assert_eq!(st.begin(), Some(app));
        st.finish_pool(app, Instant::now(), Ok(complete), false);
        assert_eq!(st.begin(), None);
        st.primary_changed(app.app_id);
        st.primary_changed(app.app_id);
        assert_eq!(st.begin(), Some(app));
        st.finish_pool(app, Instant::now(), Ok(complete), false);
        assert_eq!(st.begin(), None);
        st.cancel();
        st.primary_changed(app.app_id);
        assert_eq!(st.begin(), None);
        assert!(st.promote(app, 2, true));
        assert_eq!(st.begin(), Some(app));
    }

    #[test]
    fn request_during_cancellation_or_coverage_change_runs_exactly_once() {
        let app = find_prewarm_app("wm").unwrap();
        let complete = O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() };
        for cancel in [true, false] {
            let mut st = CoordinatorState::default();
            st.restore(vec![app], app.app_id);
            assert_eq!(st.begin(), Some(app));
            if cancel { st.cancel(); } else { st.primary_changed(app.app_id); }
            assert!(st.promote(app, 1, true));
            assert!(!st.promote(app, 2, true));
            st.finish_pool(app, Instant::now(), Ok(complete), cancel);
            assert_eq!(st.status.state, PrewarmState::Running);
            assert_eq!(st.begin(), Some(app));
            st.finish_pool(app, Instant::now(), Ok(complete), false);
            assert_eq!(st.begin(), None);
            assert_eq!(st.status.state, PrewarmState::Done);
        }
    }

    #[test]
    fn child_baseline_does_not_count_as_o3_or_loop() {
        let browser = find_prewarm_app("browser").unwrap();
        let mut st = CoordinatorState::default();
        st.invalidate_pool(Some((17, 8)));
        st.promote(browser, 1, true);
        assert_eq!(st.begin(), Some(browser));
        let c = O3Coverage { slots: 5, selected: 2, o3: 1, compile_only_cold: 3, ..Default::default() };
        st.finish_pool(browser, Instant::now(), Ok(c), false);
        assert_eq!(st.history[browser.app_id].state, AppState::Prelinked);
        assert!(!st.promote(browser, 2, true));
        assert_eq!(st.begin(), None);
        st.invalidate_pool(Some((17, 9)));
        assert_eq!(st.begin(), Some(browser));
    }

    #[test]
    fn child_rejects_a_cold_callable_even_when_selections_are_o3() {
        use crate::pool::{generation, seal, verdict};
        use makepad_os_core::pool_wire::NeverCancel;
        let child = seal("browser");
        let (root, tuple) = generation(vec![(child, [verdict(TierRank::O3Baseline); 2])]);
        let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
        assert!(pool_o3_coverage(&index, &child, &NeverCancel).unwrap().complete());
        assert!(child_coverage(&index, &child, &NeverCancel).unwrap().is_none());
    }

    #[test]
    fn child_publication_keeps_both_clocks_and_the_measured_source() {
        let child = crate::pool::seal("browser");
        let versions = (17, 8);
        for current in [None, Some((17, 9)), Some((18, 8))] {
            assert_eq!(publish_checked(versions, &child, current, |_, _| panic!("stale child")), Err::<(), _>(PoolStop::Edited));
        }
        let (source, overlay) = publish_checked(versions, &child, Some(versions), |s, o| Ok((s, o))).unwrap();
        assert_eq!((source.sequence, overlay), versions);
        assert_eq!(source.seal, child.source_seal);
    }

    /// A lease build under a script of UI activity: `Some` is a pause reason, by check.
    fn parked_write(holds: &[Option<PrewarmPauseReason>], turns: &[bool], edit_after: usize) -> (Result<&'static str, PoolStop>, Vec<Option<PrewarmPauseReason>>) {
        use std::cell::{Cell, RefCell};
        let (checks, asked) = (Cell::new(0), Cell::new(0));
        let rests = RefCell::new(Vec::new());
        let next = |at: &Cell<usize>| at.replace(at.get() + 1);
        let write = "finished write";
        let turn = lease_turn(|| LeaseHold::of(false, holds.get(next(&checks)).copied().flatten(), false),
            || rests.borrow().len() < edit_after,
            || turns.get(next(&asked)).copied().unwrap_or(true).then_some(()),
            |why| rests.borrow_mut().push(why));
        (turn.map(|()| write), rests.into_inner())
    }

    #[test]
    fn a_finished_lease_write_waits_out_ui_activity() {
        use PrewarmPauseReason::*;
        let (busy, start) = (Some(UiBusy), Some(ForegroundStartup));
        assert_eq!(parked_write(&[], &[], 99), (Ok("finished write"), vec![]));
        // The UI wakes, sleeps, wakes again as the turn is taken; another publisher has the next one.
        let (stored, rests) = parked_write(&[busy, start, None, busy, None, None, None], &[true, false], 99);
        assert_eq!(stored, Ok("finished write"));
        assert_eq!(rests, [busy, start, busy, None]);
        // Minutes of scrolling neither fail nor retry.
        let (stored, rests) = parked_write(&vec![busy; 5000], &[], usize::MAX);
        assert_eq!((stored, rests.len()), (Ok("finished write"), 5000));
        // What the write was built from moved, or its memory is wanted.
        assert_eq!(parked_write(&[busy; 9], &[], 3).0, Err(PoolStop::Edited));
        for why in [MemoryPressure, StorageHeadroom, UserPaused, DevhubLease] {
            let (stored, rests) = parked_write(&[busy, Some(why)], &[], 99);
            assert!(matches!(stored, Err(PoolStop::Retry(_))), "{why:?}");
            assert_eq!(rests.len(), 1);
        }
    }

    #[test]
    fn ui_activity_parks_the_walk_and_never_ends_the_build() {
        use PrewarmPauseReason::*;
        let probe = |hold: LeaseHold, coordinator| {
            let mut rested = false;
            (hold.probe(coordinator, || rested = true), rested)
        };
        for hold in [LeaseHold::of(false, Some(UiBusy), false), LeaseHold::of(false, Some(ForegroundStartup), false), LeaseHold::of(false, None, true)] {
            assert!(matches!(hold, LeaseHold::Wait(_)));
            assert_eq!(probe(hold, false), (Ok(true), false), "a walk worker parks on what it built");
            assert_eq!(probe(hold, true), (Ok(false), true), "the coordinator slows down and goes on");
        }
        for coordinator in [false, true] {
            assert_eq!(probe(LeaseHold::of(false, None, false), coordinator), (Ok(false), false));
            assert_eq!(probe(LeaseHold::of(true, Some(UiBusy), false), coordinator), (Err("prewarm cancelled"), false));
            assert_eq!(probe(LeaseHold::of(false, Some(MemoryPressure), true), coordinator), (Err("prewarm memory pressure"), false));
        }
    }

    /// Runs `wait` on another thread, then `release` here, and returns what the wait returned.
    fn released_by<T: Send + 'static>(l: &Arc<JitLifecycle>, wait: fn(&JitLifecycle) -> T, release: impl FnOnce(&JitLifecycle)) -> T {
        let waiter = { let l = l.clone(); std::thread::spawn(move || wait(&l)) };
        release(l);
        waiter.join().unwrap()
    }

    #[test]
    fn a_clean_pool_boot_stays_deferred_and_exit_releases_waiters() {
        let l = Arc::new(JitLifecycle::new());
        assert_eq!(lifecycle().phase().name(), "cold");
        assert!(l.begin_pool_boot() && l.phase() == JitPhase::PoolV2Boot);
        let hold = l.hold();
        assert!(l.code_running() && l.phase() == JitPhase::Deferred);
        drop(hold);
        assert!(l.startup_settled() && l.phase() == JitPhase::Settled);
        // Nothing publishes or hydrates without the front, and no wait gives up on a clock.
        assert!(l.try_publish().is_none());
        assert!(!l.is_attached());
        assert_eq!(released_by(&l, JitLifecycle::wait_attached, JitLifecycle::exit), Err(LifecycleStop::Exiting));
        assert!(!released_by(&l, JitLifecycle::wait_front_request, |_| {}));
        assert!(!l.request_front() && !l.begin_hydration());
        assert_eq!(LifecycleStop::Exiting.to_string(), "the run exits");
    }

    #[test]
    fn pool_prewarm_wakes_the_front_once_and_advances_coverage() {
        use crate::pool::{generation, seal, verdict};
        use makepad_os_core::pool_wire::NeverCancel;
        let l = JitLifecycle::new();
        let wm = find_prewarm_app("wm").unwrap();
        let seal = seal("wm");
        let read = |rank| {
            let (root, tuple) = generation(vec![(seal, [verdict(rank), verdict(TierRank::O3Baseline)])]);
            let index = Index::decode(&root, tuple, &NeverCancel).unwrap();
            PoolPlan::read(&index, &seal, 1, &NeverCancel, |_| Ok(false)).unwrap()
        };
        assert!(l.begin_pool_boot() && l.code_running());
        assert!(!l.request_prewarm(&[]));
        assert_eq!(l.phase(), JitPhase::Deferred);
        assert!(!l.lock().front_requested);
        assert!(l.startup_settled() && !l.is_attached());
        let before = read(TierRank::O1);
        assert_eq!((before.coverage.o3, before.coverage.selected, before.missing.len()), (1, 2, 1));
        assert!(!before.coverage.complete());
        let after = read(TierRank::O3Baseline);
        assert_eq!((after.coverage.o3, after.coverage.compile_only_required), (2, 0));
        assert!(after.coverage.complete() && after.missing.is_empty());
        let wants = |explicit, coverage| boot_wants_o3(explicit, coverage, &[wm], |_| panic!());
        assert!(!wants(false, Some(after.coverage)) && !wants(false, None));
        assert!(wants(false, Some(before.coverage)) && wants(true, Some(after.coverage)));
        assert!(l.request_prewarm(&[wm]));
        assert!(!l.request_prewarm(&[wm]));
        assert!(l.wait_front_request() && l.begin_hydration() && l.front_attached());
        assert!(l.try_publish().is_some());
    }

    #[test]
    fn a_refused_pool_boot_falls_back_and_publishes_after_attach() {
        let l = JitLifecycle::default();
        assert!(l.begin_pool_boot() && l.pool_boot_refused() && l.phase() == JitPhase::Cold);
        assert!(!l.pool_boot_refused() && !l.front_attached());
        assert!(l.begin_hydration() && l.front_attached() && l.phase() == JitPhase::Attached);
        let turn = l.try_publish().expect("attached and unheld");
        assert_eq!(l.phase(), JitPhase::Publishing);
        assert!(l.try_publish().is_none());
        // Settling during a turn takes effect when the turn ends.
        assert!(l.startup_settled() && l.phase() == JitPhase::Publishing);
        drop(turn);
        assert_eq!(l.phase(), JitPhase::Settled);
        assert_eq!(l.wait_attached(), Ok(()));
        assert!(!l.begin_pool_boot() && !l.code_running() && !l.begin_hydration());
    }

    #[test]
    fn post_miss_waits_for_the_election_and_rechecks_holds_and_exit() {
        let l = Arc::new(JitLifecycle::new());
        assert!(l.begin_hydration() && l.front_attached());
        let next = |l: &JitLifecycle| l.publish_after_current().is_some();
        let turn = l.try_publish().unwrap();
        assert!(released_by(&l, next, |_| drop(turn)));
        let turn = l.try_publish().unwrap();
        let held = l.hold();
        assert!(!released_by(&l, next, |_| drop(turn)));
        drop(held);
        let turn = l.try_publish().unwrap();
        assert!(!released_by(&l, next, JitLifecycle::exit));
        drop(turn);
        assert!(l.try_publish().is_none());
    }

    #[test]
    fn holds_keep_publication_off_until_released() {
        let l = JitLifecycle::new();
        assert!(l.begin_hydration() && l.front_attached());
        let (a, b) = (l.hold(), l.hold());
        assert!(l.try_publish().is_none());
        drop(a);
        assert!(l.try_publish().is_none());
        drop(b);
        assert!(l.try_publish().is_some());
        assert_eq!(l.phase(), JitPhase::Attached);
    }

    #[test]
    fn a_demand_wakes_the_front_once_and_its_outcome_wakes_waiters() {
        let l = Arc::new(JitLifecycle::new());
        assert!(l.code_running());
        assert!(released_by(&l, JitLifecycle::wait_front_request, |l| assert!(l.request_front())));
        assert!(!l.request_front());
        assert!(l.begin_hydration() && l.phase() == JitPhase::Hydrating);
        assert!(l.startup_settled() && l.phase() == JitPhase::Hydrating);
        assert_eq!(released_by(&l, JitLifecycle::wait_attached, |l| assert!(l.front_attached())), Ok(()));
        assert_eq!(l.phase(), JitPhase::Settled);

        let l = Arc::new(JitLifecycle::new());
        assert!(l.code_running() && l.request_front() && l.begin_hydration());
        let failed = released_by(&l, JitLifecycle::wait_attached, |l| assert!(l.front_failed("no recipe")));
        assert_eq!(failed, Err(LifecycleStop::FrontFailed("no recipe".into())));
        assert_eq!(failed.unwrap_err().to_string(), "JIT front end failed: no recipe");
        assert_eq!(l.phase(), JitPhase::Deferred);
        assert!(!l.begin_hydration() && !l.front_failed("again"));
    }
}
