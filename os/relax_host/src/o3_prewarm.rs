//! Per-app full-O3 pre-warming of the desktop's children into the PoolV2 code pool and their
//! slabs, and WM host C-ABI control (`mkp_jit_prewarm_*`) for MakepadOS. The boot app is complete
//! before it runs: the image ships it, or the launch compiled it ahead.
//!
//! Scheduling state (MRU order, queue, status) lives in RAM only. Readiness comes from the
//! selected pool generation's O3 coverage. A child first loaded from source needs a full install.

use makepad_os_core::jit_manifest::{pool_app_digest, pool_o3_coverage, warm_apps, O3Coverage, PoolApp, PoolTarget};
#[cfg(any(feature = "relax", test))]
use makepad_os_core::jit_manifest::PoolBootRefusal;
use makepad_os_core::jit_prewarm::{
    find_prewarm_app, parse_prewarm_target_spec, resolve_prewarm_apps,
    PrewarmAppSpec, PrewarmState, PrewarmStatusSnapshot as AppStatus, PrewarmTargetPlan,
};
use makepad_os_core::pool_wire::{index::Index, recipe::AppSeal, Cancel, Digest32, SourceFence, WireError};
#[cfg(any(feature = "relax", test))]
use makepad_os_core::pool_wire::recipe::AppKey;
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

/// The seals of what opens beside a scope, as its launches derive them.
#[cfg(feature = "relax")]
#[path = "app_boot/desktop_beside.rs"]
pub mod desktop_beside;

const STORE_RESERVE: u64 = 32 << 20;
type App = &'static PrewarmAppSpec;

pub type SourceVersions = (u64, u64);

/// Where the resident's JIT stands. Background work (O3 pre-warming, pool publication)
/// follows these phases instead of polling the front end. A PoolV2 launch runs with a deferred
/// front until a domain load, genuine miss, edit or prewarm request.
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
            LifecycleStop::FrontFailed(why) => write!(f, "Relax front end failed: {why}"),
            LifecycleStop::Exiting => f.write_str("the run exits"),
        }
    }
}

/// What the last sweep of the code pool left to do.
#[cfg(any(feature = "relax", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unswept {
    Nothing,
    /// It did not finish: again as soon as it can.
    All,
    /// Files that leases still read: again once more leases ended than this many.
    Leased(u64),
}

struct Lifecycle {
    phase: JitPhase,
    attached: bool,
    settled: bool,
    front_requested: bool,
    failed: Option<String>,
    /// Starts the front's restore, once and only when something asks for the front.
    start_front: Option<Box<dyn FnOnce() + Send>>,
    exiting: bool,
    /// Launches and sweeps let in and not over (`CacheUse`).
    uses: u32,
    /// A DevHub lease runs jobs here.
    leased: bool,
    /// The compile cache is being cleared: no launch, hold, restore or publication begins.
    clearing: bool,
    #[cfg(any(feature = "relax", test))]
    unswept: Unswept,
    /// A publication left files that no generation names, or the store has little room left.
    sweep_asked: bool,
    #[cfg(not(feature = "relax"))]
    holds: u32,
}

impl Lifecycle {
    fn held(&self) -> bool {
        #[cfg(feature = "relax")]
        return UpkeepHold::is_held();
        #[cfg(not(feature = "relax"))]
        return self.holds != 0;
    }

    #[cfg(any(feature = "relax", test))]
    fn sweep_owed(&self, leases_ended: u64) -> bool {
        self.sweep_asked || match self.unswept {
            Unswept::Nothing => false,
            Unswept::All => true,
            Unswept::Leased(before) => before != leases_ended,
        }
    }
}

/// How often a launch waiting for a clear checks whether it was stopped.
const CLEAR_WAIT_TICK: Duration = Duration::from_millis(100);

/// The run's lifecycle: one state behind a short lock, and one condition every waiter sleeps on.
/// No wait gives up on a clock. The run's exit ends every one, except that what would use the
/// compile cache still waits for a clear under way, which always ends.
pub struct JitLifecycle {
    state: Mutex<Lifecycle>,
    cv: Condvar,
    /// Background work that waits out a pause sleeps here.
    #[cfg(any(feature = "relax", test))]
    pause: PauseWake,
}

impl Default for JitLifecycle {
    fn default() -> Self { Self::new() }
}

impl JitLifecycle {
    pub const fn new() -> Self {
        JitLifecycle {
            state: Mutex::new(Lifecycle { phase: JitPhase::Cold, attached: false, settled: false, front_requested: false, failed: None,
                start_front: None, exiting: false, uses: 0, leased: false, clearing: false,
                #[cfg(any(feature = "relax", test))]
                unswept: Unswept::Nothing,
                sweep_asked: false,
                #[cfg(not(feature = "relax"))]
                holds: 0 }),
            cv: Condvar::new(),
            #[cfg(any(feature = "relax", test))]
            pause: PauseWake::new(),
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

    /// The state once no clear runs. The exit of the run does not end this wait: its callers go on
    /// to use the cache.
    fn wait_clear(&self) -> MutexGuard<'_, Lifecycle> {
        self.cv.wait_while(self.lock(), |s| s.clearing).unwrap_or_else(|e| e.into_inner())
    }

    /// Builds the slabs that an interrupted build left out, of those `apps` whose slabs are `missing`,
    /// and keeps a clear out of each look and each build. Only when some are missing does it wait for
    /// `budget`, and then it looks again. A paused build is done again once the budget is back. One
    /// that did not fit in memory goes behind the others and rests, longer each time. The slabs come
    /// from the stored image alone: this neither waits for the front nor asks for it, but once it is
    /// asked for, the compile queue waits behind this, and what did not fit is left to the queue.
    /// False: that, `stopped`, no `budget`, or the run exits.
    #[cfg(any(feature = "relax", test))]
    fn repair_slabs<A>(&self, apps: impl IntoIterator<Item = A>, stopped: impl Fn() -> bool, missing: impl Fn(&A) -> bool,
        mut budget: impl FnMut() -> bool, mut build: impl FnMut(&A) -> Result<(), Cut>) -> bool {
        let look = |app: &A| self.begin_launch(&stopped).map(|turn| missing(app).then_some(turn));
        let mut pending = VecDeque::new();
        for app in apps {
            match look(&app) {
                None => return false,
                Some(None) => {}
                Some(Some(_)) => pending.push_back((app, None::<Retry>)),
            }
        }
        while !pending.is_empty() {
            let (now, asked) = (Instant::now(), self.is_front_requested());
            let Some(at) = pending.iter().position(|(_, retry)| retry.is_none_or(|r| !asked && r.until <= now)) else {
                if asked { return false; }
                let until = pending.iter().filter_map(|(_, retry)| retry.map(|r| r.until)).min();
                let rest = || until.filter(|_| !self.is_front_requested())
                    .map(|t| t.saturating_duration_since(Instant::now())).filter(|left| !left.is_zero()).map(Some);
                if self.wait_budget(&stopped, rest).is_err() { return false; }
                continue;
            };
            if !budget() { return false; }
            let (app, retry) = pending.remove(at).unwrap();
            let _turn = match look(&app) {
                None => return false,
                Some(None) => continue,
                Some(Some(turn)) => turn,
            };
            match build(&app) {
                Ok(()) => {}
                Err(Cut::Paused) => pending.push_front((app, retry)),
                Err(Cut::LowRam) => pending.push_back((app, Some(Retry::after(Instant::now(), retry, Duration::from_millis(100))))),
            }
        }
        true
    }

    /// Waits while `held` says that background work has to, and for how long at most before it is
    /// asked again. Err: `cancelled`, the run exits, or the front is lost, without which the
    /// foreground never counts as ready.
    #[cfg(any(feature = "relax", test))]
    fn wait_budget(&self, cancelled: impl Fn() -> bool, mut held: impl FnMut() -> Option<Option<Duration>>) -> Result<(), &'static str> {
        loop {
            let seen = self.pause.seen();
            if cancelled() { return Err("cancelled"); }
            if self.is_exiting() { return Err("the run exits"); }
            if self.front_lost() { return Err("no front"); }
            let Some(limit) = held() else { return Ok(()) };
            self.pause.wait(seen, limit);
        }
    }

