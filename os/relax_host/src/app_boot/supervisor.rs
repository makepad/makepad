//! The runs of the app a person edits on the device (`AppTarget::supervised_edits`), and of the
//! desktop: the WM, which nobody edits here, starts again when it fails or hangs, ever later while
//! it keeps failing (`recover_desktop`).
//!
//! The host (GPU, FPGA bridge, network, Relax, DevHub) comes up once. The app runs in a Relax
//! domain of its own (id >= 1), so it can end and start again without a reboot and without the
//! FPGA being configured again by the kernel. A restart is staged: the next run's code links from
//! the launch's stored generation, its front attaches and the edits apply to it while the old run
//! keeps the screen. Only a run whose edits compiled takes over, so a broken edit costs nothing.
//!
//! The image's own app always launches from stored code: `/src` hides the edits
//! (`shim::hide_source_edits`) while it links, and shows them once a run has taken them. In Safe
//! Mode they stay hidden for the whole boot.
//!
//! Locks: `OPS` (one change of the app at a time, held through waits) comes before `STATE` (a few
//! instructions, also from the display callback and Relax's observer).

use super::*;
use super::pool_boot::LaunchFence;
use crate::wm_domains::{Backoff, FRONT_RAM, RAM, SUPERVISED};
use makepad_os_core::pool_wire::{Cancel, NeverCancel};
use relax_compiler::domain::{self, AppSpec, AppUnit, Around, DomainState};
use relax_compiler::reload::{self, Edit, Rung};
use relax_compiler::run::LinkedEntry;
use relax_compiler::zone_alloc;
use std::sync::{Condvar, Mutex, MutexGuard};

/// Edits the running app was found unable to take: this text, on this device, needs a compile
/// from sources, which only a launch before any stored code runs can do.
const COLD_EDITS: &str = "/cache/edits/cold";
/// How long a retired run may finish the capture in hand.
#[cfg(all(feature = "gpu-mali", target_arch = "aarch64"))]
const CAPTURE_WAIT: Duration = Duration::from_millis(200);
/// How long a replaced run's main has to return.
const QUIT_WAIT: Duration = Duration::from_secs(2);
/// How long its threads may take to leave after that before the console names them.
const LEAVE_WAIT: Duration = Duration::from_secs(10);
/// A crash this soon after a change is the change's.
const SUSPECT: Duration = Duration::from_secs(30);
/// Panics within a second that make a change suspect too: the app's event loop contains each one
/// and goes on, though nothing of the app works any more.
const PANICS: u32 = 10;
/// How long an answer waits for a restarted app's first frame; the app has longer.
const FRAME_WAIT: Duration = Duration::from_secs(10);
/// How long a change waits for the replaced run's compiler to come to rest.
const REST_WAIT: Duration = Duration::from_secs(10);

/// How long a desktop has for its first frame: it may still wait for its compiler front.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(120);
/// So many failed starts before any frame, and the desktop is the boot's to judge.
const BLANK_RUNS: u32 = 3;

/// What a restart needs of the first launch.
struct App {
    pal: &'static KernelPalTable,
    target: AppTarget,
    session: Arc<relax_compiler::Session>,
    manifest: JitBootManifest,
    tree: jit_cache::BootTree,
}

static APP: OnceLock<App> = OnceLock::new();

/// Whether `target` is the desktop, which launches apps of its own.
pub(super) fn is_desktop(target: &AppTarget) -> bool { target.app_id == "makepad-wm" }

/// Which sources a run has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shows {
    /// The image's own; stored edits stay hidden.
    Image,
    /// The image's with every stored edit.
    Edits,
}

#[derive(Clone)]
struct Run {
    number: u32,
    domain: domain::DomainId,
    /// Its domain holds it too, until the run's last thread left its code.
    unit: Arc<AppUnit>,
    /// Set once the run is replaced: a front on its way to it stops.
    withdrawn: Arc<AtomicBool>,
    shows: Shows,
    launched: Instant,
    /// When the code it runs last changed.
    changed: Instant,
    frame: Option<Instant>,
    /// Its panics since `Instant`, for up to a second.
    panics: Option<(Instant, u32)>,
}

struct State {
    run: Option<Run>,
    /// How the run ended, when it did.
    end: Option<Result<(), String>>,
    /// It ended and nothing brings it back on its own.
    over: bool,
    /// The last change of the app, for `app-status`.
    note: String,
}

static STATE: Mutex<State> = Mutex::new(State { run: None, end: None, over: false, note: String::new() });
static CHANGED: Condvar = Condvar::new();

/// What the one change in progress owns.
pub(super) struct Ops {
    /// The stored edits wait for the image's app to be up.
    replay: bool,
    /// The last edit the running app took.
    patched: Option<Patched>,
    /// The most free RAM one restart was seen to take.
    cost: u64,
    /// The desktop's failures.
    backoff: Backoff,
}

struct Patched {
    path: String,
    /// The file's stored edit before it.
    before: Option<Vec<u8>>,
}

static OPS: Mutex<Ops> = Mutex::new(Ops { replay: false, patched: None, cost: 0, backoff: Backoff::new() });

fn state() -> MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

/// Waits for the change in progress.
pub(super) fn ops() -> MutexGuard<'static, Ops> { OPS.lock().unwrap_or_else(|e| e.into_inner()) }

fn update(f: impl FnOnce(&mut State)) {
    let _kept = zone_alloc::kept();
    f(&mut state());
    CHANGED.notify_all();
}

fn note(text: String) {
    println!("[app] {text}");
    update(|s| s.note = text);
}

/// The run in progress, and whether it has not ended.
fn running() -> Option<Run> {
    let s = state();
    s.run.clone().filter(|_| s.end.is_none())
}

fn gate_of(unit: &AppUnit) -> Arc<jit::HydrateGate> {
    let up = unit.up();
    // SAFETY: the holder of the unit keeps it; its gate is set once, at the link.
    owner::call(owner::Class::Program, || unsafe { (*up).hydrate.clone() })
}

/// The app ended and nothing restarts it on its own.
pub(super) fn is_over() -> bool { state().over }

/// Whether the app launched here, in a domain that can be restarted.
pub(super) fn is_active() -> bool { APP.get().is_some() }

/// A later run replaced the first: the first's unit is no longer the app's.
pub(super) fn has_restarted() -> bool { state().run.as_ref().is_some_and(|run| run.number > 1) }

