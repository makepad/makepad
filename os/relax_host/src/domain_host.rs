//! Bare-metal MakepadOS `DomainHost` for `makepad-relax` (`apps/wm` JIT-starting child apps).
//!
//! Mirrors `tools/run/src/hal_host.rs` over `relax_compiler::domain`: when a privileged domain
//! (`makepad-app-wm`) sends `DomainStart` / `DomainStop` / `DomainRelaunch`, this host links
//! the requested app from the WM's generation or compiles it from `/src` (`MKPGIT01`),
//! enters it under `makepad_hal::with_launch`, and streams compile/run progress
//! back to the WM via `Hal::report_domain`. Each launch keeps its own progress and cancellation
//! and ends with one result. Beside a scope, the host itself starts the WM this way
//! (`start_desktop`), linked from the scope's generation when that holds it.

use makepad_hal::{domain_state, with_caps, with_launch, Caps, DomainHost, DomainLaunch, Hal};
use makepad_os_core::boot_splash::{demand_busy, demand_progress, LaunchPhases, LaunchProgress};
use makepad_os_core::jit_manifest::{optional_imports, PoolApp, PoolTarget};
use makepad_os_core::jit_prewarm::O3RuntimeTuning;
use makepad_os_core::pool_wire::{recipe::AppSeal, Cancel, Digest32, PoolLease, SourceFence};
use makepad_os_relax_host::{jit_cache, o3_prewarm};
use relax_compiler::cache::pool_publish::PoolPublisher;
use relax_compiler::cache::pool_runtime::{AppFactEnv, PoolGenerationLease};
use relax_compiler::domain::{self, AppSpec, Around, DomainState};
use relax_compiler::jit::{HydrateGate, HydrateState, PoolDemandRequest, SlabOffer, pool_link::{self, PoolHost, PoolLinkError, PoolLinkRequest}};
use relax_compiler::store::pool_pal::PoolStore;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock, RwLock};
use std::time::{Duration, Instant};

const WAITING_FOR_JIT: &str = "waiting for Relax";

/// A launch's phases in the order they first appear, weighted by their share of a typical warm
/// dock launch's time (prepare to main): "load", every crate's parse and collection, dominates.
/// A test domain returns to "link" after "checking tests".
static PHASES: LaunchPhases = LaunchPhases(&[
    (WAITING_FOR_JIT, 100),
    ("package graph", 20),
    ("resolve", 60),
    ("build scripts", 40),
    ("loading crates", 40),
    ("load", 600),
    ("link", 80),
    ("checking tests", 20),
    ("main", 40),
]);

/// A launch linked from the pool's stored code (`PoolLaunch::start_child`): between its package
/// graph and its main it opens its stored image, places its data, fills its function slots and
/// links its startup pack.
static DIRECT_PHASES: LaunchPhases = LaunchPhases(&[
    ("package graph", 20),
    ("map", 20),
    ("compile app", 180),
    ("place data", 280),
    ("prepare functions", 230),
    ("link", 230),
    ("main", 40),
]);

/// What the desktop shows for `phase`.
fn phase_text(phase: &str) -> &str {
    match phase {
        "map" => "opening stored code",
        "place data" => "placing data",
        "prepare functions" => "preparing functions",
        "link" => "linking startup code",
        other => other,
    }
}

/// How far a running app's launch view goes before the app's first frame, in percent.
const STARTING_PCT: f32 = 95.0;

/// How often running domains' JIT activity is checked: each frame at 60 fps while one of them
/// has yet to present its first frame (its launch view counts its functions), else less often.
/// With no launch in progress and no demand to wait out, the check sleeps until `wake_watch`.
const LAUNCH_TICK: Duration = Duration::from_nanos(16_666_667);
const WATCH_TICK: Duration = Duration::from_millis(50);

/// How often a launch waiting for the JIT's front end shows its progress and checks for a stop.
const JIT_WAIT_TICK: Duration = Duration::from_millis(100);

/// How long an app that was asked to quit has for it (it may be saving), and one that was not asked
/// or whose main has already ended.
const QUIT_WAIT: Duration = Duration::from_secs(20);
const KILL_WAIT: Duration = Duration::from_secs(2);
/// How long its threads may take to leave after that before the console names them.
const LEAVE_WAIT: Duration = Duration::from_secs(10);

/// The domain the supervisor runs the resident app in (`app_boot::supervisor`), which ends it itself.
pub(crate) static SUPERVISED: AtomicU32 = AtomicU32::new(0);

/// Ends what is left of app `id` once its main has returned, or after `wait`: as in a process, a
/// thread that spins or waits for ever holds neither a core nor the app's memory then.
pub(crate) fn end_left_over(id: domain::DomainId, wait: Duration) {
    let base = |id| domain::info(id).map_or(0, |d| d.base);
    let run = base(id);
    if run == 0 { return; }
    let _kept = relax_compiler::zone_alloc::kept();
    let spawned = std::thread::Builder::new().name("domain-end".into()).spawn(move || {
        match domain::end_app(id, wait, LEAVE_WAIT) {
            Some(end) if end.threads != 0 => println!("[domain-host] domain={id} {}", end.line()),
            Some(_) => {}
            // It ended, or runs its parent's code, which goes on.
            None if base(id) == run => domain::report_retained(id),
            None => {}
        }
    });
    if let Err(e) = spawned { eprintln!("[domain-host] domain={id}: its threads leave on their own time ({e})"); }
}

/// A callback of session `id` has held an audio device's thread for `ran`: its app is over, so that
/// the device plays on for the others.
pub(crate) fn audio_stalled(id: u32, ran: Duration) {
    let _kept = relax_compiler::zone_alloc::kept();
    let why = format!("an audio callback did not return in {} s", ran.as_secs());
    println!("[domain-host] domain={id}: {why}");
    // (the app in the host's own domain ends with the image only)
    if id != 0 { domain::crash(id, &why); }
}

/// The time between an app's failure and its next start: a second at first, twice as long after
/// each further failure up to a minute, and from the start again once a run went well for a while.
pub(crate) struct Backoff { fails: u32 }

impl Backoff {
    const LONGEST: Duration = Duration::from_secs(60);
    const CALM: Duration = Duration::from_secs(600);

    /// The failures since the last calm run.
    pub fn fails(&self) -> u32 { self.fails }

    pub const fn new() -> Self { Self { fails: 0 } }

    /// The wait after a run that failed after `ran`. It counts for one failure: the starts that
    /// fail before there is a next run have run for no time.
    pub fn after(&mut self, ran: &mut Duration) -> Duration {
        if std::mem::take(ran) >= Self::CALM { self.fails = 0; }
        let wait = Duration::from_secs(1 << self.fails.min(6)).min(Self::LONGEST);
        self.fails = self.fails.saturating_add(1);
        wait
    }
}

static REGISTERED: Once = Once::new();
/// The host `register` set up: the HAL's, and the one the host starts the desktop with.
static DOMAIN_HOST: OnceLock<Arc<BaremetalDomainHost>> = OnceLock::new();

/// Free RAM a compiler front needs to attach, take an edit and launch the app with it: the scope's
/// takes 1.3 GiB at its peak. The device goes down when RAM runs out, so without it nothing starts.
pub(crate) const FRONT_RAM: u64 = 1536 << 20;

