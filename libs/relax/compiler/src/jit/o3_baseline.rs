//! Idle upgrades use their own workers and never enter the profiled O3 queue.
use super::*;
use relax_backend::rir::{Callee, Func, Inst};
use relax_codegen::opt::{self, OptCfg};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::{Arc, atomic::AtomicPtr};
use std::time::Duration;
use relax_session::sync::{Mutex, Condvar};

#[derive(Clone, Copy, Debug)]
pub struct O3BaselineConfig {
    pub enabled: bool,
    pub workers: usize,
    pub start_delay_ns: u64,
    pub demand_quiet_ns: u64,
    pub min_free_ram_bytes: u64,
    /// Zero uses half the initial headroom, bounded to 16..=128 MiB.
    pub max_fn_burst_bytes: usize,
    /// Wall time per attempted upgrade, including a retry without inlining. Zero disables it.
    pub max_fn_compile_ms: u64,
    pub max_code_bytes: u64,
    pub min_o1_code_len: u32,
    pub max_o1_code_len: u32,
    pub reclaim_every: u32,
}

impl Default for O3BaselineConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            workers: if makepad_cpu_budget::machine_cores() >= 8 { 2 } else { 1 },
            start_delay_ns: 5_000_000_000,
            demand_quiet_ns: 1_000_000_000,
            min_free_ram_bytes: 256 << 20,
            max_fn_burst_bytes: 0,
            max_fn_compile_ms: if PERSISTENT { 15_000 } else { 0 },
            max_code_bytes: if crate::stack::physical_memory() as u64 <= 2 << 30 { 32 << 20 } else { 64 << 20 },
            min_o1_code_len: 49,
            max_o1_code_len: 64 << 10,
            reclaim_every: 32,
        }
    }
}

const O3_BASELINE_INLINE_CAP: usize = 32;
const BURST_FLOOR: usize = 16 << 20;
const BURST_CEILING: usize = 128 << 20;
const RETRY_DELAY: Duration = Duration::from_millis(500);
// MakepadOS keeps the app resident, including when a hot path keeps the PGO queue busy.
const PERSISTENT: bool = cfg!(feature = "makepados");
const SCAN_BATCH: u32 = if PERSISTENT { 512 } else { 2048 };
static ENABLED: AtomicBool = AtomicBool::new(false);
static MIN_FREE_RAM: AtomicU64 = AtomicU64::new(256 << 20);
static UI_BUSY: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static FREE_RAM: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static O3_BASELINE_INSTALLED: AtomicU32 = AtomicU32::new(0);
static O3_BASELINE_ELIGIBLE: AtomicU32 = AtomicU32::new(0);
static O3B_ACTIVE: AtomicU8 = AtomicU8::new(0);
// Odd during explicit work. A worker descheduled across a complete turn
// still sees the change when it next checks its wall budget.
static IDLE_EPOCH: AtomicU64 = AtomicU64::new(0);
static O3B_CODE_BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Sweep {
    cfg: Option<O3BaselineConfig>,
    generation: u64,
    unit: usize,
    scanned_at: Option<u64>,
    scanning: bool,
    partial: Option<Scan>,
    building: usize,
    deferred: Vec<u32>,
    skipped: BTreeSet<u32>,
    retry_at: Option<u64>,
    retrying: bool,
    slots: Vec<u32>,
    workers: usize,
    idle_holds: usize,
    reclaim: Vec<u32>,
}
static SWEEP: Mutex<Sweep> = Mutex::new(Sweep {
    cfg: None, generation: 0, unit: 0, scanned_at: None, scanning: false,
    partial: None, building: 0, deferred: Vec::new(), retry_at: None, retrying: false,
    slots: Vec::new(), workers: 0, idle_holds: 0, reclaim: Vec::new(), skipped: BTreeSet::new(),
});
static WAKE: Condvar = Condvar::new();

#[derive(Clone, Copy)]
struct BaselineWorker {
    unit: usize,
    work: Work,
    epoch: u64,
    start: std::time::Instant,
    max_ms: u64,
    burst_limit: usize,
    pressure_limited: bool,
}

thread_local! {
    static BASELINE_WORKER: Cell<Option<BaselineWorker>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PathologicalReason { BurstLimit, RamFloor, Timeout }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum O3BaselineBail {
    Transient,
    Pathological { reason: PathologicalReason, burst_bytes: usize, elapsed_ms: u64, free_ram: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Installed,
    Recorded,
    Deferred,
    Interrupted,
    // A changed program may produce a different body. Don't retry the same wave.
    Parked,
    Skipped(PathologicalReason),
}

pub fn set_o3_baseline_config(cfg: O3BaselineConfig) {
    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    s.cfg = Some(cfg);
    s.restart();
    MIN_FREE_RAM.store(cfg.min_free_ram_bytes, Ordering::Relaxed);
    ENABLED.store(cfg.enabled, Ordering::Release);
    WAKE.notify_all();
}

pub fn set_o3_baseline_probes(ui_busy: fn() -> bool, free_ram_bytes: fn() -> u64) {
    UI_BUSY.store(ui_busy as *mut (), Ordering::Release);
    FREE_RAM.store(free_ram_bytes as *mut (), Ordering::Release);
    wake();
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// The installed rank belongs to the slot even when the optional OS sweep is off.
/// Hydration may revisit a slot. Count it once for an active sweep.
pub(crate) fn note_linked(f: &FnEntry) {
    if !f.swap_o3_baseline(true, Ordering::AcqRel) && enabled() {
        let n = O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed) + 1;
        O3_BASELINE_ELIGIBLE.fetch_max(n, Ordering::Release);
    }
}

/// (installed, eligible, active). Eligible is read first: a link publishes it after its install,
/// so links on other threads never make `installed < eligible` look like sweep work left.
pub fn o3_baseline_counts() -> (u32, u32, u8) {
    let eligible = O3_BASELINE_ELIGIBLE.load(Ordering::Acquire);
    (O3_BASELINE_INSTALLED.load(Ordering::Relaxed), eligible, O3B_ACTIVE.load(Ordering::Relaxed))
}

/// Physical slots the baseline compiler will refuse for the life of this unit.
/// A prewarm planner can look past them without holding the sweep lock across
/// a pool read or an owner turn. The pointer is only used as an identity.
pub fn prewarm_skipped_slots(up: *mut Unit) -> BTreeSet<u32> {
    let s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    if s.unit == up as usize { s.skipped.clone() } else { BTreeSet::new() }
}

fn wake() {
    // Share the predicate mutex so run end cannot fall between a check and its wait.
    let _guard = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    WAKE.notify_all();
}

/// An explicit pool job and the idle walk share the same slots. Give the
/// job priority through its commit, including on machines with one core.
#[must_use]
pub fn pause_idle_sweep() -> impl Drop {
    struct Hold;
    impl Drop for Hold {
        fn drop(&mut self) {
            let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            s.idle_holds -= 1;
            if s.idle_holds == 0 {
                IDLE_EPOCH.fetch_add(1, Ordering::Release);
                WAKE.notify_all();
            }
        }
    }
    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    if s.idle_holds == 0 { IDLE_EPOCH.fetch_add(1, Ordering::Release); }
    s.idle_holds += 1;
    Hold
}

fn busy() -> bool {
    let p = UI_BUSY.load(Ordering::Acquire);
    !p.is_null() && unsafe { std::mem::transmute::<*mut (), fn() -> bool>(p)() }
}

pub(super) fn free_ram() -> u64 {
    let p = FREE_RAM.load(Ordering::Acquire);
    if p.is_null() { u64::MAX } else { unsafe { std::mem::transmute::<*mut (), fn() -> u64>(p)() } }
}

/// Headroom above the host's reserve. Below it even the last speculative worker pauses.
fn ram_headroom(free: u64) -> Option<u64> {
    free.checked_sub(MIN_FREE_RAM.load(Ordering::Relaxed))
}

pub(crate) fn available_ram() -> Option<u64> { ram_headroom(free_ram()) }

fn runtime_stopped() -> bool {
    SPEC_STOP.load(Ordering::Acquire) || TIER_STOP.load(Ordering::Acquire)
        || crate::preempt::is_stopped() || crate::run_threads::ending() || owner::exit_tid() != 0
}

fn unit_stopped(up: *mut Unit) -> bool {
    up.is_null() || TIER_UNIT.load(Ordering::Acquire) != up || runtime_stopped()
}

fn stopped(up: *mut Unit) -> bool {
    !enabled() || unit_stopped(up)
}

fn profile_pressure() -> bool {
    queue::counts()[2] != 0 || queue::running()[2] != 0 || !TIER_INBOX.is_empty()
        || queue::o2_non_verified_pending() != 0 || pgo_counting()
}

fn tier_pressure() -> bool {
    profile_pressure() || !TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

#[derive(Clone, Copy)]
pub(super) enum Work {
    Idle(usize),
    Walk,
    Selected,
    Lease,
}

impl Work {
    fn stopped(self, up: *mut Unit) -> bool {
        if matches!(self, Self::Lease) {
            !enabled() || up.is_null() || TIER_UNIT.load(Ordering::Acquire) == up || runtime_stopped()
        } else {
            stopped(up)
        }
    }

    // The automatic walk can leave cold callees at a lower tier. The pool
    // explicitly requests each elected body, even on an infrequent path.
    pub(super) fn wants(self, u: &Unit, id: u32) -> bool {
        matches!(self, Self::Selected) || !skip_cold_o3(u, id)
    }
}

// Both limits latch for this unit and config. Park on the usual wake, instead
// of periodically asking for code space that cannot come back.
fn code_full(u: &Unit, cfg: O3BaselineConfig) -> bool {
    u.lean_now() || O3B_CODE_BYTES.load(Ordering::Relaxed) >= cfg.max_code_bytes
}

unsafe fn admitted(up: *mut Unit, cfg: O3BaselineConfig) -> bool {
    admitted_for(up, cfg, Work::Idle(0))
}

unsafe fn admitted_for(up: *mut Unit, cfg: O3BaselineConfig, work: Work) -> bool {
    let now = wall_ns();
    // An explicit Store producer runs inside pause_idle_sweep itself.
    (!matches!(work, Work::Idle(_)) || IDLE_EPOCH.load(Ordering::Acquire) & 1 == 0)
        && !work.stopped(up)
        && (matches!(work, Work::Lease) || FIRST_PRESENT.load(Ordering::Acquire)
            && now.saturating_sub(FIRST_PRESENT_NS.load(Ordering::Acquire)) >= cfg.start_delay_ns)
        && DEMAND_COMPILES.load(Ordering::SeqCst) == 0
        && now.saturating_sub(DEMAND_LAST.load(Ordering::SeqCst)) >= cfg.demand_quiet_ns
        && crate::postframe::ui_idle_ns() >= cfg.demand_quiet_ns && !busy()
        && !PATCH_OPEN.load(Ordering::SeqCst) && RELOADING.load(Ordering::Acquire) == 0
        // TIER_ACTIVE includes other workers' first builds in this same walk.
        // pgo_busy still excludes active roots and inlinees at take and install.
        && (PERSISTENT || match work {
            Work::Idle(_) | Work::Lease => !tier_pressure(),
            Work::Walk | Work::Selected => !profile_pressure(),
        }) && !settle_rebuild::running()
        && (if matches!(work, Work::Lease) { !(*up).lean_now() } else { !code_full(&*up, cfg) })
        && free_ram() >= cfg.min_free_ram_bytes
}

pub(super) fn checkpoint() {
    let Some(worker) = BASELINE_WORKER.get() else { return };
    let up = worker.unit as *mut Unit;
    let bail = if worker.work.stopped(up) || DEMAND_COMPILES.load(Ordering::SeqCst) > 0
        || PATCH_OPEN.load(Ordering::SeqCst)
        || RELOADING.load(Ordering::Acquire) != 0
        || matches!(worker.work, Work::Idle(_)) && (worker.epoch & 1 != 0 || worker.epoch != IDLE_EPOCH.load(Ordering::Acquire))
        || ((!PERSISTENT || matches!(worker.work, Work::Idle(k) if k != 0)) && (queue::counts()[2] != 0 || queue::running()[2] != 0))
        || busy() || unsafe { (*up).lean_now() }
    {
        O3BaselineBail::Transient
    } else {
        let free_ram = free_ram();
        let low = ram_headroom(free_ram).is_none();
        let (burst_bytes, exceeded) = crate::zone_alloc::burst_usage();
        let elapsed_ms = worker.start.elapsed().as_millis() as u64;
        let reason = if low && burst_bytes >= BURST_FLOOR {
            Some(PathologicalReason::RamFloor)
        } else if low || exceeded && worker.pressure_limited {
            None
        } else if exceeded {
            Some(PathologicalReason::BurstLimit)
        } else if worker.max_ms != 0 && elapsed_ms >= worker.max_ms {
            Some(PathologicalReason::Timeout)
        } else {
            None
        };
        if let Some(reason) = reason {
            O3BaselineBail::Pathological { reason, burst_bytes, elapsed_ms, free_ram }
        } else if low || exceeded {
            O3BaselineBail::Transient
        } else {
            return;
        }
    };
    // The payload outlives the job. Keep it off the chunks we are about to release.
    crate::zone_alloc::copy_out(|| std::panic::resume_unwind(Box::new(bail)));
}

struct CompileScope;
impl CompileScope {
    fn enter(unit: usize, work: Work, cfg: O3BaselineConfig) -> Self {
        let burst_limit = if cfg.max_fn_burst_bytes == 0 {
            (free_ram().saturating_sub(cfg.min_free_ram_bytes) / 2).clamp(BURST_FLOOR as u64, BURST_CEILING as u64) as usize
        } else {
            cfg.max_fn_burst_bytes
        };
        BASELINE_WORKER.set(Some(BaselineWorker {
            unit, work, epoch: IDLE_EPOCH.load(Ordering::Acquire), start: std::time::Instant::now(),
            max_ms: cfg.max_fn_compile_ms, burst_limit,
            pressure_limited: cfg.max_fn_burst_bytes == 0 && burst_limit < BURST_CEILING,
        }));
        if !matches!(work, Work::Lease) { O3B_ACTIVE.fetch_add(1, Ordering::Relaxed); }
        Self
    }
}
impl Drop for CompileScope {
    fn drop(&mut self) {
        if BASELINE_WORKER.take().is_some_and(|w| !matches!(w.work, Work::Lease)) {
            O3B_ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

struct WorkerGuard;
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        s.workers = s.workers.saturating_sub(1);
    }
}

fn wave_due(s: &Sweep, compiled: u64) -> bool {
    // Admission already coalesces demand bursts until idle. An incremental
    // rebuild may install just one function before the next shutdown.
    s.scanned_at != Some(compiled)
}

impl Sweep {
    // Both the explicit walk and the idle workers can be first to see a unit.
    // Reconfiguring the same unit must not revive a skipped slot.
    fn select_unit(&mut self, unit: usize) -> bool {
        if self.unit == unit { return true; }
        if self.workers != 0 { return false; }
        self.unit = unit;
        self.restart();
        self.reclaim.clear();
        self.skipped.clear();
        true
    }

    fn restart(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.scanned_at = None;
        self.partial = None;
        self.deferred.clear();
        self.retry_at = None;
        self.retrying = false;
        self.slots.clear();
    }

    fn scan(&mut self, compiled: u64) -> Scan {
        if let Some(scan) = self.partial.take() { return scan; }
        let mut scan = Scan::new(compiled);
        scan.skipped.clone_from(&self.skipped);
        self.retry_at = None;
        self.retrying = self.scanned_at == Some(compiled);
        if self.retrying {
            scan.retry = std::mem::take(&mut self.deferred);
        }
        scan
    }

    fn ready(&self, compiled: u64, now: u64) -> bool {
        !self.scanning && self.building == 0 && self.slots.is_empty()
            && (self.partial.is_some() || wave_due(self, compiled) || self.retry_at.is_some_and(|at| now >= at))
    }

    fn complete(&mut self, id: u32, outcome: Outcome, persistent: bool) {
        match outcome {
            Outcome::Interrupted if !persistent => self.slots.push(id),
            Outcome::Interrupted | Outcome::Deferred if persistent => self.deferred.push(id),
            _ => {}
        }
        self.finish(wall_ns(), persistent);
    }

    // Give a late verdict one pass over just the deferred IDs. A second deferral
    // parks until new O1 code or a new configuration starts a fresh wave.
    fn finish(&mut self, now: u64, persistent: bool) {
        if self.building != 0 || !self.slots.is_empty() { return; }
        if persistent && !self.retrying && !self.deferred.is_empty() {
            self.retry_at = Some(now.saturating_add(RETRY_DELAY.as_nanos() as u64));
        } else {
            self.deferred = Vec::new();
            self.retry_at = None;
        }
    }
}

pub(super) unsafe fn tick(up: *mut Unit) {
    if stopped(up) || !queue::takes_jobs() { return; }
    let u = &*up;
    if u.aux || u.tier1.is_none() || u.session.options.no_codegen { return; }
    let count = COMPILED_FNS.load(Ordering::Relaxed);
    let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cfg) = s.cfg else { return };
    if !s.select_unit(up as usize) {
        WAKE.notify_all();
        return;
    }
    if code_full(u, cfg) { return; }
    if s.workers < cfg.workers && !crate::run_threads::ending() {
        crate::run_threads::on_end(wake);
        while s.workers < cfg.workers {
            let k = s.workers;
            let unit = up as usize;
            if let Err(e) = crate::run_threads::spawn(&format!("run-o3-base-{k}"), move || worker(unit, k)) {
                eprintln!("Relax idle O3 worker: {e}");
                break;
            }
            s.workers += 1;
        }
    }
    if s.idle_holds != 0 || s.building >= cfg.workers || s.slots.is_empty() && !s.ready(count, wall_ns()) {
        return;
    }
    // The existing tier tick observes UI and memory recovery once for the pool.
    // Probes may themselves trim the heap, so run them without the sweep lock.
    drop(s);
    if admitted(up, cfg) { wake(); }
}

// The explicit walk has its own UI and pressure gate between slots. Keep the
// live install guards without imposing an idle delay on each visited body.
pub(super) fn prewarm_config() -> Option<O3BaselineConfig> {
    if !enabled() { return None; }
    let cfg = SWEEP.lock().unwrap_or_else(|e| e.into_inner()).cfg?;
    cfg.enabled.then_some(O3BaselineConfig { start_delay_ns: 0, demand_quiet_ns: 0, ..cfg })
}

unsafe fn run_compile(up: *mut Unit, id: u32, cfg: O3BaselineConfig, work: Work) -> Outcome {
    let _job = compile_job();
    with_budget(up, id, cfg, work, || compile(up, id, cfg, work))
}

unsafe fn with_budget(up: *mut Unit, id: u32, cfg: O3BaselineConfig, work: Work, build: impl FnOnce() -> Outcome) -> Outcome {
    let result = {
        let _scope = CompileScope::enter(up as usize, work, cfg);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(build))
    };
    let bail = match result {
        Ok(outcome) => return outcome,
        Err(p) => match p.downcast::<O3BaselineBail>() {
            Ok(bail) => *bail,
            Err(p) if !matches!(work, Work::Idle(_)) => std::panic::resume_unwind(p),
            Err(p) if panic_payload(&*p).1 => O3BaselineBail::Transient,
            Err(_) => return Outcome::Parked,
        },
    };
    // The job arena and unwind payload are gone before trimming either heap.
    crate::zone_alloc::compiler_hand_back_idle();
    crate::zone_alloc::burst_trim();
    let O3BaselineBail::Pathological { reason, burst_bytes, elapsed_ms, free_ram } = bail else {
        return Outcome::Interrupted;
    };
    // Both the reserve and the derived burst budget can recover. Stop this
    // attempt immediately, but let a later idle wave retry with more RAM.
    if reason == PathologicalReason::RamFloor { return Outcome::Interrupted; }
    let first = matches!(work, Work::Lease) || {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        s.unit == up as usize && s.skipped.insert(id)
    };
    if first {
        let name = owner::publish(|| (&*up).display_name(id).into_owned());
        eprintln!("[o3-baseline] skipped slot {id} ({name}): {reason:?} (burst={} MiB, elapsed={} ms, free={} MiB)",
            burst_bytes >> 20, elapsed_ms, free_ram >> 20);
    }
    Outcome::Skipped(reason)
}

pub(super) unsafe fn upgrade_for_prewarm(up: *mut Unit, id: u32, cfg: O3BaselineConfig, work: Work) -> bool {
    if !admitted_for(up, cfg, work) { return false; }
    let _z = crate::zone_alloc::compiler();
    {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if !s.select_unit(up as usize) || s.skipped.contains(&id) { return false; }
    }
    let result = run_compile(up, id, cfg, work);
    if matches!(result, Outcome::Installed | Outcome::Recorded | Outcome::Deferred | Outcome::Parked) {
        crate::zone_alloc::compiler_hand_back_idle();
    }
    matches!(result, Outcome::Installed | Outcome::Recorded)
}

/// A running domain can keep every installed body. A trusted Store producer
/// must finish its pass before it can consume this profile's source clocks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LeaseUpgrade {
    Complete(usize),
    Interrupted(usize),
}

/// One pass over a lease's existing bodies on its background worker. The
/// caller supplies the lease's first-frame and admission policy. No unit
/// pointer, slot number or work list is retained by the resident sweep.
///
/// # Safety
/// The caller pins the auxiliary unit through this call, including unwind,
/// and holds no owner lock. Cancellation must be a nonblocking observation.
pub(crate) unsafe fn upgrade_lease(up: *mut Unit, cancelled: impl Fn() -> bool) -> LeaseUpgrade {
    use LeaseUpgrade::{Complete, Interrupted};
    let Some(cfg) = prewarm_config() else { return Complete(0) };
    if cfg.workers == 0 || owner::is_owner() || BASELINE_WORKER.get().is_some()
        || Work::Lease.stopped(up) || (*up).lean_now() { return Complete(0); }
    if cancelled() || !admitted_for(up, cfg, Work::Lease) { return Interrupted(0); }
    let _z = crate::zone_alloc::compiler_thread();
    ensure_altstack();
    let _priority = crate::pool::CurrentJob::new(makepad_cpu_budget::BACKGROUND, "lease O3");
    let end = {
        let _job = compile_job();
        owner::publish(|| {
            // SAFETY: the caller holds the unit pin, mutations run on this owner.
            let u = unsafe { &*up };
            if !u.aux || u.retired || u.tier1.is_some() || !u.session.options.tier1
                || u.session.options.no_codegen || u.cache_target_only || u.immutable_dispatch()
                || u.hydrate.pool_bridge().is_some() || inspect_o3_on() { return 0; }
            u.fns.len() as u32
        })
    };
    let mut next = 0u32;
    let mut installed = 0;
    loop {
        if next == end { return Complete(installed); }
        if cancelled() || owner::main_waiting() || !admitted_for(up, cfg, Work::Lease) { break; }
        let _job = compile_job();
        let start = next;
        let slot = owner::publish(|| {
            let u = &*up;
            if u.stats.tier1_code_bytes >= cfg.max_code_bytes || u.code_lean() {
                next = end;
                return None;
            }
            let stop = next.saturating_add(SCAN_BATCH).min(end);
            while next < stop && !owner::main_waiting() && !owner::request_waiting() && !owner::may_yield() {
                let id = next;
                next += 1;
                if !eligible(u, id, cfg, Work::Lease) { continue; }
                let f = &u.fns[id as usize];
                let Some(ticket) = TierTake::capture(u, id) else { continue };
                let root = f.meta().rir.as_ref()?.clone();
                let take = Take {
                    root, ticket, has_contracts: false, loops: None, ro: None,
                    cfg: OptCfg { inline: false, inline_all: false, ..u.opt },
                    copy_ver: copy_ver(u, id), env: baseline_env(u),
                };
                return Some((id, f.name().to_string(), take));
            }
            None
        });
        if next == start { break; }
        let Some((id, name, take)) = slot else { continue };
        if cancelled() { break; }
        if relax_codegen::interp::selected(&name) || relax_codegen::native::outline_whole(&name) { continue; }
        let result = with_budget(up, id, cfg, Work::Lease, || {
            let body = match ensure_sufficient_stack(|| build_body(up, id, &name, &take, &Snap::new(), &HashMap::new(), None)) {
                Ok(body) => body, Err(outcome) => return outcome,
            };
            checkpoint();
            if cancelled() { return Outcome::Interrupted; }
            owner::publish(|| {
                if !admitted_for(up, cfg, Work::Lease) { return Outcome::Interrupted; }
                let u = &mut *up;
                if !u.fns[id as usize].meta().rir.as_ref().is_some_and(|r| Arc::ptr_eq(r, &take.root)) {
                    return Outcome::Deferred;
                }
                install_body(u, id, cfg, Work::Lease, take.ticket, body)
            })
        });
        if result == Outcome::Interrupted { break; }
        if result == Outcome::Installed { installed += 1; }
        crate::zone_alloc::compiler_hand_back_idle();
    }
    if (*up).lean_now() { Complete(installed) } else { Interrupted(installed) }
}

fn worker(unit: usize, k: usize) {
    let _worker = WorkerGuard;
    let _z = crate::zone_alloc::compiler_thread();
    ensure_altstack();
    set_worker(true);
    makepad_cpu_budget::set_thread_idle();
    let up = unit as *mut Unit;
    let mut dirty = false;
    let mut yielded = false;
    loop {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if unit_stopped(up) { break; }
        let count = COMPILED_FNS.load(Ordering::Relaxed);
        let Some(cfg) = s.cfg else {
            drop(WAKE.wait(s).unwrap_or_else(|e| e.into_inner()));
            continue;
        };
        if yielded || !cfg.enabled || k >= cfg.workers || s.idle_holds != 0
            || s.slots.is_empty() && !s.ready(count, wall_ns()) || unsafe { code_full(&*up, cfg) }
        {
            if dirty {
                drop(s);
                unsafe { reclaim(up, None, cfg) };
                dirty = false;
                continue;
            }
            yielded = false;
            drop(WAKE.wait(s).unwrap_or_else(|e| e.into_inner()));
            continue;
        }
        let gen = s.generation;
        drop(s);
        // One idle-priority worker may coexist with unrelated tier work. The
        // per-slot and inlinee checks still exclude the profile's actual inputs.
        if !unsafe { admitted(up, cfg) } || (PERSISTENT && k != 0 && tier_pressure()) {
            yielded = true;
            continue;
        }
        s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if s.generation != gen || s.idle_holds != 0 { continue; }
        if let Some(id) = s.slots.pop() {
            if s.skipped.contains(&id) {
                s.finish(wall_ns(), PERSISTENT);
                continue;
            }
            s.building += 1;
            drop(s);
            let result = unsafe { run_compile(up, id, cfg, Work::Idle(k)) };
            dirty = PERSISTENT;
            if result == Outcome::Installed && !unit_stopped(up) {
                unsafe { reclaim(up, Some(id), cfg) }
            }
            s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            s.building -= 1;
            if s.generation == gen {
                s.complete(id, result, PERSISTENT);
            }
            drop(s);
            yielded = result == Outcome::Interrupted;
        } else if s.ready(count, wall_ns()) {
            s.scanning = true;
            let mut scan = s.scan(count);
            drop(s);
            let complete = unsafe { scan.resume(up, cfg) };
            let slots = complete.then(|| scan.slots());
            s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            if gen == s.generation {
                if let Some(slots) = slots {
                    O3_BASELINE_ELIGIBLE.store(O3_BASELINE_INSTALLED.load(Ordering::Relaxed).saturating_add(slots.len() as u32), Ordering::Relaxed);
                    s.slots = slots;
                    s.scanned_at = Some(scan.compiled);
                    s.deferred = scan.deferred;
                    s.finish(wall_ns(), PERSISTENT);
                } else if !unit_stopped(up) {
                    s.partial = Some(scan);
                }
            }
            s.scanning = false;
            dirty = PERSISTENT;
            yielded = !complete;
            if complete && !s.slots.is_empty() { WAKE.notify_all(); }
        }
    }
}

fn profile_build(u: &Unit, id: u32) -> bool {
    TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
        || queue::has_o3(u as *const Unit as usize, id)
}

fn pgo_busy(u: &Unit, id: u32) -> bool {
    u.frequency_profiles.contains_key(&id) || profile_build(u, id)
}

// A parked counting window can stay open indefinitely. An explicit pool
// election may build static code for the next launch while preserving every
// counter and the dispatch word of this launch.
fn parked_profile(u: &Unit, id: u32, work: Work) -> bool {
    if !matches!(work, Work::Selected) || !u.immutable_dispatch() || !u.cache.as_ref().is_some_and(|c| c.pool_only()) {
        return false;
    }
    let Some(profile) = u.frequency_profiles.get(&id) else { return false };
    !profile_build(u, id) && COUNTING.try_lock().is_ok_and(|windows| windows.iter().any(|e|
        e.id == id && e.parked && !e.credited && std::ptr::eq(e.counters, profile.counters)))
}

pub(super) fn candidate(u: &Unit, id: u32, cfg: O3BaselineConfig, work: Work) -> bool {
    if id as usize >= u.fns.len() { return false; }
    let f = &u.fns[id as usize];
    f.is_compiled() && !f.is_o3(Ordering::Acquire) && !f.is_o3_baseline(Ordering::Acquire)
        && f.alias_of().is_none() && f.meta().build_err.is_none()
        && (cfg.min_o1_code_len..=cfg.max_o1_code_len).contains(&f.code_len)
        && match *f.key() { FnKey::Inst(d, _) => matches!(u.prog.def(d).kind, DefKind::Fn | DefKind::AssocFn),
                         FnKey::Closure(..) => true, _ => is_synthetic_inline_key(f.key()) }
        && work.wants(u, id)
}

// The private pass, named glue and shims have no count stub. Ordinary
// resident slots still require a counting or final state.
fn can_upgrade(key: &FnKey, state: u64, work: Work) -> bool {
    if matches!(work, Work::Lease) || is_synthetic_inline_key(key) { state == 0 } else { matches!(state, T_COUNTING | T_FINAL) }
}

fn lease_body(u: &Unit, id: u32) -> bool {
    let f = &u.fns[id as usize];
    let Some(r) = f.meta().rir.as_ref() else { return false };
    // No re-lowering, cross-unit profile lookup, speculative code or
    // provisional facts. The same checks guard publication after a patch.
    u.aux && !u.retired && u.tier1.is_none() && !u.immutable_dispatch() && !u.prog.has_edit_versions()
        && !f.is_patched(Ordering::Acquire) && f.patch_gen() == 0 && f.meta().spec.is_none()
        && !u.frequency_profiles.contains_key(&id) && !u.cache.as_ref().is_some_and(|c| c.is_standin_o3(id))
        && !r.naked && r.pending.is_empty() && r.withheld_noalias.is_empty() && !needs_relower(u, id, r)
        && !LINKED_PROVISIONAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
            .is_some_and(|m| m.contains_key(&(u as *const Unit as usize, id)))
}

// A producer's final Store record also carries O1 copies and the transitive
// bodies behind the root's facts. Require witnesses for each of those inputs.
unsafe fn lease_input(u: &Unit, id: u32) -> bool {
    if !valid_callee(u, id) { return false; }
    let f = &u.fns[id as usize];
    lease_body(u, id) && !f.is_building() && !f.is_inflight(Ordering::Acquire)
        && !f.is_instrumented(Ordering::Acquire) && u.verdict_clean(id) && u.o3_allowed(id)
        && f.meta().normal_rir.as_ref().is_none_or(|r| r.pending.is_empty()
            && r.withheld_noalias.is_empty() && !needs_relower(u, id, r))
}

unsafe fn available(u: &Unit, id: u32, work: Work) -> bool {
    let f = &u.fns[id as usize];
    let state = (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire);
    !f.is_unverified(Ordering::Acquire) && !f.is_building() && !f.is_inflight(Ordering::Acquire)
        && (can_upgrade(f.key(), state, work) && (if matches!(work, Work::Lease) { lease_body(u, id) } else { !pgo_busy(u, id) })
            || state == T_QUEUED && parked_profile(u, id, work))
        && u.forward_of(id).is_none() && u.o3_allowed(id) && u.verdict_clean(id)
        && !f.is_instrumented(Ordering::Acquire)
}

unsafe fn eligible(u: &Unit, id: u32, cfg: O3BaselineConfig, work: Work) -> bool {
    candidate(u, id, cfg, work) && available(u, id, work)
}

// Retain only IDs and ranking hints across interruptions. Compile and install
// both recheck the live slot, never trusting a decision from a previous slice.
struct Scan {
    compiled: u64,
    next: u32,
    end: Option<u32>,
    retry: Vec<u32>,
    skipped: BTreeSet<u32>,
    deferred: Vec<u32>,
    ranked: Vec<(u8, u64, u32, u32)>,
}

impl Scan {
    fn new(compiled: u64) -> Self {
        Self { compiled, next: 0, end: None, retry: Vec::new(), skipped: BTreeSet::new(), deferred: Vec::new(), ranked: Vec::new() }
    }

    unsafe fn resume(&mut self, up: *mut Unit, cfg: O3BaselineConfig) -> bool {
        while self.end.is_none_or(|end| self.next < end) {
            if owner::main_waiting() || !admitted(up, cfg) { return false; }
            let start = self.next;
            owner::publish(|| self.batch(&*up, cfg, || owner::main_waiting() || owner::request_waiting() || owner::may_yield()));
            if self.next == start && self.end != Some(start) { return false; }
        }
        true
    }

    /// One publish. Advance only past visited slots, including skipped and deferred ones.
    unsafe fn batch(&mut self, u: &Unit, cfg: O3BaselineConfig, waiting: impl Fn() -> bool) {
        let end = *self.end.get_or_insert_with(|| {
            if self.retry.is_empty() { u.fns.len() as u32 } else { self.retry.len() as u32 }
        });
        let stop = self.next.saturating_add(SCAN_BATCH).min(end);
        while self.next < stop && !waiting() {
            let i = self.next;
            self.next += 1;
            let id = self.retry.get(i as usize).copied().unwrap_or(i);
            if self.skipped.contains(&id) || id as usize >= u.fns.len() { continue; }
            let f = &u.fns[id as usize];
            if f.is_compiled() && !f.is_o3(Ordering::Relaxed) && f.patch_gen() == 0
                && u.cache.as_ref().is_some_and(|c| c.is_standin_o3(id))
            {
                note_linked(f);
            }
            if !candidate(u, id, cfg, Work::Idle(0)) { continue; }
            if !u.refresh_verified(id) || !available(u, id, Work::Idle(0)) {
                if PERSISTENT { self.deferred.push(id); }
                continue;
            }
            let heat = (*tier_rec(&u.slots, id).add(9)).load(Ordering::Relaxed);
            let library = u.ahead_o3_is_std(id);
            self.ranked.push((if heat != 0 { 2 } else { u8::from(!library) }, heat, f.code_len, id));
        }
    }

    fn slots(&mut self) -> Vec<u32> {
        self.ranked.sort_unstable();
        std::mem::take(&mut self.ranked).into_iter().map(|x| x.3).collect()
    }
}

unsafe fn reclaim(up: *mut Unit, installed: Option<u32>, cfg: O3BaselineConfig) {
    let parking = installed.is_none();
    let ids = {
        let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = installed { s.reclaim.push(id); }
        if !parking && s.reclaim.len() < cfg.reclaim_every as usize { return; }
        std::mem::take(&mut s.reclaim)
    };
    let old = (!ids.is_empty()).then(|| owner::publish(|| {
        let u = &mut *up;
        let active = TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        ids.into_iter().filter_map(|s| {
            let f = &mut u.fns[s as usize];
            (!f.is_building() && !f.is_inflight(Ordering::Acquire) && !active.contains(&s)
                && !u.frequency_profiles.contains_key(&s)
                && (*tier_rec(&u.slots, s).add(3)).load(Ordering::Acquire) != T_QUEUED)
                .then(|| (f.meta_mut().rir.take(), f.meta_mut().normal_rir.take(), f.meta_mut().lowering.take()))
        }).collect::<Vec<_>>()
    }));
    drop(old);
    if parking {
        // Detach only with exclusive access. Drop the solver off-owner.
        drop(owner::call_within(owner::Class::Background, 0, || {
            let u = &mut *up;
            if !u.pending_cache_records.is_empty() || owner::main_waiting() || owner::program_waiting()
                || crate::run::capture_running() || QUIT_SEEN.load(Ordering::Relaxed) { return None; }
            let _front = front_try_write()?;
            Some(u.tcx.retire_solver_cache())
        }));
        // Includes compiler_trim. Only scan the system heap when going idle.
        crate::memstat::release_unused_heap_pages();
    } else {
        crate::zone_alloc::compiler_hand_back_idle();
        crate::zone_alloc::burst_trim();
        if PERSISTENT { crate::zone_alloc::compiler_trim(); }
    }
}

pub(super) type Snap = Vec<(u32, Arc<Func>, u8)>;

/// Whether code with this frame may be cached and installed at a slot's first
/// call. The caps bound what inlining adds to a frame: a recursive caller pays
/// it at every level. A body that took in no other body has only its own
/// locals, which each of its tiers needs too.
pub(super) fn frame_fits(frame: u32, recursive: bool, inlined: bool) -> bool {
    !inlined || frame <= if recursive { TIER1_CACHE_FRAME_MAX } else { TIER1_CACHE_FRAME_MAX_FLAT }
}

pub(super) fn calls_in(b: &relax_backend::rir::Block) -> impl Iterator<Item = u32> + '_ {
    b.insts.iter().filter_map(|i| match i {
        Inst::Call(Callee::Fn(c), ..) => Some(*c), _ => None,
    })
}