pub(super) fn safe_mode(pal: &KernelPalTable) -> bool {
    pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_SAFE_MODE != 0
}

// ---------------------------------------------------------------------------------------------
// The boot's decision
// ---------------------------------------------------------------------------------------------

/// Before the launch looks at the sources: hides the edits when the image's app is to run first.
/// Safe Mode hides them for good; else the app's launch takes them once it is up
/// (`replay_stored`), unless they are known to need a compile from sources.
pub(super) fn plan_boot(pal: &KernelPalTable, target: &AppTarget) {
    if safe_mode(pal) {
        shim::hide_source_edits(true);
        println!("[jit-boot] {}: Safe Mode runs the image's own sources; edits stay stored", target.app_id);
        return;
    }
    if !target.supervised_edits || !jit_cache::source_edited(pal) { return; }
    let Some(edits) = shim::stored_source_edits() else { return };
    if std::fs::read(COLD_EDITS).is_ok_and(|known| known == digest(&edits)) {
        println!("[jit-boot] {}: these edits need a compile from sources", target.app_id);
        return;
    }
    shim::hide_source_edits(true);
    ops().replay = true;
    println!("[jit-boot] {}: the image's app launches first, then takes {} edited files", target.app_id, edits.files.len());
}

/// The image's stored code was refused, so nothing is gained by launching without the edits.
/// Whether they were hidden for that: `/src` shows them again.
pub(super) fn launch_with_edits() -> bool {
    let hidden = std::mem::take(&mut ops().replay);
    if hidden { shim::hide_source_edits(false); }
    hidden
}