/// How often a launch in progress measures the free RAM. The probe trims the kernel's heap, so
/// the link's many cancel checks share one reading.
const RAM_SAMPLE: Duration = Duration::from_millis(20);

/// The board's RAM as launches see it. Allocation is infallible below them (std, the compiler), so
/// a launch must end while there is still RAM: what the desktop, the running apps and a kernel
/// update need stays free. There is no fixed limit for an app: it may take all RAM above that.
pub(crate) static RAM: RamBudget = RamBudget::new(
    || crate::domain_host::PAL.get().map_or(u64::MAX, |pal| (pal.free_frames)().saturating_mul(pal.page_size)),
    || crate::domain_host::PAL.get().map_or(0, |pal|
        O3RuntimeTuning::for_machine(pal.cpu_count as usize, pal.total_ram_bytes, false).min_free_ram_bytes),
);

pub(crate) struct RamBudget {
    free: fn() -> u64,
    reserve: fn() -> u64,
    /// The launches in progress, the newest last.
    launches: Mutex<Vec<u64>>,
    next: AtomicU64,
}

impl RamBudget {
    pub const fn new(free: fn() -> u64, reserve: fn() -> u64) -> Self {
        Self { free, reserve, launches: Mutex::new(Vec::new()), next: AtomicU64::new(0) }
    }

    /// Whether `needed` bytes are free, and more than the reserve. The allocators' idle pages go
    /// back before the answer is no.
    pub fn room(&self, needed: u64) -> Result<(), String> {
        let reserve = (self.reserve)();
        let needed = needed.max(reserve.saturating_add(1));
        if (self.free)() >= needed { return Ok(()); }
        relax_compiler::memstat::release_unused_heap_pages();
        let free = (self.free)();
        if free >= needed { return Ok(()); }
        Err(format!("not enough memory: {} MiB are free, {} MiB are needed and {} MiB of them stay reserved for the system",
            free >> 20, needed.div_ceil(1 << 20), reserve >> 20))
    }

    /// Lets a launch in when there is `room`, and counts it until its budget closes.
    pub fn admit(&'static self) -> Result<LaunchBudget, String> {
        self.room(0)?;
        let _kept = relax_compiler::zone_alloc::kept();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.launches).push(id);
        Ok(LaunchBudget { ram: self, id, since: Instant::now(), next_sample: AtomicU64::new(0), short: OnceLock::new() })
    }

    /// Runs `task`, work the running app does without, when there is `room`. Its own checks end
    /// it early when RAM gets short later on.
    pub fn run_optional(&self, what: &str, task: impl FnOnce()) -> bool {
        match self.room(0) {
            Ok(()) => { task(); true }
            Err(why) => {
                println!("[domain-host] {what} skipped, calls link on demand: {why}");
                false
            }
        }
    }
}

/// One launch's hold on the RAM above the reserve, until it runs or fails.
pub(crate) struct LaunchBudget {
    ram: &'static RamBudget,
    id: u64,
    since: Instant,
    next_sample: AtomicU64,
    /// The free RAM that ended the launch.
    short: OnceLock<u64>,
}

impl LaunchBudget {
    /// Whether this launch has to end: free RAM fell into the reserve, and no launch is newer.
    /// The newest goes first, and what it gives back may let the others finish. Allocates nothing.
    pub fn over(&self) -> bool {
        if self.short.get().is_some() { return true; }
        let now = self.since.elapsed().as_nanos() as u64;
        let due = self.next_sample.load(Ordering::Relaxed);
        if now < due || self.next_sample.compare_exchange(due, now + RAM_SAMPLE.as_nanos() as u64, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return false;
        }
        let free = (self.ram.free)();
        if free >= (self.ram.reserve)() || lock(&self.ram.launches).last() != Some(&self.id) { return false; }
        let _ = self.short.set(free);
        true
    }

    /// Why the launch had to end, if it had to.
    pub fn refusal(&self) -> Option<String> {
        self.short.get().map(|free| format!("out of memory while starting: {} MiB were left and {} MiB stay reserved for the system",
            free >> 20, (self.ram.reserve)() >> 20))
    }

    /// The launch is over: from here on it neither counts nor ends for want of RAM.
    fn close(&self) { lock(&self.ram.launches).retain(|&id| id != self.id); }
}

impl Cancel for LaunchBudget {
    fn cancelled(&self) -> bool { self.over() }
}

impl Drop for LaunchBudget {
    fn drop(&mut self) { self.close(); }
}

/// Where a run's code comes from.
pub(crate) enum LaunchCode {
    /// An installed archive, which holds the run's other apps too.
    Archive(crate::app_boot::OpenArchive),
    /// A generation this device published. Children link from the newest one on the run's seal and
    /// source fence, each under a lease of its own.
    Pool(PoolGenerationLease<PoolPublisher<PoolStore>>),
}

impl LaunchCode {
    /// Its name in the launch marks (`crash_reports::LaunchStrikes`).
    pub fn mark(&self) -> String {
        match self {
            Self::Archive(open) => format!("archive-{}", open.generation),
            Self::Pool(lease) => format!("pool-{}", lease.selector().current.generation),
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::Archive(open) => open.generation,
            Self::Pool(lease) => lease.selector().current.generation,
        }
    }

    /// The slabs of `seal`'s app in it, for one launch.
    pub fn slabs(&self, seal: &AppSeal) -> Option<SlabOffer> {
        match self {
            Self::Archive(_) => installed_slabs(seal),
            Self::Pool(_) => pool_slabs(seal),
        }
    }
}

/// The installed slabs of an archive's apps (`jit_cache_pack::SLABS_DIR`).
const SLABS: &str = "/cache/slabs";

/// The installed slabs of `seal`'s app, for one launch from the archive they were made from.
pub(crate) fn installed_slabs(seal: &AppSeal) -> Option<SlabOffer> { SlabOffer::of_dir(std::path::Path::new(SLABS), seal) }

/// The slabs this device built of the image of `seal`'s app in its own pool, for one launch of that image.
pub(crate) fn pool_slabs(seal: &AppSeal) -> Option<SlabOffer> { SlabOffer::of_dir(std::path::Path::new(o3_prewarm::POOL_SLABS), seal) }

/// `pool_link::by_slabs`, which says in the boot log why the slabs failed.
pub(crate) fn by_slabs<T>(request: &PoolLinkRequest<'_>, launch: impl Fn() -> Result<T, PoolLinkError>) -> Result<T, PoolLinkError> {
    pool_link::by_slabs(request, launch, |why| println!("[jit-boot] the launch by slabs failed ({why}); linking instead"))
}

/// The run's stored code, held until power-off: the boot app (the WM or a scope) runs it. The WM's
/// children, and the WM beside a scope, link from it too.
pub(crate) struct PoolLaunch {
    pub code: LaunchCode,
    pub seal: AppSeal,
    pub source: SourceFence,
    pub overlay_gen: u64,
    pub abi_flags: u32,
    pub session: Arc<relax_compiler::Session>,
    pub current: Arc<RwLock<SourceFence>>,
    pub workers: usize,
    pub pal: &'static makepad_os_core::abi::KernelPalTable,
    /// Keep returned TLS spans available across cancelled and overlapping launches.
    pub receivers: Mutex<std::collections::HashMap<PoolApp, Arc<PoolHost>>>,
}