    /// Lets a launch in, after the clear that runs. None: `stopped`, or the run exits.
    pub fn begin_launch(&self, stopped: impl Fn() -> bool) -> Option<CacheUse<'_>> {
        let mut s = self.lock();
        while s.clearing && !s.exiting && !stopped() {
            s = self.cv.wait_timeout(s, CLEAR_WAIT_TICK).unwrap_or_else(|e| e.into_inner()).0;
        }
        // (a stop can come as the clear ends)
        if s.exiting || stopped() { return None; }
        s.uses += 1;
        Some(CacheUse(self))
    }

    /// What no generation names can go at the next sweep: a publication replaced it, or the store
    /// needs the room.
    pub fn request_sweep(&self) { self.change(|s| !std::mem::replace(&mut s.sweep_asked, true)); }

    /// Notes what a sweep of the code pool left.
    #[cfg(any(feature = "relax", test))]
    fn swept(&self, left: Unswept) {
        self.change(|s| std::mem::replace(&mut s.unswept, left) != left);
    }

    /// Waits for the next look of the code pool's upkeep: `every` so often with the front attached or
    /// a sweep owed, else until that changes. It never asks for the front. False when the run exits.
    #[cfg(any(feature = "relax", test))]
    fn wait_upkeep(&self, every: Duration) -> bool {
        let rests = |s: &mut Lifecycle| !s.exiting && !s.attached && !s.sweep_asked && s.unswept == Unswept::Nothing;
        let s = self.cv.wait_while(self.lock(), rests).unwrap_or_else(|e| e.into_inner());
        let s = self.cv.wait_timeout_while(s, every, |s| !s.exiting).unwrap_or_else(|e| e.into_inner()).0;
        !s.exiting
    }

    /// Runs `sweep` if the code pool is owed one, `leases_ended` leases having ended, and neither a
    /// clear, a launch's hold nor a publication is at work. One that fails is owed again.
    #[cfg(any(feature = "relax", test))]
    fn sweep_if_owed<E>(&self, leases_ended: u64, sweep: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let _turn = {
            let mut s = self.lock();
            if s.exiting || s.clearing || s.held() || s.phase == JitPhase::Publishing || !s.sweep_owed(leases_ended) { return Ok(()); }
            s.sweep_asked = false;
            s.uses += 1;
            CacheUse(self)
        };
        sweep().inspect_err(|_| self.request_sweep())
    }

    /// Starts a clear of the compile cache. None while anything that reads or writes the cache is
    /// at work; until the turn is dropped nothing of that begins.
    fn begin_clear(&self) -> Option<ClearTurn<'_>> {
        let mut s = self.lock();
        if s.clearing || s.exiting || s.leased || s.uses != 0 || s.held()
            || matches!(s.phase, JitPhase::Hydrating | JitPhase::Publishing) { return None; }
        // (what apps compile and keep on their own threads takes no turn here)
        #[cfg(feature = "relax")]
        let cache = relax_compiler::cache::clear_gate().begin_clear()?;
        s.clearing = true;
        Some(ClearTurn { gate: self, #[cfg(feature = "relax")] _cache: cache })
    }

    /// Whether a DevHub lease runs jobs here. One that starts waits for the clear that runs.
    fn set_leased(&self, leased: bool) {
        let mut s = if leased { self.wait_clear() } else { self.lock() };
        s.leased = leased;
    }

    pub fn phase(&self) -> JitPhase { self.lock().phase }

    pub fn is_attached(&self) -> bool { self.lock().attached }

    /// Whether the front end is there or was asked for, so that the compile queue can be served.
    #[cfg(any(feature = "relax", test))]
    fn is_front_requested(&self) -> bool {
        let s = self.lock();
        s.front_requested || s.attached
    }

    /// Whether the front end was tried and will not attach in this run.
    #[cfg(any(feature = "relax", test))]
    fn front_lost(&self) -> bool {
        let s = self.lock();
        s.failed.is_some() && !s.attached
    }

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

    /// Asks for the front end, and starts what [`Self::on_front_request`] was given. True for the
    /// first request of a run that has none, wants one and is not exiting.
    pub fn request_front(&self) -> bool {
        let mut start = None;
        let first = self.change(|s| !s.front_requested && !s.attached && s.failed.is_none() && !s.exiting && {
            s.front_requested = true;
            start = s.start_front.take();
            true
        });
        if let Some(start) = start { start(); }
        // (also for a later request: a repair that rests makes way for the queue)
        #[cfg(any(feature = "relax", test))]
        self.pause.changed();
        first
    }

    /// `start` begins the front's restore at the first request for it, on the thread that asks: at
    /// once after an earlier request, and never in a run that asks for none.
    pub fn on_front_request(&self, start: impl FnOnce() + Send + 'static) {
        let mut s = self.lock();
        if !s.front_requested {
            s.start_front = Some(Box::new(start));
            return;
        }
        drop(s);
        start();
    }

    /// Loads the front for an explicit request or a child without an image.
    fn request_prewarm(&self, apps: &[App]) -> bool {
        !apps.is_empty() && self.request_front()
    }

    /// -> Hydrating: from Cold (a cold boot or full restore builds the front before the app runs),
    /// or from Deferred or Settled while the front is absent. Waits for a clear that runs.
    pub fn begin_hydration(&self) -> bool {
        let mut s = self.wait_clear();
        let from = matches!(s.phase, JitPhase::Cold) || (matches!(s.phase, JitPhase::Deferred | JitPhase::Settled) && !s.attached);
        if !from || s.exiting || s.failed.is_some() { return false; }
        s.phase = JitPhase::Hydrating;
        drop(s);
        self.cv.notify_all();
        true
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
        let failed = self.change(|s| !s.attached && s.failed.is_none() && matches!(s.phase, JitPhase::Hydrating | JitPhase::Deferred | JitPhase::Settled) && {
            s.failed = Some(why.into());
            s.phase = if s.settled { JitPhase::Settled } else { JitPhase::Deferred };
            true
        });
        #[cfg(any(feature = "relax", test))]
        if failed { self.pause.changed(); }
        failed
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

    /// A launch or front restore defers both Relax upkeep and new publication turns. It waits for
    /// a clear that runs.
    #[cfg(feature = "relax")]
    pub fn hold(&self) -> UpkeepHold {
        let _state = self.wait_clear();
        UpkeepHold::new()
    }

    // The standalone scheduler tests link without the resident compiler.
    #[cfg(not(feature = "relax"))]
    pub fn hold(&self) -> LifecycleHold<'_> {
        self.wait_clear().holds += 1;
        LifecycleHold(self)
    }

    /// One background publication turn: only with the front attached, no hold, clear or exit.
    /// Dropping the turn returns to Attached, or Settled.
    pub fn try_publish(&self) -> Option<PublishTurn<'_>> {
        let mut s = self.lock();
        if !s.attached || s.held() || s.clearing || s.exiting || !matches!(s.phase, JitPhase::Attached | JitPhase::Settled) { return None; }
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

    #[cfg(any(feature = "relax", test))]
    pub fn is_exiting(&self) -> bool { self.lock().exiting }

    /// The run exits: no turn starts, and every waiter returns once no clear runs.
    pub fn exit(&self) {
        self.change(|s| !s.exiting && { s.exiting = true; true });
        #[cfg(any(feature = "relax", test))]
        self.pause.changed();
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

/// A launch ([`JitLifecycle::begin_launch`]), a repair of slabs or a sweep of the code pool under
/// way: no clear starts while it lives.
pub struct CacheUse<'a>(&'a JitLifecycle);

impl Drop for CacheUse<'_> {
    fn drop(&mut self) { self.0.lock().uses -= 1; }
}

/// A clear of the compile cache under way ([`JitLifecycle::begin_clear`]).
struct ClearTurn<'a> {
    gate: &'a JitLifecycle,
    #[cfg(feature = "relax")]
    _cache: relax_compiler::cache::Clearing<'a>,
}