fn digest(edits: &shim::SourceEdits) -> [u8; 32] {
    let mut hash = makepad_os_core::jit_manifest::overlay_hasher();
    let mut part = |bytes: &[u8]| {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    for (path, text) in &edits.files {
        part(path.as_bytes());
        part(text);
    }
    part(b"deleted");
    for path in &edits.deleted { part(path.as_bytes()); }
    hash.finalize()
}

/// The next boot compiles the stored edits from sources.
fn mark_cold() {
    let mark = || {
        let edits = shim::stored_source_edits().ok_or_else(|| std::io::Error::other("the stored edits cannot be read"))?;
        std::fs::create_dir_all("/cache/edits")?;
        std::fs::write(COLD_EDITS, digest(&edits))
    };
    if let Err(e) = mark() { println!("[app] the next boot tries the edits live first ({e})"); }
}

// ---------------------------------------------------------------------------------------------
// A run
// ---------------------------------------------------------------------------------------------

/// The boot's launch: `up` runs as the app's first run. The returned thread ends when the app
/// ended and nothing restarts it.
pub(super) fn launch_first(up: *mut Unit, target: &AppTarget, inputs: &BootInputs, manifest: &JitBootManifest, entry: LinkedEntry,
    prepare: impl FnOnce() + Send + 'static) -> AppMain {
    let tree = inputs.current_tree().ok_or("the sources changed since the launch")?;
    let app = App { pal: inputs.pal, target: target.clone(), session: inputs.session.clone(), manifest: *manifest, tree };
    let app = APP.get_or_init(|| app);
    // SAFETY: the published boot unit lives for the device's lifetime.
    let unit = unsafe { AppUnit::resident(up) };
    let withdrawn = pool_boot::boot_withdrawn();
    let hydrate = gate_of(&unit);
    set_app_gate(hydrate.clone());
    crate::domain_host::register(hydrate);
    LAUNCH.mark(&LAUNCH.spawn);
    std::thread::Builder::new().name("app-launch".into()).stack_size(8 << 20).spawn(move || {
        set_launch_sched(app.pal);
        {
            // Edits sent from here on wait until the app runs.
            let _ops = ops();
            if app.target.supervised_edits { super::edits::start(app.pal); }
            // This thread is the sequential pack reader; the boot thread draws the progress.
            prepare();
            launch(app, unit, withdrawn, entry, 1, Shows::Image)?;
        }
        std::thread::Builder::new().name("app-watch".into()).stack_size(8 << 20).spawn(move || watch(app))
            .map_err(|e| format!("Cannot start app-watch: {e}"))?;
        replay_beside(app)?;
        let ended = CHANGED.wait_while(state(), |s| !s.over).unwrap_or_else(|e| e.into_inner());
        ended.end.clone().unwrap_or(Ok(()))
    }).map_err(|e| format!("Cannot start app thread: {e}"))
}

/// The class of a run's own UI thread: the desktop's is above the apps'.
fn set_run_class(pal: &KernelPalTable, desktop: bool) {
    if pal.version >= 10 {
        use makepad_os_core::abi::{CORE_PREF_PREFER_BIG, SCHED_CLASS_INTERACTIVE, SCHED_CLASS_UI};
        (pal.thread_set_sched)(if desktop { SCHED_CLASS_UI } else { SCHED_CLASS_INTERACTIVE }, CORE_PREF_PREFER_BIG);
    }
}

/// The watchdog gave the desktop's UI thread up: its run is over (`watch`).
fn stuck(id: domain::DomainId, busy: Duration) {
    let end = Err(format!("no frame in {} s of work", busy.as_secs()));
    update(|s| if s.run.as_ref().is_some_and(|run| run.domain == id) && s.end.is_none() { s.end = Some(end) });
}

/// Starts run `number` in a new domain.
fn launch(app: &'static App, unit: Arc<AppUnit>, withdrawn: Arc<AtomicBool>, entry: LinkedEntry, number: u32, shows: Shows) -> Result<(), String> {
    let _kept = zone_alloc::kept();
    let hook = makepad_hal::Hal::global().with_world(|world|
        world.start_domain(makepad_hal::session::HOST, 0, app.target.app_id.to_string(), String::new()));
    let id = hook.domain;
    let session = hook.clone();
    let desktop = is_desktop(&app.target);
    SUPERVISED.store(id, Ordering::Release);
    let around: Around = Arc::new(move |run: &mut dyn FnMut()| {
        let _services = {
            // The host keeps what this sets up; the thread is in the app's heap by now.
            let _kept = zone_alloc::kept();
            set_run_class(app.pal, desktop);
            let _ = makepad_cpu_budget::set_ui_thread();
            if desktop { crate::ui_watchdog::watch_session(id, stuck); } else {
                #[cfg(all(feature = "gpu-mali", target_arch = "aarch64"))]
                crate::ui_watchdog::watch_this_thread();
            }
            if number == 1 {
                shim::set_boot_io_main();
                gpu().app_enter(app.pal);
                LAUNCH.mark(&LAUNCH.app_main);
            }
            if desktop { crate::service_host::attach_wm(id) } else { crate::service_host::attach_app(id) }
                .inspect_err(|e| eprintln!("[app] run {number}: services unavailable: {e:?}")).ok()
        };
        let _decoders = makepad_os_relax_host::hwdec_bridge::Owner::current();
        makepad_hal::with_caps(makepad_hal::Caps { privileged: desktop }, || makepad_hal::with_launch(&session, || run()))
    });
    let spec = AppSpec { package: app.target.package_name.into(), id: Some(id), around: Some(around), ..Default::default() };
    let now = Instant::now();
    update(|s| {
        s.run = Some(Run { number, domain: id, unit: unit.clone(), withdrawn, shows, launched: now, changed: now, frame: None, panics: None });
        (s.end, s.over) = (None, false);
    });
    let started = domain::prepare(&spec).and_then(|_| {
        // SAFETY: the pool link committed this unit with this entry and nothing entered it.
        // `STATE` holds it until the next run.
        unsafe { relax_compiler::run::start_linked_app(&unit, entry, spec, id) }
    });
    started.map_err(|e| {
        let why = e.join(" | ");
        makepad_hal::Hal::global().close(id);
        update(|s| s.end = Some(Err(why.clone())));
        why
    })?;
    println!("[app] run {number} is domain {id}");
    Ok(())
}

/// Relax's report of a domain's state (`wm_domains::observe`).
pub(crate) fn observe(id: domain::DomainId, domain: &DomainState) {
    let end = match domain {
        DomainState::Exited(0) => Ok(()),
        DomainState::Exited(code) => Err(format!("the app exited with status {code}")),
        DomainState::Crashed(why) => Err(why.clone()),
        _ => return,
    };
    update(|s| if s.run.as_ref().is_some_and(|run| run.domain == id) && s.end.is_none() { s.end = Some(end) });
}

/// A panic of the app, which may go on. A change it keeps panicking with ends the run.
pub(crate) fn observe_panic(id: domain::DomainId, why: &str) {
    let mut s = state();
    if s.end.is_some() { return; }
    let Some(run) = s.run.as_mut().filter(|run| run.domain == id) else { return };
    if run.shows == Shows::Image || run.changed.elapsed() >= SUSPECT || !keeps_panicking(&mut run.panics, Instant::now()) { return; }
    s.end = Some(Err(format!("it panics again and again: {why}")));
    drop(s);
    CHANGED.notify_all();
}

/// Counts a panic at `now`. Whether it is one too many within a second.
fn keeps_panicking(panics: &mut Option<(Instant, u32)>, now: Instant) -> bool {
    let (since, count) = panics.filter(|(since, _)| now.duration_since(*since) < Duration::from_secs(1)).unwrap_or((now, 0));
    *panics = Some((since, count + 1));
    count + 1 >= PANICS
}

/// The display shows a frame of the run (the board's first-frame callback).
pub(super) fn frame_shown(_ns: u64) {
    let mut s = state();
    if let Some(run) = &mut s.run { run.frame.get_or_insert_with(Instant::now); }
    drop(s);
    CHANGED.notify_all();
}

/// Waits for the run's first frame, up to `limit`. Err: it ended without one, or since.
fn wait_frame(limit: Option<Duration>) -> Result<Option<Run>, String> {
    let waiting = |s: &mut State| s.end.is_none() && s.run.as_ref().is_some_and(|run| run.frame.is_none());
    let s = match limit {
        Some(limit) => CHANGED.wait_timeout_while(state(), limit, waiting).unwrap_or_else(|e| e.into_inner()).0,
        None => CHANGED.wait_while(state(), waiting).unwrap_or_else(|e| e.into_inner()),
    };
    match &s.end {
        Some(Err(why)) => Err(why.clone()),
        Some(Ok(())) => Err("the app returned".into()),
        None => Ok(s.run.clone().filter(|run| run.frame.is_some())),
    }
}

// ---------------------------------------------------------------------------------------------
// A staged restart
// ---------------------------------------------------------------------------------------------

/// Why no new run was staged. The running app is untouched.
pub(super) enum Unstaged {
    /// The edits do not compile.
    Refused(String),
    /// The app cannot take them in place: they need a compile from sources, at a boot.
    Cold(String),
    /// The restart itself is not possible now.
    Unavailable(String),
}

/// Waits for run `number`'s first frame. False: it ended or was replaced, or `stop` is set.
fn shown(number: u32, stop: &AtomicBool) -> bool {
    let waiting = |s: &mut State| s.end.is_none() && s.run.as_ref().is_some_and(|run| run.number == number && run.frame.is_none());
    let mut s = state();
    while waiting(&mut s) && !stop.load(Ordering::Acquire) {
        s = CHANGED.wait_timeout_while(s, Duration::from_millis(100), waiting).unwrap_or_else(|e| e.into_inner()).0;
    }
    s.end.is_none() && s.run.as_ref().is_some_and(|run| run.number == number && run.frame.is_some())
}

fn room_for_front() -> Result<(), String> {
    let (free, needed) = (pal_free_ram_bytes() >> 20, FRONT_RAM >> 20);
    if free < needed { return Err(format!("{free} MiB of RAM are free and the compiler needs {needed}: reboot the device")); }
    Ok(())
}

/// Frees the compiler front of `run`, which another run replaces. It runs on from the code it has.
/// An error says why its front stayed.
fn release_front(run: &Run) -> Result<(), &'static str> {
    let gate = gate_of(&run.unit);
    let end = Instant::now() + REST_WAIT;
    let before = pal_free_ram_bytes();
    while gate.is_ready() {
        // SAFETY: `run` holds the unit, and this thread is not its owner.
        match unsafe { jit::release_pool_front(run.unit.up(), "a restart of the app took its place") } {
            Ok(()) => {
                println!("[app] run {}: its compiler front is gone, {} MiB freed", run.number, pal_free_ram_bytes().saturating_sub(before) >> 20);
                break;
            }
            Err(jit::APP_ENDED) => break,
            Err(why) if Instant::now() >= end => {
                println!("[app] run {}: its compiler front stays: {why}", run.number);
                return Err(why);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    Ok(())
}

/// The next run, ready to take over.
struct Staged {
    unit: Arc<AppUnit>,
    withdrawn: Arc<AtomicBool>,
    entry: LinkedEntry,
    shows: Shows,
    /// The front still to attach: an unedited run needs none to start.
    front: Option<Front>,
    rest: Option<Box<dyn FnOnce() + Send>>,
    times: Times,
    free_before: u64,
}

struct Front {
    inputs: BootInputs,
    fence: LaunchFence,
    slots: usize,
}

impl Front {
    /// Attaches the front once something needs it: the run's stored code does without.
    fn attach_on_demand(self, app: &'static App, unit: Arc<AppUnit>, number: u32) {
        let gate = gate_of(&unit);
        let (ask, asked) = std::sync::mpsc::sync_channel(1);
        gate.set_on_urgent(Box::new(move || {
            let _kept = zone_alloc::kept();
            let _ = ask.try_send(());
        }));
        let spawned = std::thread::Builder::new().name("app-front".into()).stack_size(8 << 20).spawn(move || {
            if asked.recv().is_err() { return; }
            if let Err(e) = self.attach(app, &unit) { println!("[app] run {number}: no compiler front ({e}); it keeps its stored code"); }
        });
        if let Err(e) = spawned { gate.mark_failed(format!("no thread for the compiler front: {e}")); }
    }

    /// Attaches the front to `unit`. Its gate answers every waiter, whatever the outcome.
    fn attach(self, app: &App, unit: &AppUnit) -> Result<(), String> {
        let hydrate = gate_of(unit);
        // Someone waits for it: its workers run on the big cores too.
        let pal = app.pal;
        hydrate.set_on_worker_start(Arc::new(move || set_hydration_interactive(pal)));
        // What the replaced run had may still be on its way back.
        let end = Instant::now() + REST_WAIT;
        while room_for_front().is_err() && Instant::now() < end { std::thread::sleep(Duration::from_millis(100)); }
        let restored = room_for_front().and_then(|()| match self.inputs.current_tree() {
            Some(tree) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                restore_front_for_hydration(unit.up(), &hydrate, &self.inputs, &app.target, tree, self.slots, &self.fence)))
                .unwrap_or_else(|_| Err("the front restore panicked".into())),
            None => Err("the sources changed meanwhile".into()),
        });
        restored.inspect_err(|e| hydrate.mark_failed(e.clone()))
    }
}

/// The steps of one change, in milliseconds.
#[derive(Clone, Copy, Default)]
struct Times { link: f64, front: f64, edits: f64, swap: f64, frame: f64 }

impl std::fmt::Display for Times {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "link {:.0} + front {:.0} + compile {:.0} + swap {:.0} + first frame {:.0} ms", self.link, self.front, self.edits, self.swap, self.frame)
    }
}