pub(crate) static POOL_LAUNCH: OnceLock<PoolLaunch> = OnceLock::new();

impl PoolLaunch {
    /// Whether the run's archive has the app `seal` names, and then whether it is complete at O3.
    pub fn installed(&self, seal: &AppSeal) -> Option<bool> {
        match &self.code { LaunchCode::Archive(open) => open.complete(seal), LaunchCode::Pool(_) => None }
    }

    /// Links `app` from the run's stored code: a WM's child, or beside the scope the WM or another
    /// window of the scope's app.
    fn start_child(&self, app: PoolApp, spec: &AppSpec, loader: &Launch) -> Result<u32, String> {
        // After a clear, what the image shipped would hide that the cache is empty.
        if matches!(self.code, LaunchCode::Archive(_)) && o3_prewarm::archive_skipped(app) {
            return Err("the compile cache was cleared".into());
        }
        // Also covers a child's publication: neither upkeep nor a background publisher runs beside it.
        let _hold = o3_prewarm::lifecycle().hold();
        crate::provided_host::check_pool_receiver(self.pal).map_err(|e| e.to_string())?;
        let target = PoolTarget::parse(&relax_compiler::codegen_id::target_tag()).ok_or("unknown pool partition")?;
        let seal = crate::app_boot::desktop_beside::launch_seal(target, app, &self.seal).map_err(|e| e.to_string())?;
        let abi = relax_compiler::codegen_id::pool_abi().0;
        let host = {
            use std::collections::hash_map::Entry;
            match lock(&self.receivers).entry(app) {
                Entry::Occupied(entry) => entry.get().clone(),
                Entry::Vacant(entry) => entry.insert(Arc::new(PoolHost::for_receiver(&seal, abi, self.abi_flags, optional_imports(app))?)).clone(),
            }
        };
        let facts = Arc::new(AppFactEnv::new(&seal, abi)?);
        // Each child keeps its startup cohort beside the WM's (`/cache/startup/<app>.order`).
        let cohorts = Some(std::path::Path::new("/cache"));
        let unchanged = || jit_cache::source_versions(self.pal) == Some((self.source.sequence, self.overlay_gen));
        let link = || {
            // (an offer serves one launch, and this links again after a compile)
            let slabs = self.code.slabs(&seal);
            let request = PoolLinkRequest {
                session: &self.session, seal, source: self.source, current: self.current.clone(), dispatch_abi: abi,
                routes_allocator: relax_compiler::provided::any_runs_in_program(), host: &host, facts: &*facts, callbacks: &[],
                workers: self.workers, cancel: loader, slabs: slabs.as_ref(),
            };
            let demand = || PoolDemandRequest { facts: facts.clone(), abi_flags: self.abi_flags, reach: Default::default(), cancel: loader.stopped.clone() };
            match &self.code {
                LaunchCode::Archive(open) =>
                    by_slabs(&request, ||
                        domain::start_archived_in_run(spec, loader.domain, &open.archive, self.seal, &request, demand(), cohorts, unchanged)),
                LaunchCode::Pool(lease) => {
                    let run = || domain::RunGeneration { lease, seal: self.seal };
                    by_slabs(&request, || domain::start_pooled_in_run(spec, loader.domain, run(), &request, demand(), cohorts, unchanged))
                }
            }
        };
        // An archive's children have to come from that same immutable archive.
        let recordable = (matches!(self.code, LaunchCode::Pool(_)) && app.child_spec().is_some()).then_some(seal.key.app_id_digest);
        loader.direct.store(true, Ordering::Release);
        link_or_compile(recordable, link, || {
            if loader.cancelled() { return Err("child launch cancelled".into()); }
            loader.report("compile app", None, "compiling app");
            crate::app_boot::publish_child(self, app, seal, loader, &mut |done, total| {
                loader.report("compile app", Some((done as u64, total as u64)), &format!("compiling app, {done} functions"));
            })
        }).inspect_err(|_| loader.direct.store(false, Ordering::Release))
    }
}

/// Only an absent app image can be filled. Other link errors (including
/// missing objects inside an image) keep the ordinary source fallback.
fn link_or_compile(app: Option<Digest32>, link: impl Fn() -> Result<u32, PoolLinkError>,
    compile: impl FnOnce() -> Result<(), String>) -> Result<u32, String> {
    match link() {
        Err(PoolLinkError::MissingCompulsoryObject(id)) if Some(id) == app => {
            compile()?;
            link().map_err(|e| e.to_string())
        }
        result => result.map_err(|e| e.to_string()),
    }
}

/// The launches not yet running, by domain.
static LAUNCHES: Mutex<Vec<(u32, Arc<Launch>)>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Tells the desktop of a domain: its progress, or its result, which closes its session. A post:
/// no launch waits for a frame of the desktop's, a result follows its progress, and progress that
/// comes after it is dropped.
fn report(domain: u32, state: u32, phase: u32, pct: f32, text: &str) {
    Hal::global().report_domain(domain, state, phase, pct, text);
}

/// One launch of a domain, from its start to its result: running, crashed, exited or stopped.
struct Launch {
    domain: u32,
    app: String,
    started: Instant,
    stopped: Arc<AtomicBool>,
    /// Set once the launch was let in.
    budget: OnceLock<LaunchBudget>,
    /// Set only for a load into the resident front, including uncatalogued packages.
    loading_child: OnceLock<Option<&'static makepad_os_core::jit_prewarm::PrewarmAppSpec>>,
    progress: Mutex<LaunchProgress>,
    /// Linked from the pool's stored code: its phases are `DIRECT_PHASES`.
    direct: AtomicBool,
    /// the phases entered, each with when it began after `started`
    entered: Mutex<Vec<(&'static str, Duration)>>,
}

impl Launch {
    /// Registers a prepared launch, replacing an ended run's under the same id.
    fn begin(domain: u32, app: &str) -> Arc<Self> {
        let _kept = relax_compiler::zone_alloc::kept();
        let launch = Arc::new(Self {
            domain, app: app.to_string(), started: Instant::now(),
            stopped: Arc::default(), budget: OnceLock::new(), loading_child: OnceLock::new(), progress: Mutex::new(LaunchProgress::default()),
            direct: AtomicBool::new(false), entered: Mutex::new(Vec::new()),
        });
        let mut launches = lock(&LAUNCHES);
        launches.retain(|(id, _)| *id != domain);
        launches.push((domain, launch.clone()));
        drop(launches);
        wake_watch();
        launch
    }