impl Drop for ClearTurn<'_> {
    fn drop(&mut self) {
        self.gate.change(|s| { s.clearing = false; true });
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

/// The WM's image is complete, and a child can still lack one. Stop at the first that does, and keep
/// the front unloaded when the entire selection is ready. No coverage: the launch keeps nothing.
fn boot_wants_o3(explicit: bool, coverage: Option<O3Coverage>, apps: &[App], mut ready: impl FnMut(PoolApp) -> bool) -> bool {
    explicit || coverage.is_some() && apps.iter().filter_map(|a| PoolApp::child(a.app_id)).any(|child| !ready(child))
}

/// Whether `why` says that the store has no image of this build of the app: none at all, or one
/// sealed for another build. A compile puts that right. Every other refusal is the receiver's own or
/// one of reading the store, and a new image would meet it too.
#[cfg(any(feature = "relax", test))]
pub fn lacks_image(why: &PoolBootRefusal) -> bool {
    matches!(why, PoolBootRefusal::NoGeneration | PoolBootRefusal::NoApp | PoolBootRefusal::SealMismatch(_))
}

/// What the boot app's turn finds: nothing is left to build for an image that runs.
fn primary_coverage(image: Option<O3Coverage>) -> Result<O3Coverage, PoolStop> {
    let coverage = image.ok_or_else(|| PoolStop::Failed("no matching pool image".into()))?;
    if coverage.complete() { return Ok(coverage); }
    Err(PoolStop::Failed(format!("the image has {} of {} functions at O3", coverage.o3, coverage.selected)))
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

/// What became of the last request to clear the compile cache.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CacheClear {
    #[default]
    Idle,
    Running,
    Done,
    /// As Done, but files of the dropped apps stay until the running apps that use them end, or
    /// until the next sweep.
    Reclaiming,
    Failed(String),
}

/// The derived caches beside the code pool. The desktop's front never reads the CodeDB, and a
/// missing startup order only costs a launch its prediction. `/cache/launch` is not a cache: it
/// counts the launches that crashed, and keeps a crashing generation from booting again.
#[cfg(any(feature = "relax", test))]
const DERIVED_CACHES: [&str; 2] = ["codedb", "startup"];

#[cfg(any(feature = "relax", test))]
const ENOMEM: i32 = 12;
#[cfg(any(feature = "relax", test))]
const EBUSY: i32 = 16;
#[cfg(any(feature = "relax", test))]
const ENODEV: i32 = 19;

/// The slabs of the apps this device compiled itself. Each app's launch record names its two. The
/// image's own slabs are not here (`jit_cache_pack::SLABS_DIR`): no clear touches those.
#[cfg(feature = "relax")]
pub const POOL_SLABS: &str = "/cache/pool/slabs";

#[cfg(any(feature = "relax", test))]
fn hex(id: &Digest32) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }

/// The name of the launch record of `app`.
#[cfg(any(feature = "relax", test))]
fn launch_record(app: &Digest32) -> String { format!("launch-{}", hex(app)) }

/// The name of the desktop's launch record.
#[cfg(any(feature = "relax", test))]
fn desktop_record() -> String { launch_record(&pool_app_digest(PoolApp::Wm.id())) }

/// Whether `dir` has the slabs by which `seal`'s app launches from the image `image`: its launch
/// record is of both, and the two slabs it names are there. The launch itself checks their bytes.
#[cfg(any(feature = "relax", test))]
fn pool_slabs_current(dir: &std::path::Path, seal: &AppSeal, image: &Digest32) -> bool {
    use makepad_os_core::{jit_cache_pack::wire_sha, pool_wire::{page::seal_digest, slab::SlabLaunchHead}};
    let Ok(record) = std::fs::read(dir.join(launch_record(&seal.key.app_id_digest))) else { return false };
    let Ok((launch, _)) = SlabLaunchHead::parse(&record, &wire_sha) else { return false };
    seal_digest(seal, &wire_sha) == Ok(launch.seal) && launch.image == *image
        && ["base", "app"].iter().zip(&launch.keys).all(|(kind, key)| dir.join(format!("{kind}-{}.slab", hex(key))).is_file())
}