/// Milliseconds since `at`, which moves to now.
pub(super) fn lap(at: &mut Instant) -> f64 {
    let now = Instant::now();
    now.duration_since(std::mem::replace(at, now)).as_secs_f64() * 1e3
}

/// Puts the hide back when a stage does not come through.
struct Hide { before: bool, done: bool }

impl Hide {
    fn edits() -> Self {
        let before = shim::source_edits_hidden();
        shim::hide_source_edits(true);
        Self { before, done: false }
    }
}

impl Drop for Hide {
    fn drop(&mut self) {
        if !self.done { shim::hide_source_edits(self.before); }
    }
}

/// While a change is made someone waits for the compiler's owner thread, which prefers the big
/// cores that long. It shares them below the UI's class (`launch_sched_class`).
struct Hurry(&'static KernelPalTable);

impl Hurry {
    fn new(pal: &'static KernelPalTable) -> Self {
        owner::call(owner::Class::Program, || set_launch_sched(pal));
        Self(pal)
    }
}

impl Drop for Hurry {
    fn drop(&mut self) {
        use makepad_os_core::abi::{CORE_PREF_ANY, SCHED_CLASS_NORMAL};
        if self.0.version >= 10 { owner::call(owner::Class::Program, || { (self.0.thread_set_sched)(SCHED_CLASS_NORMAL, CORE_PREF_ANY); }); }
    }
}

/// Links the app again from the launch's stored code and, given `edits`, applies them to it.
/// On success `/src` shows what the staged run has.
fn stage(app: &'static App, ops: &mut Ops, edits: Option<&shim::SourceEdits>) -> Result<Staged, Unstaged> {
    use Unstaged::{Cold, Refused, Unavailable};
    let _kept = zone_alloc::kept();
    if let Some(path) = edits.and_then(|edits| edits.deleted.first()) { return Err(Cold(format!("{path} was deleted"))); }
    let free_before = pal_free_ram_bytes();
    if free_before < ops.cost {
        return Err(Unavailable(format!("{} MiB of RAM are free and the last restart took {}: reboot the device", free_before >> 20, ops.cost >> 20)));
    }
    let _hold = o3_prewarm::lifecycle().hold();
    if edits.is_some() {
        if let Some(run) = state().run.clone() {
            release_front(&run).map_err(|why| Unavailable(format!("the running app's compiler is at work ({why}): send the edit again")))?;
        }
        room_for_front().map_err(Unavailable)?;
    }
    let _hurry = Hurry::new(app.pal);
    let mut at = Instant::now();
    let mut times = Times::default();
    let mut hide = Hide::edits();
    // The running app is worth more than the next one. One that ended may hold the very RAM its
    // successor needs until `swap` retires it, so then the link goes ahead.
    let budget = running().map(|_| RAM.admit()).transpose().map_err(Unavailable)?;
    let cancel: &(dyn Cancel + Sync) = budget.as_ref().map_or(&NeverCancel, |budget| budget);
    let (outcome, fence) = pool_boot::relink(app.pal, &app.target, &app.session, &app.manifest, cancel)
        .map_err(|e| Unavailable(budget.as_ref().and_then(|b| b.refusal()).unwrap_or_else(|| format!("the stored code cannot link again ({e})"))))?;
    drop(budget);
    let entry = LinkedEntry { main: outcome.main, lang: outcome.lang, ctors: outcome.ctors };
    let unit = AppUnit::new(outcome.unit);
    let up = unit.up();
    let withdrawn = fence.withdrawn();
    use jit::pool_demand::{prepare_prelink_with_cohort, CohortPrelink, PrelinkOrder};
    let (order, _) = PrelinkOrder::for_launch(app.pal.cpu_count, false);
    // SAFETY: nothing has entered the unit. `task` ends here, and `rest` runs beside the app,
    // which keeps the unit.
    let prelink = unsafe { prepare_prelink_with_cohort(up, order, Some(Path::new("/cache"))) };
    let mut rest: Option<Box<dyn FnOnce() + Send>> = None;
    if let Some(CohortPrelink { task, after_present, .. }) = prelink {
        if let Some(task) = task { task(); }
        rest = after_present.map(|task| Box::new(task) as _);
    }
    times.link = lap(&mut at);
    // The seal is the launch's, so the tree is too, under today's clocks.
    let tree = jit_cache::BootTree { key: app.tree.key, versions: fence.versions() };
    let front = Front {
        inputs: BootInputs { session: app.session.clone(), tree_key: Mutex::new(Some(tree)), pal: app.pal },
        // SAFETY: the unit is this thread's.
        slots: unsafe { (*up).fns.len() },
        fence,
    };
    let (shows, front) = match edits {
        None => (Shows::Image, Some(front)),
        Some(edits) => {
            front.attach(app, &unit).map_err(|e| Unavailable(format!("the compiler front did not attach ({e})")))?;
            times.front = lap(&mut at);
            let changes = edits_for(up, &edits.files);
            if let Some(why) = built_in(&changes) { return Err(Cold(why)); }
            // SAFETY: the staged unit; nothing runs it.
            let applied = unsafe { reload::apply_staged(up, changes) };
            times.edits = lap(&mut at);
            let lines = applied.lines.join("\n");
            match applied.rung {
                Rung::Refuse => return Err(Refused(lines)),
                Rung::Restart => return Err(Cold(lines)),
                Rung::Patch => {}
            }
            shim::hide_source_edits(false);
            (Shows::Edits, None)
        }
    };
    hide.done = true;
    Ok(Staged { unit, withdrawn, entry, shows, front, rest, times, free_before })
}

/// Why `edits` cannot be patched into stored code: one is of a file the program has not loaded
/// and that is no module it could load, so a build may have compiled it in (a manifest, a build
/// script, included data).
fn built_in(edits: &[Edit]) -> Option<String> {
    edits.iter().find(|e| e.file == u32::MAX && (!e.path.ends_with(".rs") || e.path.ends_with("/build.rs")))
        .map(|e| format!("{} is no source file of the running app, and a build may have compiled it in", e.path))
}

/// `files` as one transaction on `up`: a file no loaded module has goes along as a source, for
/// the modules that come to name it.
pub(super) fn edits_for(up: *mut Unit, files: &[(String, Vec<u8>)]) -> Vec<Edit> {
    // SAFETY: the caller keeps the unit, and the owner serializes reads of its tables.
    let known: Vec<_> = owner::call(owner::Class::Program, || unsafe {
        files.iter().map(|(path, _)| (*up).prog.file_paths.iter().rposition(|p| p == path)).collect()
    });
    files.iter().zip(known).map(|((path, src), file)| Edit { file: file.map_or(u32::MAX, |i| i as u32), path: path.clone(), src: src.clone() }).collect()
}

/// Ends the running app and launches `staged`. The answer's text, or how the new run ended.
fn swap(app: &'static App, ops: &mut Ops, staged: Staged) -> Result<String, String> {
    let _kept = zone_alloc::kept();
    let Staged { unit, withdrawn, entry, shows, front, rest, mut times, free_before } = staged;
    let mut at = Instant::now();
    let old = state().run.clone();
    if let Some(old) = &old { retire(old); }
    // The old unit's patches go with it.
    ops.patched = None;
    let gate = gate_of(&unit);
    set_app_gate(gate.clone());
    crate::wm_domains::follow_app(gate);
    // A run replaced before any frame leaves the boot screen to the next one.
    gpu().first_frame(if APP_FIRST_FRAME.get().is_some() { frame_shown } else { notify_first_frame });
    let number = old.as_ref().map_or(1, |run| run.number + 1);
    launch(app, unit.clone(), withdrawn, entry, number, shows)?;
    times.swap = lap(&mut at);
    if let Some(front) = front { front.attach_on_demand(app, unit, number); }
    let id = state().run.as_ref().map_or(0, |run| run.domain);
    let background = domain::run_beside(id, "app-links", move |stop| {
        let shown = shown(number, stop);
        set_boot_background(app.pal);
        // The replaced run's memory goes off the new one's way: the boot's unit stays, its front not.
        if let Some(old) = old { let _ = release_front(&old); }
        if let Some(rest) = rest.filter(|_| shown) { RAM.run_optional("background links", rest); }
    });
    if let Err(e) = background { println!("[app] run {number}: no background linker ({e})"); }
    let frame = wait_frame(Some(FRAME_WAIT))?;
    times.frame = lap(&mut at);
    ops.cost = ops.cost.max(free_before.saturating_sub(pal_free_ram_bytes()));
    let late = if frame.is_some() { "" } else { "; no frame yet" };
    let text = format!("restarted in-place ({:.0} ms){late}: run {number}, {times}", times.link + times.front + times.edits + times.swap + times.frame);
    note(text.clone());
    Ok(text)
}

/// Takes the screen, the scope, the sockets and the services from `old`. Its main has `QUIT_WAIT`
/// to return, then what is left of it ends and its memory goes. Once: `withdrawn` says it was done.
fn retire(old: &Run) {
    if old.withdrawn.swap(true, Ordering::AcqRel) { return; }
    let id = old.domain;
    let base = domain::info(id).map_or(0, |i| i.base);
    domain::begin_replace(id);
    let gate = gate_of(&old.unit);
    jit::pool_demand::stop_background_prelink(&gate);
    // A front that is not there yet never comes, and the threads that wait for it leave.
    gate.mark_failed("a restart of the app took its place".into());
    if base != 0 { makepad_os_relax_host::retired_apps::retire(base); }
    #[cfg(all(feature = "gpu-mali", target_arch = "aarch64"))]
    if !makepad_os_relax_host::dho900_bridge::wait_capture_idle(CAPTURE_WAIT) {
        println!("[app] run {}: its capture is still in progress after {} ms", old.number, CAPTURE_WAIT.as_millis());
    }
    // Apps the desktop loaded from source run its unit's code, which goes with it: what their audio
    // callbacks use stays until those returned too. Held first, closed after the desktop, whose close
    // has the HAL stop each of them.
    let desktop = APP.get().is_some_and(|app| is_desktop(&app.target));
    let children: Vec<_> = if desktop { domain::residents(old.unit.up()) } else { Vec::new() }.into_iter()
        .filter(|&child| child != id)
        .filter_map(|child| Some((child, domain::hold(child, "its close")?)))
        .collect();
    makepad_os_relax_host::retired_apps::close_session(id);
    for (child, _held) in children { makepad_os_relax_host::retired_apps::close_session(child); }
    if base != 0 { makepad_os_relax_host::host_net::close_app_sockets(base); }
    crate::service_host::disconnect(id);
    if let Err(e) = domain::retire(id) { println!("[app] run {}: {e}", old.number); }
    let _kept = zone_alloc::kept();
    let number = old.number;
    let unit = old.unit.clone();
    let end = std::thread::Builder::new().name("app-end".into()).spawn(move || {
        // (the leases beside a desktop go on)
        let end = if desktop { Some(domain::end_residents(unit.up(), LEAVE_WAIT)) } else { domain::end_app(id, QUIT_WAIT, LEAVE_WAIT) };
        if let Some(end) = end { println!("[app] run {number}: {}", end.line()); }
    });
    if let Err(e) = end { println!("[app] run {number}: its threads leave on their own time ({e})"); }
}

/// Launches the app again, with the stored edits or without.
fn restart(app: &'static App, ops: &mut Ops, shows: Shows) -> Result<String, Unstaged> {
    let edits = match shows {
        Shows::Image => None,
        Shows::Edits => Some(shim::stored_source_edits().ok_or_else(|| Unstaged::Unavailable("the stored edits cannot be read".into()))?)
            .filter(|edits| !edits.files.is_empty() || !edits.deleted.is_empty()),
    };
    let staged = stage(app, ops, edits.as_ref())?;
    ops.replay = false;
    swap(app, ops, staged).map_err(|why| Unstaged::Unavailable(format!("the new run ended: {why}")))
}

// ---------------------------------------------------------------------------------------------
// Changes
// ---------------------------------------------------------------------------------------------

/// What became of an edit.
pub(super) enum Edited {
    /// The app runs it, and it is stored.
    Live(String),
    /// It does not compile, or the app ended with it: nothing of it is left.
    Refused(String),
    /// Stored; the running app does not have it.
    Stored(String),
    /// The store refused it.
    Unsaved(String),
}

/// Applies one file's new text to the app: live, else by a restart in place, else at the next boot.
pub(super) fn edit(path: &str, source: &[u8]) -> Edited {
    let app = APP.get().expect("a supervised app");
    let mut ops = ops();
    let mut at = Instant::now();
    if safe_mode(app.pal) { return keep(path, source, "Safe Mode runs the image's own app"); }
    let _ = replay_stored(app, &mut ops);
    // A run without the stored edits cannot take one more on its own: they all apply together.
    let whole = shim::source_edits_hidden() && jit_cache::source_edited(app.pal);
    let mut why = String::from("the app shows the image's own sources");
    if let Some(run) = running().filter(|_| !whole) {
        let up = run.unit.up();
        let gate = gate_of(&run.unit);
        let _hurry = Hurry::new(app.pal);
        let front = gate.wait_ready_for_compile(false, || running().is_none_or(|now| now.number != run.number));
        let waited = lap(&mut at);
        match front {
            Err(e) => why = format!("the running app has no compiler front ({e})"),
            Ok(()) => {
                // Files pushed before their module are read with it.
                let mut files: Vec<_> = shim::stored_source_edits().unwrap_or_default().files.into_iter().filter(|(p, _)| p != path).collect();
                files.push((path.to_string(), source.to_vec()));
                let mut edits = edits_for(up, &files);
                let edit = edits.pop().expect("the edit");
                edits.retain(|e| e.file == u32::MAX);
                let loaded = edit.file != u32::MAX;
                edits.push(edit);
                if let Some(why) = built_in(&edits) { return keep_cold(path, source, &why); }
                // SAFETY: as above; reload serializes its transactions.
                let out = unsafe { reload::apply_update(up, edits) };
                let lines = out.lines.join("\n");
                let compiled = lap(&mut at);
                if !loaded {
                    return match shim::store_source_edit(path, source) {
                        Ok(()) => Edited::Stored(format!("saved; no running code reads this file yet, and a module that names it will\n{lines}")),
                        Err(e) => Edited::Unsaved(format!("error {e}")),
                    };
                }
                match out.rung {
                    Rung::Refuse => return Edited::Refused(format!("does not compile; the running app is unchanged and nothing was saved\n{lines}")),
                    Rung::Restart => why = lines,
                    Rung::Patch => {
                        let before = shim::stored_source_edit(path);
                        if let Err(e) = shim::store_source_edit(path, source) {
                            // What runs and what is stored stay the same text.
                            let undone = out.undo.map(|undo| unsafe { reload::rollback(up, undo, "the edit could not be saved") });
                            return Edited::Unsaved(format!("error {e}; {}", if matches!(undone, Some(Ok(_))) { "the live patch was undone" } else { "it still runs until the next launch" }));
                        }
                        shim::hide_source_edits(false);
                        let saved = lap(&mut at);
                        ops.patched = Some(Patched { path: path.into(), before });
                        update(|s| if let Some(run) = &mut s.run { (run.changed, run.shows) = (Instant::now(), Shows::Edits); });
                        let text = format!("patched live ({} items changed): hydrate wait {waited:.0} + compile and reload {compiled:.0} + save {saved:.0} ms\n{lines}", out.changed);
                        note(format!("{path}: {}", text.lines().next().unwrap_or("")));
                        return Edited::Live(text);
                    }
                }
            }
        }
    }
    // In place, with every stored edit and this one.
    let Some(mut edits) = shim::stored_source_edits() else { return Edited::Unsaved("the stored edits cannot be read".into()) };
    edits.files.retain(|(p, _)| p != path);
    edits.deleted.retain(|p| p != path);
    edits.files.push((path.to_string(), source.to_vec()));
    let staged = match stage(app, &mut ops, Some(&edits)) {
        Ok(staged) => staged,
        Err(Unstaged::Refused(lines)) => return Edited::Refused(format!("does not compile; the running app is unchanged and nothing was saved\n{lines}")),
        Err(Unstaged::Cold(lines)) => return keep_cold(path, source, &format!("the app cannot take it in place\n{lines}")),
        Err(Unstaged::Unavailable(lines)) => return keep(path, source, &format!("{why}\n{lines}")),
    };
    lap(&mut at);
    let before = shim::stored_source_edit(path);
    if let Err(e) = shim::store_source_edit(path, source) { return Edited::Unsaved(format!("error {e}; the running app is unchanged")); }
    let saved = lap(&mut at);
    ops.replay = false;
    match swap(app, &mut ops, staged) {
        Ok(text) => {
            ops.patched = Some(Patched { path: path.into(), before });
            Edited::Live(format!("{text}, save {saved:.0} ms\n{why}"))
        }
        Err(crash) => {
            let undone = put_back(path, before);
            let back = recover(app, &mut ops, Some(undone));
            Edited::Refused(format!("compiles, but the app ended with it: {crash}\n{back}"))
        }
    }
}

/// Stores the edit for a later boot.
pub(super) fn keep(path: &str, source: &[u8], why: &str) -> Edited {
    match shim::store_source_edit(path, source) {
        Ok(()) => Edited::Stored(format!("saved; it runs after a reboot: {why}")),
        Err(e) => Edited::Unsaved(format!("error {e}: {why}")),
    }
}

/// Stores the edit for the next boot, which compiles from sources.
pub(super) fn keep_cold(path: &str, source: &[u8], why: &str) -> Edited {
    let kept = keep(path, source, why);
    mark_cold();
    kept
}

/// The file's stored edit is what it was before a change that failed. Whether it could be.
fn put_back(path: &str, before: Option<Vec<u8>>) -> bool {
    let done = match before {
        Some(text) => shim::store_source_edit(path, &text),
        None => shim::drop_source_edit(path),
    };
    if let Err(e) = done { println!("[app] {path}: its earlier text could not be put back (error {e})"); }
    done.is_ok()
}

/// `replay_stored` on a thread of its own.
fn replay_beside(app: &'static App) -> Result<(), String> {
    std::thread::Builder::new().name("app-replay".into()).stack_size(8 << 20).spawn(move || { let _ = replay_stored(app, &mut ops()); })
        .map(|_| ()).map_err(|e| format!("Cannot start app-replay: {e}"))
}

/// Applies the edits the boot left hidden, once the image's app is up and its front attached.
fn replay_stored(app: &'static App, ops: &mut Ops) -> Result<(), ()> {
    if !ops.replay { return Ok(()); }
    let Ok(Some(run)) = wait_frame(None) else { return Err(()) };
    let up = run.unit.up();
    let gate = gate_of(&run.unit);
    let front = gate.wait_ready_for_compile(false, || running().is_none());
    ops.replay = false;
    let _hurry = Hurry::new(app.pal);
    let started = Instant::now();
    let (Ok(()), Some(edits)) = (front, shim::stored_source_edits()) else {
        note("the saved edits do not run: the image's app has no compiler front, or the store cannot be read".into());
        return Err(());
    };
    let changes = edits_for(up, &edits.files);
    let applied = match edits.deleted.first().map(|path| format!("{path} was deleted")).or_else(|| built_in(&changes)) {
        Some(why) => Err(Unstaged::Cold(why)),
        None => {
            // SAFETY: as above; reload serializes its transactions.
            let out = unsafe { reload::apply_update(up, changes) };
            let lines = out.lines.join("\n");
            match out.rung {
                Rung::Patch => {
                    shim::hide_source_edits(false);
                    update(|s| if let Some(run) = &mut s.run { (run.changed, run.shows) = (Instant::now(), Shows::Edits); });
                    Ok(format!("{} saved edits patched live in {} ms", edits.files.len(), started.elapsed().as_millis()))
                }
                Rung::Refuse => Err(Unstaged::Refused(lines)),
                Rung::Restart => {
                    println!("[app] the saved edits need a restart: {lines}");
                    restart(app, ops, Shows::Edits)
                }
            }
        }
    };
    match applied {
        Ok(text) => { note(text); Ok(()) }
        Err(Unstaged::Refused(why)) => { note(format!("the saved edits do not compile, so the image's own app runs\n{why}")); Err(()) }
        Err(Unstaged::Unavailable(why)) => { note(format!("the saved edits do not run now: {why}")); Err(()) }
        Err(Unstaged::Cold(why)) => {
            mark_cold();
            note(format!("the saved edits need a compile from sources: reboot for it, the image's own app runs until then\n{why}"));
            Err(())
        }
    }
}

/// `ota restart-app`.
pub(super) fn restart_app(pristine: bool, clear: bool) -> Result<String, String> {
    let app = APP.get().ok_or("the app was compiled from sources at this boot, so it restarts only with the device: `ota reboot`")?;
    let mut ops = ops();
    if clear {
        shim::clear_source_edits().map_err(|e| format!("the saved edits could not be removed (error {e}); the running app is unchanged"))?;
    }
    let shows = if pristine || safe_mode(app.pal) { Shows::Image } else { Shows::Edits };
    let head = match (clear, shows) {
        (true, _) => "the saved edits are gone; ",
        (false, Shows::Image) if jit_cache::source_edited(app.pal) => "the saved edits stay stored and do not run; ",
        _ => "",
    };
    match restart(app, &mut ops, shows) {
        Ok(text) => Ok(format!("{head}{text}")),
        Err(Unstaged::Refused(why)) => Err(format!("{head}the saved edits do not compile; the running app is unchanged\n{why}")),
        Err(Unstaged::Unavailable(why)) => Err(format!("{head}{why}")),
        Err(Unstaged::Cold(why)) => {
            mark_cold();
            Err(format!("{head}the saved edits need a compile from sources, after `ota reboot`; the running app is unchanged\n{why}"))
        }
    }
}

/// `ota app-status`.
pub(super) fn status(pal: &KernelPalTable) -> String {
    let mut text = String::new();
    let (run, end, last) = { let s = state(); (s.run.clone(), s.end.clone(), s.note.clone()) };
    match (&run, APP.get()) {
        (Some(run), Some(app)) => {
            let _ = write!(text, "{}: run {} (domain {}), ", app.target.app_id, run.number, run.domain);
            let _ = match (&end, run.frame) {
                (Some(Err(why)), _) => write!(text, "ended: {why}"),
                (Some(Ok(())), _) => write!(text, "returned"),
                (None, None) => write!(text, "up {} s, no frame yet", run.launched.elapsed().as_secs()),
                (None, Some(frame)) => write!(text, "up {} s, first frame after {} ms", run.launched.elapsed().as_secs(), frame.duration_since(run.launched).as_millis()),
            };
            let _ = write!(text, "\nsources: {}", if run.shows == Shows::Edits { "the image's with the saved edits" } else { "the image's own" });
        }
        _ => text.push_str(if app_ended() { "the app ended" } else { "the app was compiled from sources at this boot (it restarts only with the device)" }),
    }
    if safe_mode(pal) { text.push_str("\nSafe Mode: saved edits do not run"); }
    match shim::stored_source_edits() {
        None => text.push_str("\nsaved edits: unreadable"),
        Some(edits) => {
            let _ = write!(text, "\nsaved edits: {} files, {} deletions", edits.files.len(), edits.deleted.len());
            for (path, src) in &edits.files { let _ = write!(text, "\n  {path} ({} bytes)", src.len()); }
        }
    }
    // Every domain of the app but the live one: what a replaced run still holds.
    let live = run.as_ref().map(|run| run.domain);
    let left: usize = domain::list().iter().filter(|d| d.id != 0 && Some(d.id) != live && APP.get().is_some_and(|app| d.package == app.target.package_name))
        .map(|d| d.threads).sum();
    if left != 0 { let _ = write!(text, "\nreplaced runs: {left} threads have not left"); }
    let _ = write!(text, "\nfree RAM: {} MiB", pal_free_ram_bytes() >> 20);
    if !last.is_empty() { let _ = write!(text, "\nlast change: {last}"); }
    text
}

// ---------------------------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------------------------

/// How long the run may still take for its first frame, where that is limited: a desktop's.
fn first_frame_due(app: &App, s: &State) -> Option<Duration> {
    let run = s.run.as_ref().filter(|run| s.end.is_none() && run.frame.is_none() && is_desktop(&app.target))?;
    Some(FIRST_FRAME_WAIT.saturating_sub(run.launched.elapsed()))
}

/// Brings the app back when a run ends by itself: the desktop always, an edited app as long as its
/// edits can be the reason.
fn watch(app: &'static App) {
    loop {
        let number = {
            let mut s = state();
            while s.end.is_none() || s.over {
                s = match first_frame_due(app, &s) {
                    Some(left) if left.is_zero() => {
                        s.end = Some(Err(format!("no first frame in {} s", FIRST_FRAME_WAIT.as_secs())));
                        s
                    }
                    Some(left) => CHANGED.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0,
                    None => CHANGED.wait(s).unwrap_or_else(|e| e.into_inner()),
                };
            }
            s.run.as_ref().map(|run| run.number)
        };
        // An edit or restart in progress finishes first, and may have replaced the run.
        let mut ops = ops();
        let ended = { let s = state(); s.run.as_ref().map(|run| run.number) == number && s.end.is_some() && !s.over };
        if ended { recover(app, &mut ops, None); }
    }
}

/// The run ended. The image's own app comes up at once in its place, and takes the saved edits live
/// after that: those from before the change that ended the run, or the same ones when they had run
/// for a while. `undone`: the change was taken back already. What became of it, in words.
fn recover(app: &'static App, ops: &mut Ops, undone: Option<bool>) -> String {
    let (run, end) = { let s = state(); (s.run.clone(), s.end.clone()) };
    let (Some(run), Some(Err(why))) = (run, end) else {
        update(|s| s.over = s.end.is_some());
        return "the app returned".into();
    };
    println!("[app] run {} ended: {why}", run.number);
    if is_desktop(&app.target) { return recover_desktop(app, ops, run); }
    if run.shows == Shows::Image && undone.is_none() {
        // The image's own app failed: that is the boot's to judge, not an edit's.
        update(|s| s.over = true);
        return "the image's own app ended".into();
    }
    let recent = run.changed.elapsed() < SUSPECT;
    let undone = undone.unwrap_or_else(|| match ops.patched.take().filter(|_| recent) {
        Some(Patched { path, before }) => {
            println!("[app] {path}: the edit is taken back");
            put_back(&path, before)
        }
        None => false,
    });
    match restart(app, ops, Shows::Image) {
        Ok(text) => {
            ops.replay = (undone || !recent) && jit_cache::source_edited(app.pal);
            let edits = match (ops.replay, undone) {
                (true, true) => "and takes the edits from before that one",
                (true, false) => "and takes the saved edits again",
                (false, true) => "without that edit",
                (false, false) => "the saved edits do not",
            };
            if ops.replay { if let Err(e) = replay_beside(app) { println!("[app] {e}"); } }
            format!("the image's own app runs, {edits}: {text}")
        }
        Err(Unstaged::Refused(e) | Unstaged::Cold(e) | Unstaged::Unavailable(e)) => {
            note(format!("the app is down: {e}"));
            update(|s| s.over = true);
            format!("the app is down ({e}); push a fix or reboot")
        }
    }
}

/// Starts the desktop again after a wait, until a run is up. Its apps ended with it.
fn recover_desktop(app: &'static App, ops: &mut Ops, mut run: Run) -> String {
    let shown = |run: &Run| run.frame.map_or(Duration::ZERO, |frame| frame.elapsed());
    let mut ran = shown(&run);
    loop {
        // What it held goes first: the next run may need the RAM.
        retire(&run);
        let wait = ops.backoff.after(&mut ran);
        if APP_FIRST_FRAME.get().is_none() && ops.backoff.fails() >= BLANK_RUNS {
            update(|s| s.over = true);
            return format!("the desktop failed {BLANK_RUNS} times before its first frame");
        }
        println!("[app] the desktop starts again in {} s", wait.as_secs());
        std::thread::sleep(wait);
        match restart(app, ops, Shows::Image) {
            Ok(text) => return text,
            Err(Unstaged::Refused(why) | Unstaged::Cold(why) | Unstaged::Unavailable(why)) => note(format!("the desktop is down: {why}")),
        }
        // A run that came as far as its launch is the one to clear away.
        if let Some(last) = state().run.clone().filter(|last| last.number != run.number) { (ran, run) = (shown(&last), last); }
    }
}

/// How long the app has shown frames without a failure since: what a launch is judged by.
pub(super) fn shown_for() -> Option<Duration> {
    let s = state();
    s.run.as_ref().filter(|_| s.end.is_none())?.frame.map(|frame| frame.elapsed())
}

/// The app's main returned after its first frame: a launch that went well.
pub(super) fn returned() -> bool {
    let s = state();
    s.over && matches!(s.end, Some(Ok(()))) && s.run.as_ref().is_some_and(|run| run.frame.is_some())
}