    fn of(domain: u32) -> Option<Arc<Self>> {
        lock(&LAUNCHES).iter().find(|(id, _)| *id == domain).map(|(_, launch)| launch.clone())
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Whether the launch has to end for want of RAM (`LaunchBudget::over`).
    fn over_budget(&self) -> bool {
        self.budget.get().is_some_and(LaunchBudget::over)
    }

    /// Why the launch ended for want of RAM. None: it did not, or it was stopped anyway.
    fn refusal(&self) -> Option<String> {
        self.budget.get().filter(|_| !self.stopped())?.refusal()
    }

    /// Reports `phase` with `text`, `done` of `total` inside it when they are known: never after
    /// the launch's end, and the bar never moves back.
    fn report(&self, phase: &str, count: Option<(u64, u64)>, text: &str) {
        let phases = if self.direct.load(Ordering::Acquire) { &DIRECT_PHASES } else { &PHASES };
        let at = phases.index(phase);
        let permille = {
            let mut progress = lock(&self.progress);
            let entered = match at {
                Some(i) => progress.enter(phases, i),
                None => (!progress.ended()).then(|| progress.permille()),
            };
            match count {
                Some((done, total)) if entered.is_some() => progress.count(phases, done, total),
                _ => entered,
            }
        };
        if let Some(permille) = permille {
            if let Some(i) = at {
                let mut entered = lock(&self.entered);
                if entered.last().is_none_or(|&(last, _)| last != phase) {
                    entered.push((phases.0[i].0, self.started.elapsed()));
                }
            }
            let at = at.unwrap_or(phases.0.len()) as u32;
            report(self.domain, domain_state::COMPILING, at, f32::from(permille) / 10.0, text);
        }
    }

    /// The launch's result: logged once with the time in each phase, and the launch leaves the
    /// registry.
    fn end(self: &Arc<Self>, result: &str) {
        if let Some(budget) = self.budget.get() { budget.close(); }
        let first = lock(&self.progress).end();
        lock(&LAUNCHES).retain(|(_, launch)| !Arc::ptr_eq(launch, self));
        if first {
            let all = self.started.elapsed();
            let entered = lock(&self.entered);
            let ends = entered.iter().skip(1).map(|&(_, at)| at).chain([all]);
            let phases: Vec<_> = entered.iter().zip(ends).map(|(&(phase, at), end)| format!("{phase} {}", end.saturating_sub(at).as_millis())).collect();
            let count = |name| entered.iter().filter(|(phase, _)| *phase == name).count();
            println!("[domain-host] domain={} app={}: {result} after {} ms, path={} resolve={} build_scripts={} loading_crates={} ({})",
                self.domain, self.app, all.as_millis(), launch_path(&entered), count("resolve"), count("build scripts"),
                count("loading crates"), phases.join(", "));
        }
    }
}

impl Cancel for Launch {
    fn cancelled(&self) -> bool { self.stopped() || self.over_budget() }
}

/// The path a launch took, from the phases it entered: `legacy` resolved its package and loaded
/// its crates into the resident front, `cold-pool` built a private image and
/// `direct` linked stored code. A failed private build can still go legacy.
fn launch_path(entered: &[(&'static str, Duration)]) -> &'static str {
    let legacy = entered.iter().any(|&(phase, _)| matches!(phase, "package graph" | "resolve" | "build scripts" | "loading crates" | "load"));
    let linked = entered.iter().any(|&(phase, _)| matches!(phase, "map" | "place data" | "prepare functions" | "link" | "main"));
    if legacy { "legacy" }
    else if entered.iter().any(|&(phase, _)| phase == "compile app") { "cold-pool" }
    else if linked { "direct" }
    else { "none" }
}

/// Waits for the JIT's compiler front end, showing its progress as this launch's first phase,
/// until it is ready or failed, or the launch is stopped.
fn wait_for_jit(hydrate: &HydrateGate, launch: &Launch) -> Result<(), String> {
    let mut shown = None;
    loop {
        if launch.stopped() {
            return Err("stopped while waiting for Relax".into());
        }
        if let Some(why) = launch.refusal() { return Err(why); }
        if matches!(hydrate.state(), HydrateState::Ready | HydrateState::Failed) {
            return hydrate.wait_ready_for_compile(false, || false);
        }
        let permille = relax_compiler::postframe::hydrate_status().map_or(0, |h| h.permille);
        if shown != Some(permille) {
            shown = Some(permille);
            launch.report(WAITING_FOR_JIT, Some((u64::from(permille), 1000)), &format!("{WAITING_FOR_JIT} {}%", permille / 10));
        }
        // The first wait asks for the front end now; each returns within a tick.
        let tick = Instant::now() + JIT_WAIT_TICK;
        let _ = hydrate.wait_ready_for_compile(false, || launch.stopped() || Instant::now() >= tick);
    }
}

struct BaremetalDomainHost {
    /// The running app's front, which launches from source wait for.
    hydrate: Mutex<Arc<HydrateGate>>,
    ram: &'static RamBudget,
}

/// The resident app was launched again: `hydrate` is its front.
pub(crate) fn follow_app(hydrate: Arc<HydrateGate>) {
    let _kept = relax_compiler::zone_alloc::kept();
    if let Some(host) = DOMAIN_HOST.get() { *lock(&host.hydrate) = hydrate; }
}

impl BaremetalDomainHost {
    fn launch(&self, launch: DomainLaunch) -> Result<(), String> {
        let domain = launch.domain;
        // The WM started by the host beside the boot app (no parent session) is the desktop:
        // a privileged session on a head of its own, and the parent of what it launches.
        let desktop = launch.parent == 0 && is_desktop_app(&launch.app);
        let hook = launch.clone();
        let around: Around = Arc::new(move |run: &mut dyn FnMut()| {
            // Relax has entered the child on this thread. Keep admission scoped
            // to its main even when cancellation skips the app's constructors.
            // Priority refusal records outlive the domain.
            let services = if desktop {
                // Mark the dedicated WM main here.
                let _ = relax_compiler::zone_alloc::kept_with(makepad_cpu_budget::set_ui_thread);
                crate::service_host::attach_wm(domain)
            } else {
                relax_compiler::zone_alloc::kept_with(run_interactive);
                crate::service_host::attach(domain)
            };
            let _decoders = makepad_os_relax_host::hwdec_bridge::Owner::current();
            let _services = services
                .inspect_err(|error| eprintln!("[domain-host] domain={domain} services unavailable: {error:?}"))
                .ok();
            with_caps(Caps { privileged: desktop }, || with_launch(&hook, || run()))
        });
        let child = PoolApp::child(&launch.app);
        let catalog = child.and_then(PoolApp::child_spec);
        // The WM's app id (`makepad-wm`) is not its package (`makepad-app-wm`).
        let known = catalog.or_else(|| makepad_os_core::jit_prewarm::find_prewarm_app(&launch.app));
        let pooled = if desktop { Some(PoolApp::Wm) } else {
            child.or_else(|| known.and_then(|app| jit_cache::pool_app(app.app_id)).filter(|&app| app == PoolApp::Dso))
        };
        let spec = AppSpec {
            package: known.map_or(launch.app.as_str(), |app| app.package_name).to_string(),
            cargo_flags: known.map(|app| app.cargo_flags()).unwrap_or_default(),
            args: launch.args.split_terminator('\0').map(str::to_string).collect(),
            parent: (launch.parent != 0).then_some(launch.parent),
            id: Some(domain),
            around: Some(around),
            // The desktop beside the scope loads from source between the scope's frames.
            background_load: desktop,
            ..Default::default()
        };
        domain::prepare(&spec).map_err(|e| e.join(" | "))?;
        let loader = Launch::begin(domain, &launch.app);
        makepad_os_relax_host::o3_prewarm::note_app_launched(&launch.app);
        let hydrate = lock(&self.hydrate).clone();
        let ram = self.ram;
        // Parsing and type checking run here. The kernel clamps and demand-pages the stack.
        if let Err(e) = std::thread::Builder::new()
            .name(format!("domain-load-{domain}"))
            .stack_size(64 << 20)
            .spawn(move || {
                // Someone waits for a child they opened; the desktop loads between the scope's frames.
                if !desktop { relax_compiler::zone_alloc::kept_with(run_interactive); }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let refuse = |why: String| {
                        domain::loading_failed(domain, &why);
                        Err(vec![why])
                    };
                    // A clear of the compile cache ends before the launch reads it, and none starts
                    // until the app's main runs.
                    let Some(_turn) = o3_prewarm::lifecycle().begin_launch(|| loader.stopped()) else {
                        return refuse("stopped while the Relax cache was cleared".into());
                    };
                    match ram.admit() {
                        Ok(budget) => { let _ = loader.budget.set(budget); }
                        Err(why) => return refuse(why),
                    }
                    // Waiting for the front requests hydration, so try the pinned image first.
                    if let (Some(pool), Some(app)) = (POOL_LAUNCH.get(), pooled) {
                        match pool.start_child(app, &spec, &loader) {
                            Ok(id) => return Ok(id),
                            // Its stored code did not fit, and a load from source takes far more.
                            Err(_) if loader.refusal().is_some() => {
                                // The end below reports it.
                                domain::begin_stop(domain);
                                return refuse(loader.refusal().unwrap_or_default());
                            }
                            Err(why) if !loader.stopped() =>
                                println!("[domain-host] domain={domain} app={}: PoolV2 refused ({why}), trying legacy", launch.app),
                            Err(_) => {}
                        }
                    }
                    // The wait asks for a front that is not there, and a restore under way cannot be ended.
                    if hydrate.state() == HydrateState::Deferred {
                        if let Err(why) = ram.room(FRONT_RAM) { return refuse(why); }
                    }
                    if let Err(reason) = wait_for_jit(&hydrate, &loader) { return refuse(reason); }
                    let _ = loader.loading_child.set(catalog);
                    domain::start_prepared_in_run(spec, domain)
                }));
                let result = result.unwrap_or_else(|panic| {
                    let reason = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "domain loader panicked".into());
                    domain::loading_failed(domain, &reason);
                    Err(vec![reason])
                });
                let loaded = result.is_ok();
                if let Some(why) = loader.refusal() {
                    // A load from source ends at its next phase, a main that just began at once.
                    domain::begin_stop(domain);
                    if let Err(e) = domain::retire(domain) { eprintln!("[domain-host] domain={domain}: {e}"); }
                    relax_compiler::memstat::release_unused_heap_pages();
                    eprintln!("[domain-host] {}: {why}; {} MiB free after its end", launch.app, (ram.free)() >> 20);
                    report(domain, domain_state::CRASHED, 0, 0.0, &why);
                } else if let Err(e) = result {
                    if !matches!(domain::state(domain), Some(DomainState::Stopped)) {
                        eprintln!("[domain-host] {}: {}", launch.app, e.join(" | "));
                    }
                }
                if loader.loading_child.get().is_some() {
                    // Running precedes the first calls to main. Wait on this loader,
                    // outside the launch turn, also covering apps with no window.
                    if loaded { domain::wait_first_frame(domain, Duration::from_secs(10)); }
                    crate::app_boot::request_reclaim();
                }
            })
        {
            domain::loading_failed(domain, &e.to_string());
            return Err(format!("starting domain loader thread: {e}"));
        }
        Ok(())
    }
}

/// Gives the calling thread, for the rest of its life, what an app someone looks at runs on: the
/// Interactive class, on a big core where one is free. The WM is a class above, so the compositor
/// still preempts it. Pool work the thread helps with cannot lower it.
fn run_interactive() {
    makepad_cpu_budget::set_thread_floor(true);
    let _ = makepad_cpu_budget::set_thread_class(makepad_cpu_budget::INTERACTIVE);
}

fn is_desktop_app(app: &str) -> bool {
    app.strip_prefix("makepad-").unwrap_or(app).eq_ignore_ascii_case("wm")
}

/// The desktop beside the boot app.
struct Desktop {
    domain: domain::DomainId,
    wm: &'static makepad_os_core::jit_prewarm::PrewarmAppSpec,
    /// When the main of this run began.
    running: Option<Instant>,
    /// Whether any run's main began.
    ran: bool,
    backoff: Backoff,
}

static DESKTOP: Mutex<Option<Desktop>> = Mutex::new(None);

/// Starts the desktop, the WM (`wm`), beside the boot app: a root domain of the host's,
/// privileged, on a head of its own (`launch`). It links from the run's generation when that
/// holds the WM, else it loads from source. Its exit closes its session and nothing else, and a
/// crash starts it again (`desktop_ended`). `register` comes first.
pub(crate) fn start_desktop(wm: &'static makepad_os_core::jit_prewarm::PrewarmAppSpec) -> Result<u32, String> {
    let _kept = relax_compiler::zone_alloc::kept();
    let host = DOMAIN_HOST.get().ok_or("no domain host is registered")?;
    let launch = Hal::global().with_world(|world| world.start_domain(makepad_hal::session::HOST, 0, wm.app_id.to_string(), String::new()));
    let domain = launch.domain;
    {
        let mut desktop = lock(&DESKTOP);
        let (ran, backoff) = desktop.take().map_or((false, Backoff::new()), |last| (last.ran, last.backoff));
        *desktop = Some(Desktop { domain, wm, running: None, ran, backoff });
    }
    host.start(launch).map(|()| domain).inspect_err(|e| {
        Hal::global().report_domain(domain, domain_state::CRASHED, 0, 0.0, e);
    })
}

/// The desktop failed, if `id` is it: it starts again after a wait. One that never ran does not:
/// this image or board cannot run it.
fn desktop_ended(id: domain::DomainId) {
    let (wm, mut ran, mut wait) = {
        let mut desktop = lock(&DESKTOP);
        let Some(desktop) = desktop.as_mut().filter(|desktop| desktop.domain == id && desktop.ran) else { return };
        let mut ran = desktop.running.take().map_or(Duration::ZERO, |since| since.elapsed());
        let wait = desktop.backoff.after(&mut ran);
        (desktop.wm, ran, wait)
    };
    let spawned = std::thread::Builder::new().name("desktop-restart".into()).spawn(move || loop {
        println!("[domain-host] the desktop starts again in {} s", wait.as_secs());
        std::thread::sleep(wait);
        match start_desktop(wm) {
            Ok(domain) => return println!("[domain-host] the desktop is domain {domain}"),
            Err(why) => {
                println!("[domain-host] the desktop did not start: {why}");
                let Some(next) = lock(&DESKTOP).as_mut().map(|desktop| desktop.backoff.after(&mut ran)) else { return };
                wait = next;
            }
        }
    });
    if let Err(e) = spawned { eprintln!("[domain-host] the desktop does not start again: {e}"); }
}

impl DomainHost for BaremetalDomainHost {
    fn start(&self, launch: DomainLaunch) -> Result<(), String> {
        println!("[domain-host] start domain={} app={} parent={}", launch.domain, launch.app, launch.parent);
        self.launch(launch)
    }