/// The keys of the slabs that the desktop's launch record in `dir` names. None without a record.
#[cfg(any(feature = "relax", test))]
fn desktop_slab_keys(dir: &std::path::Path) -> std::io::Result<Option<[Digest32; 2]>> {
    use makepad_os_core::{jit_cache_pack::wire_sha, pool_wire::slab::SlabLaunchHead};
    match std::fs::read(dir.join(desktop_record())) {
        Ok(record) => SlabLaunchHead::parse(&record, &wire_sha).map(|(head, _)| Some(head.keys)).map_err(|e| std::io::Error::other(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The slabs of the pool that the running desktop launched by.
#[cfg(any(feature = "relax", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesktopSlabs {
    /// It runs from packs, or from the image's own slabs.
    None,
    Keys([Digest32; 2]),
    /// It has some, and its launch record did not say which.
    Unknown,
}

/// Removes the slabs in `dir` of every app but the desktop: those stay that it launched by
/// (`running`), and those its record names for the next launch. All stay while either is unknown.
#[cfg(any(feature = "relax", test))]
fn remove_pool_slabs(dir: &std::path::Path, running: DesktopSlabs) -> std::io::Result<()> {
    use std::io::ErrorKind::NotFound;
    let files = match std::fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let desktop = desktop_record();
    let running = match running {
        DesktopSlabs::None => Some(None),
        DesktopSlabs::Keys(keys) => Some(Some(keys)),
        DesktopSlabs::Unknown => None,
    };
    let kept: Option<Vec<String>> = running.zip(desktop_slab_keys(dir).ok())
        .map(|(running, next)| running.iter().chain(&next).flatten().map(hex).collect());
    for file in files {
        let file = file?;
        let name = file.file_name();
        let Some(name) = name.to_str() else { continue };
        let slab = name.strip_prefix("base-").or(name.strip_prefix("app-")).and_then(|n| n.strip_suffix(".slab").or(n.strip_suffix(".side")));
        let goes = match slab {
            Some(key) => kept.as_ref().is_some_and(|kept| !kept.iter().any(|k| k == key)),
            None => name.starts_with(".tmp-") || name.starts_with("launch-") && name != desktop,
        };
        if goes { std::fs::remove_file(file.path())?; }
    }
    Ok(())
}

/// Removes the [`DERIVED_CACHES`] below `cache`, and nothing beside them.
#[cfg(any(feature = "relax", test))]
fn remove_derived_caches(cache: &std::path::Path) -> std::io::Result<()> {
    for name in DERIVED_CACHES {
        match std::fs::remove_dir_all(cache.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// The stored apps a clear drops: all but the running desktop, which links its cold functions
/// from its own.
#[cfg(any(feature = "relax", test))]
fn cleared_apps(stored: impl IntoIterator<Item = AppKey>) -> BTreeSet<AppKey> {
    let desktop = pool_app_digest(PoolApp::Wm.id());
    stored.into_iter().filter(|key| key.app_id_digest != desktop).collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrewarmStatusSnapshot {
    pub progress: AppStatus,
    /// None where the cache cannot be cleared.
    pub cache_clear: Option<CacheClear>,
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
        if let Some(clear) = &self.cache_clear {
            json.pop();
            let (state, error) = match clear {
                CacheClear::Idle => ("idle", ""),
                CacheClear::Running => ("running", ""),
                CacheClear::Done => ("done", ""),
                CacheClear::Reclaiming => ("reclaiming", ""),
                CacheClear::Failed(why) => ("failed", why.as_str()),
            };
            let error: String = error.chars().map(|c| if c.is_control() || matches!(c, '"' | '\\') { ' ' } else { c }).collect();
            json.push_str(&format!(",\"cache_clear\":\"{state}\",\"cache_clear_error\":\"{error}\"}}"));
        }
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
    /// None where the cache cannot be cleared.
    clear: Option<CacheClear>,
    /// After a clear, the installed archive hides that the cache is empty: only the apps
    /// pre-warmed since launch from it. None: every app does.
    archive_only: Option<Vec<PoolApp>>,
    /// The sources whose DevHub lease stores were checked, per profile (`seed_store`).
    #[cfg(any(feature = "relax", test))]
    seeded: [Option<SourceVersions>; 2],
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

    /// The runtime of the boot app `primary` is in place. The desktop can clear the cache from
    /// here on, before anything asked for it.
    #[cfg(any(feature = "relax", test))]
    fn installed(&mut self, primary: &str, workers: usize) {
        self.status.workers = workers;
        if primary == "makepad-wm" { self.clear = Some(CacheClear::Idle); }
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

    fn clearing(&self) -> bool { self.clear == Some(CacheClear::Running) }

    /// Drops the waiting pre-warm and hands a clear to `spawn`. Refused with nothing changed:
    /// `-EBUSY` while an app compiles (`busy`: outside the pre-warm and what `gate` knows of) or
    /// the pool takes no writes, `-ENOMEM` when no thread starts.
    #[cfg(any(feature = "relax", test))]
    fn start_clear<'a>(&mut self, gate: &'a JitLifecycle, busy: bool, spawn: impl FnOnce(ClearTurn<'a>) -> std::io::Result<()>) -> Result<(), i32> {
        if self.clear.is_none() { return Err(-ENODEV); }
        if busy || self.active_app.is_some() || self.pool_frozen || self.clearing() { return Err(-EBUSY); }
        let turn = gate.begin_clear().ok_or(-EBUSY)?;
        // (its thread ends in `finish_clear`, which needs the lock this state is under)
        spawn(turn).map_err(|e| {
            println!("[jit-cache] not cleared: {e}");
            -ENOMEM
        })?;
        self.cancel();
        // (the stores go too, whatever becomes of this clear)
        self.seeded = [None; 2];
        for p in self.history.values_mut() { p.state = AppState::Pending; }
        self.status = AppStatus { workers: self.status.workers, ..AppStatus::default() };
        self.clear = Some(CacheClear::Running);
        Ok(())
    }

    /// The clear is over; the pre-warm may walk again. `Ok(true)`: every file it dropped is gone.
    /// Of a clear that worked, warm apps asked for meanwhile are the newer news.
    #[cfg(any(feature = "relax", test))]
    fn finish_clear(&mut self, result: Result<bool, String>) {
        if result.is_ok() { self.archive_only = Some(Vec::new()); }
        self.clear = Some(match result {
            Ok(_) if !self.selected.is_empty() => CacheClear::Idle,
            Ok(true) => CacheClear::Done,
            Ok(false) => CacheClear::Reclaiming,
            Err(why) => CacheClear::Failed(why),
        });
    }

    /// A sweep left no file that only a running app still uses.
    #[cfg(any(feature = "relax", test))]
    fn swept_clean(&mut self) {
        if self.clear == Some(CacheClear::Reclaiming) { self.clear = Some(CacheClear::Done); }
    }

    /// Someone asked for warm apps: what the last clear did is no longer the news.
    #[cfg(any(feature = "relax", test))]
    fn forget_clear(&mut self) {
        if self.clear.is_some() && !self.clearing() { self.clear = Some(CacheClear::Idle); }
    }

    #[cfg(any(feature = "relax", test))]
    fn archive_skipped(&self, app: PoolApp) -> bool {
        self.archive_only.as_ref().is_some_and(|warm| !warm.contains(&app))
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
        if self.pause_reason.is_some() || self.pool_frozen || self.clearing() { return None; }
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
                    if let (AppState::ReadyBaselineO3 | AppState::Prelinked, Some(warm)) = (p.state, &mut self.archive_only) {
                        warm.extend(PoolApp::parse(app.app_id.strip_prefix("makepad-").unwrap_or(app.app_id)));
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

#[cfg(feature = "relax")]
#[derive(Clone, Copy)]
pub enum PoolTask {
    Prewarm(App),
    LeaseStore(App, LeaseProfile),
}

#[cfg(feature = "relax")]
impl PoolTask {
    pub fn app(self) -> App {
        match self { Self::Prewarm(spec) | Self::LeaseStore(spec, _) => spec }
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

/// The looks of one admission at a store without room. Each is later than the last.
#[cfg(any(feature = "relax", test))]
#[derive(Default)]
struct StoreWait(Option<Duration>);

#[cfg(any(feature = "relax", test))]
impl StoreWait {
    /// How long to wait for the next look. The first asks for a sweep: after a reboot nothing else
    /// says that the pool has files to give back.
    fn next(&mut self, lifecycle: &JitLifecycle) -> Duration {
        let delay = match self.0 {
            Some(last) => (last * 2).min(Duration::from_secs(300)),
            None => {
                lifecycle.request_sweep();
                Duration::from_secs(10)
            }
        };
        self.0 = Some(delay);
        delay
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

/// Wakes background work that waits out a pause, when what paused it changes.
#[cfg(any(feature = "relax", test))]
struct PauseWake(Mutex<u64>, Condvar);

#[cfg(any(feature = "relax", test))]
impl PauseWake {
    const fn new() -> Self { Self(Mutex::new(0), Condvar::new()) }

    /// Read before the reasons are looked at: a change after that ends the wait at once.
    fn seen(&self) -> u64 { *self.0.lock().unwrap_or_else(|e| e.into_inner()) }

    fn changed(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.1.notify_all();
    }

    /// Until a change after `seen`, and no longer than `limit`.
    fn wait(&self, seen: u64, limit: Option<Duration>) {
        let count = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match limit {
            Some(limit) => drop(self.1.wait_timeout_while(count, limit, |count| *count == seen)),
            None => drop(self.1.wait_while(count, |count| *count == seen)),
        }
    }
}

/// How long `reason` can hold with nothing to say that it ended: a pause and a lease always say
/// so, and a UI last busy `ui_idle_ns` ago is not quiet before `quiet_ns` are over. The rest have
/// no event and are looked at again. No reason is another publisher's short turn.
#[cfg(any(feature = "relax", test))]
fn pause_limit(reason: Option<PrewarmPauseReason>, ui_idle_ns: u64, quiet_ns: u64) -> Option<Duration> {
    use PrewarmPauseReason::*;
    Some(match reason {
        Some(UserPaused | DevhubLease) => return None,
        Some(UiBusy) => match quiet_ns.saturating_sub(ui_idle_ns) {
            0 => Duration::from_millis(500),
            left => Duration::from_nanos(left),
        },
        Some(ForegroundStartup) => Duration::from_millis(500),
        Some(MemoryPressure) => Duration::from_secs(2),
        Some(StorageHeadroom) => Duration::from_secs(10),
        None => Duration::from_millis(100),
    })
}

#[cfg(test)]
mod pause_tests {
    use super::*;

    #[test]
    fn a_pause_is_waited_out_without_looking_again() {
        use PrewarmPauseReason::*;
        let ms = Duration::from_millis;
        assert_eq!(pause_limit(Some(UserPaused), 0, 1_500), None);
        assert_eq!(pause_limit(Some(DevhubLease), 0, 1_500), None);
        assert_eq!(pause_limit(Some(UiBusy), 400_000_000, 1_500_000_000), Some(ms(1_100)), "exactly until it is quiet");
        assert_eq!(pause_limit(Some(UiBusy), u64::MAX, 1_500_000_000), Some(ms(500)), "a long turn keeps it busy");

        // A change between the look at the reasons and the wait is not missed.
        let wake = PauseWake::new();
        let seen = wake.seen();
        wake.changed();
        wake.wait(seen, None);
        let seen = wake.seen();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| wake.wait(seen, None));
            wake.changed();
            waiter.join().unwrap();
        });
        wake.wait(wake.seen(), Some(ms(1)));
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

/// Why a repair of slabs had to make way.
#[cfg(any(feature = "relax", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// It was stopped, or what holds it holds all background work.
    Paused,
    /// This build took the memory that is missing. A smaller one may fit.
    LowRam,
}

#[cfg(any(feature = "relax", test))]
impl Cut {
    fn of(stop: bool, reason: Option<PrewarmPauseReason>) -> Option<Self> {
        let LeaseHold::Unwind(_) = LeaseHold::of(stop, reason, false) else { return None };
        Some(if !stop && reason == Some(PrewarmPauseReason::MemoryPressure) { Self::LowRam } else { Self::Paused })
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
    let (progress, cache_clear, pause_reason, queue, completed, apps_total) = {
        let completed = st.selected.iter()
            .filter(|a| st.history[a.app_id].state == AppState::ReadyBaselineO3)
            .map(|a| a.app_id).collect::<Vec<_>>();
        (st.status.clone(), st.clear.clone(), st.pause_reason, st.queue.clone(), completed, st.selected.len())
    };
    drop(st);
    let mut snap = PrewarmStatusSnapshot {
        progress, cache_clear, pause_reason, apps_ready: completed.len(), apps_total,
    };
    snap.progress.queued = queue.iter().map(|app| app.app_id.to_string()).collect();
    snap.progress.completed = completed.into_iter().map(str::to_string).collect();
    snap
}

/// Whether the calling thread is the desktop's: the only caller the `mkp_jit_prewarm_*` symbols
/// answer. The boot WM's threads run in the resident unit's block (0 when nothing assigned them
/// one), a launched WM's in its own.
#[cfg(any(feature = "relax", test))]
fn caller_authorized() -> bool {
    #[cfg(test)]
    use crate::domain;
    #[cfg(not(test))]
    use relax_compiler::domain;
    crate::wm_authority::is_caller(domain::relax_domain_base(), domain::default_base())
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
        O3RuntimeTuning, ENV_PREWARM_O3, PREWARM_OP_CANCEL, PREWARM_OP_CLEAR_CACHE, PREWARM_OP_PAUSE, PREWARM_OP_RESUME,
    };
    use makepad_os_std_shim as shim;
    use relax_compiler::{domain, jit, postframe, store};
    use relax_compiler::cache::{
        pool_gc::GcPolicy,
        pool_index::{is_paged, seal_id, Election, IndexBytes},
        pool_pack::{read_root, PoolOpError, WireSha},
        pool_runtime::{LiveWrite, PoolGenerationLease},
        pool_publish::{slab_build, PoolPublisher, PublishOutcome, PublishRequest},
    };
    use makepad_os_core::pool_wire::{page::{Catalog, PageKind}, NeverCancel, PoolError, PoolLease};
    use relax_compiler::codedb::DirectoryStore;
    use relax_compiler::fxhash::HashSet;
    use relax_compiler::jit::cache_target::{MakepadOsTarget, TargetPool};
    use relax_compiler::jit::pool_demand::cohort;
    use std::sync::{Condvar, Once, OnceLock};
    use std::time::SystemTime;

    const EPERM: i32 = 1;
    const EAGAIN: i32 = 11;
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
        /// Whether the archive the run linked from has the app this seal names, and then whether
        /// that is complete at O3.
        pub installed: Option<fn(&AppSeal) -> Option<bool>>,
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
    static UPKEEP_STARTED: Once = Once::new();
    static COORD: OnceLock<(Mutex<CoordinatorState>, Condvar)> = OnceLock::new();
    static RAM: RamGate = RamGate::new();
    static PAUSE: &PauseWake = &LIFECYCLE.pause;
    /// Unset: the desktop launched by none.
    static DESKTOP_SLABS: OnceLock<DesktopSlabs> = OnceLock::new();

    /// The desktop launched by its slabs in [`POOL_SLABS`]: no clear removes them, whatever becomes of
    /// its launch record. Call it before [`install_runtime_context`], which lets clears in.
    pub fn note_desktop_slabs() {
        let keys = desktop_slab_keys(std::path::Path::new(POOL_SLABS)).ok().flatten();
        let _ = DESKTOP_SLABS.set(keys.map_or(DesktopSlabs::Unknown, DesktopSlabs::Keys));
    }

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
        PAUSE.changed();
    }

    /// What of the `free` bytes of RAM the background compiles can use ([`RamGate::spare`]).
    pub fn spare_ram(free: u64) -> u64 { RAM.spare(free, ram_changed) }

    pub type Pause<'a> = dyn Fn() -> Result<bool, &'static str> + Sync + 'a;

    pub enum PoolWork {
        /// `slabs`: launches of this run can use them.
        Child { seal: AppSeal, slabs: bool, build: Box<dyn FnOnce(&Pause<'_>) -> Result<TargetPool, PoolStop>> },
        LeaseStore { seal: AppSeal, build: Box<dyn FnOnce(&Pause<'_>) -> Result<Option<LiveWrite<store::pool_pal::PoolStore>>, PoolStop>> },
    }

    /// Boot supplies the measured seal and the work for this exact pair
    /// of clocks. The lease Store uses a separate, live auxiliary front.
    pub type OpenPoolBatch = fn(&'static PrewarmRuntimeContext, PoolTask, SourceVersions)
        -> Result<PoolWork, PoolStop>;
    static POOL_BATCH: OnceLock<OpenPoolBatch> = OnceLock::new();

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
        if let Some(complete) = RUNTIME_CTX.get().and_then(|ctx| ctx.installed?(seal)) {
            return Ok(Some(O3Coverage { slots: 1, selected: 1, o3: complete.into(), ..Default::default() }));
        }
        let pin = selected_pool()?;
        let mut bytes = IndexBytes::default();
        Ok(match bytes.open_selected(&pin, seal, &CANCEL_REQUESTED).map_err(pool_error)? {
            Some(Election::Image(image)) => image_coverage(&image.launch, image.slots, image.optional),
            Some(Election::Tables(index)) if child => child_coverage(&index, seal, &CANCEL_REQUESTED)?,
            Some(Election::Tables(index)) => Some(pool_o3_coverage(&index, seal, &CANCEL_REQUESTED)?),
            None => None,
        })
    }

    /// Builds the slabs by which the next launches of `seal`'s app run the image just published
    /// ([`POOL_SLABS`]). A launch without them links from the pool, so a failure only tells. The
    /// caller keeps a clear of the cache out. `immutable`: the crates of the Base slab.
    pub fn build_slabs(app: &str, seal: &AppSeal, immutable: &HashSet<Digest32>, workers: usize, cancel: &(dyn Cancel + Sync)) {
        let start = Instant::now();
        let built = MakepadOsTarget::resident().ok_or_else(|| "unknown resident target".to_string()).and_then(|target| {
            let pin = selected_pool().map_err(|e| format!("{e:?}"))?;
            let (pool, lease) = pin.backend();
            slab_build::materialize_from_pool_image(&**pool, lease, pin.selector().current, seal, immutable, target,
                std::path::Path::new(POOL_SLABS), workers, cancel)
        });
        relax_compiler::memstat::release_unused_heap_pages();
        match built {
            Ok(Some(report)) => println!("[jit-boot] {app}: slabs of {} functions, {} bytes, in {} ms{}",
                report.slabs.iter().map(|s| s.functions).sum::<usize>(), report.slabs.iter().map(|s| s.bytes).sum::<usize>(),
                start.elapsed().as_millis(), if report.reused { " (kept)" } else { "" }),
            Ok(None) => println!("[jit-boot] {app}: no slabs, a newer image took its place"),
            Err(why) => println!("[jit-boot] {app}: no slabs ({why}); it links from the pool"),
        }
    }

    /// Ends a repair of slabs when it has to give its memory back or make way. A busy UI does not.
    struct RepairCancel {
        ctx: &'static PrewarmRuntimeContext,
        /// Why it ended the repair, which stays ended when the reason goes away meanwhile.
        cut: OnceLock<Cut>,
    }

    impl Cancel for RepairCancel {
        fn cancelled(&self) -> bool {
            if self.cut.get().is_some() { return true; }
            let stop = CANCEL_REQUESTED.load(Ordering::Acquire) || lifecycle().is_exiting();
            let Some(cut) = Cut::of(stop, self.ctx.pause_reason(BudgetCheck::Walk)) else { return false };
            let _ = self.cut.set(cut);
            true
        }
    }

    /// [`build_slabs`] for an image without them. Err: it had to make way, and is to be done again.
    /// A build that failed by itself would fail again.
    fn rebuild_slabs(ctx: &'static PrewarmRuntimeContext, app: &str, seal: &AppSeal) -> Result<(), Cut> {
        let immutable = if ctx.boot_seal == Some(*seal) { boot_immutable(ctx, seal) } else { HashSet::default() };
        let cancel = RepairCancel { ctx, cut: OnceLock::new() };
        build_slabs(app, seal, &immutable, ctx.tuning.prewarm_workers, &cancel);
        cancel.cut.into_inner().map_or(Ok(()), Err)
    }

    /// The repair in a publication turn, which the caller holds.
    fn repair_in_turn(ctx: &'static PrewarmRuntimeContext, app: &str, seal: &AppSeal) -> Result<(), PoolStop> {
        if !slabs_missing(app, seal) { return Ok(()); }
        rebuild_slabs(ctx, app, seal).map_err(|_| PoolStop::Retry("slab repair interrupted".into()))
    }

    /// Whether the run launched from the code pool: only then do launches take slabs from [`POOL_SLABS`].
    fn launched_from_pool(ctx: &PrewarmRuntimeContext, boot: &AppSeal) -> bool {
        ctx.installed.and_then(|installed| installed(boot)).is_none()
    }

    /// Whether the newest image of `seal`'s app is without its slabs: their build was cut short. False
    /// when that is not known, or there is no image to build them from.
    fn slabs_missing(app: &str, seal: &AppSeal) -> bool {
        let find = || -> Result<bool, PoolStop> {
            let pin = selected_pool()?;
            let tuple = pin.selector().current;
            let root = read_root(&pin, &pin, tuple, &CANCEL_REQUESTED).map_err(pool_error)?;
            if !is_paged(&root) { return Ok(false); }
            let newest = Catalog::decode(&root, tuple, &WireSha)?.pages_of(seal.key, PageKind::Image)?.next().transpose()?;
            let wanted = seal_id(seal)?;
            Ok(newest.filter(|page| page.seal == wanted)
                .is_some_and(|page| !pool_slabs_current(std::path::Path::new(POOL_SLABS), seal, &cohort::identity(&page))))
        };
        find().unwrap_or_else(|why| {
            println!("[jit-prewarm] {app}: slabs not checked ({why:?})");
            false
        })
    }

    /// The crates of the boot app's Base slab, as its CodeDB has them. None known: App holds everything.
    fn boot_immutable(ctx: &PrewarmRuntimeContext, seal: &AppSeal) -> HashSet<Digest32> {
        let recipe = DirectoryStore::partition(std::path::Path::new("/cache"), seal).ok().and_then(|dir| std::fs::read(dir.join("root")).ok());
        recipe.zip(jit_cache::source_versions(ctx.pal))
            .and_then(|(root, versions)| slab_build::immutable_crates(&root, versions.0, "/std")).unwrap_or_default()
    }

    /// Builds the slabs that an interrupted build left out, of the boot app and then of every app that
    /// this run can launch from its own stored image: the desktop's children, and beside a scope the
    /// desktop too, whatever is to be compiled. Nothing else comes back to them in a run whose images
    /// are complete: that one never loads the front.
    fn repair_pool_slabs(ctx: &'static PrewarmRuntimeContext, target: PoolTarget) {
        let Some(boot) = ctx.boot_seal.filter(|seal| launched_from_pool(ctx, seal)) else { return };
        let others = warm_apps(target).iter().filter_map(|&app| Some((app.id(), desktop_beside::launch_seal(target, app, &boot).ok()?)))
            .filter(|(_, seal)| *seal != boot);
        // (not held while it waits for the budget)
        let job = || (relax_compiler::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "pool slabs"), relax_compiler::zone_alloc::kept());
        // A repair that panics would panic again: it is not done again.
        fn guarded<T>(app: &str, panicked: T, step: impl FnOnce() -> T) -> T {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)).unwrap_or_else(|_| {
                println!("[jit-prewarm] {app}: the repair of its slabs panicked");
                panicked
            })
        }
        let missing = |(app, seal): &(&str, AppSeal)| guarded(app, false, || { let _job = job(); slabs_missing(app, seal) });
        let budget = || wait_for_budget(ctx).is_ok() && !store::makepados_pool().is_frozen();
        let build = |(app, seal): &(&str, AppSeal)| guarded(app, Ok(()), || { let _job = job(); rebuild_slabs(ctx, app, seal) });
        let apps = std::iter::once((ctx.primary_app_id, boot)).chain(others);
        lifecycle().repair_slabs(apps, || CANCEL_REQUESTED.load(Ordering::Acquire), missing, budget, build);
    }

    enum Progress {
        StoreChecked,
        Coverage(O3Coverage),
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
        let _kept = relax_compiler::zone_alloc::kept();
        let pool = store::makepados_pool();
        if pool.is_frozen() { return Err(PoolStop::Frozen); }
        if matches!(task, PoolTask::Prewarm(_)) && app.app_id == ctx.primary_app_id {
            let seal = ctx.boot_seal.ok_or_else(|| PoolStop::Failed("unsealed launch".into()))?;
            let coverage = primary_coverage(selected_coverage(&seal, false)?)?;
            if launched_from_pool(ctx, &seal) && slabs_missing(app.app_id, &seal) {
                let _turn = lifecycle().try_publish().ok_or_else(|| PoolStop::Retry("slab repair busy".into()))?;
                repair_in_turn(ctx, app.app_id, &seal)?;
            }
            return Ok(Progress::Coverage(coverage));
        }
        let open = POOL_BATCH.get().ok_or_else(|| PoolStop::Failed("no pool prewarm service".into()))?;
        let work = open(ctx, task, versions)?;
        let (PoolWork::Child { seal, .. } | PoolWork::LeaseStore { seal, .. }) = &work;
        let seal = *seal;
        let target = PoolTarget::parse(&relax_compiler::codegen_id::target_tag())
            .ok_or_else(|| PoolStop::Failed("unknown prewarm target".into()))?;
        if !makepad_os_core::jit_manifest::warm_pairing_digest(target, &seal.key)
            || pool_app(target, app) != Some(seal.key.app_id_digest) {
            return Err(PoolStop::Failed("prewarm app or target mismatch".into()));
        }
        let cancel: &(dyn Cancel + Sync) = match task {
            PoolTask::LeaseStore(..) => &StoreCancel,
            PoolTask::Prewarm(_) => &CANCEL_REQUESTED,
        };
        let paused = |check| {
            if cancel.cancelled() { return Err("prewarm cancelled"); }
            let reason = ctx.pause_reason(check);
            // A private front or the walk's scratch can be the missing
            // headroom. Unwind the walk so it can be reclaimed before retry.
            if reason == Some(PrewarmPauseReason::MemoryPressure) { return Err("prewarm memory pressure"); }
            Ok(reason.is_some() || UpkeepHold::is_held())
        };
        let pause = || paused(BudgetCheck::Walk);
        match work {
            PoolWork::LeaseStore { build, .. } => {
                let PoolTask::LeaseStore(_, profile) = task else { return Err(PoolStop::Failed("missing prewarm app".into())) };
                let hold = |check| LeaseHold::of(cancel.cancelled() || lifecycle().is_exiting(),
                    ctx.pause_reason(check), UpkeepHold::is_held());
                let ready = || hold(BudgetCheck::Batch);
                let current = || jit_cache::source_versions(ctx.pal) == Some(versions);
                let seen = std::cell::Cell::new(PAUSE.seen());
                let rest = |why| {
                    publish_pause(why);
                    PAUSE.wait(seen.get(), pause_limit(why, postframe::ui_idle_ns(), QUIET_NS));
                    seen.set(PAUSE.seen());
                };
                lease_turn(ready, current, || Some(()), rest)?;
                publish_pause(None);
                let coordinator = std::thread::current().id();
                let probe = || hold(BudgetCheck::Walk).probe(std::thread::current().id() == coordinator,
                    || PAUSE.wait(PAUSE.seen(), Some(Duration::from_millis(10))));
                let Some(mut write) = build(&probe)? else { return Ok(Progress::StoreChecked) };
                // The private unit and its compile scratch have retired.
                // Only the unlinked, ledger-checked records survive this far.
                let o3 = write.o3_functions();
                let _turn = lease_turn(ready, current, || lifecycle().try_publish(), rest)?;
                publish_pause(None);
                let stored = publish_checked(versions, &seal, jit_cache::source_versions(ctx.pal), |_, _| {
                    write.store_until(cancel).map_err(|why| if pool.is_frozen() { PoolStop::Frozen } else { PoolStop::Retry(why) })
                });
                lifecycle().request_sweep();
                let stored = stored?;
                if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
                println!("[jit-prewarm] {}: submitted {stored} lease builds, {o3} at O3 ({})", app.app_id, profile.test_profile().unwrap_or("release"));
                Ok(Progress::StoreChecked)
            }
            PoolWork::Child { build, slabs, .. } => {
                {
                    let _turn = lifecycle().try_publish().ok_or_else(|| PoolStop::Retry("child publication busy".into()))?;
                    if let Some(coverage) = selected_coverage(&seal, true)?.filter(|c| c.complete()) {
                        if slabs { repair_in_turn(ctx, app.app_id, &seal)?; }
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
                lifecycle().request_sweep();
                let done = done?;
                let coverage = selected_coverage(&seal, true)?
                    .ok_or_else(|| PoolStop::Failed(format!("{}: incomplete child coverage", app.app_id)))?;
                if slabs { build_slabs(app.app_id, &seal, &HashSet::default(), ctx.tuning.prewarm_workers, &CANCEL_REQUESTED); }
                drop(turn);
                if jit_cache::source_versions(ctx.pal) != Some(versions) { return Err(PoolStop::Edited); }
                println!("[jit-prewarm] {}: generation {}, {} prelinked, {} at O3", app.app_id,
                    done.selector.current.generation, coverage.selected, coverage.o3);
                Ok(Progress::Coverage(coverage))
            }
        }
    }

    fn coord() -> &'static (Mutex<CoordinatorState>, Condvar) {
        COORD.get_or_init(|| (Mutex::new(CoordinatorState::default()), Condvar::new()))
    }

    /// Permits the boot WM (threads in the resident unit's block, `domain::default_base()`, or in
    /// none) to trigger O3 pre-warming via the `mkp_jit_prewarm_*` host C-ABI symbols; a WM
    /// launched as a domain registers its own base with `wm_authority`.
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
        lifecycle().set_leased(held);
        DEVHUB_LEASE.store(held, Ordering::Release);
        PAUSE.changed();
    }

    /// Installs the live booted `Unit` context so `MAKEPAD_OS_PREWARM_O3`, WM IPC pre-warm
    /// requests and the pool's upkeep operate on it.
    pub fn install_runtime_context(mut ctx: PrewarmRuntimeContext) {
        let cores = ctx.pal.cpu_count as usize;
        let cap = makepad_os_core::jit_prewarm::multicore_o3_workers(cores);
        ctx.tuning.prewarm_workers = ctx.tuning.prewarm_workers.clamp(1, cap);
        let workers = ctx.tuning.prewarm_workers;
        let primary = ctx.primary_app_id;
        let _ = RUNTIME_CTX.set(ctx);
        let (lock, _) = coord();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.installed(primary, workers);
    }

    /// Starts the pool's upkeep and the coordinator. The coordinator selects apps by the boot
    /// selection; IPC stays available when that is off.
    pub fn start_post_boot_services() {
        spawn_pool_upkeep();
        ensure_coordinator_started(false);
    }

    impl PrewarmRuntimeContext {
        fn pause_reason(&self, check: BudgetCheck) -> Option<PrewarmPauseReason> {
            let fresh = check == BudgetCheck::Batch;
            let holds = Holds {
                low_ram: self.free_ram_bytes.is_some_and(|probe| RAM.pressed((self.pal.monotonic_ns)(), fresh, probe, ram_changed)),
                manual: MANUAL_PAUSED.load(Ordering::Acquire),
                lease: DEVHUB_LEASE.load(Ordering::Acquire),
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

    /// Waits until background work may run ([`JitLifecycle::wait_budget`]).
    fn wait_for_budget(ctx: &PrewarmRuntimeContext) -> Result<(), &'static str> {
        let mut store = StoreWait::default();
        lifecycle().wait_budget(|| CANCEL_REQUESTED.load(Ordering::Acquire), || {
            let reason = ctx.pause_reason(BudgetCheck::Batch)
                .or_else(|| UpkeepHold::is_held().then_some(PrewarmPauseReason::ForegroundStartup));
            publish_pause(reason).then(|| match reason {
                Some(PrewarmPauseReason::StorageHeadroom) => Some(store.next(lifecycle())),
                reason => pause_limit(reason, postframe::ui_idle_ns(), QUIET_NS),
            })
        })
    }

    fn set_background_sched(pal: &KernelPalTable) {
        use makepad_os_core::abi::{CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND};
        let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::BACKGROUND);
        if pal.version >= 10 {
            (pal.thread_set_sched)(SCHED_CLASS_BACKGROUND, CORE_PREF_LITTLE_ONLY);
        }
    }

    /// Idle services never wake the front themselves. A launch from stored code can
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
        repair_pool_slabs(ctx, target);
        wait_for_front(ctx.up)?;
        let (lock, cv) = coord();
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if CANCEL_REQUESTED.load(Ordering::Acquire) { apps.clear(); }
            st.restore(apps, ctx.primary_app_id);
        }
        loop {
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                while (st.queue.is_empty() || st.clearing()) && !st.pool_frozen {
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.pool_frozen { return Ok(()); }
                CANCEL_REQUESTED.store(false, Ordering::Release);
            }
            // Keep the entire queue promotable while waiting for the foreground or for headroom.
            if wait_for_budget(ctx).is_err() {
                if lifecycle().is_exiting() { return Ok(()); }
                continue;
            }
            let versions = jit_cache::source_versions(ctx.pal);
            let (next, mut seeded) = {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if CANCEL_REQUESTED.load(Ordering::Acquire) || st.clearing() { continue; }
                if st.pool_frozen { return Ok(()); }
                st.invalidate_pool(versions);
                if let Some(delay) = st.pool_delay(Instant::now()) {
                    drop(cv.wait_timeout(st, delay).unwrap_or_else(|e| e.into_inner()));
                    continue;
                }
                let Some(app) = st.begin() else { continue };
                (app, st.seeded)
            };

            let start = Instant::now();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let versions = versions.ok_or_else(|| PoolStop::Failed("no source fence".into()))?;
                let Progress::Coverage(c) = pool_turn(ctx, PoolTask::Prewarm(next), versions)? else {
                    return Err(PoolStop::Failed("missing pool coverage".into()));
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
            // (no clear came between: the app was active)
            st.seeded = seeded;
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
        st.forget_clear();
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

    /// Whether `app` launches without the installed archive: from a clear of the cache until it is
    /// pre-warmed again, or a reboot. The archive itself is part of the system and stays.
    pub fn archive_skipped(app: PoolApp) -> bool {
        coord().0.lock().unwrap_or_else(|e| e.into_inner()).archive_skipped(app)
    }

    /// The apps the newest pool generation holds.
    fn stored_apps() -> Result<Vec<AppKey>, PoolStop> {
        let pin = PoolGenerationLease::pin(store::makepados_pool().clone()).map_err(|e| pool_error(e.into()))?;
        let Some(pin) = pin else { return Ok(Vec::new()) };
        let tuple = pin.selector().current;
        let root = read_root(&pin, &pin, tuple, &NeverCancel).map_err(pool_error)?;
        if !is_paged(&root) { return Err(PoolStop::Failed("the pool has an older layout".into())); }
        let apps = Catalog::decode(&root, tuple, &WireSha)?.pages().map(|page| page.map(|p| p.key)).collect::<Result<_, _>>()?;
        Ok(apps)
    }

    /// Publishes a generation without the cleared apps, then removes what no generation names. The
    /// running desktop links from the generation it leased at boot: the store keeps those files
    /// until its lease ends, and every new launch reads the newest generation. The compiler lets go
    /// of what earlier launches loaded, so an app compiles again however often it ran. False when
    /// files of the dropped apps are still there.
    ///
    /// It prints nothing: an app that waits for the clear to compile may hold the lock of stdout.
    /// The second result is the line for the log.
    fn clear_cache(ctx: &PrewarmRuntimeContext) -> Result<(bool, String), PoolStop> {
        let pool = store::makepados_pool();
        let versions = jit_cache::source_versions(ctx.pal).ok_or_else(|| PoolStop::Failed("no source fence".into()))?;
        let request = || PublishRequest {
            source: SourceFence { sequence: versions.0, ..SourceFence::default() },
            overlay_gen: versions.1, attempts: 4, cancel: &NeverCancel,
        };
        let apps = cleared_apps(stored_apps()?);
        for &key in &apps { publication(pool.retire_app(request(), key))?; }
        publication(pool.retire_previous(request()))?;
        remove_derived_caches(std::path::Path::new("/cache")).map_err(|e| PoolStop::Failed(e.to_string()))?;
        let running = DESKTOP_SLABS.get().copied().unwrap_or(DesktopSlabs::None);
        remove_pool_slabs(std::path::Path::new(POOL_SLABS), running).map_err(|e| PoolStop::Failed(format!("{POOL_SLABS}: {e}")))?;
        let crates = domain::retire_loaded();
        let ended = store::pool_pal::leases_ended();
        let swept = publication(pool.run_gc_and_compact(request(), &GcPolicy { sweep: true, measure_dead: false }, None));
        lifecycle().swept(match &swept {
            Ok(done) if done.files.leased_pinned_bytes == 0 => Unswept::Nothing,
            Ok(_) => Unswept::Leased(ended),
            Err(_) => Unswept::All,
        });
        Ok(match swept {
            Ok(done) => {
                (done.files.leased_pinned_bytes == 0, format!("cleared {} apps and {crates} loaded crates: {} bytes removed, {} bytes stay leased",
                    apps.len(), done.files.reclaimed_bytes, done.files.leased_pinned_bytes))
            }
            // No launch reads the dropped apps any more. The next sweep has the files.
            Err(why) => {
                (false, format!("cleared {} apps and {crates} loaded crates, their files go with the next sweep ({why:?})", apps.len()))
            }
        })
    }

    /// Clears the cache on a thread of its own: the caller is the desktop's UI thread.
    fn start_clear(st: &mut CoordinatorState) -> Result<(), i32> {
        let ctx = RUNTIME_CTX.get().ok_or(-ENODEV)?;
        let busy = domain::loading() || ctx.foreground_ready.is_some_and(|ready| !ready());
        st.start_clear(lifecycle(), busy, |turn| {
            std::thread::Builder::new().name("jit-cache-clear".into()).stack_size(8 << 20).spawn(move || {
                let _kept = relax_compiler::zone_alloc::kept();
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| clear_cache(ctx)))
                    .unwrap_or_else(|_| Err(PoolStop::Failed("the clear panicked".into())));
                let (done, line) = match done {
                    Ok((gone, line)) => (Ok(gone), line),
                    Err(why) => (Err(format!("{why:?}")), format!("not cleared: {why:?}")),
                };
                let (lock, cv) = coord();
                lock.lock().unwrap_or_else(|e| e.into_inner()).finish_clear(done);
                drop(turn);
                cv.notify_all();
                println!("[jit-cache] {line}");
            }).map(drop)
        })?;
        CANCEL_REQUESTED.store(true, Ordering::Release);
        MANUAL_PAUSED.store(false, Ordering::Release);
        Ok(())
    }

    /// Controls the background O3 pre-warm coordinator (`PREWARM_OP_RESUME`, `PAUSE`, `CANCEL`)
    /// and clears the cache (`PREWARM_OP_CLEAR_CACHE`).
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
            PREWARM_OP_CLEAR_CACHE => start_clear(&mut st)?,
            _ => return Err(-EINVAL),
        }
        cv.notify_one();
        PAUSE.changed();
        Ok(())
    }

    /// Starts the one background thread that sweeps the code pool while the UI is idle.
    fn spawn_pool_upkeep() {
        UPKEEP_STARTED.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("pool-upkeep".into()).stack_size(4 << 20).spawn(pool_upkeep_loop) {
                println!("[jit-pool-upkeep] worker unavailable: {e}");
            }
        });
    }

    /// Removes what no generation names. Files that a lease still reads stay, and the sweep is owed
    /// again once a lease ends. The caller holds a turn of the lifecycle.
    fn sweep_pool(versions: SourceVersions) -> Result<(), PoolStop> {
        let request = PublishRequest {
            source: SourceFence { sequence: versions.0, ..SourceFence::default() },
            overlay_gen: versions.1, attempts: 1, cancel: &NeverCancel,
        };
        // (read first: a lease may end while this sweeps)
        let ended = store::pool_pal::leases_ended();
        let done = publication(store::makepados_pool().run_gc_and_compact(request, &GcPolicy { sweep: true, measure_dead: false }, None))?;
        let clean = done.files.leased_pinned_bytes == 0;
        lifecycle().swept(if clean { Unswept::Nothing } else { Unswept::Leased(ended) });
        if clean { coord().0.lock().unwrap_or_else(|e| e.into_inner()).swept_clean(); }
        // (the pre-warm may wait for the room this made)
        PAUSE.changed();
        Ok(())
    }

    /// Removes what publications, clears and ended leases leave in the code pool. It runs without the
    /// front and never asks for it.
    fn pool_upkeep_loop() {
        let Some(ctx) = RUNTIME_CTX.get() else { return };
        set_background_sched(ctx.pal);
        let pool = store::makepados_pool();
        while lifecycle().wait_upkeep(Duration::from_secs(4)) {
            let versions = jit_cache::source_versions(ctx.pal);
            let (lock, cv) = coord();
            let freeze = || {
                lock.lock().unwrap_or_else(|e| e.into_inner()).freeze_pool();
                cv.notify_one();
            };
            if pool.is_frozen() { return freeze(); }
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                if st.pool_versions != versions {
                    st.invalidate_pool(versions);
                    cv.notify_one();
                }
            }
            let Some(versions) = versions else { continue };
            // (a full store is what a sweep is for)
            if ctx.pause_reason(BudgetCheck::Batch).is_some_and(|why| why != PrewarmPauseReason::StorageHeadroom) { continue; }
            match lifecycle().sweep_if_owed(store::pool_pal::leases_ended(), || sweep_pool(versions)) {
                Ok(()) => {}
                Err(PoolStop::Frozen) => return freeze(),
                Err(why) => println!("[jit-pool-upkeep] sweep: {why:?}"),
            }
        }
    }

    mod abi {
        use super::*;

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

        /// Controls background O3 pre-warming (`0` = resume, `1` = pause, `2` = cancel)
        /// and clears the cache (`3`).
        #[cfg_attr(not(test), no_mangle)]
        pub(super) extern "C" fn mkp_jit_prewarm_control(op: u32) -> i32 {
            let _kept = relax_compiler::zone_alloc::kept();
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
    use makepad_os_core::pool_wire::TierRank;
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
    fn only_a_request_or_a_child_without_an_image_wants_the_front() {
        use makepad_os_core::pool_wire::image::{LaunchHead, OPT_BASELINE_O3_COMPLETE};
        let launch = LaunchHead { seal: crate::pool::seal("dso"), sealed_inputs: Digest32([1; 32]), root_crate: Digest32([2; 32]),
            ro_len: 0, rw_len: 0, exec_len: 0, mapped_o1: 3, mapped_o3_baseline: 5, mapped_o3_pgo: 2, startup_slot_count: 4 };
        let cold = image_coverage(&launch, 10, 0).unwrap();
        assert_eq!((cold.selected, cold.o3), (10, 7));
        // An incomplete boot image stays as it is: nothing compiles the running app again.
        assert!(!boot_wants_o3(false, Some(cold), &[], |_| panic!()));
        assert!(matches!(primary_coverage(Some(cold)), Err(PoolStop::Failed(why)) if why.contains("7 of 10")));
        assert!(matches!(primary_coverage(None), Err(PoolStop::Failed(_))));
        let warm = image_coverage(&launch, 10, OPT_BASELINE_O3_COMPLETE).unwrap();
        assert_eq!((warm.selected, warm.o3), (7, 7));
        assert_eq!(primary_coverage(Some(warm)), Ok(warm));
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
        assert!(!boot_wants_o3(false, None, &[browser], |_| panic!()), "a launch that keeps nothing");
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
    fn request_during_cancellation_or_an_edit_runs_exactly_once() {
        let app = find_prewarm_app("wm").unwrap();
        let complete = O3Coverage { slots: 1, selected: 1, o3: 1, ..Default::default() };
        for cancel in [true, false] {
            let mut st = CoordinatorState::default();
            st.restore(vec![app], app.app_id);
            assert_eq!(st.begin(), Some(app));
            if cancel { st.cancel(); } else { st.invalidate_pool(Some((1, 2))); }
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
        l.on_front_request(|| panic!("nothing asked for the front"));
        assert!(!l.request_front() && !l.begin_hydration());
        assert_eq!(LifecycleStop::Exiting.to_string(), "the run exits");
    }

    #[test]
    fn the_front_starts_at_the_first_request_and_never_without_one() {
        use std::sync::atomic::AtomicU32;
        let wm = find_prewarm_app("wm").unwrap();
        for early in [false, true] {
            let (l, starts) = (JitLifecycle::new(), Arc::new(AtomicU32::new(0)));
            assert!(l.begin_pool_boot() && l.code_running());
            if early { assert!(l.request_front()); }
            let started = starts.clone();
            l.on_front_request(move || { started.fetch_add(1, Ordering::Relaxed); });
            assert!(l.startup_settled() && !l.is_attached() && !l.request_prewarm(&[]));
            assert_eq!(starts.load(Ordering::Relaxed), u32::from(early));
            assert_eq!(l.request_prewarm(&[wm]), !early);
            assert!(!l.request_prewarm(&[wm]) && !l.request_front());
            assert_eq!(starts.load(Ordering::Relaxed), 1);
            assert!(l.begin_hydration() && l.front_attached());
            assert!(l.try_publish().is_some());
        }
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
        assert!(l.request_front());
        assert!(!l.request_front());
        assert!(l.begin_hydration() && l.phase() == JitPhase::Hydrating);
        assert!(l.startup_settled() && l.phase() == JitPhase::Hydrating);
        assert_eq!(released_by(&l, JitLifecycle::wait_attached, |l| assert!(l.front_attached())), Ok(()));
        assert_eq!(l.phase(), JitPhase::Settled);

        let l = Arc::new(JitLifecycle::new());
        assert!(l.code_running() && l.request_front() && l.begin_hydration());
        let failed = released_by(&l, JitLifecycle::wait_attached, |l| assert!(l.front_failed("no recipe")));
        assert_eq!(failed, Err(LifecycleStop::FrontFailed("no recipe".into())));
        assert_eq!(failed.unwrap_err().to_string(), "Relax front end failed: no recipe");
        assert_eq!(l.phase(), JitPhase::Deferred);
        assert!(!l.begin_hydration() && !l.front_failed("again"));
    }
}
