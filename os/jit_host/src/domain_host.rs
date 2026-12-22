//! Bare-metal MakepadOS `DomainHost` for `makepad-jit` (`apps/wm` JIT-starting child apps).
//!
//! Mirrors `tools/run/src/hal_host.rs` over `relax_compiler::domain`: when a privileged domain
//! (`makepad-app-wm`) sends `DomainStart` / `DomainStop` / `DomainRelaunch`, this host links
//! the requested app from the WM's generation or compiles it from `/src` (`MKPGIT01`),
//! enters it under `makepad_hal::with_launch`, and streams compile/run progress
//! back to the WM via `Hal::report_domain`. Each launch keeps its own progress and cancellation
//! and ends with one result. Beside a scope, the host itself starts the WM this way
//! (`start_desktop`), linked from the scope's generation when that holds it.

use makepad_hal::{domain_state, with_caps, with_launch, Caps, DomainHost, DomainLaunch, Hal};
use makepad_os_core::boot_splash::{LaunchPhases, LaunchProgress};
use makepad_os_core::jit_manifest::{optional_imports, PoolApp, PoolTarget};
use makepad_os_core::pool_wire::{recipe::AppSeal, SourceFence};
use makepad_os_jit_host::{jit_cache, o3_prewarm};
use relax_compiler::cache::pool_publish::PoolPublisher;
use relax_compiler::cache::pool_runtime::{AppFactEnv, PoolGenerationLease};
use relax_compiler::domain::{self, AppSpec, Around, DomainState};
use relax_compiler::jit::{HydrateGate, HydrateState, PoolDemandRequest, pool_link::{PoolHost, PoolLinkRequest}};
use relax_compiler::store::pool_pal::PoolStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock, RwLock};
use std::time::{Duration, Instant};

const WAITING_FOR_JIT: &str = "waiting for JIT";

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

/// A launch linked from the pool's stored code (`PoolLaunch::start_child`): mapping its stored
/// image and linking it take the time between its package graph and its main.
static DIRECT_PHASES: LaunchPhases = LaunchPhases(&[
    ("package graph", 20),
    ("map", 560),
    ("link", 380),
    ("main", 40),
]);

/// How far a running app's launch view goes before the app's first frame, in percent.
const STARTING_PCT: f32 = 95.0;

/// How often running domains' JIT activity is checked: each frame at 60 fps while one of them
/// has yet to present its first frame (its launch view counts its functions), else less often.
const LAUNCH_TICK: Duration = Duration::from_nanos(16_666_667);
const WATCH_TICK: Duration = Duration::from_millis(50);

/// How often a launch waiting for the JIT's front end shows its progress and checks for a stop.
const JIT_WAIT_TICK: Duration = Duration::from_millis(100);

static REGISTERED: Once = Once::new();
/// The host `register` set up: the HAL's, and the one the host starts the desktop with.
static DOMAIN_HOST: OnceLock<Arc<BaremetalDomainHost>> = OnceLock::new();

/// The run's generation, held until power-off: a linked boot app (the WM or a
/// scope) runs it, a cold one published it. The WM's children, and the WM
/// beside a scope, link from the newest generation on this seal and source
/// fence, each under a lease of its own.
pub(crate) struct PoolLaunch {
    pub lease: PoolGenerationLease<PoolPublisher<PoolStore>>,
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
    /// Links `app` from the run's generation: a WM's child, or beside the scope the WM or another
    /// window of the scope's app.
    fn start_child(&self, app: PoolApp, spec: &AppSpec, loader: &Launch) -> Result<u32, String> {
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
        let request = PoolLinkRequest {
            session: &self.session, seal, source: self.source, current: self.current.clone(), dispatch_abi: abi,
            routes_allocator: relax_compiler::provided::any_runs_in_program(), host: &host, facts: &*facts, callbacks: &[],
            workers: self.workers, cancel: &*loader.stopped,
        };
        let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: self.abi_flags, reach: Default::default(), cancel: loader.stopped.clone() };
        let run = domain::RunGeneration { lease: &self.lease, seal: self.seal };
        loader.direct.store(true, Ordering::Release);
        // Each child keeps its startup cohort beside the WM's (`/cache/startup/<app>.order`).
        domain::start_pooled_in_run(spec, loader.domain, run, &request, demand, Some(std::path::Path::new("/cache")), || {
            jit_cache::source_versions(self.pal) == Some((self.source.sequence, self.overlay_gen))
        }).map_err(|e| {
            loader.direct.store(false, Ordering::Release);
            e.to_string()
        })
    }
}