// C ABI calls cannot be substituted by the Rust inliner but can recurse
// into the caller and pay for its enlarged frame at every level.
pub(super) fn calls_slot(f: &Func, slot: u32) -> bool {
    f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
        Inst::Call(Callee::Fn(c) | Callee::CFn(c, _), ..) if *c == slot))
}

// An upgrade may leave a retained body in place when the verified version
// needs fresh lowering. Never optimize or inline it without the verdict's checks.
fn needs_relower(u: &Unit, id: u32, rir: &Func) -> bool {
    rir.plain_calls || upgradable(rir) && !u.fns[id as usize].is_d3_lowered(Ordering::Relaxed)
        && u.disjoint_checks(id).is_some()
}

unsafe fn valid_callee(u: &Unit, id: u32) -> bool {
    if id as usize >= u.fns.len() { return false; }
    let f = &u.fns[id as usize];
    !f.is_unverified(Ordering::Acquire) && !f.is_patched(Ordering::Acquire) && f.meta().build_err.is_none()
        && !matches!(*f.key(), FnKey::Ctfe(_) | FnKey::Plain(_) | FnKey::Sandbox(_))
}

unsafe fn safe_callee(u: &Unit, id: u32) -> bool {
    valid_callee(u, id)
        && (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) != T_QUEUED && !pgo_busy(u, id)
}

struct Take {
    has_contracts: bool,
    root: Arc<Func>,
    ticket: TierTake,
    cfg: OptCfg,
    env: x64::Env,
    ro: Option<relax_backend::passes::RoReader>,
    loops: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>,
    copy_ver: Option<(relax_backend::rir::Sym, u64)>,
}

/// An O3 baseline's loops count only for a tier that reads the count: the
/// next O3 build of a mutable dispatch, or a pool slot's PGO window. With
/// PGO off a pool's O3 baseline is final, and rt_loop_hot only refills its
/// word, so every back edge would pay for nothing.
unsafe fn baseline_loops(u: &Unit, id: u32) -> Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)> {
    if u.immutable_dispatch() && !pgo_on(&u.session.options) { return None; }
    loop_syms(u, id)
}

pub(super) fn baseline_env(u: &Unit) -> x64::Env {
    let e = &u.env;
    x64::Env { slots: e.slots, tls_key: e.tls_key, tls_slow: e.tls_slow, resume: e.resume,
        opt_regs: true, syms: e.syms, sym_class: e.sym_class, near: e.near }
}

impl Take {
    unsafe fn capture(u: &Unit, id: u32, root: Arc<Func>, loops: Option<(relax_backend::rir::Sym, relax_backend::rir::Sym)>) -> Result<Self, Outcome> {
        Ok(Take {
            has_contracts: relax_front::item_hints::has_contracts(&u.prog),
            root, ticket: TierTake::capture(u, id).ok_or(Outcome::Deferred)?,
            cfg: u.tier1.as_ref().ok_or(Outcome::Parked)?.opt, ro: u.ro_reader(), loops, copy_ver: copy_ver(u, id),
            env: baseline_env(u),
        })
    }
}

struct Body {
    compiled: x64::Compiled,
    inlined: Vec<u32>,
    o3_inlined: Vec<u32>,
    nounwind: Vec<(u32, bool)>,
    summaries: Vec<u32>,
    digest: Arc<crate::gate::CodeDigest>,
    rules: [u32; opt::RULE_NAMES.len()],
    self_call: bool,
    kept: Vec<u32>,
}

pub(super) fn verify_precompile() -> bool {
    static RIR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(any(test, debug_assertions)) || relax_backend::rir::verify_passes_on()
        || relax_backend::verify_sem::verify_sem_on()
        || *RIR.get_or_init(|| std::env::var_os("RELAX_VERIFY_RIR").is_some_and(|v| v == "1"))
}

/// Static O3 for the resident sweep, first-code builds and the installer.
fn optimize_baseline(
    options: &crate::options::Options, id: u32, name: &str, func: Func,
    snap: &[(u32, Arc<Func>, u8)], get: &dyn Fn(u32) -> Option<(*const Func, u8)>,
    single: &dyn Fn(u32, u32) -> bool, ro: Option<relax_backend::passes::RoReader>, cfg: &OptCfg,
    policy: Tier1Opts,
) -> Result<(Func, Vec<(u32, usize)>, [u32; opt::RULE_NAMES.len()]), String> {
    let mut frequencies = |_: usize, f: &Func| {
        if options.no_block_freq { return None; }
        if relax_backend::profile::has_counts(f) {
            if let Some(freq) = relax_backend::profile::inline_freqs(f) { return Some(freq); }
        }
        Some(inline_structural_freqs(f))
    };
    let mut rules = [0; opt::RULE_NAMES.len()];
    let mut build = |f: &mut Func, nw: &dyn Fn(u32) -> bool| {
        Ok(tier1_optimize_body_with(options, f, id, name, snap, get, single, ro, cfg, nw,
            &mut frequencies, false, None, &mut rules, &INLINE_STATS, policy, None))
    };
    let (func, deps) = if policy.bounds.is_some() {
        crate::nounwind::optimize_snapshot(func, snap, &mut build)
    } else {
        crate::nounwind::QueryCx::new(snap).optimize(id, func, &mut build)
    }?;
    // Always check resident builds, and both sides of the optimizer in verification modes.
    if policy.bounds.is_none() || verify_precompile() { func.verify()?; }
    Ok((func, deps, rules))
}