    fn stop(&self, domain: u32, mode: u32) {
        domain::begin_stop(domain);
        // After Relax's own cancel: a launch that leaves its JIT wait then ends as stopped.
        if let Some(launch) = Launch::of(domain) {
            launch.stopped.store(true, Ordering::Release);
        }
        if domain != 0 {
            crate::service_host::disconnect(domain);
        }
        if let Err(e) = domain::retire(domain) {
            eprintln!("[domain-host] stop domain={domain}: {e}");
        }
        end_left_over(domain, if mode == makepad_hal::domain_stop::KILL { KILL_WAIT } else { QUIT_WAIT });
    }

    fn can_reuse_domain(&self, domain: u32) -> bool {
        if domain::still_owned(domain).is_none() {
            return true;
        }
        domain::report_retained(domain);
        false
    }

    fn relaunch(&self, launch: DomainLaunch) -> Result<(), String> {
        let id = launch.domain;
        self.launch(launch)
            .inspect_err(|e| eprintln!("[domain-host] relaunch domain={id}: {e}"))
    }
}

fn observe(id: domain::DomainId, state: &DomainState) {
    let _kept = relax_compiler::zone_alloc::kept();
    crate::app_boot::observe(id, state);
    let mut left = None;
    if matches!(state, DomainState::Crashed(_) | DomainState::Exited(_) | DomainState::Stopped) {
        let mut running = lock(&RUNNING);
        let legacy = Watch::remove(&mut running, id);
        RUNNING_CHANGED.store(true, Ordering::Release);
        drop(running);
        wake_watch();
        if legacy { crate::app_boot::request_reclaim(); }
        crate::service_host::disconnect(id);
        // (held, so that no later run has this id before its session is closed below)
        if id != SUPERVISED.load(Ordering::Acquire) { left = domain::hold(id, "its end"); }
    }
    // A domain another host part started gets its own launch at its first phase.
    let launch = Launch::of(id).or_else(|| match state {
        DomainState::Compiling(_) => Some(Launch::begin(id, &domain::info(id).map(|i| i.package).unwrap_or_default())),
        _ => None,
    });
    match state {
        DomainState::Compiling(phase) => {
            if let Some(launch) = launch {
                launch.report(phase, None, phase_text(phase));
            }
        }
        DomainState::Running => {
            let legacy = launch.as_ref().is_some_and(|l| l.loading_child.get().is_some());
            if let Some(launch) = launch {
                launch.end("running");
                if let Some(&Some(app)) = launch.loading_child.get() { o3_prewarm::note_child_loaded(app); }
            }
            report(id, domain_state::RUNNING, 0, STARTING_PCT, "starting app");
            if let Some(desktop) = lock(&DESKTOP).as_mut().filter(|desktop| desktop.domain == id) {
                (desktop.running, desktop.ran) = (Some(Instant::now()), true);
            }
            if id != 0 {
                let source = if legacy { CodeSource::Resident }
                    else if domain::links_from_pool(id) { CodeSource::Pool }
                    else { CodeSource::Other };
                let mut running = lock(&RUNNING);
                running.push(Watch { id, source, stall: domain::CompileStall::default(), told_busy: false, published: 0 });
                RUNNING_CHANGED.store(true, Ordering::Release);
                drop(running);
                wake_watch();
            }
        }
        DomainState::Crashed(msg) => {
            eprintln!("[domain-host] domain={id} crashed: {msg}");
            if let Some(launch) = launch {
                launch.end("crashed");
            }
            report(id, domain_state::CRASHED, 0, 0.0, msg);
            desktop_ended(id);
        }
        DomainState::Exited(code) => {
            if let Some(launch) = launch {
                launch.end(&format!("exited ({code})"));
            }
            report(id, domain_state::EXITED, 0, 100.0, &code.to_string());
            if *code != 0 { desktop_ended(id); }
        }
        DomainState::Stopped => {
            if let Some(launch) = launch {
                launch.end(if launch.refusal().is_some() { "out of memory" } else { "stopped" });
            }
        }
    }
    // After the report, whose reason the desktop shows: a close of our own has none.
    if left.is_some() {
        makepad_os_relax_host::retired_apps::close_session(id);
        end_left_over(id, KILL_WAIT);
    }
}

/// Only loads into the resident front leave work for the boot compiler.
/// Leases and supervised domains have their own compiler lifetimes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeSource { Resident, Pool, Other }

#[derive(Clone, Copy)]
struct Watch {
    id: domain::DomainId,
    source: CodeSource,
    stall: domain::CompileStall,
    /// The desktop heard that the app waits for its code.
    told_busy: bool,
    published: u32,
}

/// What the desktop hears of a running domain's demand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Demand { Busy, Idle, Linked }

impl Watch {
    /// An exit can be followed by a stop. Consume the run's source once.
    fn remove(running: &mut Vec<Self>, id: domain::DomainId) -> bool {
        let mut resident = false;
        running.retain(|w| {
            if w.id != id { return true; }
            resident |= w.source == CodeSource::Resident;
            false
        });
        resident
    }