/// The launches not yet running, by domain.
static LAUNCHES: Mutex<Vec<(u32, Arc<Launch>)>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A domain's progress on its way to the desktop.
struct Report {
    domain: u32,
    state: u32,
    phase: u32,
    pct: f32,
    text: String,
}

/// Progress goes out on a thread of its own, the newest of each domain: a report takes the HAL's
/// lock, under which the desktop draws, and no launch waits for a frame of the desktop's.
static REPORTS: Mutex<Vec<Report>> = Mutex::new(Vec::new());
static REPORTED: Condvar = Condvar::new();
/// Held from the take of a report to its end, so that a domain's result follows its progress.
static SENDING: Mutex<()> = Mutex::new(());

fn report_progress(domain: u32, state: u32, phase: u32, pct: f32, text: &str) {
    let _kept = relax_compiler::zone_alloc::kept();
    let report = Report { domain, state, phase, pct, text: text.to_string() };
    let mut reports = lock(&REPORTS);
    reports.retain(|r| r.domain != domain);
    reports.push(report);
    REPORTED.notify_one();
}

/// A domain's result, which closes its session: it is out when this returns, and nothing follows it.
fn report_result(domain: u32, state: u32, pct: f32, text: &str) {
    lock(&REPORTS).retain(|r| r.domain != domain);
    let _sending = lock(&SENDING);
    Hal::global().report_domain(domain, state, 0, pct, text);
}

fn send_reports() {
    loop {
        drop(REPORTED.wait_while(lock(&REPORTS), |reports| reports.is_empty()).unwrap_or_else(|e| e.into_inner()));
        let _sending = lock(&SENDING);
        let next = { let mut reports = lock(&REPORTS); (!reports.is_empty()).then(|| reports.remove(0)) };
        if let Some(r) = next { Hal::global().report_domain(r.domain, r.state, r.phase, r.pct, &r.text); }
    }
}