/// Static O3 of one body that inlines nothing (its calls stay calls); with the bodies the
/// pipeline took in all the same.
pub(super) fn optimize_alone(options: &crate::options::Options, id: u32, name: &str, func: Func) -> Result<(Func, Vec<(u32, usize)>), String> {
    let tier = Tier1Cfg::from_options(options).ok_or("O3 disabled for target")?;
    let cfg = OptCfg { inline: false, inline_all: false, ..tier.opt };
    let (func, deps, _) = optimize_baseline(options, id, name, func, &[], &|_| None, &|_, _| false, None, &cfg, Tier1Opts::jit())?;
    Ok((func, deps))
}

/// Keep the lowering digest and the normal slot dispatch. Both backends try
/// the streaming emitter on baseline RIR and handle unsupported ops themselves.
pub(super) fn cold_cache_target(options: &crate::options::Options, mut func: Func) -> Result<Func, String> {
    baseline_rir(options, &mut func, None);
    opt::demote_invokes(&mut func, &|_| false);
    relax_backend::passes::simplify_fold_dce(&mut func, None, OptCfg::from_options(options).imm);
    func.baseline = true;
    if verify_precompile() { func.verify()?; }
    Ok(func)
}

/// RELAX_DUMP of an O3 baseline build (`dump_base`): a first build (`try_ahead`, the sweep) as
/// `.t1`, the files tier_up writes for its builds, and a precompiled cache target's as `.pre`, so
/// one dump dir holds both for a file-by-file compare (tools/run/tools/asmcmp). `.map` needs
/// `set_rir_map` before the emit; `src` renders a source position.
pub(super) fn dump_o3(base: &str, kind: &str, func: &Func, c: &relax_backend::rir::Compiled, src: &dyn Fn(u64) -> String) {
    let _ = std::fs::write(format!("{base}.{kind}.bin"), &c.code[..c.text_len as usize]);
    let slots = func.slots.iter().enumerate().map(|(i, x)| format!("{}:{}/{}", i, x.size, x.align)).collect::<Vec<_>>().join(" ");
    let _ = std::fs::write(format!("{base}.{kind}.frame"), format!("frame {} slot-area {} of {}\nslots (size/align): {}\n",
        c.frame_size, relax_backend::frame::slot_layout(func, 0, true, true).1, slot_bytes(func), slots));
    let _ = std::fs::write(format!("{base}.{kind}.rir"), func.dump());
    // offset<TAB>block<TAB>instruction (- = terminator)<TAB>source position, per emitted RIR instruction
    let mut m = String::new();
    let mut pi = 0usize;
    for &(off, b, i) in &c.rir_map {
        while pi + 1 < c.pc_map.len() && c.pc_map[pi + 1].0 <= off { pi += 1; }
        let pos = c.pc_map.get(pi).map_or(0, |x| x.1);
        let ins = if i == u32::MAX { "-".to_string() } else { i.to_string() };
        m.push_str(&format!("{:x}\t{}\t{}\t{}\n", off, b, ins, src(pos)));
    }
    let _ = std::fs::write(format!("{base}.{kind}.map"), m);
    let _ = std::fs::write(format!("{base}.{kind}.emit.rir"), &c.rir_emitted);
}

pub(super) fn optimize_cache_target(options: &crate::options::Options, id: u32, name: &str, mut func: Func,
    marked: bool, snap: &[(u32, Arc<Func>, u8)]) -> Result<(Func, Vec<u32>), String> {
    let mut cfg = Tier1Cfg::from_options(options).ok_or("O3 disabled for target")?.opt;
    cfg.inline &= !snap.is_empty();
    cfg.inline_all &= cfg.inline;
    let index = snap_index(snap);
    let get = |c| index.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    let repeated = cfg.inline && has_backedge(&func) && {
        let depths = relax_backend::regalloc::loop_depths(&func, &relax_backend::regalloc::reachable(&func));
        func.blocks.iter().enumerate().any(|(i, b)| depths[i] > 0 && calls_in(b).next().is_some())
    };
    if !repeated { func.copy_ver = None; }
    // A live O3 build starts with O1's simplified body. Do that work on
    // repeated calls and explicit inline boundaries before pricing sites.
    // Leave guarded calls for the versioned round. Every early copy
    // carries its source digest and inline context through that round.
    let raw = opt::inst_count(&func);
    if cfg.inline && (repeated || marked && !rir_insts_le(&func, 69)) {
        let mut limits = o1_inline_limits(options, name);
        limits.budget = limits.budget.min(raw + 200);
        let early = |c| index.get(&c).and_then(|&i| {
            let (_, f, attrs) = &snap[i];
            f.patch_flag.is_none().then(|| (Arc::as_ptr(f), *attrs))
        });
        opt::inline_calls(options, &mut func, id, &early, &|_| false, &limits);
        opt_pipeline(options, &mut func, None, &cfg, true, false, &|_| false);
        relax_backend::passes::renumber_rpo(&mut func);
    } else if cfg.inline {
        opt_pipeline(options, &mut func, None, &cfg, true, false, &|_| false);
    }
    let bounds = precompile_bounds(&func, raw, repeated, &get);

    let policy = Tier1Opts { lto: false, cold_tiny: false, shared_prep: false, bounds: Some(bounds) };
    let (func, deps, _) = optimize_baseline(options, id, name, func, snap, &get, &|_, _| false, None, &cfg, policy)?;
    let mut inlined = deps.into_iter().map(|(slot, _)| slot).chain(func.inl_slots.iter().copied()).collect::<Vec<_>>();
    inlined.sort_unstable();
    inlined.dedup();
    Ok((func, inlined))
}

/// How far a precompiled body may grow, free copies included. The early round has already grown
/// `func` from `raw` instructions. A loop's room follows the raw size, so that growth neither
/// compounds nor makes a small loop dense.
fn precompile_bounds(func: &Func, raw: usize, repeated: bool, get: &dyn Fn(u32) -> Option<(*const Func, u8)>) -> opt::InlineBounds {
    let n = opt::inst_count(func);
    let mut sites = 0;
    let mut always = 0;
    if repeated && n.min(raw) >= 1000 {
        let depths = relax_backend::regalloc::loop_depths(func, &relax_backend::regalloc::reachable(func));
        for (i, b) in func.blocks.iter().enumerate() {
            for c in calls_in(b) {
                if let Some((_, attrs)) = get(c) {
                    if depths[i] > 0 { sites += 1; }
                    if attrs & opt::ATTR_ALWAYS != 0 { always += 1; }
                }
            }
        }
    }
    if sites >= 60 || sites >= 12 && always >= 6 {
        return opt::InlineBounds { depth: 9, insts: n + (5 * n).min(30_000), dense: true };
    }
    // Straight-line glue of a few instructions rarely gains from a deep copy.
    let growth = if !repeated && n <= opt::INLINE_FREE_INSTS { 60 }
        else { (2 * if repeated { n.min(raw) } else { n } + 200).min(n.max(4000)) };
    opt::InlineBounds { depth: usize::MAX, insts: n + growth, dense: false }
}

unsafe fn compile(up: *mut Unit, id: u32, cfg: O3BaselineConfig, work: Work) -> Outcome {
    checkpoint();
    if matches!(work, Work::Walk | Work::Selected) && !materialize_tier_root(up, id) { return Outcome::Deferred; }
    let Some((front, needs_front, need_rir, name)) = owner::publish(|| {
        let u = &*up;
        // The verifier can finish after a lower-tier install. Clear a stale
        // flag here only when its matching verdict is clean.
        if !candidate(u, id, cfg, work) || !u.refresh_verified(id) || !available(u, id, work) { return None; }
        let f = &u.fns[id as usize];
        let missing = f.meta().rir.is_none();
        let need_rir = missing || f.meta().rir.as_ref().is_some_and(|r| upgradable(r));
        let needs_front = !is_synthetic_inline_key(f.key()) && (missing || (need_rir && f.meta().lowering.is_none()));
        let (needs_front, front) = refront_settled(up, id, needs_front);
        Some((front, needs_front, need_rir, f.name().to_string()))
    }) else { return Outcome::Deferred };
    let _label = crate::postframe::ActiveLabelGuard::enter(1, &name);
    if need_rir {
        let _front_site = FrontSite::enter(7);
        if needs_front {
            let _ = prefront_slot(&front, id);
        }
        build_off_owner(up, &[(id, RirMode::Normal)]);
    }
    checkpoint();
    let take = owner::publish(|| {
        let u = &*up;
        if !eligible(u, id, cfg, work) { return Err(Outcome::Deferred); }
        let root = u.fns[id as usize].meta().rir.as_ref().ok_or(Outcome::Parked)?.clone();
        if needs_relower(u, id, &root) || root.naked || !root.pending.is_empty() { return Err(Outcome::Parked); }
        Take::capture(u, id, root, baseline_loops(u, id))
    });
    let take = match take { Ok(take) => take, Err(outcome) => return outcome };
    let mut snap = Snap::new();
    let mut singles = HashMap::new();
    let mut seen = std::collections::HashSet::from([id]);
    let mut round = vec![(id, take.root.clone())];
    for _ in 0..2 {
        let mut next = Vec::new();
        // Inspect the immutable IR off-owner. Each publish takes at most the remaining snapshot capacity.
        let mut candidates = Vec::new();
        for (parent, rir) in &round {
            for c in rir.blocks.iter().flat_map(calls_in) {
                if seen.insert(c) { candidates.push((*parent, c)); }
                if candidates.len() + snap.len() == O3_BASELINE_INLINE_CAP { break; }
            }
            if candidates.len() + snap.len() == O3_BASELINE_INLINE_CAP { break; }
        }
        if candidates.is_empty() { break; }
        owner::publish(|| {
            let u = &*up;
            for (parent, c) in candidates {
                if !safe_callee(u, c) { continue; }
                let Some(r) = inline_body(&u.fns[c as usize]) else { continue };
                let Ok(attrs) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, take.cfg.inline_all, true, false) else { continue };
                if needs_relower(u, c, r) || !r.pending.is_empty() || attrs & opt::ATTR_ALWAYS == 0 && opt::inst_count(r) > opt::INLINE_HINT_INSTS { continue; }
                if u.single_ref(c) && !u.recursive_fn(c) { singles.insert(c, parent); }
                next.push((c, r.clone()));
                snap.push((c, r.clone(), body_attrs(&u.prog, &u.tcx, &u.fns, c, r, attrs)));
            }
        });
        if next.is_empty() || snap.len() == O3_BASELINE_INLINE_CAP { break; }
        round = next;
    }
    let body = match build_body(up, id, &name, &take, &snap, &singles, None) {
        Ok(body) => body, Err(outcome) => return outcome,
    };
    checkpoint();
    prebuild_callees(up, &body.compiled.relocs, &[]);
    let rt = realtime_before_install(up, id, &body.compiled.relocs);
    if rt.cut { return Outcome::Deferred; }
    checkpoint();
    owner::publish(|| {
        if !admitted_for(up, cfg, work) { return Outcome::Deferred; }
        install_body(&mut *up, id, cfg, work, take.ticket, body)
    })
}

impl Body {
    fn promote(&self, u: &mut Unit, id: u32, ticket: TierTake, rearm: bool) -> Result<u64, String> {
        self.register_deps(u, id);
        let c = &self.compiled;
        u.promote_pool_o3(id, ticket, &c.code, &c.relocs, &c.pc_map, c.used_features,
            &self.inlined, &self.nounwind, &self.digest, 0, rearm)
    }

    fn register_deps(&self, u: &mut Unit, id: u32) {
        note_body_deps(u, id, self.inlined.iter().copied());
        u.fact_deps.record_inlined(id, self.inlined.iter().copied());
        u.fact_deps.record_nounwind(id, self.nounwind.iter().filter(|x| x.1).map(|x| x.0));
        u.fact_deps.record_ip_summary(id, self.summaries.iter().copied());
        note_body_deps(u, id, self.summaries.iter().copied());
        for &callee in &self.inlined {
            if callee != id { note_inlined_copy(u, callee, id); }
        }
    }
}

unsafe fn build_body(up: *mut Unit, id: u32, name: &str, take: &Take, snap: &Snap, singles: &HashMap<u32, u32>,
    missing: Option<&std::collections::HashSet<u32>>) -> Result<Body, Outcome> {
    let session = unit_session(up);
    let options = &session.options;
    let private = (*up).aux;
    let (summaries, mut summary_deps, _) = if private || relax_backend::stats::opt_off(options, "-ipsummary") {
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        collect_ip_summaries(up, &ip_summary_asks(&take.root, snap))
    };
    let nocapture = if missing.is_none() || relax_backend::stats::opt_off(options, "-o3nocap") {
        Vec::new()
    } else {
        let asks = o3_nocapture_asks(&take.root, snap);
        if asks.is_empty() { Vec::new() } else { owner::publish(|| o3_nocapture_facts(up, id, &asks).0) }
    };
    let index = snap_index(snap);
    let get = |c| index.get(&c).map(|&i| (Arc::as_ptr(&snap[i].1), snap[i].2));
    let single = |parent, c| singles.get(&c) == Some(&parent);
    let contract_root = if take.has_contracts && take.cfg.inline && take.cfg.fold && missing.is_none() {
        contracts::specialize(up, options, id, &take.root, snap, &mut summary_deps, take.ticket.epoch)
    } else { None };
    let mut cfg_opt = take.cfg;
    let mut retried = false;
    let body = loop {
        checkpoint();
        // Only this function's optimizer and backend may unwind at the lower-layer hooks.
        let _passes = BASELINE_WORKER.get().map(|w| crate::zone_alloc::watch_passes(w.burst_limit, checkpoint));
        let _arena = crate::zone_alloc::job("O3Baseline", session.runtime.burst_arena);
        let mut func = contract_root.as_ref().filter(|_| !retried).unwrap_or(&take.root).clone();
        func.copy_ver = take.copy_ver;
        for fact in &nocapture {
            if !func.nocapture.contains(fact) { func.nocapture.push(fact.clone()); }
        }
        if !summaries.is_empty() { func.call_summaries.clone_from(&summaries); }
        checkpoint();
        let policy = Tier1Opts { shared_prep: !private, ..Tier1Opts::jit() };
        let optimized = optimize_baseline(options, id, name, func, snap, &get, &single, take.ro, &cfg_opt, policy);
        checkpoint();
        let Ok((func, deps, rules)) = optimized else { return Err(Outcome::Parked) };
        if private && (upgradable(&func) || !func.pending.is_empty()) { return Err(Outcome::Deferred); }
        let mut o3_inlined: Vec<_> = deps.into_iter().map(|(c, _)| c).collect();
        o3_inlined.sort_unstable();
        o3_inlined.dedup();
        let mut inlined: Vec<_> = o3_inlined.iter().copied().chain(func.inl_slots.iter().copied()).collect();
        inlined.sort_unstable();
        inlined.dedup();
        let cg = with_loop_counters(std::borrow::Cow::Borrowed(&func), take.loops);
        let freq = (!options.no_block_freq).then(|| inline_structural_freqs(&cg));
        let dump = if private { None } else { dump_base(name) };
        if dump.is_some() { x64::set_rir_map(true); }
        let compiled = compile_for_slots(options, &cg, &take.env, freq.as_deref());
        checkpoint();
        let Ok(compiled) = compiled else { return Err(Outcome::Parked) };
        if let Some(base) = dump {
            // (a debug dump: the program's files, read off the unit, as tier_up's)
            dump_o3(&base, "t1", &cg, &compiled, &|pos| (&*up).pos_str(relax_backend::rir::pos_file(pos), pos as u32));
        }
        let self_call = calls_slot(&func, id);
        if !frame_fits(compiled.frame_size, self_call || inlined.contains(&id), !inlined.is_empty()) {
            if retried { return Err(Outcome::Parked); }
            retried = true;
            cfg_opt = OptCfg { inline: false, inline_all: false, ..cfg_opt };
            continue;
        }
        if missing.is_some() {
            code_sig(id, &func, &compiled.code, compiled.alloc_sig, true);
            note_frame(id, compiled.frame_size, slot_bytes(&func), true);
        }
        let kept = crate::zone_alloc::copy_out(|| {
            let Some(missing) = missing.filter(|m| !m.is_empty()) else { return Vec::new() };
            let mut kept: Vec<_> = func.blocks.iter()
                .filter(|b| !matches!(b.term, relax_backend::rir::Term::Unreachable | relax_backend::rir::Term::Resume))
                .flat_map(|b| &b.insts).filter_map(|i| match i {
                    Inst::Call(Callee::Fn(c), ..) if missing.contains(c) => Some(*c), _ => None,
                }).collect();
            kept.sort_unstable();
            kept.dedup();
            kept
        });
        // Each source position covers the range to the next change. Keep debug
        // and inline payloads intact, including consecutive equal words.
        let mut compiled = compiled;
        compiled.pc_map.dedup_by(|a, b| a.0 < relax_backend::dbgloc::PC_VARS && a.1 == b.1);
        let compiled = copied_out(compiled);
        let (inlined, o3_inlined, nounwind, digest) = crate::zone_alloc::copy_out(|| {
            (inlined.clone(), o3_inlined.clone(), func.nounwind_inputs.clone(), crate::gate::of_func(&func))
        });
        break Body { compiled, inlined, o3_inlined, nounwind, summaries: summary_deps, digest, rules, self_call, kept };
    };
    Ok(body)
}

unsafe fn fresh(u: &Unit, id: u32) -> bool {
    let f = &u.fns[id as usize];
    !f.is_compiled() && !f.is_inflight(Ordering::Acquire) && !f.is_building()
        && !f.is_o3(Ordering::Acquire) && f.patch_gen() == 0 && valid_callee(u, id)
        && f.alias_of().is_none() && u.forward_of(id).is_none() && !u.ahead_o3_never(id)
        && !u.lean_now() && !u.code_lean() && u.o3_allowed(id) && u.verdict_clean(id)
        && !f.is_instrumented(Ordering::Acquire) && !inspect_o3_on()
        && u.profile_of(id).is_none() && (*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire) == 0
        && RELOADING.load(Ordering::Acquire) == 0 && !PATCH_OPEN.load(Ordering::SeqCst)
}

/// The first install has no hot call sites. Snapshot the ready graph and
/// lower missing local or explicitly requested inline candidates one level
/// at a time. Leave dependencies that need fresh verdicts to compile_tier1.
unsafe fn ahead_snapshot(up: *mut Unit, id: u32, take: &Take, pool: bool, owner_ns: &Cell<u64>)
    -> Option<(O3Assembled, std::collections::HashSet<u32>)> {
    let session = unit_session(up);
    let options = &session.options;
    let mut seen = std::collections::HashSet::from([id]);
    let mut callees = Vec::new();
    for i in take.root.blocks.iter().flat_map(|b| &b.insts) {
        if let Inst::Call(Callee::Fn(c), ..) | Inst::FnAddr(_, c) = i {
            if seen.insert(*c) { callees.push(*c); }
        }
    }
    let mut views = HashMap::new();
    let mut missing = std::collections::HashSet::new();
    let mut frontier = callees.clone();
    let inline_all = take.cfg.inline_all;
    // Match the tier-one inliner's graph depth in compile_tier1_body.
    const LEVELS: usize = 16;
    for level in 0..LEVELS {
        if frontier.is_empty() { break; }
        let mut read = |ids: &[u32], required: bool| {
            let mut wanted = Vec::new();
            let mut todo = ids.iter();
            while !todo.as_slice().is_empty() {
                owner::publish(|| {
                    let t = cpu_ns();
                    let u = &*up;
                    for &c in todo.by_ref() {
                        let f = &u.fns[c as usize];
                        let v = o3_view(u, c, pool.then_some(id));
                        if let Some(r) = &v.rir {
                            if !valid_callee(u, c) || needs_relower(u, c, r) || !r.pending.is_empty() { return None; }
                        } else if required {
                            return None;
                        } else if let Ok(attrs) = callee_attrs(&u.sandbox, &u.prog, &u.tcx, &u.fns, u.core_crate, c, inline_all, true, false) {
                            // callee_attrs also gives unannotated bodies the O3 pricing hint.
                            let local = level == 0 && slot_crate(&u.prog, &u.fns, id) == slot_crate(&u.prog, &u.fns, c);
                            let hinted = matches!(*f.key(), FnKey::Inst(d, _) if inline_attrs(&u.prog, d) & opt::ATTR_HINT != 0);
                            if f.is_building() { return None; }
                            if attrs & opt::ATTR_ALWAYS != 0 || (local || hinted) && inline_source_wanted(u, c, true) {
                                if !valid_callee(u, c) || !splits_off_owner(u, c, false) { return None; }
                                wanted.push((c, RirMode::Baseline));
                            } else {
                                missing.insert(c);
                            }
                        }
                        views.insert(c, v);
                        if owner::may_yield() || owner::main_waiting() { break; }
                    }
                    owner_ns.set(owner_ns.get() + cpu_ns() - t);
                    Some(())
                })?;
            }
            Some(wanted)
        };
        let wanted = read(&frontier, false)?;
        if !wanted.is_empty() {
            build_off_owner(up, &wanted);
            let ids: Vec<_> = wanted.iter().map(|&(c, _)| c).collect();
            read(&ids, true)?;
        }
        if level + 1 == LEVELS { break; }
        let front = front_read("O3 first level");
        frontier = o3_next_level(up, front.unit(up), options, id, inline_all, &frontier, &views, &mut callees, &mut seen);
    }
    let mut a = {
        let front = front_read("O3 first snapshot");
        o3_assemble(up, front.unit(up), id, &take.root, &callees, &views, inline_all)
    };
    if a.root_unverified || !a.unverified_in.is_empty() || !a.unverified_left.is_empty() { return None; }
    if !a.snap.is_empty() {
        owner::publish(|| {
            let t = cpu_ns();
            o3_assemble_owner(up, options, &mut a);
            owner_ns.set(owner_ns.get() + cpu_ns() - t);
        });
    }
    if !a.snap_counts.is_empty() {
        let index = snap_index(&a.snap);
        for (c, cc) in &a.snap_counts {
            let r = &mut a.snap[index[c]].1;
            *r = counted_body(*c, r, cc);
        }
    }
    Some((a, missing))
}