    /// `state`: `domain::compile_state` at `now`. An app that has yet to present has no frame to
    /// put a badge on: its launch view counts the functions for as long as that takes, through
    /// every stall. One that still stalls as it presents is busy from there on.
    fn step(&mut self, now: u64, (active, since, total): (u32, u64, u32), launching: bool) -> Option<Demand> {
        self.stall.update(now, active, since);
        let linked = std::mem::replace(&mut self.published, total) != total;
        let busy = self.stall.busy() && !launching;
        if std::mem::replace(&mut self.told_busy, busy) != busy {
            return Some(if busy { Demand::Busy } else { Demand::Idle });
        }
        (linked && launching).then_some(Demand::Linked)
    }

    /// Nothing about the domain changes before its next demand, which wakes the watcher.
    fn rests(&self, (active, _, total): (u32, u64, u32)) -> bool {
        active == 0 && total == self.published && !self.told_busy
    }
}

// The watcher uses a local copy. Take the registry lock only on lifecycle
// changes or to order a report before a concurrent stop / relaunch.
static RUNNING: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
static RUNNING_CHANGED: AtomicBool = AtomicBool::new(false);

/// The watcher sleeps, or is about to: set before its last look at what it watches.
static WATCH_ASLEEP: AtomicBool = AtomicBool::new(false);
static WATCH_WOKEN: Mutex<bool> = Mutex::new(false);
static WATCH_WAKE: Condvar = Condvar::new();
#[cfg(test)]
static WATCH_ROUNDS: AtomicU64 = AtomicU64::new(0);

/// There is something to watch: a launch, a change of the running domains or a demand compile.
/// One atomic read while the watcher is awake.
fn wake_watch() {
    // Pairs with `sleep_until_woken`: either the watcher sees what the caller did, or this sees it asleep.
    fence(Ordering::SeqCst);
    if WATCH_ASLEEP.load(Ordering::Relaxed) && WATCH_ASLEEP.swap(false, Ordering::AcqRel) {
        *lock(&WATCH_WOKEN) = true;
        WATCH_WAKE.notify_one();
    }
}

/// Sleeps until `wake_watch`, unless `rests` finds something to do.
fn sleep_until_woken(rests: impl FnOnce() -> bool) {
    WATCH_ASLEEP.store(true, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    if !rests() && WATCH_ASLEEP.swap(false, Ordering::AcqRel) { return; }
    let mut woken = lock(&WATCH_WOKEN);
    while !*woken { woken = WATCH_WAKE.wait(woken).unwrap_or_else(|e| e.into_inner()); }
    *woken = false;
}

fn watch_compiles() {
    let mut watches: Vec<Watch> = Vec::new();
    let mut tick = WATCH_TICK;
    loop {
        let rests = || lock(&LAUNCHES).is_empty() && !RUNNING_CHANGED.load(Ordering::Acquire)
            && watches.iter().all(|w| w.rests(domain::compile_state(w.id)));
        if rests() { sleep_until_woken(rests); } else { std::thread::sleep(tick); }
        #[cfg(test)]
        WATCH_ROUNDS.fetch_add(1, Ordering::Relaxed);
        // A load from source asks no `Cancel` of the host's: Relax hears it from here.
        let over = lock(&LAUNCHES).iter().find(|(_, launch)| launch.over_budget()).map(|&(id, _)| id);
        if let Some(id) = over { domain::begin_stop(id); }
        if RUNNING_CHANGED.load(Ordering::Acquire) {
            let running = lock(&RUNNING);
            watches.clone_from(&running);
            RUNNING_CHANGED.store(false, Ordering::Release);
        }
        let now = relax_compiler::jit::wall_ns();
        tick = WATCH_TICK;
        for (i, watch) in watches.iter_mut().enumerate() {
            let id = watch.id;
            let state = domain::compile_state(id);
            let total = state.2;
            // Count demand in shared crates too, without scanning the install log.
            let launching = domain::awaiting_first_present(id);
            if launching { tick = LAUNCH_TICK; }
            let Some(demand) = watch.step(now, state, launching) else { continue };
            let mut running = lock(&RUNNING);
            if RUNNING_CHANGED.load(Ordering::Acquire) { break; }
            running[i] = *watch;
            drop(running);
            match demand {
                Demand::Busy => report(id, domain_state::RUNNING, total, 0.0, demand_busy(watch.source == CodeSource::Pool)),
                Demand::Idle => report(id, domain_state::RUNNING, total, 1.0, ""),
                Demand::Linked => report(id, domain_state::RUNNING, total, STARTING_PCT, &demand_progress(watch.source == CodeSource::Pool, total)),
            };
        }
    }
}

/// Registers `BaremetalDomainHost` and Relax's cross-domain call scopes on `Hal::global()`.
pub fn register(hydrate: Arc<relax_compiler::jit::HydrateGate>) {
    REGISTERED.call_once(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        let host = DOMAIN_HOST.get_or_init(|| Arc::new(BaremetalDomainHost { hydrate: Mutex::new(hydrate), ram: &RAM }));
        Hal::global().set_domain_host(host.clone());
        relax_api::set_app_call(relax_compiler::jit::app_call);
        domain::set_run_end_wake(|| Hal::global().wake());
        makepad_hal::call_scope::set_call_scope(makepad_hal::call_scope::CallScope {
            capture: domain::foreign_scope,
            enter: |scope| domain::foreign_enter(scope).into_words(),
            leave: |saved| domain::foreign_leave(domain::ForeignSaved::from_words(saved)),
        });
        domain::set_observer(observe);
        domain::set_compile_wake(wake_watch);
        domain::set_panic_observer(crate::app_boot::observe_panic);
        if let Err(e) = std::thread::Builder::new().name("domain-jit-watch".into()).spawn(watch_compiles) {
            eprintln!("[domain-host] starting Relax watcher: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_missing_child_is_published_once_then_linked_again() {
        let app = Digest32([1; 32]);
        let published = Cell::new(false);
        let link = || if published.get() { Ok(7) } else { Err(PoolLinkError::MissingCompulsoryObject(app)) };
        assert_eq!(link_or_compile(Some(app), link, || { published.set(true); Ok(()) }), Ok(7));
        assert_eq!(link_or_compile(Some(app), link, || panic!("already published")), Ok(7));
    }

    #[test]
    fn only_a_missing_recordable_app_gets_a_private_build() {
        use PoolLinkError::{AppSealMismatch, Cancelled, MissingCompulsoryObject};
        let app = Digest32([1; 32]);
        let refuse = || panic!("must not compile");
        assert!(link_or_compile(None, || Err(MissingCompulsoryObject(app)), refuse).is_err());
        assert!(link_or_compile(Some(app), || Err(MissingCompulsoryObject(Digest32([2; 32]))), refuse).is_err());
        assert!(link_or_compile(Some(app), || Err(AppSealMismatch), refuse).is_err());
        assert!(link_or_compile(Some(app), || Err(Cancelled), refuse).is_err());
        let tries = Cell::new(0);
        let miss = || { tries.set(tries.get() + 1); Err(MissingCompulsoryObject(app)) };
        assert_eq!(link_or_compile(Some(app), miss, || Err("publish refused".into())), Err("publish refused".into()));
        assert_eq!(tries.get(), 1);
        assert!(link_or_compile(Some(app), miss, || Ok(())).is_err());
        assert_eq!(tries.get(), 3, "a second miss falls back to source");
    }

    #[test]
    fn only_a_resident_child_leaves_a_sweep_on_exit() {
        let run = |id, source| Watch { id, source, stall: Default::default(), told_busy: false, published: 0 };
        let mut runs = vec![run(1, CodeSource::Pool), run(2, CodeSource::Resident), run(3, CodeSource::Other)];
        assert!(Watch::remove(&mut runs, 2));
        assert!(!Watch::remove(&mut runs, 2));
        assert!(!Watch::remove(&mut runs, 1));
        assert!(!Watch::remove(&mut runs, 3));
        assert!(runs.is_empty());
        runs.push(run(2, CodeSource::Resident));
        assert!(Watch::remove(&mut runs, 2));
    }

    #[test]
    fn cold_child_progress_survives_reopen_and_reports_the_path_taken() {
        let mut progress = LaunchProgress::default();
        let mut last = 0;
        let mut entered = Vec::new();
        for phase in ["map", "compile app", "map", "place data", "prepare functions", "link", "main"] {
            let at = progress.enter(&DIRECT_PHASES, DIRECT_PHASES.index(phase).unwrap()).unwrap();
            assert!(at >= last);
            last = at;
            entered.push((phase, Duration::ZERO));
        }
        assert_eq!(launch_path(&entered[..1]), "direct");
        assert_eq!(launch_path(&entered), "cold-pool");
        entered.push(("resolve", Duration::ZERO));
        assert_eq!(launch_path(&entered), "legacy");
    }

    #[test]
    fn a_launch_counts_its_functions_through_a_stall_and_a_shown_app_says_busy() {
        const LONG: u64 = 1_000_000_000;
        let mut w = Watch { id: 1, source: CodeSource::Pool, stall: Default::default(), told_busy: false, published: 0 };
        assert_eq!(w.step(LONG, (0, 0, 0), true), None);
        assert_eq!(w.step(LONG, (1, 1, 7), true), Some(Demand::Linked), "stalled before its first frame");
        assert_eq!(w.step(LONG, (1, 1, 7), true), None);
        assert_eq!(w.step(LONG, (1, 1, 9), true), Some(Demand::Linked));
        assert!(!w.rests((1, 1, 9)) && w.rests((0, 0, 9)) && !w.rests((0, 0, 10)));
        assert_eq!(w.step(LONG, (1, 1, 9), false), Some(Demand::Busy), "the stall outlives the first frame");
        assert_eq!(w.step(LONG, (1, 1, 12), false), None);
        assert!(!w.rests((0, 0, 12)), "the desktop has yet to hear that it goes on");
        assert_eq!(w.step(LONG, (0, 0, 12), false), Some(Demand::Idle));
        assert!(w.rests((0, 0, 12)));
        assert_eq!(w.step(LONG, (0, 0, 13), false), None, "a shown app's quick links are no news");
    }

    #[test]
    fn a_failing_app_starts_ever_later_and_a_calm_run_starts_over() {
        let mut backoff = Backoff::new();
        let waits: Vec<_> = (0..8).map(|_| backoff.after(&mut Duration::from_secs(3)).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
        // The calm run counts once, however often the next start fails.
        let mut ran = Backoff::CALM;
        let waits: Vec<_> = (0..8).map(|_| backoff.after(&mut ran).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn a_direct_launch_moves_its_bar_through_every_link_step() {
        let mut progress = LaunchProgress::default();
        let mut last = None;
        for phase in ["package graph", "map", "place data", "prepare functions", "link", "main"] {
            let at = progress.enter(&DIRECT_PHASES, DIRECT_PHASES.index(phase).unwrap());
            assert!(at > last, "{phase}: {at:?} after {last:?}");
            last = at;
        }
    }

    /// One watcher and one launch registry serve the process: the tests that use them take turns.
    fn watcher() -> MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        static STARTED: Once = Once::new();
        let turn = lock(&TURN);
        STARTED.call_once(|| { std::thread::spawn(watch_compiles); });
        turn
    }

    /// An idle watcher runs no round. A launch wakes it, and it rests again once that ended.
    #[test]
    fn the_watcher_sleeps_until_a_launch_or_a_demand_wakes_it() {
        let _turn = watcher();
        let rounds = || WATCH_ROUNDS.load(Ordering::Relaxed);
        let until = |what: &str, ok: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while !ok() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let asleep = || WATCH_ASLEEP.load(Ordering::Acquire);
        until("the idle watcher sleeps", &asleep);
        let before = rounds();
        std::thread::sleep(WATCH_TICK * 3);
        assert_eq!(rounds(), before, "an idle watcher polls");
        let launch = Launch::begin(u32::MAX, "makepad-none");
        until("a launch wakes the watcher", &|| rounds() > before + 1);
        launch.end("stopped");
        until("the watcher rests after the launch", &asleep);
        let before = rounds();
        // What `domain::set_compile_wake` calls as a demand begins.
        wake_watch();
        until("a demand wakes the watcher", &|| rounds() > before);
    }

    const RESERVE: u64 = 256 << 20;
    const LOW: u64 = 100 << 20;
    const PLENTY: u64 = 4 << 30;

    /// Launches `app` as the WM's host does and returns how the desktop hears of its end.
    fn launch_result(host: &BaremetalDomainHost, app: &str, started: impl FnOnce()) -> String {
        let world = |f: &mut dyn FnMut(&mut makepad_hal::session::World)| Hal::global().with_world(|w| f(w));
        let mut launch = None;
        world(&mut |w| launch = Some(w.start_domain(makepad_hal::session::HOST, 0, app.to_string(), String::new())));
        let launch = launch.unwrap();
        let id = launch.domain;
        host.launch(launch).unwrap();
        started();
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let mut state = 0;
            world(&mut |w| state = w.domains_of(makepad_hal::session::HOST).iter().find(|d| d.domain == id).unwrap().state);
            if state == domain_state::CRASHED && lock(&host.ram.launches).is_empty() && domain::still_owned(id).is_none() {
                assert!(Launch::of(id).is_none());
                let why = match domain::state(id) { Some(DomainState::Crashed(why)) => why, other => format!("{other:?}") };
                return why;
            }
            assert!(Instant::now() < end, "domain {id} never ended: {state}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_launch_without_room_fails_alone_and_gives_its_budget_back() {
        static FREE: AtomicU64 = AtomicU64::new(LOW);
        static RAM: RamBudget = RamBudget::new(|| FREE.load(Ordering::Relaxed), || RESERVE);
        let _turn = watcher();
        domain::set_observer(observe);
        let gate = Arc::new(HydrateGate::deferred());
        let host = BaremetalDomainHost { hydrate: Mutex::new(gate.clone()), ram: &RAM };
        // Never admitted.
        let why = launch_result(&host, "makepad-none", || {});
        assert!(why.starts_with("not enough memory: 100 MiB are free"), "{why}");
        // Above the reserve, but the compiler front it needs would take the device down.
        FREE.store(RESERVE * 2, Ordering::Relaxed);
        let why = launch_result(&host, "makepad-none", || {});
        assert!(why.contains("1536 MiB are needed"), "{why}");
        // Admitted, and RAM runs short while it waits for the front: Relax hears a stop, the desktop the reason.
        FREE.store(PLENTY, Ordering::Relaxed);
        let state = launch_result(&host, "makepad-none", || {
            std::thread::sleep(Duration::from_millis(30));
            FREE.store(LOW, Ordering::Relaxed);
        });
        assert_eq!(state, "Some(Stopped)");
        // With room the next one goes as far as the front, whose failure is its own.
        FREE.store(PLENTY, Ordering::Relaxed);
        gate.mark_failed("no front in this test".into());
        let why = launch_result(&host, "makepad-none", || {});
        assert!(why.contains("no front in this test"), "{why}");
    }

    thread_local! { static FREE: Cell<u64> = const { Cell::new(PLENTY) }; }

    #[test]
    fn the_newest_launch_ends_first_and_one_that_runs_never_does() {
        static RAM: RamBudget = RamBudget::new(|| FREE.get(), || RESERVE);
        let wait = || std::thread::sleep(RAM_SAMPLE + Duration::from_millis(1));
        let (running, older, newer) = (RAM.admit().unwrap(), RAM.admit().unwrap(), RAM.admit().unwrap());
        running.close();
        assert!(!running.over() && !older.over() && !newer.over());
        FREE.set(RESERVE - 1);
        wait();
        assert!(!running.over() && !older.over() && newer.over());
        assert!(newer.refusal().unwrap().contains("255 MiB were left"));
        // What it gave back lets the older one finish.
        drop(newer);
        FREE.set(RESERVE);
        wait();
        assert!(!older.over());
        drop((older, running));
        assert!(lock(&RAM.launches).is_empty());
    }

    #[test]
    fn optional_links_stop_at_the_reserve_and_the_running_child_does_not() {
        static RAM: RamBudget = RamBudget::new(|| FREE.get(), || RESERVE);
        let child = RAM.admit().unwrap();
        child.close();
        let mut ran = 0;
        assert!(RAM.run_optional("test links", || ran += 1));
        FREE.set(RESERVE);
        assert!(!RAM.run_optional("test links", || ran += 1));
        assert_eq!(ran, 1);
        assert!(!child.over() && child.refusal().is_none());
    }
}