/// One launch of a domain, from its start to its result: running, crashed, exited or stopped.
struct Launch {
    domain: u32,
    app: String,
    started: Instant,
    stopped: Arc<AtomicBool>,
    /// Only the source path loads a catalog package into the resident front.
    loading_child: OnceLock<&'static makepad_os_core::jit_prewarm::PrewarmAppSpec>,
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
            stopped: Arc::default(), loading_child: OnceLock::new(), progress: Mutex::new(LaunchProgress::default()),
            direct: AtomicBool::new(false), entered: Mutex::new(Vec::new()),
        });
        let mut launches = lock(&LAUNCHES);
        launches.retain(|(id, _)| *id != domain);
        launches.push((domain, launch.clone()));
        launch
    }

    fn of(domain: u32) -> Option<Arc<Self>> {
        lock(&LAUNCHES).iter().find(|(id, _)| *id == domain).map(|(_, launch)| launch.clone())
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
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
            report_progress(self.domain, domain_state::COMPILING, at, f32::from(permille) / 10.0, text);
        }
    }

    /// The launch's result: logged once with the time in each phase, and the launch leaves the
    /// registry.
    fn end(self: &Arc<Self>, result: &str) {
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

/// The path a launch took, from the phases it entered: `legacy` resolved its package and loaded
/// its crates through the front end, `direct` linked stored code without them, and `none` ended
/// before either.
fn launch_path(entered: &[(&'static str, Duration)]) -> &'static str {
    let legacy = entered.iter().any(|&(phase, _)| matches!(phase, "package graph" | "resolve" | "build scripts" | "loading crates" | "load"));
    let linked = entered.iter().any(|&(phase, _)| matches!(phase, "map" | "link" | "main"));
    match (legacy, linked) {
        (true, _) => "legacy",
        (false, true) => "direct",
        (false, false) => "none",
    }
}

/// Waits for the JIT's compiler front end, showing its progress as this launch's first phase,
/// until it is ready or failed, or the launch is stopped.
fn wait_for_jit(hydrate: &HydrateGate, launch: &Launch) -> Result<(), String> {
    let mut shown = None;
    loop {
        if launch.stopped() {
            return Err("stopped while waiting for the JIT".into());
        }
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
    hydrate: Arc<HydrateGate>,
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
            let services = if desktop { crate::service_host::attach_wm(domain) } else { crate::service_host::attach(domain) };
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
        makepad_os_jit_host::o3_prewarm::note_app_launched(&launch.app);
        let hydrate = self.hydrate.clone();
        // Parsing and type checking run here. The kernel clamps and demand-pages the stack.
        if let Err(e) = std::thread::Builder::new()
            .name(format!("domain-load-{domain}"))
            .stack_size(64 << 20)
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Waiting for the front requests hydration, so try the pinned image first.
                    if let (Some(pool), Some(app)) = (POOL_LAUNCH.get(), pooled) {
                        match pool.start_child(app, &spec, &loader) {
                            Ok(id) => return Ok(id),
                            Err(why) if !loader.stopped() =>
                                println!("[domain-host] domain={domain} app={}: PoolV2 refused ({why}), trying legacy", launch.app),
                            Err(_) => {}
                        }
                    }
                    if let Err(reason) = wait_for_jit(&hydrate, &loader) {
                        domain::loading_failed(domain, &reason);
                        return Err(vec![reason]);
                    }
                    if let Some(app) = catalog { let _ = loader.loading_child.set(app); }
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
                if let Err(e) = result {
                    if !matches!(domain::state(domain), Some(DomainState::Stopped)) {
                        eprintln!("[domain-host] {}: {}", launch.app, e.join(" | "));
                    }
                }
            })
        {
            domain::loading_failed(domain, &e.to_string());
            return Err(format!("starting domain loader thread: {e}"));
        }
        Ok(())
    }
}

fn is_desktop_app(app: &str) -> bool {
    app.strip_prefix("makepad-").unwrap_or(app).eq_ignore_ascii_case("wm")
}

/// Starts the desktop, the WM (`wm`), beside the boot app: a root domain of the host's,
/// privileged, on a head of its own (`launch`). It links from the run's generation when that
/// holds the WM, else it loads from source; its crash or exit closes its session and nothing else.
/// `register` comes first.
pub(crate) fn start_desktop(wm: &'static makepad_os_core::jit_prewarm::PrewarmAppSpec) -> Result<u32, String> {
    let host = DOMAIN_HOST.get().ok_or("no domain host is registered")?;
    let launch = Hal::global().with_world(|world| world.start_domain(makepad_hal::session::HOST, 0, wm.app_id.to_string(), String::new()));
    let domain = launch.domain;
    host.start(launch).map(|()| domain).inspect_err(|e| {
        Hal::global().report_domain(domain, domain_state::CRASHED, 0, 0.0, e);
    })
}

impl DomainHost for BaremetalDomainHost {
    fn start(&self, launch: DomainLaunch) -> Result<(), String> {
        println!("[domain-host] start domain={} app={} parent={}", launch.domain, launch.app, launch.parent);
        self.launch(launch)
    }

    fn stop(&self, domain: u32, _mode: u32) {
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
    if matches!(state, DomainState::Crashed(_) | DomainState::Exited(_) | DomainState::Stopped) {
        let mut running = lock(&RUNNING);
        running.retain(|watch| watch.id != id);
        RUNNING_CHANGED.store(true, Ordering::Release);
        drop(running);
        crate::service_host::disconnect(id);
    }
    // A domain another host part started gets its own launch at its first phase.
    let launch = Launch::of(id).or_else(|| match state {
        DomainState::Compiling(_) => Some(Launch::begin(id, &domain::info(id).map(|i| i.package).unwrap_or_default())),
        _ => None,
    });
    match state {
        DomainState::Compiling(phase) => {
            if let Some(launch) = launch {
                launch.report(phase, None, phase);
            }
        }
        DomainState::Running => {
            if let Some(launch) = launch {
                launch.end("running");
                if let Some(&app) = launch.loading_child.get() { o3_prewarm::note_child_loaded(app); }
            }
            report_progress(id, domain_state::RUNNING, 0, STARTING_PCT, "starting app");
            if id != 0 {
                let mut running = lock(&RUNNING);
                running.push(Watch { id, stall: domain::CompileStall::default(), published: 0 });
                RUNNING_CHANGED.store(true, Ordering::Release);
            }
        }
        DomainState::Crashed(msg) => {
            eprintln!("[domain-host] domain={id} crashed: {msg}");
            if let Some(launch) = launch {
                launch.end("crashed");
            }
            report_result(id, domain_state::CRASHED, 0.0, msg);
        }
        DomainState::Exited(code) => {
            if let Some(launch) = launch {
                launch.end(&format!("exited ({code})"));
            }
            report_result(id, domain_state::EXITED, 100.0, &code.to_string());
        }
        DomainState::Stopped => {
            if let Some(launch) = launch {
                launch.end("stopped");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Watch {
    id: domain::DomainId,
    stall: domain::CompileStall,
    published: u32,
}

// The watcher uses a local copy. Take the registry lock only on lifecycle
// changes or to order a report before a concurrent stop / relaunch.
static RUNNING: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
static RUNNING_CHANGED: AtomicBool = AtomicBool::new(false);

fn watch_compiles() {
    let mut watches = Vec::new();
    let mut tick = WATCH_TICK;
    loop {
        std::thread::sleep(tick);
        if RUNNING_CHANGED.load(Ordering::Acquire) {
            let running = lock(&RUNNING);
            watches.clone_from(&running);
            RUNNING_CHANGED.store(false, Ordering::Release);
        }
        let now = relax_compiler::jit::wall_ns();
        tick = WATCH_TICK;
        for (i, watch) in watches.iter_mut().enumerate() {
            let id = watch.id;
            let (active, since, total) = domain::compile_state(id);
            let edge = watch.stall.update(now, active, since);
            // Keep the launch view's progress until first present. Count
            // demand in shared crates too, without scanning the install log.
            let launching = domain::awaiting_first_present(id);
            if launching { tick = LAUNCH_TICK; }
            let progress = total != watch.published && !watch.stall.busy() && launching;
            watch.published = total;
            if edge.is_none() && !progress { continue; }
            let mut running = lock(&RUNNING);
            if RUNNING_CHANGED.load(Ordering::Acquire) { break; }
            running[i] = *watch;
            match edge {
                Some(true) => report_progress(id, domain_state::RUNNING, total, 0.0, "jit-busy: JIT compiling…"),
                Some(false) => report_progress(id, domain_state::RUNNING, total, 1.0, ""),
                None => report_progress(id, domain_state::RUNNING, total, STARTING_PCT, &format!("JIT   +{total} functions of this app")),
            };
        }
    }
}

/// Registers `BaremetalDomainHost` and Relax's cross-domain call scopes on `Hal::global()`.
pub fn register(hydrate: Arc<relax_compiler::jit::HydrateGate>) {
    REGISTERED.call_once(|| {
        let _kept = relax_compiler::zone_alloc::kept();
        let host = DOMAIN_HOST.get_or_init(|| Arc::new(BaremetalDomainHost { hydrate }));
        Hal::global().set_domain_host(host.clone());
        relax_api::set_app_call(relax_compiler::jit::app_call);
        domain::set_run_end_wake(|| Hal::global().wake());
        makepad_hal::call_scope::set_call_scope(makepad_hal::call_scope::CallScope {
            capture: domain::foreign_scope,
            enter: |scope| domain::foreign_enter(scope).into_words(),
            leave: |saved| domain::foreign_leave(domain::ForeignSaved::from_words(saved)),
        });
        domain::set_observer(observe);
        if let Err(e) = std::thread::Builder::new().name("domain-reports".into()).spawn(send_reports) {
            eprintln!("[domain-host] launches show no progress: {e}");
        }
        if let Err(e) = std::thread::Builder::new().name("domain-jit-watch".into()).spawn(watch_compiles) {
            eprintln!("[domain-host] starting JIT watcher: {e}");
        }
    });
}