unsafe fn install_first(u: &mut Unit, id: u32, take: &Take, body: &Body, owner_ns: u64, free_ns: u64) -> bool {
    let ticket = take.ticket;
    let c = &body.compiled;
    let len = relax_backend::rir::split_unwind_info(&c.code).code_len;
    u.stats.tier1_locked_ns += owner_ns;
    u.stats.tier1_free_ns += free_ns;
    if ticket.pin(u, id, &u.hydrate).is_err() || !u.immutable_dispatch() || !fresh(u, id)
        || !u.fns[id as usize].meta().rir.as_ref().is_some_and(|r| Arc::ptr_eq(r, &take.root))
        || !body.inlined.iter().chain(&body.summaries).chain(body.nounwind.iter().filter(|x| x.1).map(|x| &x.0))
            .all(|&c| valid_callee(u, c))
        || !u.link_check(&c.code[..len], &c.relocs)
        || crate::invalid::group_of(u, id, 0, &body.inlined).is_some_and(|g| crate::invalid::is_dead(u, g)) {
        return false;
    }
    u.finish_link_walk();
    for &callee in &body.kept {
        let f = &u.fns[callee as usize];
        if f.is_unverified(Ordering::Relaxed) || f.meta().rir.is_some() || f.is_building() { return false; }
        if !f.is_compiled() && !f.is_ran_before(Ordering::Relaxed) {
            crate::zone_alloc::kept_with(|| {
                let users = u.kept_users.entry(callee).or_default();
                if !users.contains(&id) { users.push(id); }
            });
        }
    }
    u.record_unverified_inlines(id, &[]);
    if !u.aux { crate::harness::reach::note(id, body.inlined.iter().copied()); }
    let Ok(at) = body.promote(u, id, ticket, false) else { return false };
    u.stats.tier1_installed += 1;
    u.stats.tier1_code_bytes += c.code.len() as u64;
    for (n, t) in u.stats.inline_rules.iter_mut().zip(body.rules) { *n += t; }
    TIER1_INSTALLS.fetch_add(1, Ordering::Relaxed);
    busy::note(busy::O3);
    crate::boot_stats::o3_installed(id, u.aux, c.code.len());
    crate::inspect::tierlog::note(id, crate::inspect::tierlog::ev::O3_INSTALLED, 0, free_ns, at);
    bail_done(u, id);
    true
}

/// Use the sweep's O3 optimizer and backend for a fresh slot. A caller with a
/// profile, custom inline policy or incomplete inputs uses the full tier path.
pub(super) unsafe fn try_ahead(up: *mut Unit, id: u32, pool: bool) -> bool {
    let session = unit_session(up);
    let options = &session.options;
    if enabled() || export_o3_mode() || outline_requested(options) || reloc_sig_on()
        || std::env::var_os("RELAX_LOOP_TRACE").is_some() {
        return false;
    }
    let _regular = pool.then(|| Counted::on(&(&*up).tier_regular_active));
    let t0 = cpu_ns();
    let owner_ns = Cell::new(0);
    let Some((take, name, _pin)) = owner::publish(|| {
        let start = cpu_ns();
        let u = &*up;
        let tier = u.tier1.as_ref()?;
        if tier.noinl.is_some() || tier.noinl_callee.is_some() || !fresh(u, id) || pgo_busy(u, id)
            || u.hydrate.pool_bridge().is_some() && !u.hydrate.is_ready() || relax_level(u, id) >= 3 { return None; }
        let f = &u.fns[id as usize];
        let root = f.meta().rir.as_ref()?;
        if root.naked || needs_relower(u, id, root) || !root.pending.is_empty() || !root.withheld_noalias.is_empty()
            || root.hints.contains(relax_base::hints::RelaxHints::DEVIRT) || !u.devirt_plan(id, root).is_empty() { return None; }
        let name = f.name().to_string();
        let take = Take::capture(u, id, root.clone(), None).ok()?;
        TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(id);
        owner_ns.set(cpu_ns() - start);
        Some((take, name, TierActive(id)))
    }) else { return false };
    if relax_codegen::interp::selected(&name) || relax_codegen::native::outline_whole(&name) { return false; }
    let _label = crate::postframe::ActiveLabelGuard::enter(2, &name);
    let _cost = relax_codegen::fncost::Record::new(id, 1, "O3");
    let mut measure = tier1_stats_on().then(|| Tier1Measure::new(t0));
    let Some((a, missing)) = ahead_snapshot(up, id, &take, pool, &owner_ns) else { return false };
    let t1 = cpu_ns();
    if let Some(m) = &mut measure { m.phase(1, t1); }
    let Ok(body) = build_body(up, id, &name, &take, &a.snap, &a.singles, Some(&missing)) else { return false };
    let t2 = cpu_ns();
    if let Some(m) = &mut measure { m.phase(2, t2); }
    let ticket = take.ticket;
    let installed = if pool {
        let owner_ns = owner_ns.get();
        owner::publish(|| install_first(&mut *up, id, &take, &body, owner_ns, t2 - t1))
    } else {
        let c = body.compiled;
        ahead_o3_enqueue_standin(up, PendingStandin {
            id, version: ticket.version, epoch: ticket.epoch, code: c.code, map: c.pc_map, relocs: c.relocs,
            used_features: c.used_features, inlined: body.inlined, nounwind_used: body.nounwind,
            frame_size: c.frame_size, self_call: body.self_call, digest: body.digest, ip_summary_deps: body.summaries,
            owner_ns: owner_ns.get(), free_ns: t2 - t1, enqueued_ns: wall_ns(),
        }, false);
        true
    };
    if let Some(m) = &mut measure { m.installed = installed; }
    installed
}

struct TierClaim<'a>(&'a AtomicU64, u64);
impl Drop for TierClaim<'_> {
    fn drop(&mut self) { self.0.store(self.1, Ordering::SeqCst); }
}

unsafe fn install_body(u: &mut Unit, id: u32, cfg: O3BaselineConfig, work: Work, ticket: TierTake, body: Body) -> Outcome {
    let c = &body.compiled;
    let len = relax_backend::rir::split_unwind_info(&c.code).code_len;
    let private = matches!(work, Work::Lease);
    if ticket.pin(u, id, &u.hydrate).is_err() || RELOADING.load(Ordering::Acquire) != 0 || u.code_lean()
        || !eligible(u, id, cfg, work)
        || private && !body.o3_inlined.is_empty()
        || !body.inlined.iter().all(|&c| c == id || if private { lease_input(u, c) } else { valid_callee(u, c) })
        || !body.o3_inlined.iter().all(|&c| c == id || safe_callee(u, c)) {
        return Outcome::Deferred;
    }
    let used = if private { u.stats.tier1_code_bytes } else { O3B_CODE_BYTES.load(Ordering::Relaxed) };
    if used.saturating_add(len as u64) > cfg.max_code_bytes
        || !u.link_check(&c.code[..len], &c.relocs)
        || crate::invalid::group_of(u, id, 0, &body.inlined).is_some_and(|g| crate::invalid::is_dead(u, g)) {
        return Outcome::Parked;
    }
    let rec = tier_rec(&u.slots, id);
    let st = (*rec.add(3)).load(Ordering::SeqCst);
    if st == T_QUEUED && parked_profile(u, id, work) {
        if c.used_features & relax_backend::rir::IrFeature::ContractBounds.bit() != 0 { return Outcome::Deferred; }
        let gate = u.hydrate.clone();
        let Ok(_source) = ticket.pin(u, id, &gate) else { return Outcome::Deferred };
        let Some(record) = u.cache.as_ref().and_then(|cache| cache.defer_record_o3_baseline(
            u, id, &c.code, &c.relocs, &c.pc_map, c.used_features, &body.inlined, &body.nounwind, body.digest))
            else { return Outcome::Deferred };
        u.defer_cache_record(record.with_summaries(u, &body.summaries));
        return Outcome::Recorded;
    }
    if !can_upgrade(u.fns[id as usize].key(), st, work) { return Outcome::Deferred; }
    // Exclude queue_counting and settle_unfinal until the entry and tier record agree.
    let mut claim = if matches!(st, T_COUNTING | T_FINAL) {
        if (*rec.add(3)).compare_exchange(st, T_REARMING, Ordering::SeqCst, Ordering::SeqCst).is_err() { return Outcome::Deferred; }
        Some(TierClaim(&*rec.add(3), st))
    } else { None };
    let old = u.fns[id as usize].code;
    let _kind = code_as(CodeKind::new(tier::O3, origin::O3_BASELINE));
    let pool = u.immutable_dispatch();
    let armed = if pool { claim.is_some() && pgo_on(&u.session.options) } else { st == T_COUNTING };
    let installed = if pool {
        body.promote(u, id, ticket, armed)
    } else if st == T_COUNTING {
        u.install_with_rearm(id, c)
    } else {
        u.install(id, &c.code, &c.relocs, c.pc_map.clone(), 0)
    };
    let Ok(a) = installed else { return Outcome::Parked };
    if a == old { return Outcome::Parked; }
    if pool {
        if let Some(claim) = &mut claim { claim.1 = if armed { T_COUNTING } else { 0 }; }
        if st == T_FINAL { FINAL_SLOTS.fetch_sub(1, Ordering::Relaxed); }
    } else if st == T_FINAL {
        (*rec.add(2)).store(0, Ordering::Release);
        (*rec.add(1)).store(a, Ordering::Release);
        (*rec.add(5)).update(Ordering::AcqRel, Ordering::Acquire, |v| (v & !CODE_BYTES) | u64::from(u.fns[id as usize].code_len));
    }
    drop(claim);
    if armed {
        crate::inspect::tierlog::note_arm(id, crate::inspect::tierlog::ARM_REARM, a);
    }
    if !pool {
        body.register_deps(u, id);
        let mut table = u.code.write().unwrap_or_else(|e| e.into_inner());
        table.note_inlined(a, &body.inlined);
        table.note_digest(a, Some(body.digest.clone()), crate::gate::DigestOrigin::O3);
    }
    u.fns[id as usize].set_base_code(false, Ordering::Relaxed);
    u.fns[id as usize].set_o3_baseline(true, Ordering::Release);
    // (build_body keeps only a frame that fits: frame_fits)
    if !pool && !inspect_o3_on() && c.used_features & relax_backend::rir::IrFeature::ContractBounds.bit() == 0 {
        let record = u.cache.as_ref().and_then(|cache| {
            if private {
                // Only a trusted producer can record. Static O3 is its final
                // tier. No PGO window, missing body or provisional stand-in.
                if !cache.is_lease_producer() || !body.kept.is_empty() || !lease_input(u, id) { return None; }
                cache.defer_record_o3(u, id, &c.code, &c.relocs, &c.pc_map, c.used_features,
                    &body.inlined, &body.nounwind, body.digest)
                    .filter(|p| p.lease_inputs_verified(|slot| lease_input(u, slot)))
            } else {
                cache.defer_record_o3_baseline(u, id, &c.code, &c.relocs, &c.pc_map, c.used_features,
                    &body.inlined, &body.nounwind, body.digest)
            }
        });
        if let Some(record) = record {
            u.defer_cache_record(record);
        }
    }
    if private {
        u.stats.tier1_code_bytes += len as u64;
    } else {
        O3B_CODE_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        O3_BASELINE_INSTALLED.fetch_add(1, Ordering::Relaxed);
        if !pool { jit_obs().inc_tier_promotions(1); }
    }
    Outcome::Installed
}

pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&ENABLED, AtomicBool::new(false));
    reset(&MIN_FREE_RAM, AtomicU64::new(256 << 20));
    reset(&UI_BUSY, AtomicPtr::new(std::ptr::null_mut()));
    reset(&FREE_RAM, AtomicPtr::new(std::ptr::null_mut()));
    reset(&O3_BASELINE_INSTALLED, AtomicU32::new(0));
    reset(&O3_BASELINE_ELIGIBLE, AtomicU32::new(0));
    reset(&O3B_ACTIVE, AtomicU8::new(0));
    reset(&IDLE_EPOCH, AtomicU64::new(0));
    reset(&O3B_CODE_BYTES, AtomicU64::new(0));
    reset(&SWEEP, Mutex::new(Sweep::default()));
    reset(&WAKE, Condvar::new());
    BASELINE_WORKER.set(None);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn scalar_cache_target_min_keeps_the_nan_proof() {
        isolated_test!(scalar_cache_target_min_keeps_the_nan_proof);
        use relax_backend::rir::{Cls, FOp, Inst, Term};
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        for (constant, expected) in [(true, FOp::MinLt), (false, FOp::Min)] {
            let mut f = Func::new("minimum".into(), 0);
            let x = f.vreg(Cls::F64);
            let y = f.vreg(Cls::F64);
            let d = f.vreg(Cls::F64);
            f.params.push(x);
            f.rets.push(Cls::F64);
            f.block();
            if constant { f.blocks[0].insts.push(Inst::Fconst(y, 1.0f64.to_bits(), true)); }
            else { f.params.push(y); }
            f.blocks[0].insts.push(Inst::FBin(FOp::Min, true, d, x, y));
            f.blocks[0].pos.resize(if constant { 2 } else { 1 }, 0);
            f.blocks[0].term = Term::Ret(vec![d]);
            let (bounded, _) = optimize_cache_target(&opts, 0, "minimum", f.clone(), false, &[]).unwrap();
            let (full, _) = optimize_alone(&opts, 0, "minimum", f).unwrap();
            for body in [bounded, full] {
                assert!(body.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
                    Inst::FBin(op, true, ..) if *op == expected)));
            }
        }
    }

    /// `x = f(x)` for each callee, `per` calls of one after another; in a loop when `looped`.
    fn caller(callees: &[u32], per: usize, looped: bool) -> Func {
        use relax_backend::rir::{Callee, Cls, IOp, Inst, Term, I64};
        let mut f = Func::new("caller".into(), 0);
        let (x, n, p) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![x, n, p];
        f.rets.push(Cls::I);
        for _ in 0..3 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        for &c in callees {
            f.blocks[1].insts.extend(vec![Inst::Call(Callee::Fn(c), vec![x, p], vec![x]); per]);
        }
        f.blocks[1].insts.push(Inst::IBinI(IOp::Sub, I64, n, n, 1));
        f.blocks[1].term = Term::Branch(n, if looped { 1 } else { 2 }, 2);
        f.blocks[2].term = Term::Ret(vec![x]);
        for b in &mut f.blocks { b.pos = vec![0; b.insts.len()]; }
        f
    }

    /// `work` instructions no pass removes; one that writes also stores through its second parameter.
    fn worker(work: usize, writes: bool, calls: Option<u32>) -> Arc<Func> {
        use relax_backend::rir::{Callee, Cls, IOp, Inst, Mem, Term, I64};
        let mut f = Func::new("worker".into(), 0);
        let (x, p) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![x, p];
        f.rets.push(Cls::I);
        f.block();
        let b = &mut f.blocks[0];
        b.insts = (0..work).map(|k| Inst::IBinI(if k % 2 == 0 { IOp::Mul } else { IOp::Xor }, I64, x, x, 2 * k as i64 + 3)).collect();
        if writes { b.insts.push(Inst::Store(Mem::Int(8, false), p, 0, x)); }
        if let Some(c) = calls { b.insts.push(Inst::Call(Callee::Fn(c), vec![x, p], vec![x])); }
        b.pos = vec![0; b.insts.len()];
        b.term = Term::Ret(vec![x]);
        Arc::new(f)
    }

    /// A loop's room and its dense policy follow its size before the early round.
    #[test]
    fn precompile_room_follows_the_raw_size_of_a_loop() {
        let body = worker(1, false, None);
        let bounds = |sites: usize, pad: usize, raw: usize, looped: bool, attrs: u8| {
            let mut f = caller(&[1], sites, looped);
            f.blocks[0].insts = vec![relax_backend::rir::Inst::Iconst(f.params[0], 1); pad];
            f.blocks[0].pos = vec![0; pad];
            let n = opt::inst_count(&f);
            let b = precompile_bounds(&f, raw.min(n), looped, &|_| Some((Arc::as_ptr(&body), attrs)));
            (b.depth, b.insts - n, b.dense, n)
        };
        let deep = usize::MAX;
        // Sixty sites are dense in a loop that was large by itself, not in one the early round grew.
        let (.., n) = bounds(60, 1200, deep, true, 0);
        assert_eq!(bounds(60, 1200, deep, true, 0), (9, 5 * n, true, n));
        assert_eq!(bounds(60, 1200, 1000, true, 0), (9, 5 * n, true, n));
        assert_eq!(bounds(60, 1200, 999, true, 0), (deep, 2 * 999 + 200, false, n));
        assert_eq!(bounds(60, 1200, 300, true, 0), (deep, 2 * 300 + 200, false, n));
        assert!(bounds(12, 1200, deep, true, opt::ATTR_ALWAYS).2 && !bounds(12, 1200, deep, true, 0).2);
        assert_eq!(bounds(60, 9000, deep, true, 0).1, 30_000);
        // The other bodies, by their simplified size
        let (.., n) = bounds(1, 100, deep, false, 0);
        assert_eq!(bounds(1, 100, 10, false, 0), (deep, 2 * n + 200, false, n));
        assert_eq!(bounds(1, 3000, 10, false, 0).1, 4000);
        assert_eq!(bounds(1, 0, deep, false, 0).1, 60);
        assert_eq!(bounds(1, 0, deep, true, 0).3, bounds(1, 0, deep, false, 0).3);
        assert!(bounds(1, 0, deep, true, 0).1 > 200, "a tiny loop keeps its room");
    }

    /// The early round and the bounded one share a loop's growth instead of multiplying it.
    #[test]
    fn precompiled_loop_growth_does_not_compound() {
        use relax_backend::rir::{Callee, Inst};
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let snap = vec![(1, worker(24, true, None), opt::ATTR_ALWAYS)];
        let root = caller(&[1], 100, true);
        let raw = opt::inst_count(&root);
        let (f, inlined) = optimize_cache_target(&opts, 0, "caller", root, false, &snap).unwrap();
        assert_eq!(inlined, [1]);
        let n = opt::inst_count(&f);
        // The early round adds up to raw + 200, the bounded one 2 * raw + 200, and some moves stay.
        assert!(n > 2 * raw && n < 5 * raw + 400, "{raw} -> {n}");
        assert!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(Callee::Fn(1), ..))));
    }

    /// A reload is certified against the bodies copied and the unwind answers read. Nothing else of
    /// a callee that stayed a call may reach the code, however deep the snapshot offered it.
    #[test]
    fn precompile_reads_only_certified_facts_of_kept_callees() {
        let opts = crate::options::Options { tier1: true, target: "x86_64-unknown-linux-gnu".into(), ..Default::default() };
        let small = worker(4, false, Some(3));
        let build = |kept: Arc<Func>| {
            let snap = vec![(1, small.clone(), 0), (2, kept.clone(), 0), (3, kept, 0)];
            let (f, inlined) = optimize_cache_target(&opts, 0, "caller", caller(&[1, 2], 1, true), false, &snap).unwrap();
            assert_eq!(inlined, [1], "the wrapper alone is copied");
            for id in [2, 3] { assert!(calls_slot(&f, id)); }
            f
        };
        let (pure, writes, unwinds) = (build(worker(700, false, None)), build(worker(900, true, None)), build(worker(700, false, Some(9))));
        assert_eq!(pure.dump(), writes.dump());
        assert_eq!(pure.nounwind_inputs, writes.nounwind_inputs);
        assert_eq!(pure.nounwind_inputs, [(2, true), (3, true)]);
        assert!(unwinds.nounwind_inputs.iter().any(|x| !x.1), "the unwinding answer is certified");
    }

    /// One build's dump: its code, frame, RIR, offset map (each emitted instruction's source
    /// position: the last one at or before its offset) and emitted RIR, under its kind's suffix.
    #[test]
    fn dump_o3_writes_one_file_set_per_kind() {
        use relax_backend::rir::{Cls, Compiled, IrFeature, Term};
        let mut f = Func::new("dumped".into(), 0);
        let x = f.vreg(Cls::I);
        f.params.push(x);
        f.rets.push(Cls::I);
        f.block();
        f.blocks[0].term = Term::Ret(vec![x]);
        let c = Compiled { used_features: IrFeature::CoreAbi.bit(), code: vec![1, 2, 3, 4, 5, 6, 7, 8, 9], text_len: 8,
            pc_map: vec![(0, 7), (4, 9)], frame_size: 32, alloc_sig: 0, relocs: vec![], part_calls: vec![],
            rir_map: vec![(0, 0, 0), (6, 0, u32::MAX)], rir_emitted: "emitted".into() };
        let dir = std::env::temp_dir().join(format!("relax-dump-o3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("relax_dump_dumped").display().to_string();
        for kind in ["pre", "t1"] {
            dump_o3(&base, kind, &f, &c, &|pos| format!("L{pos}"));
            let read = |ext: &str| std::fs::read(format!("{base}.{kind}.{ext}")).unwrap();
            assert_eq!(read("bin"), c.code[..8]);
            assert!(String::from_utf8(read("frame")).unwrap().starts_with("frame 32 slot-area "));
            assert_eq!(read("rir"), f.dump().into_bytes());
            assert_eq!(read("map"), b"0\t0\t0\tL7\n6\t0\t-\tL9\n");
            assert_eq!(read("emit.rir"), b"emitted");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The pool round trip owns this live unit and joins all workers.
    #[cfg(unix)]
    pub(crate) unsafe fn park_counted(up: *mut Unit, id: u32) {
        // This fixture drives the O2 job itself. A queue worker must
        // not claim it between parking the window and taking the job.
        stop_queue_workers(std::time::Duration::from_secs(1));
        owner::call(owner::Class::Program, || {
            let u = &*up;
            let rec = tier_rec(&u.slots, id);
            assert_eq!((*rec.add(3)).swap(T_QUEUED, Ordering::SeqCst), T_COUNTING);
            SlotWord::of(&u.slots, id).store(u.fns[id as usize].code, Ordering::SeqCst);
        });
        assert!(counted_build(up, id, true));
        assert_eq!(prewarm_selected_o3(up, vec![id], 1, &|| Ok(false)).unwrap().compiled_o3, 0,
            "a live window still decides its own build");
        pgo_poll_at(wall_ns() + PGO_FIRST_PARK_NS);
        let mut queued = false;
        queue::retain(|job| {
            let take = matches!(job, queue::Job::O2(unit, slot, queue::O2Kind::Normal) if *unit == up as usize && *slot == id);
            queued |= take;
            !take
        });
        if queued { run_o2_now(up as usize, id); }
        assert_eq!(queue::o2_non_verified_pending(), 0);
        owner::call(owner::Class::Program, || assert!(parked_profile(&*up, id, Work::Selected)));
    }

    #[test]
    fn one_new_body_schedules_one_idle_wave() {
        let mut sweep = Sweep::default();
        assert!(wave_due(&sweep, 0));
        sweep.scanned_at = Some(22_000);
        assert!(!wave_due(&sweep, 22_000));
        assert!(wave_due(&sweep, 22_001));
        sweep.scanned_at = Some(22_001);
        assert!(!wave_due(&sweep, 22_001));
    }

    #[test]
    fn only_inlining_is_held_to_the_frame_caps() {
        // core::array::from_fn::<[u8; 4096], 80, _> keeps a 320 KiB result in its own frame.
        for recursive in [false, true] {
            assert!(frame_fits(320 << 10, recursive, false));
        }
        assert!(frame_fits(TIER1_CACHE_FRAME_MAX_FLAT, false, true));
        assert!(!frame_fits(TIER1_CACHE_FRAME_MAX_FLAT + 1, false, true));
        assert!(frame_fits(TIER1_CACHE_FRAME_MAX, true, true));
        assert!(!frame_fits(TIER1_CACHE_FRAME_MAX + 1, true, true));
    }

    #[test]
    fn deferred_slots_retry_once_then_park_until_new_work() {
        let mut s = Sweep { scanned_at: Some(12), ..Sweep::default() };
        s.finish(100, true);
        assert!(!s.ready(12, u64::MAX));
        s.deferred.push(3);
        s.building = 1;
        s.finish(100, true);
        assert!(!s.ready(13, u64::MAX));
        s.building = 0;
        s.finish(100, true);
        let at = s.retry_at.unwrap();
        assert!(!s.ready(12, at - 1));
        assert!(s.ready(12, at));
        assert!(s.ready(13, at - 1));
        let mut scan = s.scan(12);
        assert_eq!(scan.retry, [3]);
        scan.next = 1;
        s.partial = Some(scan);
        assert_eq!(s.scan(12).next, 1);
        s.deferred.push(3);
        s.finish(at, true);
        assert!(s.retry_at.is_none());
        assert!(!s.ready(12, u64::MAX));
        assert!(s.deferred.is_empty());
        assert!(s.ready(13, at));
        assert!(s.scan(13).retry.is_empty());
        s.scanned_at = Some(13);
        s.complete(4, Outcome::Interrupted, true);
        let at = s.retry_at.unwrap();
        assert_eq!(s.scan(13).retry, [4]);
        s.complete(4, Outcome::Interrupted, true);
        assert!(!s.ready(13, u64::MAX));
        s.restart();
        assert!(s.ready(13, at));
        assert!(s.deferred.is_empty());
        s.scanned_at = Some(13);
        s.complete(3, Outcome::Parked, true);
        assert!(!s.ready(13, u64::MAX));
        s.complete(4, Outcome::Deferred, false);
        assert!(!s.ready(13, u64::MAX));
        s.complete(5, Outcome::Interrupted, false);
        assert_eq!(s.slots, [5]);
    }

    #[test]
    fn o3_baseline_skips_only_the_over_budget_functions() {
        isolated_test!(o3_baseline_skips_only_the_over_budget_functions);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_limits",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let up = &mut *u as *mut Unit;
        let (large, slow, next) = (ids[0], ids[1], ids[2]);
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);
        assert!(SWEEP.lock().unwrap().select_unit(up as usize));
        // Foreground builds have no callback even under UI pressure.
        set_o3_baseline_probes(|| true, || u64::MAX);
        let old = ids.iter().map(|&id| compile_fn(up, id)).collect::<Vec<_>>();
        assert!(old.iter().all(|&a| a != 0));
        set_o3_baseline_probes(|| false, || u64::MAX);
        let _compiler = crate::zone_alloc::compiler();
        let before = crate::zone_alloc::burst_stats();
        let tiny = O3BaselineConfig { max_fn_burst_bytes: 1, ..cfg };
        let result = unsafe { run_compile(up, large, tiny, Work::Idle(0)) };
        assert_eq!(result, Outcome::Skipped(PathologicalReason::BurstLimit));
        let after = crate::zone_alloc::burst_stats();
        assert!(after.1 <= before.1 && after.2 <= before.2, "{before:?} -> {after:?}");
        assert_eq!(crate::zone_alloc::burst_usage(), (0, false));

        // Advance the worker's elapsed time at its first UI probe, without sleeping.
        set_o3_baseline_probes(|| {
            if let Some(mut w) = BASELINE_WORKER.get() {
                w.start -= Duration::from_secs(1);
                BASELINE_WORKER.set(Some(w));
            }
            false
        }, || u64::MAX);
        let timed = O3BaselineConfig { max_fn_compile_ms: 500, ..cfg };
        let timeout = unsafe { run_compile(up, slow, timed, Work::Idle(0)) };
        assert_eq!(timeout, Outcome::Skipped(PathologicalReason::Timeout));
        assert_eq!(prewarm_skipped_slots(up), BTreeSet::from([large, slow]));
        assert!(prewarm_skipped_slots(std::ptr::null_mut()).is_empty());

        // A budget derived from reduced headroom can grow again. Trigger its
        // real pass checkpoint without allocating a large body in the test.
        set_o3_baseline_probes(|| {
            if let Some(mut w) = BASELINE_WORKER.get() {
                w.burst_limit = 1;
                BASELINE_WORKER.set(Some(w));
            }
            false
        }, || 64 << 20);
        assert_eq!(unsafe { run_compile(up, next, cfg, Work::Idle(0)) }, Outcome::Interrupted);
        assert_eq!(prewarm_skipped_slots(up), BTreeSet::from([large, slow]));
        set_o3_baseline_probes(|| false, || u64::MAX);

        DEMAND_COMPILES.store(1, Ordering::SeqCst);
        let interrupted = unsafe { run_compile(up, next, cfg, Work::Idle(0)) };
        assert_eq!(interrupted, Outcome::Interrupted);
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        let mut scan = {
            let mut s = SWEEP.lock().unwrap();
            s.scanned_at = Some(1);
            s.complete(large, result, true);
            s.complete(slow, timeout, true);
            s.complete(next, interrupted, true);
            assert_eq!(s.scan(1).retry, [next]);
            assert_eq!(s.skipped, BTreeSet::from([large, slow]));
            s.scan(2)
        };
        assert!(unsafe { scan.resume(up, cfg) });
        assert_eq!(scan.slots(), [next]);
        assert!(!unsafe { upgrade_for_prewarm(up, large, cfg, Work::Walk) });
        assert_eq!(unsafe { run_compile(up, next, cfg, Work::Idle(0)) }, Outcome::Installed);
        let trims = crate::memstat::TRIMS.load(Ordering::Relaxed);
        unsafe { reclaim(up, Some(next), cfg) };
        assert_eq!(SWEEP.lock().unwrap().reclaim, [next]);
        unsafe { reclaim(up, None, cfg) };
        assert!(SWEEP.lock().unwrap().reclaim.is_empty());
        assert!(crate::memstat::TRIMS.load(Ordering::Relaxed) > trims);
        owner::call(owner::Class::Program, || {
            for i in 0..2 {
                let f = &u.fns[ids[i] as usize];
                assert_eq!(f.code, old[i]);
                assert!(!f.is_o3_baseline(Ordering::Acquire));
            }
            assert!(u.fns[next as usize].is_o3_baseline(Ordering::Acquire));
        });
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn queued_profiles_block_only_their_own_slots_on_makepados() {
        isolated_test!(queued_profiles_block_only_their_own_slots_on_makepados);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_queue",
            "#![no_std] pub fn a(x:u64)->u64{(x & 255) + 1} pub fn b(x:u64)->u64{(x & 255) + 2}",
            &["a", "b"], false,
        );
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);
        for &id in &ids { compile_fn(up, id); }
        let compiled = COMPILED_FNS.load(Ordering::Relaxed);
        let mut scan = Scan::new(compiled);
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            for &id in &ids { assert!(eligible(u, id, cfg, Work::Idle(0)), "expected an idle compiled slot {id}"); }
            queue::push(queue::Job::O3((ids[1], Q_CALLS, wall_ns(), 100)), wall_ns());
        });
        assert!(tier_pressure());
        assert_eq!(unsafe { admitted(up, cfg) }, PERSISTENT);
        {
            let _secondary = CompileScope::enter(up as usize, Work::Idle(1), cfg);
            assert!(std::panic::catch_unwind(compile_checkpoint).unwrap_err().is::<O3BaselineBail>());
        }
        {
            let _scope = CompileScope::enter(up as usize, Work::Idle(0), cfg);
            assert_eq!(std::panic::catch_unwind(compile_checkpoint).is_ok(), PERSISTENT);
            if PERSISTENT {
                assert!(unsafe { scan.resume(up, cfg) });
                assert_eq!(scan.deferred, [ids[1]]);
                assert!(scan.slots().contains(&ids[0]));
                assert_eq!(unsafe { compile(up, ids[0], cfg, Work::Idle(0)) }, Outcome::Installed);
            }
        }
        queue::retain(|_| false);
        if PERSISTENT {
            let mut retry = Scan::new(compiled);
            retry.retry = scan.deferred;
            assert!(unsafe { retry.resume(up, cfg) });
            assert_eq!(retry.slots(), [ids[1]]);
        }
        let before = o3_baseline_counts().0;
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let f = &u.fns[ids[1] as usize];
            note_linked(f);
            note_linked(f);
            assert!(!eligible(u, ids[1], cfg, Work::Idle(0)));
        });
        assert_eq!(o3_baseline_counts().0, before + 1);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        assert!(!unsafe { admitted(up, cfg) });
        let _scope = CompileScope::enter(up as usize, Work::Idle(0), cfg);
        assert!(std::panic::catch_unwind(compile_checkpoint).unwrap_err().is::<O3BaselineBail>());
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_plain_relinks_with_counts_and_yields_to_pgo() {
        isolated_test!(prewarm_plain_relinks_with_counts_and_yields_to_pgo, cores = 4);
        queue::stop_workers(Duration::from_secs(1));
        CHECK_FIRST.store(true, Ordering::Relaxed);
        crate::layout::set_root_crate(0);
        let dir = std::env::temp_dir().join(format!("relax-o3b-twin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let mut session = crate::Session::default();
            session.options.tier1 = true;
            session.options.tyck_ahead = false;
            session.options.pgo = true;
            let (mut u, ids) = crate::jit::tests::unit_of_session("prewarm_twin", r#"
                #![no_std]
                pub fn work(io: *mut [u64; 3]) {
                    unsafe {
                        let mut n = (*io)[0];
                        let mut acc = 7u64;
                        while n > 0 { acc = acc ^ n; n -= 1; }
                        (*io)[1] = acc;
                    }
                }
            "#, &["work"], session);
            arm_baseline_env(&mut *u, test_cfg());
            let twin = owner::call(owner::Class::Program, || {
                let cache = crate::cache::tests::open_test_cache(&u, &dir);
                u.set_cache(cache);
                u.plain_twin(ids[0])
            });
            (u, ids, twin)
        };
        let check = |u: &mut Unit, twin: u32, rank: u8| {
            owner::call(owner::Class::Program, || unsafe {
                let mut c = u.cache.take().unwrap();
                assert_eq!(c.slot_entry_rank(u, twin), Some(Some(rank)));
                u.cache = Some(c);
                let f = &u.fns[twin as usize];
                assert!(f.is_compiled() && f.is_unverified(Ordering::Acquire) && f.alias_of().is_none());
                assert_eq!(f.is_o3_baseline(Ordering::Acquire), rank == 6);
                assert_eq!(f.is_o3(Ordering::Acquire), rank == 7);
                if rank == 6 {
                    let rec = tier_rec(&u.slots, twin);
                    assert_eq!((*rec.add(3)).load(Ordering::Acquire), T_COUNTING);
                    assert_eq!(SlotWord::of(&u.slots, twin).load(Ordering::Acquire), (*rec.add(2)).load(Ordering::Acquire));
                }
            });
        };
        let (mut cold, _, twin) = open();
        let up = &mut *cold as *mut Unit;
        let (report, _) = unsafe { precompile_o3_parallel(up, &[twin], 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1, "{report:?}");
        assert!(owner::call(owner::Class::Program, || unsafe { test_write_cache(up) }) > 0);
        check(&mut cold, twin, 6);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);

        let (mut warm, ids, twin) = open();
        let up = &mut *warm as *mut Unit;
        CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
        owner::call(owner::Class::Program, || unsafe {
            assert!(cache_lookup(up, ids[0]).is_none(), "a provisional twin is not a base entry");
            assert!(ready_code_locked(up, twin).is_some());
        });
        check(&mut warm, twin, 6);
        assert!(unsafe { counted_build(up, twin, false) });
        assert_eq!(call_io(up, twin, [3, 0, 0])[1], 7);
        owner::call(owner::Class::Program, || {
            let r = warm.fns[twin as usize].meta().rir.as_ref().unwrap();
            assert!(r.noalias.is_empty());
            assert!(warm.pgo_counts_for(twin, r).is_some());
        });
        assert!(unsafe { compile_tier1(up, twin) });
        assert!(owner::call(owner::Class::Program, || unsafe { test_write_cache(up) }) > 0);
        check(&mut warm, twin, 7);
        COUNTING.lock().unwrap().clear();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(dir);
        std::mem::forget((cold, warm));
    }

    #[test]
    fn provisional_twin_restores_inline_rejection_tracking_by_base() {
        isolated_test!(provisional_twin_restores_inline_rejection_tracking_by_base);
        let (mut u, ids) = crate::jit::tests::unit_of(
            "twin_inputs", "#![no_std] pub fn caller(){} pub fn callee(){}", &["caller", "callee"], false,
        );
        let up = &mut *u as *mut Unit;
        let dir = std::env::temp_dir().join(format!("relax-o3b-deps-{}", std::process::id()));
        owner::call(owner::Class::Program, || {
            u.set_cache(crate::cache::tests::open_test_cache(&u, &dir));
            let caller = u.plain_twin(ids[0]);
            let callee = u.plain_twin(ids[1]);
            u.cache.as_mut().unwrap().note_standin_o3(caller);
            u.attach_snapshot_inlines(caller, &[callee], &[]);
            assert!(u.fns[caller as usize].is_unverified(Ordering::Acquire));
            assert!(!u.fns[caller as usize].is_o3(Ordering::Acquire));
            let registered = || UNVERIFIED_IN.lock().unwrap().contains(&(up as usize, ids[1], caller));
            assert!(registered());
            u.restore_twin_inputs(caller, &[]);
            assert!(!registered(), "a replacement with no inlinees clears the old dependency");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn prewarm_excludes_active_slots_without_blocking_unrelated_upgrades() {
        isolated_test!(prewarm_excludes_active_slots_without_blocking_unrelated_upgrades);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_active",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} #[cold] pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);
        for &id in &ids { compile_fn(up, id); }
        TIER_ACTIVE.lock().unwrap().push(ids[1]);
        let active = TierActive(ids[1]);
        assert!(tier_pressure());
        assert_eq!(unsafe { admitted(up, cfg) }, PERSISTENT);
        let (report, _) = unsafe { precompile_o3_parallel(up, &ids, 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(report.compiled_o3, 1, "{report:?}");
        assert!(u.fns[ids[0] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[1] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[2] as usize].is_o3_baseline(Ordering::Acquire));
        let selected = unsafe { prewarm_selected_o3(up, ids[1..].to_vec(), 1, &|| Ok(false)) }.unwrap();
        assert_eq!((selected.compiled_o3, selected.already_compiled), (1, 1));
        assert!(u.fns[ids[2] as usize].is_o3_baseline(Ordering::Acquire));
        assert!(!u.fns[ids[1] as usize].is_o3_baseline(Ordering::Acquire));
        drop(active);
        assert!(unsafe { upgrade_for_prewarm(up, ids[1], cfg, Work::Walk) });
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_upgrades_installed_and_just_linked_lower_tiers_once() {
        isolated_test!(prewarm_upgrades_installed_and_just_linked_lower_tiers_once, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let dir = std::env::temp_dir().join(format!("relax-o3b-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", &dir);
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_walk",
            "#![no_std] pub fn a(x:u64)->u64{x ^ 42} pub fn b(x:u64)->u64{x ^ 43} pub fn c(x:u64)->u64{x ^ 44}",
            &["a", "b", "c"], false,
        );
        let [live, disk, pgo] = [ids[0], ids[1], ids[2]];
        let up = &mut *u as *mut Unit;
        crate::layout::set_root_crate(0);
        arm_baseline_env(up, test_cfg());
        compile_fn(up, live);
        compile_fn(up, pgo);
        assert!(unsafe { compile_tier1(up, pgo) });
        let final_code = owner::call(owner::Class::Program, || unsafe {
            test_open_cache(up);
            let (code, pc, relocs, used_features) = crate::jit::compile_fn_with_features(up, disk).unwrap();
            let u = &mut *up;
            let record = u.cache.as_ref().unwrap().defer_record_as(
                u, disk, code, relocs, pc, used_features, crate::cache::RecKind::O2, None,
            ).unwrap();
            u.defer_cache_record(record);
            // The first spill stores the body, its PC map and the crate dependency graph.
            assert_eq!(test_write_cache(up), 3);
            assert_eq!((&*up).cache.as_ref().unwrap().stats.recorded, 1);
            test_open_cache(up);
            CODE_CACHE_EMPTY.store(false, Ordering::Relaxed);
            let u = &*up;
            assert!(!u.fns[disk as usize].is_compiled());
            u.fns[live as usize].set_unverified(true, Ordering::Release);
            assert!(u.verdict_clean(live));
            u.fns[pgo as usize].code
        });

        let (r, reached) = unsafe { precompile_o3_parallel(up, &ids, 2, &|| false, &|_| {}) }.unwrap();
        assert_eq!(r.compiled_o3, 2, "{r:?}");
        assert_eq!(r.already_compiled, 1, "{r:?}");
        assert_eq!(reached.len(), 3);
        assert!(ids.iter().all(|id| reached.contains(id)));
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            assert_eq!(u.cache.as_ref().unwrap().stats.hits, 1);
            for id in [live, disk] {
                let f = &u.fns[id as usize];
                assert!(f.is_o3_baseline(Ordering::Acquire) && !f.is_o3(Ordering::Acquire));
                assert!(!f.is_unverified(Ordering::Acquire));
            }
            assert_eq!(u.fns[pgo as usize].code, final_code);
            assert!(u.fns[pgo as usize].is_o3(Ordering::Acquire));
            assert_eq!(test_write_cache(up), 4, "two upgrades and their PC maps");
            assert_eq!((&*up).cache.as_ref().unwrap().stats.recorded, 2);
        });
        let (again, _) = unsafe { precompile_o3_parallel(up, &ids, 1, &|| false, &|_| {}) }.unwrap();
        assert_eq!(again.compiled_o3, 0);
        assert_eq!(again.already_compiled, 3);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        std::mem::forget(u);
    }

    #[test]
    fn prewarm_rebuilds_linked_generated_code_without_arming_counters() {
        isolated_test!(prewarm_rebuilds_linked_generated_code_without_arming_counters, cores = 4);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_generated",
            "#![no_std] pub struct Wrap(pub u64); pub fn write(out: &mut u64) { *out = 0x1234; }",
            &["Wrap", "write"], false,
        );
        let up = &mut *u as *mut Unit;
        arm_baseline_env(up, test_cfg());
        let ctor = ids[0];
        let shim = owner::call(owner::Class::Program, || {
            let FnKey::Inst(d, _) = *u.fns[ids[1] as usize].key() else { unreachable!() };
            assert!(!can_upgrade(u.fns[ids[1] as usize].key(), 0, Work::Walk));
            let empty = u.fn_id(FnKey::Glue(GLUE_UNNAMED, u.tcx.tys.unit));
            assert!(!can_upgrade(u.fns[empty as usize].key(), 0, Work::Walk));
            assert!(!splits_off_owner(&u, ctor, false));
            u.fn_id(FnKey::Shim(ShimInstance { kind: ShimKind::Reify(d, None), args: vec![] }))
        });
        for id in [ctor, shim] { compile_fn(up, id); }
        owner::call(owner::Class::Program, || unsafe {
            for id in [ctor, shim] {
                assert!(splits_off_owner(&u, id, false));
                assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
                assert!(eligible(&u, id, test_cfg(), Work::Walk));
                // Match a lower-tier warm link with no retained lowering.
                let f = &mut u.fns[id as usize];
                f.meta_mut().rir = None;
                f.meta_mut().normal_rir = None;
                f.meta_mut().lowering = None;
            }
        });
        let (report, _) = unsafe { precompile_o3_parallel(up, &[ctor, shim], 2, &|| false, &|_| {}) }.unwrap();
        let entry = owner::call(owner::Class::Program, || unsafe {
            for id in [ctor, shim] {
                let f = &u.fns[id as usize];
                assert!(f.is_o3_baseline(Ordering::Acquire), "{} {report:?}", f.name());
                assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
                assert_eq!(SlotWord::of(&u.slots, id).load(Ordering::Acquire), f.code);
            }
            u.entry(shim)
        });
        let mut out = 0u64;
        unsafe { call_jit(up, entry, &mut out as *mut u64 as u64) }.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(out, 0x1234);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    fn test_cfg() -> O3BaselineConfig {
        O3BaselineConfig {
            enabled: true,
            workers: 1,
            start_delay_ns: 0,
            demand_quiet_ns: 0,
            min_free_ram_bytes: 0,
            max_code_bytes: 16 << 20,
            min_o1_code_len: 1,
            max_o1_code_len: 64 << 10,
            reclaim_every: 32,
            ..Default::default()
        }
    }

    fn arm_baseline_env(up: *mut Unit, cfg: O3BaselineConfig) {
        FIRST_PRESENT_NS.store(0, Ordering::Release);
        FIRST_PRESENT.store(true, Ordering::Release);
        DEMAND_LAST.store(0, Ordering::SeqCst);
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        PATCH_OPEN.store(false, Ordering::SeqCst);
        RELOADING.store(0, Ordering::Release);
        TIER_UNIT.store(up, Ordering::Release);
        unsafe { UNIT = up };
        set_o3_baseline_config(cfg);
    }

    fn compile_fn(up: *mut Unit, id: u32) -> u64 {
        let _ = unsafe { compile_slot(up, id) };
        owner::call(owner::Class::Program, || unsafe { (&*up).fns[id as usize].code })
    }

    fn call_io(up: *mut Unit, id: u32, mut io: [u64; 3]) -> [u64; 3] {
        let entry = owner::call(owner::Class::Program, || unsafe { (*up).entry(id) });
        unsafe { call_jit(up, entry, &mut io as *mut [u64; 3] as u64) }
            .unwrap_or_else(|p| panic!("{}", p.message));
        io
    }

    fn lease_unit(names: &[&str]) -> (Box<Unit>, u32) {
        let mut session = crate::Session::default();
        session.options.ctfe = crate::options::Ctfe::Off;
        session.options.live = true;
        let src = "#![no_std]
            pub fn body(io: *mut [u64; 3]) { unsafe { (*io)[1] = (*io)[0] * 5 + 7; } }
            pub fn other(io: *mut [u64; 3]) { unsafe { (*io)[2] = (*io)[0] * 9 + 1; } }";
        let (prog, tcx, defs) = crate::jit::tests::program_of("lease_baseline", src, names, session);
        let mut u = Unit::new_aux(prog, tcx, 0);
        u.hydrate.mark_ready();
        let ids = owner::call(owner::Class::Program, || defs.into_iter().map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect::<Vec<_>>());
        let up = &mut *u as *mut Unit;
        for &id in &ids { assert_ne!(compile_fn(up, id), 0); }
        owner::call(owner::Class::Program, || {
            let mut cache = crate::cache::Cache::open_pool_for_unit(&u).unwrap();
            cache.mode = crate::cache::Mode::ReadOnly;
            u.set_cache(cache);
            for &id in &ids { assert!(u.fns[id as usize].meta().rir.is_some()); }
        });
        (u, ids[0])
    }

    #[test]
    fn lease_baseline_upgrades_only_its_own_dispatch_and_retires() {
        use LeaseUpgrade::Complete;
        isolated_test!(lease_baseline_upgrades_only_its_own_dispatch_and_retires);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let (mut resident, ids) = crate::jit::tests::unit_of("resident_baseline",
            "#![no_std] pub fn body(io: *mut [u64; 3]) { unsafe { (*io)[1] = (*io)[0] + 1; } }", &["body"], false);
        let main = &mut *resident as *mut Unit;
        arm_baseline_env(main, test_cfg());
        let main_code = compile_fn(main, ids[0]);
        let (mut u, id) = lease_unit(&["body"]);
        assert_eq!(id, ids[0]);
        let up = &mut *u as *mut Unit;
        let before = u.fns[id as usize].code;
        let weak = Arc::downgrade(&u.domain_load);
        let counts = o3_baseline_counts();
        let bytes = O3B_CODE_BYTES.load(Ordering::Relaxed);
        let pushes = TIER_PUSHES.load(Ordering::Relaxed);
        let shared = crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed);
        owner::call(owner::Class::Program, || {
            u.retier(id);
            u.retier_fix(id);
            assert!(u.retiers.is_empty());
        });
        assert_eq!(call_io(up, id, [4, 0, 0])[1], 27);
        // SAFETY: this test pins both units across all calls and retirement.
        unsafe {
            assert_eq!(upgrade_lease(main, || false), Complete(0));
            let _turn = pause_idle_sweep();
            assert_eq!(upgrade_lease(up, || false), Complete(1));
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            assert_eq!((*tier_rec(&u.slots, id).add(3)).load(Ordering::Acquire), 0);
            assert_eq!((*tier_rec(&u.slots, id).add(5)).load(Ordering::Acquire) & RETIER_FIX, 0);
        }
        assert_eq!(call_io(up, id, [8, 0, 0])[1], 47);
        assert_ne!(u.fns[id as usize].code, before);
        assert!(u.fns[id as usize].is_o3_baseline(Ordering::Acquire));
        assert!(u.stats.tier1_code_bytes > 0 && u.pending_cache_records.is_empty());
        assert_eq!(TIER_UNIT.load(Ordering::Acquire), main);
        assert_eq!(TIER_PUSHES.load(Ordering::Relaxed), pushes);
        assert_eq!(O3B_CODE_BYTES.load(Ordering::Relaxed), bytes);
        assert_eq!(o3_baseline_counts(), counts);
        assert_eq!(crate::run::PREP_SHARED_BYTES.load(Ordering::Relaxed), shared);
        assert_eq!(resident.fns[id as usize].code, main_code);
        assert!(!resident.fns[id as usize].is_o3_baseline(Ordering::Acquire));
        // SAFETY: the last worker returned and the test owns the only unit pin.
        unsafe { retire_unit(up); }
        drop(u);
        assert!(weak.upgrade().is_none());
        assert_eq!(call_io(main, id, [8, 0, 0])[1], 9);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::Release);
    }

    #[test]
    fn lease_baseline_reports_interruption_after_a_partial_install() {
        use LeaseUpgrade::{Complete, Interrupted};
        isolated_test!(lease_baseline_reports_interruption_after_a_partial_install);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        arm_baseline_env(std::ptr::null_mut(), test_cfg());
        let (mut u, first) = lease_unit(&["body", "other"]);
        let up = &mut *u as *mut Unit;
        let built = Cell::new(false);
        // SAFETY: this test pins the auxiliary unit through both passes.
        unsafe {
            assert_eq!(upgrade_lease(up, || BASELINE_WORKER.get().is_some() && built.replace(true)), Interrupted(1));
            assert!(u.fns[first as usize].is_o3_baseline(Ordering::Acquire));
            assert_eq!(upgrade_lease(up, || false), Complete(1));
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            retire_unit(up);
        }
    }

    #[test]
    fn lease_baseline_stops_for_pressure_cancellation_stale_and_provisional_inputs() {
        use LeaseUpgrade::{Complete, Interrupted};
        isolated_test!(lease_baseline_stops_for_pressure_cancellation_stale_and_provisional_inputs);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));
        let cfg = test_cfg();
        arm_baseline_env(std::ptr::null_mut(), cfg);
        let (mut u, id) = lease_unit(&["body"]);
        let up = &mut *u as *mut Unit;
        let before = u.fns[id as usize].code;
        // SAFETY: this isolated test holds the auxiliary unit through retirement.
        unsafe {
            assert_eq!(upgrade_lease(up, || true), Interrupted(0));
            set_o3_baseline_probes(|| true, || u64::MAX);
            assert_eq!(upgrade_lease(up, || false), Interrupted(0));
            set_o3_baseline_probes(|| false, || 0);
            set_o3_baseline_config(O3BaselineConfig { min_free_ram_bytes: 1, ..cfg });
            assert_eq!(upgrade_lease(up, || false), Interrupted(0));
            set_o3_baseline_probes(|| false, || u64::MAX);
            set_o3_baseline_config(O3BaselineConfig { max_code_bytes: 1, ..cfg });
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            set_o3_baseline_config(cfg);
            let observed = Cell::new(false);
            assert_eq!(upgrade_lease(up, || {
                if BASELINE_WORKER.get().is_none() { return false; }
                observed.set(true);
                true
            }), Interrupted(0));
            assert!(observed.replace(false) && BASELINE_WORKER.get().is_none());
            assert_eq!(upgrade_lease(up, || {
                if BASELINE_WORKER.get().is_some() && !observed.replace(true) { bump_patch_epoch(); }
                false
            }), Complete(0));
            assert!(observed.get());
            let original = owner::call(owner::Class::Program, || {
                let rir = u.fns[id as usize].meta_mut().rir.as_mut().unwrap();
                let saved = rir.clone();
                Arc::make_mut(rir).pending.push(id);
                saved
            });
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            owner::call(owner::Class::Program, || {
                u.fns[id as usize].meta_mut().rir = Some(original);
                note_linked_provisional(up, id, 1);
            });
            assert_eq!(upgrade_lease(up, || false), Complete(0));
            assert_eq!(u.fns[id as usize].code, before);
            assert_eq!(u.stats.tier1_code_bytes, 0);
            assert!(u.pending_cache_records.is_empty());
            retire_unit(up);
        }
    }

    fn want_loop(n: u64, salt: u64) -> u64 {
        let mut acc = salt;
        let mut i = 0u64;
        while i < n {
            acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
            i += 1;
        }
        acc
    }

    #[test]
    fn o3_baseline_rearms_counter_and_still_promotes_to_pgo_o3() {
        isolated_test!(o3_baseline_rearms_counter_and_still_promotes_to_pgo_o3);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn f_counting(n: u64) -> u64 {
    let mut acc = 11u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_final(n: u64) -> u64 {
    let mut acc = 23u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_race(n: u64) -> u64 {
    let mut acc = 37u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
#[inline(never)]
pub fn f_o2_guard(n: u64) -> u64 {
    let mut acc = 53u64;
    let mut i = 0u64;
    while i < n {
        acc = ((acc & 0x0fff_ffff) * 31) + (i ^ 0x9e37);
        i += 1;
    }
    acc
}
pub fn go_counting(io: *mut [u64; 3]) { unsafe { (*io)[1] = f_counting((*io)[0]); } }
pub fn go_final(io: *mut [u64; 3]) { unsafe { (*io)[1] = f_final((*io)[0]); } }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_rearm",
            src,
            &["f_counting", "f_final", "f_race", "f_o2_guard", "go_counting", "go_final"],
            false,
        );
        let (f_counting, f_final, f_race, f_o2_guard, go_counting, go_final) =
            (ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        let old_counting = compile_fn(up, f_counting);
        let old_final = compile_fn(up, f_final);
        let _old_race = compile_fn(up, f_race);
        let _old_o2 = compile_fn(up, f_o2_guard);
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));

        // Part A: T_COUNTING -> O3Baseline -> re-armed count stub -> full PGO O3 promotion.
        let before = jit_obs().snapshot().counters.tier_promotions;
        owner::call(owner::Class::Program, || WATCH_SLOT_STORES.set(Some((f_counting, 0))));
        assert_eq!(unsafe { run_compile(up, f_counting, cfg, Work::Idle(0)) }, Outcome::Installed, "O3Baseline must upgrade T_COUNTING slot");
        owner::call(owner::Class::Program, || unsafe {
            assert_eq!(WATCH_SLOT_STORES.take(), Some((f_counting, 1)), "publish only the new count stub");
            let u = &*up;
            let f = &u.fns[f_counting as usize];
            let rec = tier_rec(&u.slots, f_counting);
            assert!(!queue_now(u, f_counting, Q_MARKED, 0), "a redundant marked job would strand the counter");
            let sw = SlotWord::of(&u.slots, f_counting).load(Ordering::SeqCst);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            assert!(!f.is_o3(Ordering::Acquire), "O3Baseline must keep f.o3 == false");
            assert!(f.is_o3_baseline(Ordering::Acquire), "O3Baseline must set f.o3_baseline == true");
            assert!(!f.is_base_code(Ordering::Relaxed), "O3Baseline must clear base_code");
            assert_ne!(f.code, old_counting, "O3Baseline must install fresh code");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING, "T_COUNTING preserved");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), f.code, "rec[1] tracks new O3Baseline code");
            assert_ne!(stub, 0, "count stub re-emitted behind O3Baseline");
            assert_eq!(sw, stub, "SlotWord points at re-armed count stub");
        });
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        assert!(unsafe { counted_build(up, f_counting, false) }, "O3Baseline slot still takes counted build");
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        assert!(unsafe { compile_tier1(up, f_counting) }, "O3Baseline slot still promotes to full PGO O3");
        assert!(u.fns[f_counting as usize].is_o3(Ordering::Acquire), "PGO promotion sets f.o3 == true");
        assert!(jit_obs().snapshot().counters.tier_promotions >= before + 2);
        assert_eq!(call_io(up, go_counting, [20, 0, 0])[1], want_loop(20, 11));
        // Clear the finished PGO window entry (in production `pgo_poll` drains COUNTING before tier1).
        COUNTING.lock().unwrap_or_else(|e| e.into_inner()).clear();
        queue::retain(|_| false);

        // Part B: T_FINAL -> O3Baseline updates rec[1], clears stale rec[2], updates SlotWord;
        // subsequent settle_rearm_all cleanly materializes a fresh stub pointing at O3Baseline code.
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, f_final);
            assert_ne!((*rec.add(2)).load(Ordering::Acquire), 0);
            SlotWord::of(&u.slots, f_final).store(old_final, Ordering::SeqCst);
            (*rec.add(1)).store(old_final, Ordering::Release);
            (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(unsafe { run_compile(up, f_final, cfg, Work::Idle(0)) }, Outcome::Installed, "O3Baseline must upgrade T_FINAL slot");
        let new_final = owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let f = &u.fns[f_final as usize];
            let rec = tier_rec(&u.slots, f_final);
            assert!(!f.is_o3(Ordering::Acquire));
            assert!(f.is_o3_baseline(Ordering::Acquire));
            assert_ne!(f.code, old_final);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_FINAL);
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), f.code);
            assert_eq!((*rec.add(2)).load(Ordering::Acquire), 0, "stale stub cleared under T_FINAL");
            assert_eq!(SlotWord::of(&u.slots, f_final).load(Ordering::SeqCst), f.code);
            f.code
        });
        assert_eq!(call_io(up, go_final, [20, 0, 0])[1], want_loop(20, 23));
        unsafe { settle_rearm_all(up, false) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, f_final);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING, "settle_rearm_all re-armed T_FINAL");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), new_final);
            assert_ne!(stub, 0);
            assert_eq!(SlotWord::of(&u.slots, f_final).load(Ordering::SeqCst), stub);
        });
        assert_eq!(call_io(up, go_final, [20, 0, 0])[1], want_loop(20, 23));

        // Part C: callers of the standalone rearm_counter must still respect a queued slot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, f_race);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, f_race).load(Ordering::SeqCst), old_stub);
            // Simulate a body already published when queue_counting fires on the old stub.
            let o3b_code = new_final;
            SlotWord::of(&u.slots, f_race).store(o3b_code, Ordering::SeqCst);
            u.fns[f_race as usize].code = o3b_code;
            u.fns[f_race as usize].set_o3_baseline(true, Ordering::Release);
            assert!(queue_counting(u, f_race, rec, Q_CALLS, 100), "queue_counting wins T_COUNTING -> T_QUEUED");
            assert!(!u.rearm_counter(f_race, o3b_code), "rearm_counter must refuse queued slot");
            assert_eq!(SlotWord::of(&u.slots, f_race).load(Ordering::SeqCst), o3b_code, "SlotWord keeps O3Baseline code");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert!(!u.fns[f_race as usize].is_o3(Ordering::Acquire));
            assert!(u.fns[f_race as usize].is_o3_baseline(Ordering::Acquire));
        });
        drain_tier_inbox();
        queue::retain(|_| false);

        // Part D: o2_finish must never downgrade a slot already upgraded by O3Baseline.
        assert_eq!(unsafe { run_compile(up, f_o2_guard, cfg, Work::Idle(0)) }, Outcome::Installed);
        let o3b_o2_code = owner::call(owner::Class::Program, || unsafe { (&*up).fns[f_o2_guard as usize].code });
        let fake_o2 = O2Done {
            id: f_o2_guard,
            version: None,
            epoch: PATCH_EPOCH.load(Ordering::SeqCst),
            snapshot: false,
            o1: false,
            skip_store_rir: true,
            kind: queue::O2Kind::Normal,
            t0: 0,
            built: Ok(Err("unused".into())),
            done: Vec::new(),
        };
        owner::call(owner::Class::Program, || unsafe {
            o2_finish(up, fake_o2, false);
            let u = &*up;
            assert_eq!(u.fns[f_o2_guard as usize].code, o3b_o2_code, "o2_finish kept O3Baseline code");
            assert!(u.fns[f_o2_guard as usize].is_o3_baseline(Ordering::Acquire));
        });

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_skips_active_pgo_and_never_retiers_callers() {
        isolated_test!(o3_baseline_skips_active_pgo_and_never_retiers_callers);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn opaque_sink(x: u64) -> u64 { x ^ 0x55aa }
pub fn safe_leaf(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 3) + k + 7; k += 1; } opaque_sink(a) }
pub fn hot_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 5) + k + 11; k += 1; } opaque_sink(a) }
pub fn queued_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 7) + k + 13; k += 1; } opaque_sink(a) }
pub fn active_callee(x: u64) -> u64 { let mut a = opaque_sink(x); let mut k = 0; while k < 3 { a = ((a & 0x0fff_ffff) * 11) + k + 17; k += 1; } opaque_sink(a) }
pub fn unverified_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 1 }
pub fn patched_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 2 }
pub fn o3_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 3 }
pub fn o3b_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 4 }
pub fn building_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 5 }
pub fn inflight_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 6 }
pub fn alias_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 7 }
pub fn queue_o3_fn(x: u64) -> u64 { (x & 0x0fff_ffff) + 8 }
#[inline(never)]
pub fn caller_mix(n: u64) -> u64 {
    let mut t = 0u64;
    let mut i = 0u64;
    while i < n {
        t = (t & 0x0fff_ffff) + safe_leaf(i) + hot_callee(i) + queued_callee(i) + active_callee(i);
        i += 1;
    }
    t
}
"#;
        let names = [
            "safe_leaf", "hot_callee", "queued_callee", "active_callee",
            "unverified_fn", "patched_fn", "o3_fn", "o3b_fn",
            "building_fn", "inflight_fn", "alias_fn", "queue_o3_fn", "caller_mix",
        ];
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_skip", src, &names, false);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for &id in &ids {
            compile_fn(up, id);
        }
        let [
            safe_leaf, hot_callee, queued_callee, active_callee,
            unverified_fn, patched_fn, o3_fn, o3b_fn,
            building_fn, inflight_fn, alias_fn, queue_o3_fn, caller_mix,
        ] = [
            ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7],
            ids[8], ids[9], ids[10], ids[11], ids[12],
        ];

        // Populate a real PGO frequency profile on hot_callee.
        assert!(unsafe { counted_build(up, hot_callee, false) }, "hot_callee gets frequency_profiles entry");

        // Configure each exclusion state and verify both eligible() and safe_callee().
        let sentinel_user = safe_leaf;
        let (retiers_before, o2_q_before) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            assert!(u.frequency_profiles.contains_key(&hot_callee));
            (*tier_rec(&u.slots, queued_callee).add(3)).store(T_QUEUED, Ordering::SeqCst);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).push(active_callee);
            u.fns[unverified_fn as usize].set_unverified(true, Ordering::Release);
            u.fns[patched_fn as usize].set_patched(true, Ordering::Release);
            u.fns[o3_fn as usize].set_o3(true, Ordering::Release);
            u.fns[o3b_fn as usize].set_o3_baseline(true, Ordering::Release);
            u.fns[building_fn as usize].set_building(true);
            u.fns[inflight_fn as usize].set_inflight(true, Ordering::Release);
            u.fns[alias_fn as usize].set_alias_of(Some(safe_leaf));
            queue::push(queue::Job::O3((queue_o3_fn, Q_CALLS, wall_ns(), 100)), wall_ns());

            for &(bad, label) in &[
                (hot_callee, "frequency_profiles"),
                (queued_callee, "T_QUEUED"),
                (active_callee, "TIER_ACTIVE"),
                (unverified_fn, "unverified"),
                (o3_fn, "f.o3"),
                (o3b_fn, "f.o3_baseline"),
                (building_fn, "f.building"),
                (inflight_fn, "f.inflight"),
                (alias_fn, "f.alias_of"),
                (queue_o3_fn, "queue::has_o3"),
            ] {
                assert!(!eligible(u, bad, cfg, Work::Idle(0)), "eligible() must skip {label}");
            }
            assert!(eligible(u, caller_mix, cfg, Work::Idle(0)), "caller_mix must be eligible");

            assert!(safe_callee(u, safe_leaf), "safe_leaf must be inline-safe");
            for &(bad, label) in &[
                (hot_callee, "frequency_profiles"),
                (queued_callee, "T_QUEUED"),
                (active_callee, "TIER_ACTIVE"),
                (unverified_fn, "unverified"),
                (patched_fn, "patched"),
                (queue_o3_fn, "queue::has_o3"),
            ] {
                assert!(!safe_callee(u, bad), "safe_callee() must forbid inlining {label}");
            }

            // Clear queue_o3_fn, TIER_ACTIVE, and active PGO window so admitted() is true, while
            // keeping hot_callee in u.frequency_profiles (parked profile) and queued_callee in T_QUEUED
            // to verify safe_callee filtering end-to-end inside compile().
            queue::retain(|_| false);
            TIER_ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|&x| x != active_callee);
            COUNTING.lock().unwrap_or_else(|e| e.into_inner()).clear();

            u.kept_users.entry(caller_mix).or_default().push(sentinel_user);
            (u.stats.tier1_retier, queue::counts()[1])
        });

        assert_eq!(unsafe { run_compile(up, caller_mix, cfg, Work::Idle(0)) }, Outcome::Installed, "O3Baseline compiles caller_mix");

        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let inlined = u.direct_inlined_deps(caller_mix);
            assert!(!inlined.contains(&hot_callee), "must never inline frequency_profiles callee");
            assert!(!inlined.contains(&queued_callee), "must never inline T_QUEUED callee");
            assert_eq!(u.stats.tier1_retier, retiers_before, "O3Baseline must never call retier");
            assert_eq!(
                u.kept_users.get(&caller_mix).map(Vec::as_slice),
                Some(&[sentinel_user][..]),
                "O3Baseline must never drain kept_users"
            );
            assert_eq!(queue::counts()[1], o2_q_before, "O3Baseline must never call o1v_enqueue");
        });

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_cache_rank_upgrades_o2_never_downgrades_o3() {
        isolated_test!(o3_baseline_cache_rank_upgrades_o2_never_downgrades_o3);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let dir = std::env::temp_dir().join(format!("relax-o3b-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RELAX_CACHE_DIR", &dir);

        let src = r#"#![no_std]
#[inline(never)]
pub fn f_o1(n: u64) -> u64 {
    let mut a = 1u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 31) + i; i += 1; }
    a
}
#[inline(never)]
pub fn f_o2(n: u64) -> u64 {
    let mut a = 2u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 33) + i; i += 1; }
    a
}
#[inline(never)]
pub fn f_o3(n: u64) -> u64 {
    let mut a = 3u64;
    let mut i = 0u64;
    while i < n { a = ((a & 0x0fff_ffff) * 37) + i; i += 1; }
    a
}
"#;
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_cache", src, &["f_o1", "f_o2", "f_o3"], false);
        let (f_o1, f_o2, f_o3) = (ids[0], ids[1], ids[2]);
        let up = &mut *u as *mut Unit;
        crate::layout::set_root_crate(0);
        owner::call(owner::Class::Program, || unsafe { test_open_cache(up) });

        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for id in [f_o1, f_o2, f_o3] {
            compile_fn(up, id);
        }

        // Seed disk cache: f_o1 at O1 (<=3), f_o2 at O2 (5), f_o3 at full PGO O3 (7).
        assert!(unsafe { compile_tier1(up, f_o3) }, "f_o3 reaches full PGO O3");
        let rank_of = |slot: u32| -> Option<Option<u8>> {
            owner::call(owner::Class::Program, || unsafe {
                let u = &mut *up;
                let mut c = u.cache.take().unwrap();
                let r = c.slot_entry_rank(u, slot);
                u.cache = Some(c);
                r
            })
        };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let bytes = vec![0x90u8; 32];
            if let Some(c) = u.cache.take() {
                let p1 = c.defer_record_as(u, f_o1, &bytes, &[], &[], 1, crate::cache::RecKind::First, None);
                let p2 = c.defer_record_as(u, f_o2, &bytes, &[], &[], 1, crate::cache::RecKind::O2, None);
                u.cache = Some(c);
                if let Some(p) = p1 { u.defer_cache_record(p); }
                if let Some(p) = p2 { u.defer_cache_record(p); }
            }
            let _ = test_write_cache(up);
            // Mark f_o1 and f_o2 as already linked warm slots to prove RecKind::O3Baseline still upgrades them.
            if let Some(c) = u.cache.as_mut() {
                c.test_mark_linked(f_o1);
                c.test_mark_linked(f_o2);
            }
        });
        assert!(rank_of(f_o1).flatten().is_some_and(|r| r <= 3), "f_o1 starts <= O1 rank: {:?}", rank_of(f_o1));
        assert_eq!(rank_of(f_o2), Some(Some(5)), "f_o2 starts at O2 rank 5");
        assert_eq!(rank_of(f_o3), Some(Some(7)), "f_o3 starts at full O3 rank 7");

        // O3Baseline upgrades both already-linked O1 (f_o1) and O2 (f_o2) slots to rank 6.
        assert_eq!(unsafe { run_compile(up, f_o1, cfg, Work::Idle(0)) }, Outcome::Installed);
        assert_eq!(unsafe { run_compile(up, f_o2, cfg, Work::Idle(0)) }, Outcome::Installed);
        let written = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(written >= 2, "both O3Baseline upgrades must persist to disk cache");
        assert_eq!(rank_of(f_o1), Some(Some(6)), "f_o1 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");
        assert_eq!(rank_of(f_o2), Some(Some(6)), "f_o2 upgraded to rank 6 (TIER_O3 | TIER_PROVISIONAL)");

        // O3Baseline must NOT overwrite rank 6, O2 must NOT downgrade rank 6, and O3Baseline must NOT downgrade rank 7.
        let (w_dup, w_o2, w_o3_true, w_o3_false) = owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let bytes = vec![0x90u8; 40];
            let digest = crate::gate::of_func(u.fns[f_o2 as usize].meta().rir.as_ref().unwrap());
            let defer_o3b = |u: &mut Unit, slot: u32| {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_o3_baseline(u, slot, &bytes, &[], &[], 1, &[], &[], digest.clone());
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_dup = defer_o3b(u, f_o2);
            let w_o2 = {
                let c = u.cache.take().unwrap();
                let p = c.defer_record_as(u, f_o2, &bytes, &[], &[], 1, crate::cache::RecKind::O2, None);
                u.cache = Some(c);
                if let Some(p) = p { u.defer_cache_record(p); }
                test_write_cache(u)
            };
            let w_o3_true = defer_o3b(u, f_o3);
            // Even if f.o3 were transiently false against a rank-7 entry on disk, record_entry rejects rank >= 6.
            u.fns[f_o3 as usize].set_o3(false, Ordering::Relaxed);
            let w_o3_false = defer_o3b(u, f_o3);
            u.fns[f_o3 as usize].set_o3(true, Ordering::Relaxed);
            (w_dup, w_o2, w_o3_true, w_o3_false)
        });
        assert_eq!(w_dup, 0, "O3Baseline must not rewrite existing rank-6 entry");
        assert_eq!(w_o2, 0, "O2 must not downgrade rank-6 entry");
        assert_eq!(w_o3_true, 0, "O3Baseline must not overwrite f.o3 == true slot");
        assert_eq!(w_o3_false, 0, "O3Baseline must not downgrade rank-7 disk entry");
        assert_eq!(rank_of(f_o2), Some(Some(6)));
        assert_eq!(rank_of(f_o3), Some(Some(7)));

        // Full PGO O3 (rank 7) always upgrades a rank-6 O3Baseline entry.
        assert!(unsafe { compile_tier1(up, f_o1) }, "f_o1 promotes to full PGO O3");
        let w_full = owner::call(owner::Class::Program, || unsafe { test_write_cache(up) });
        assert!(w_full >= 1, "rank-7 PGO O3 must replace rank-6 O3Baseline");
        assert_eq!(rank_of(f_o1), Some(Some(7)), "f_o1 upgraded from rank 6 to rank 7");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        let _ = std::fs::remove_dir_all(&dir);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_bails_on_ui_busy_and_ram_floor() {
        isolated_test!(o3_baseline_bails_on_ui_busy_and_ram_floor);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        assert!(!O3BaselineConfig::default().enabled, "O3Baseline must default to disabled");

        static TEST_UI_BUSY: AtomicBool = AtomicBool::new(false);
        static TEST_FREE_RAM: AtomicU64 = AtomicU64::new(1 << 30);
        fn probe_busy() -> bool { TEST_UI_BUSY.load(Ordering::Acquire) }
        fn probe_ram() -> u64 { TEST_FREE_RAM.load(Ordering::Acquire) }

        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_bail",
            "#![no_std] pub fn work(x: u64) -> u64 { x.wrapping_mul(17).wrapping_add(3) }",
            &["work"],
            false,
        );
        let up = &mut *u as *mut Unit;
        let cfg = O3BaselineConfig {
            min_free_ram_bytes: 256 << 20,
            max_code_bytes: 64 << 10,
            ..test_cfg()
        };
        arm_baseline_env(up, cfg);
        set_o3_baseline_probes(probe_busy, probe_ram);

        // Admission checks: idle + RAM ok + under cap -> admitted; busy / low RAM / code cap -> paused.
        assert!(unsafe { admitted(up, cfg) }, "idle with RAM above floor must admit");
        TEST_UI_BUSY.store(true, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg) }, "ui_busy_probe pauses admission");
        TEST_UI_BUSY.store(false, Ordering::Release);
        TEST_FREE_RAM.store((256 << 20) - 1, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg) }, "RAM below floor pauses admission");
        TEST_FREE_RAM.store(1 << 30, Ordering::Release);
        O3B_CODE_BYTES.store(cfg.max_code_bytes, Ordering::Relaxed);
        assert!(!unsafe { admitted(up, cfg) }, "O3B_CODE_BYTES >= max_code_bytes pauses admission");
        O3B_CODE_BYTES.store(0, Ordering::Relaxed);
        assert!(unsafe { admitted(up, cfg) });

        // A whole pool turn can pass while the idle compiler is descheduled.
        // Its old timer must never exclude an elected slot from prewarm.
        {
            let _scope = CompileScope::enter(up as usize, Work::Idle(0), cfg);
            let one = pause_idle_sweep();
            let two = pause_idle_sweep();
            drop(one);
            assert!(!unsafe { admitted(up, cfg) });
            assert!(unsafe { admitted_for(up, cfg, Work::Selected) });
            drop(two);
            assert!(unsafe { admitted(up, cfg) });
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<O3BaselineBail>(), Some(&O3BaselineBail::Transient));
        }
        {
            let _hold = pause_idle_sweep();
            let _scope = CompileScope::enter(up as usize, Work::Selected, cfg);
            compile_checkpoint();
        }

        // Mid-compile bail via compile_checkpoint() under CompileScope without counting O3 panics.
        let panics0 = TIER1_PANICS.load(Ordering::Relaxed);
        let opt_panics0 = O3_OPT_PANICS[0].load(Ordering::Relaxed);
        {
            let _scope = CompileScope::enter(up as usize, Work::Idle(0), cfg);
            assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 1);
            // Idle: no bail.
            assert!(std::panic::catch_unwind(compile_checkpoint).is_ok());

            // ui_busy triggers immediate O3BaselineBail.
            TEST_UI_BUSY.store(true, Ordering::Release);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<O3BaselineBail>(), Some(&O3BaselineBail::Transient));
            TEST_UI_BUSY.store(false, Ordering::Release);

            // Demand compile triggers immediate O3BaselineBail.
            DEMAND_COMPILES.store(1, Ordering::SeqCst);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<O3BaselineBail>(), Some(&O3BaselineBail::Transient));
            DEMAND_COMPILES.store(0, Ordering::SeqCst);

            // RAM floor breach triggers immediate O3BaselineBail.
            TEST_FREE_RAM.store(64 << 20, Ordering::Release);
            let err = std::panic::catch_unwind(compile_checkpoint).unwrap_err();
            assert_eq!(err.downcast_ref::<O3BaselineBail>(), Some(&O3BaselineBail::Transient));
            {
                let _compiler = crate::zone_alloc::compiler();
                let _passes = crate::zone_alloc::watch_passes(2 * BURST_FLOOR, checkpoint);
                let _arena = crate::zone_alloc::job("O3Baseline", true);
                let bytes = std::hint::black_box(Vec::<u8>::with_capacity(BURST_FLOOR));
                let err = std::panic::catch_unwind(crate::zone_alloc::pass_checkpoint).unwrap_err();
                assert!(matches!(err.downcast_ref::<O3BaselineBail>(),
                    Some(O3BaselineBail::Pathological { reason: PathologicalReason::RamFloor, .. })));
                drop(bytes);
            }
            TEST_FREE_RAM.store(1 << 30, Ordering::Release);

            // optimize_tree_panicked re-throws O3BaselineBail without bumping panic counters.
            let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = optimize_tree_panicked(up, ids[0], Box::new(O3BaselineBail::Transient));
            }))
            .unwrap_err();
            assert!(err.is::<O3BaselineBail>(), "optimize_tree_panicked must propagate O3BaselineBail");
        }
        assert_eq!(O3B_ACTIVE.load(Ordering::Relaxed), 0);
        assert_eq!(TIER1_PANICS.load(Ordering::Relaxed), panics0, "O3BaselineBail must not increment TIER1_PANICS");
        assert_eq!(O3_OPT_PANICS[0].load(Ordering::Relaxed), opt_panics0, "O3BaselineBail must not increment O3_OPT_PANICS");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_baseline_yields_for_the_entire_busy_interval() {
        isolated_test!(o3_baseline_yields_for_the_entire_busy_interval);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        // A live trace, a game or video: every frame keeps the host's UI probe busy.
        static PRESENTING: AtomicBool = AtomicBool::new(true);
        fn probe_busy() -> bool { PRESENTING.load(Ordering::Acquire) }
        fn probe_ram() -> u64 { 1 << 30 }

        let (mut u, _ids) = crate::jit::tests::unit_of(
            "o3b_steady",
            "#![no_std] pub fn work(x: u64) -> u64 { x.wrapping_mul(17).wrapping_add(3) }",
            &["work"],
            false,
        );
        let up = &mut *u as *mut Unit;
        // The clock starts with the process. Size the quiet window to elapsed time,
        // so a stamp at its origin is old and a stamp taken now is fresh.
        std::thread::sleep(Duration::from_millis(100));
        let half = wall_ns() / 2;
        let cfg = O3BaselineConfig { demand_quiet_ns: half, ..test_cfg() };
        arm_baseline_env(up, cfg);
        set_o3_baseline_probes(probe_busy, probe_ram);
        let checkpoint_bails = || {
            let _scope = CompileScope::enter(up as usize, Work::Idle(0), cfg);
            std::panic::catch_unwind(compile_checkpoint)
                .is_err_and(|p| p.downcast_ref::<O3BaselineBail>() == Some(&O3BaselineBail::Transient))
        };

        for _ in 0..3 {
            assert!(!unsafe { admitted(up, cfg) }, "a busy UI holds the sweep");
            assert!(checkpoint_bails(), "a busy UI bails a running build");
        }
        PRESENTING.store(false, Ordering::Release);
        assert!(unsafe { admitted(up, cfg) });
        assert!(!checkpoint_bails());

        // A demand compile still holds the sweep and bails a running build.
        DEMAND_COMPILES.store(1, Ordering::SeqCst);
        assert!(!unsafe { admitted(up, cfg) }, "an open demand compile holds the sweep");
        assert!(checkpoint_bails(), "an open demand compile bails a running build");
        // Its end restarts the quiet window, however long frames have been presenting.
        DEMAND_COMPILES.store(0, Ordering::SeqCst);
        DEMAND_LAST.store(wall_ns(), Ordering::SeqCst);
        assert!(!unsafe { admitted(up, cfg) }, "a fresh demand compile restarts the quiet window");
        DEMAND_LAST.store(0, Ordering::SeqCst);
        assert!(unsafe { admitted(up, cfg) });

        // An explicit pool job's hold still defers the idle sweep.
        {
            let _hold = pause_idle_sweep();
            assert!(!unsafe { admitted(up, cfg) }, "an idle-sweep hold defers the sweep");
        }
        assert!(unsafe { admitted(up, cfg) });

        // A new interaction immediately takes priority again.
        PRESENTING.store(true, Ordering::Release);
        assert!(!unsafe { admitted(up, cfg) }, "a new busy streak holds the sweep again");

        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn o3_settled_ignores_o3_baseline_backlog() {
        isolated_test!(o3_settled_ignores_o3_baseline_backlog);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
#[inline(never)]
pub fn a(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 3; i += 1; } t }
#[inline(never)]
pub fn b(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 5; i += 1; } t }
#[inline(never)]
pub fn c(n: u64) -> u64 { let mut t = 0u64; let mut i = 0; while i < n { t = (t & 0x0fff_ffff) + i * 7; i += 1; } t }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_settled", src, &["a", "b", "c"], false);
        let up = &mut *u as *mut Unit;
        let cfg = test_cfg();
        arm_baseline_env(up, cfg);

        for &id in &ids {
            compile_fn(up, id);
        }
        let mut scan = Scan::new(0);
        assert!(unsafe { scan.resume(up, cfg) });
        let discovered = scan.slots();
        assert!(discovered.len() >= 3, "expected >= 3 eligible slots, got {}", discovered.len());

        // A foreground request after one visit must resume at the next slot, preserving rank.
        let mut partial = Scan::new(0);
        partial.retry = discovered.clone();
        let seen = Cell::new(false);
        owner::publish(|| unsafe { partial.batch(&*up, cfg, || seen.replace(true)) });
        assert_eq!(partial.next, 1);
        assert!(unsafe { partial.resume(up, cfg) });
        assert_eq!(partial.slots(), discovered);
        {
            let mut s = SWEEP.lock().unwrap_or_else(|e| e.into_inner());
            s.slots = discovered.clone();
        }
        O3_BASELINE_ELIGIBLE.store(discovered.len() as u32, Ordering::Relaxed);
        O3B_ACTIVE.store(1, Ordering::Relaxed);

        assert!(o3_settled(&u), "o3_settled must ignore O3Baseline backlog and active baseline worker");

        let tier1_before = TIER1_INSTALLS.load(Ordering::Relaxed);
        let settle_before = settle_activity();
        let installed_before = o3_baseline_counts().0;
        assert_eq!(unsafe { run_compile(up, ids[0], cfg, Work::Idle(0)) }, Outcome::Installed);
        assert_eq!(TIER1_INSTALLS.load(Ordering::Relaxed), tier1_before, "O3Baseline must not bump TIER1_INSTALLS");
        assert_eq!(settle_activity(), settle_before, "O3Baseline must not bump settle_activity");
        assert_eq!(o3_baseline_counts().0, installed_before + 1);
        assert!(o3_settled(&u));

        O3B_ACTIVE.store(0, Ordering::Relaxed);
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn rearm_counter_and_queue_counting_never_leave_stub_on_queued_slot() {
        isolated_test!(rearm_counter_and_queue_counting_never_leave_stub_on_queued_slot);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        const N: usize = 256;
        let mut src = String::from("#![no_std]\n");
        let mut names_owned = Vec::with_capacity(N);
        for i in 0..N {
            let _ = writeln!(src, "pub fn f{i}(x: u64) -> u64 {{ x.wrapping_add({i}) }}");
            names_owned.push(format!("f{i}"));
        }
        let names: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_rearm_race", &src, &names, false);
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        // Give every slot a distinct non-zero synthetic code address and arm its counter.
        let base_code = |slot: u32, ver: u64| -> u64 { 0x1000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c0 = base_code(id, 1);
                u.fns[id as usize].set_compiled(true);
                u.fns[id as usize].code = c0;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c0, Ordering::SeqCst);
                u.arm_counter(id, c0);
            }
        });

        // Deterministic Interleaving A: queue_counting wins before rearm_counter.
        let s0 = ids[0];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s0);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), old_stub);
            let new_code = base_code(s0, 2);
            SlotWord::of(&u.slots, s0).store(new_code, Ordering::SeqCst);
            u.fns[s0 as usize].code = new_code;
            assert!(queue_counting(u, s0, rec, Q_CALLS, 50));
            assert!(!u.rearm_counter(s0, new_code));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_code);
            assert_ne!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), (*rec.add(2)).load(Ordering::Acquire));
        });

        // Deterministic T_REARMING exclusion + rt_hot + queue_now.
        let s1 = ids[1];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s1);
            let code = (*rec.add(1)).load(Ordering::Acquire);
            let stub = (*rec.add(2)).load(Ordering::Acquire);
            (*rec.add(3)).store(T_REARMING, Ordering::SeqCst);
            assert!(!queue_counting(u, s1, rec, Q_CALLS, 50), "queue_counting must refuse T_REARMING");
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_REARMING);
            let ret = rt_hot(u64::from(s1));
            assert_eq!(ret, code, "rt_hot under T_REARMING must return rec[1] code, never stub");
            assert_ne!(ret, stub);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_REARMING);
            // Restore to T_COUNTING and verify queue_now strips stub before publishing T_QUEUED.
            (*rec.add(3)).store(T_COUNTING, Ordering::SeqCst);
            assert!(queue_now(u, s1, Q_MARKED, 50));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s1).load(Ordering::SeqCst), code);
        });

        // Deterministic Interleaving B: rearm_counter finishes before queue_counting.
        let s2 = ids[2];
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s2);
            let new_code = base_code(s2, 2);
            SlotWord::of(&u.slots, s2).store(new_code, Ordering::SeqCst);
            u.fns[s2 as usize].code = new_code;
            assert!(u.rearm_counter(s2, new_code));
            let new_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), new_stub);
            assert!(queue_counting(u, s2, rec, Q_CALLS, 50));
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_QUEUED);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), new_code);
        });

        // Concurrent 256-slot race stress: owner rearm_counter vs 2 app threads calling queue_counting + rt_hot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c0 = base_code(id, 3);
                u.fns[id as usize].code = c0;
                SlotWord::of(&u.slots, id).store(c0, Ordering::SeqCst);
                u.arm_after_patch(id, c0);
            }
        });
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let up_addr = up as usize;
        let ids_a = ids.clone();
        let ids_b = ids.clone();
        let b1 = barrier.clone();
        let b2 = barrier.clone();
        let t1 = std::thread::spawn(move || {
            let u = unsafe { &*(up_addr as *const Unit) };
            b1.wait();
            for &id in &ids_a {
                unsafe {
                    let rec = tier_rec(&u.slots, id);
                    let _ = queue_counting(u, id, rec, Q_CALLS, 100);
                }
            }
        });
        let t2 = std::thread::spawn(move || {
            let u = unsafe { &*(up_addr as *const Unit) };
            b2.wait();
            for &id in ids_b.iter().rev() {
                unsafe {
                    let rec = tier_rec(&u.slots, id);
                    let stub_before = (*rec.add(2)).load(Ordering::Acquire);
                    let ret = rt_hot(u64::from(id));
                    assert_ne!(ret, stub_before, "rt_hot must never return count stub for slot {id}");
                    let _ = queue_counting(u, id, rec, Q_LOOP, 100);
                }
            }
        });
        barrier.wait();
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for round in 4u64..8 {
                for &id in &ids {
                    let c = base_code(id, round);
                    u.fns[id as usize].code = c;
                    SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                    let _ = u.rearm_counter(id, c);
                }
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
        drain_tier_inbox();

        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            for &id in &ids {
                let rec = tier_rec(&u.slots, id);
                let st = (*rec.add(3)).load(Ordering::SeqCst);
                let sw = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
                let stub = (*rec.add(2)).load(Ordering::Acquire);
                let code = (*rec.add(1)).load(Ordering::Acquire);
                assert!(matches!(st, T_COUNTING | T_QUEUED), "slot {id} stuck in transient state {st}");
                if st == T_QUEUED {
                    assert_ne!(sw, stub, "queued slot {id} left pointing at stub {stub:#x}");
                    assert_ne!(sw, 0);
                } else {
                    assert_eq!(sw, stub, "counting slot {id} must point at its stub");
                    assert_ne!(stub, 0);
                    assert_ne!(code, 0);
                }
            }
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn patch_aba_and_duplicate_inbox_push_are_safe() {
        isolated_test!(patch_aba_and_duplicate_inbox_push_are_safe);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        let src = r#"#![no_std]
pub fn s0(x: u64) -> u64 { x + 1 }
pub fn s1(x: u64) -> u64 { x + 2 }
pub fn s2(x: u64) -> u64 { x + 3 }
pub fn s3(x: u64) -> u64 { x + 4 }
pub fn s4(x: u64) -> u64 { x + 5 }
pub fn s5(x: u64) -> u64 { x + 6 }
pub fn s6(x: u64) -> u64 { x + 7 }
pub fn s7(x: u64) -> u64 { x + 8 }
pub fn s8(x: u64) -> u64 { x + 9 }
"#;
        let (mut u, ids) = crate::jit::tests::unit_of(
            "o3b_patch_aba",
            src,
            &["s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8"],
            false,
        );
        let [s0, s1, s2, s3, s4, s5, s6, s7, s8] = [
            ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7], ids[8],
        ];
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        let code_of = |slot: u32, ver: u64| -> u64 { 0x2000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c = code_of(id, 1);
                u.fns[id as usize].set_compiled(true);
                u.fns[id as usize].code = c;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                u.arm_counter(id, c);
            }
        });

        // 1. Live-patch ABA: descheduled queue_counting holding `tok1` is invalidated by arm_after_patch.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s0);
            let old_code = (*rec.add(1)).load(Ordering::Acquire);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            let tok1 = next_queue_tok();
            assert!((*rec.add(3)).compare_exchange(T_COUNTING, tok1, Ordering::SeqCst, Ordering::SeqCst).is_ok());
            // Owner installs patched code and calls arm_after_patch while tok1 is in flight.
            let new_code = code_of(s0, 2);
            u.fns[s0 as usize].code = new_code;
            u.fns[s0 as usize].meta_mut().patch_gen = 1;
            SlotWord::of(&u.slots, s0).store(new_code, Ordering::SeqCst);
            u.arm_after_patch(s0, new_code);
            let new_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_stub);
            // Resumed stale thread sees rec[3] != tok1 and its old stub CAS fails harmlessly.
            assert_ne!((*rec.add(3)).load(Ordering::SeqCst), tok1);
            assert!(SlotWord::of(&u.slots, s0).compare_exchange(old_stub, old_code, Ordering::SeqCst, Ordering::SeqCst).is_err());
            assert!((*rec.add(3)).compare_exchange(tok1, T_QUEUED, Ordering::SeqCst, Ordering::SeqCst).is_err());
            assert_eq!(SlotWord::of(&u.slots, s0).load(Ordering::SeqCst), new_stub);
        });

        // 2. Duplicate tier_inbox_push without drain terminates cleanly with 1 enqueue and masked tier_why.
        let _ = queue::quit();
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            let rec = tier_rec(&u.slots, s1);
            (*rec.add(3)).store(T_QUEUED, Ordering::SeqCst);
            tier_inbox_push(rec, s1, Q_CALLS, 111);
            assert_ne!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "INBOX_QUEUED bit set");
            assert_eq!((tier_why(rec).load(Ordering::Acquire) & INBOX_WHY_MASK) as u8, Q_CALLS, "tier_why masks INBOX_QUEUED");
            // Second push before drain must NOT link a duplicate node / cycle into TIER_INBOX.
            tier_inbox_push(rec, s1, Q_LOOP, 222);
            assert_eq!((tier_why(rec).load(Ordering::Acquire) & INBOX_WHY_MASK) as u8, Q_LOOP, "second push updates reason while keeping INBOX_QUEUED");
        });
        let q_before = queue::counts()[2];
        drain_tier_inbox();
        assert!(TIER_INBOX.is_empty(), "drain_tier_inbox terminated without cycling");
        assert_eq!(queue::counts()[2], q_before + 1, "duplicate push enqueued exactly once");
        owner::call(owner::Class::Program, || unsafe {
            let rec = tier_rec(&(*up).slots, s1);
            assert_eq!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "INBOX_QUEUED cleared after drain");
        });
        let _ = queue::quit();

        // 3. arm_after_patch decrements FINAL_SLOTS on is_unfinal_tok, and arm_counter_with_flags
        // publishes SlotWord == new_stub before T_COUNTING on a fresh (rec[3] == 0) slot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let f0 = FINAL_SLOTS.load(Ordering::Relaxed);
            let rec2 = tier_rec(&u.slots, s2);
            let tok_u = next_unfinal_tok();
            assert!(is_unfinal_tok(tok_u));
            (*rec2.add(3)).store(tok_u, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
            let nc2 = code_of(s2, 2);
            u.fns[s2 as usize].code = nc2;
            SlotWord::of(&u.slots, s2).store(nc2, Ordering::SeqCst);
            u.arm_after_patch(s2, nc2);
            assert_eq!((*rec2.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s2).load(Ordering::SeqCst), (*rec2.add(2)).load(Ordering::Acquire));
            assert_eq!((*rec2.add(1)).load(Ordering::Acquire), nc2);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), f0, "arm_after_patch decremented FINAL_SLOTS by 1 on unfinal_tok");

            let rec3 = tier_rec(&u.slots, s3);
            (*rec3.add(3)).store(0, Ordering::SeqCst);
            let nc3 = code_of(s3, 2);
            u.fns[s3 as usize].code = nc3;
            SlotWord::of(&u.slots, s3).store(nc3, Ordering::SeqCst);
            u.arm_counter(s3, nc3);
            assert_eq!((*rec3.add(3)).load(Ordering::SeqCst), T_COUNTING);
            assert_eq!(SlotWord::of(&u.slots, s3).load(Ordering::SeqCst), (*rec3.add(2)).load(Ordering::Acquire));
            assert_eq!((*rec3.add(1)).load(Ordering::Acquire), nc3);
        });

        // 4. Replaced-body T_FINAL guard: arm_after_patch clears rec[2] leaving rec[1] != new_code,
        // so settle_unfinal refuses and never installs a stale stub over the patched body.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let rec = tier_rec(&u.slots, s4);
            let old_code = (*rec.add(1)).load(Ordering::Acquire);
            let old_stub = (*rec.add(2)).load(Ordering::Acquire);
            assert_ne!(old_stub, 0);
            SlotWord::of(&u.slots, s4).store(old_code, Ordering::SeqCst);
            (*rec.add(3)).store(T_FINAL, Ordering::SeqCst);
            FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);

            let new_code = code_of(s4, 2);
            u.fns[s4 as usize].code = new_code;
            u.fns[s4 as usize].meta_mut().patch_gen = 1;
            SlotWord::of(&u.slots, s4).store(new_code, Ordering::SeqCst);
            u.arm_after_patch(s4, new_code);

            assert_eq!((*rec.add(3)).load(Ordering::SeqCst), T_FINAL);
            assert_eq!((*rec.add(2)).load(Ordering::SeqCst), 0, "stale stub cleared on T_FINAL patch");
            assert_eq!((*rec.add(1)).load(Ordering::Acquire), old_code, "rec[1] preserved for periodic recount");
            let th = u.tier1.as_ref().unwrap().threshold;
            assert!(!settle_unfinal(u, s4, th), "settle_unfinal must refuse patched T_FINAL without stub");
            assert_eq!(SlotWord::of(&u.slots, s4).load(Ordering::SeqCst), new_code);
        });

        // 5. Missing-stub T_FINAL materialization and descheduled unfinal_tok non-blocking contention
        // in materialize_final_stubs_batch & materialize_unfinal_stubs (Rule I-PUB: zero spins).
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            // s5: T_FINAL with rec[2] == 0 -> materialize_final_stubs_batch materializes fresh stub and stays T_FINAL.
            let rec5 = tier_rec(&u.slots, s5);
            let c5 = u.fns[s5 as usize].code;
            SlotWord::of(&u.slots, s5).store(c5, Ordering::SeqCst);
            (*rec5.add(2)).store(0, Ordering::SeqCst);
            (*rec5.add(3)).store(T_FINAL, Ordering::SeqCst);
            u.materialize_final_stubs_batch(&[s5], false);
            assert_eq!((*rec5.add(3)).load(Ordering::SeqCst), T_FINAL, "stays T_FINAL after stub materialization");
            assert_ne!((*rec5.add(2)).load(Ordering::Acquire), 0, "fresh stub published");
            assert_eq!((*rec5.add(1)).load(Ordering::Acquire), c5);

            // s6: descheduled unfinal_tok with missing stub -> neither materialize_final_stubs_batch nor
            // materialize_unfinal_stubs spins; materialize_unfinal_stubs defers s6 to its retry list.
            let rec6 = tier_rec(&u.slots, s6);
            let c6 = u.fns[s6 as usize].code;
            let tok6 = next_unfinal_tok();
            SlotWord::of(&u.slots, s6).store(c6, Ordering::SeqCst);
            (*rec6.add(1)).store(c6, Ordering::SeqCst);
            (*rec6.add(2)).store(0, Ordering::SeqCst);
            (*rec6.add(3)).store(tok6, Ordering::SeqCst);
            u.materialize_final_stubs_batch(&[s6], false);
            assert_eq!((*rec6.add(3)).load(Ordering::SeqCst), tok6, "batch skipped pre-existing unfinal_tok without spinning");
            let retry = u.materialize_unfinal_stubs(&[s6]);
            assert_eq!(retry, vec![s6], "descheduled unfinal_tok deferred to retry list without spinning");
        });

        // 6. rollback_gen clears tier_rec (rec[3]=0, rec[2]=0, rec[1]=restored, FINAL_SLOTS balanced, o3_baseline=false)
        // and count_again_now never leaves a stub on an invalidated/rolled-back slot.
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            let f0 = FINAL_SLOTS.load(Ordering::Relaxed);
            for (slot, state) in [(s7, T_FINAL), (s8, next_unfinal_tok())] {
                let prev_code = code_of(slot, 1);
                let patched_code = code_of(slot, 2);
                let f = &mut u.fns[slot as usize];
                f.meta_mut().history.get_or_insert_with(Default::default).prev.push((prev_code, 64, PcMap::default(), 0));
                f.code = patched_code;
                f.code_len = 64;
                f.meta_mut().patch_gen = 7;
                f.set_o3_baseline(true, Ordering::Relaxed);
                let rec = tier_rec(&u.slots, slot);
                (*rec.add(1)).store(patched_code, Ordering::SeqCst);
                (*rec.add(3)).store(state, Ordering::SeqCst);
                FINAL_SLOTS.fetch_add(1, Ordering::Relaxed);
            }
            let rolled = u.rollback_gen(7);
            assert_eq!(rolled.len(), 2);
            assert_eq!(FINAL_SLOTS.load(Ordering::Relaxed), f0, "rollback_gen balanced FINAL_SLOTS");
            for slot in [s7, s8] {
                let prev_code = code_of(slot, 1);
                let rec = tier_rec(&u.slots, slot);
                assert_eq!((*rec.add(3)).load(Ordering::SeqCst), 0, "rollback_gen cleared rec[3]");
                assert_eq!((*rec.add(2)).load(Ordering::SeqCst), 0, "rollback_gen cleared rec[2]");
                assert_eq!((*rec.add(1)).load(Ordering::SeqCst), prev_code, "rollback_gen updated rec[1]");
                assert!(!u.fns[slot as usize].is_o3_baseline(Ordering::Acquire), "rollback_gen cleared o3_baseline");
                assert_eq!(SlotWord::of(&u.slots, slot).load(Ordering::SeqCst), prev_code);
            }
            // count_again_now refuses a slot whose rec[2] == 0 (after rollback) without touching SlotWord.
            let rec7 = tier_rec(&u.slots, s7);
            let prev7 = code_of(s7, 1);
            (*rec7.add(3)).store(T_QUEUED, Ordering::SeqCst);
            count_again_now(up, s7);
            assert_eq!(SlotWord::of(&u.slots, s7).load(Ordering::SeqCst), prev7);
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }

    #[test]
    fn concurrent_patch_rearm_queue_and_inbox_stress() {
        isolated_test!(concurrent_patch_rearm_queue_and_inbox_stress);
        crate::borrowck::lazy::disable_gandalf();
        queue::stop_workers(Duration::from_secs(1));

        const N: usize = 128;
        let mut src = String::from("#![no_std]\n");
        let mut names_owned = Vec::with_capacity(N);
        for i in 0..N {
            let _ = writeln!(src, "pub fn g{i}(x: u64) -> u64 {{ x.wrapping_add({i}) }}");
            names_owned.push(format!("g{i}"));
        }
        let names: Vec<&str> = names_owned.iter().map(String::as_str).collect();
        let (mut u, ids) = crate::jit::tests::unit_of("o3b_stress", &src, &names, false);
        let up = &mut *u as *mut Unit;
        TIER_UNIT.store(up, Ordering::SeqCst);
        unsafe { UNIT = up };

        let code_of = |slot: u32, ver: u64| -> u64 { 0x3000_0000 + (u64::from(slot) << 12) + (ver << 4) };
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for &id in &ids {
                let c = code_of(id, 1);
                u.fns[id as usize].set_compiled(true);
                u.fns[id as usize].code = c;
                u.fns[id as usize].code_len = 64;
                SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                u.arm_counter(id, c);
            }
        });

        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let up_addr = up as usize;

        let spawn_app = |rev: bool| {
            let stop = stop.clone();
            let barrier = barrier.clone();
            let ids = ids.clone();
            std::thread::spawn(move || {
                let u = unsafe { &*(up_addr as *const Unit) };
                barrier.wait();
                let mut iter = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let slice = if rev { ids.iter().rev().copied().collect::<Vec<_>>() } else { ids.clone() };
                    for id in slice {
                        unsafe {
                            let rec = tier_rec(&u.slots, id);
                            let stub_before = (*rec.add(2)).load(Ordering::Acquire);
                            if (iter + u64::from(id)) & 1 == 0 {
                                let _ = queue_counting(u, id, rec, Q_CALLS, 80);
                            } else {
                                let ret = rt_hot(u64::from(id));
                                assert_ne!(ret, 0, "rt_hot returned null for slot {id}");
                                if stub_before != 0 {
                                    // A stub address is never valid target code to jump into from rt_hot.
                                    assert_ne!(ret, stub_before, "rt_hot returned stub for slot {id}");
                                }
                            }
                        }
                    }
                    iter = iter.wrapping_add(1);
                }
            })
        };
        let app1 = spawn_app(false);
        let app2 = spawn_app(true);
        let drain_stop = stop.clone();
        let drain_barrier = barrier.clone();
        let drainer = std::thread::spawn(move || {
            drain_barrier.wait();
            while !drain_stop.load(Ordering::Relaxed) {
                drain_tier_inbox();
                std::thread::yield_now();
            }
            drain_tier_inbox();
        });

        barrier.wait();
        owner::call(owner::Class::Program, || unsafe {
            let u = &mut *up;
            for round in 2u64..18 {
                for (i, &id) in ids.iter().enumerate() {
                    let c = code_of(id, round);
                    u.fns[id as usize].code = c;
                    SlotWord::of(&u.slots, id).store(c, Ordering::SeqCst);
                    match (round as usize + i) % 3 {
                        0 => { let _ = u.rearm_counter(id, c); }
                        1 => {
                            u.fns[id as usize].meta_mut().patch_gen = round as u32;
                            u.arm_after_patch(id, c);
                        }
                        _ => {
                            let _ = queue_now(u, id, Q_MARKED, 50);
                        }
                    }
                }
            }
        });
        stop.store(true, Ordering::Release);
        app1.join().unwrap();
        app2.join().unwrap();
        drainer.join().unwrap();
        drain_tier_inbox();

        assert!(TIER_INBOX.is_empty(), "TIER_INBOX must drain completely with zero cycles");
        owner::call(owner::Class::Program, || unsafe {
            let u = &*up;
            for &id in &ids {
                let rec = tier_rec(&u.slots, id);
                let st = (*rec.add(3)).load(Ordering::SeqCst);
                let sw = SlotWord::of(&u.slots, id).load(Ordering::SeqCst);
                let stub = (*rec.add(2)).load(Ordering::Acquire);
                let code = (*rec.add(1)).load(Ordering::Acquire);
                assert!(matches!(st, T_COUNTING | T_QUEUED), "slot {id} stuck in transient state {st}");
                assert_eq!(tier_why(rec).load(Ordering::Acquire) & INBOX_QUEUED, 0, "slot {id} kept INBOX_QUEUED");
                if st == T_QUEUED {
                    assert_ne!(sw, stub, "queued slot {id} left pointing at stub");
                    assert_ne!(sw, 0);
                } else {
                    assert_eq!(sw, stub, "counting slot {id} must point at active stub");
                    assert_ne!(stub, 0);
                    assert_ne!(code, 0);
                }
            }
        });

        let _ = queue::quit();
        TIER_UNIT.store(std::ptr::null_mut(), Ordering::SeqCst);
        std::mem::forget(u);
    }
}
