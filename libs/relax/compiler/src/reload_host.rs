//! Changes a running process cannot take in place: the provided crates built into makepad, std,
//! makepad run's own sources, the Cargo graph and build scripts (a program edit the patcher
//! cannot absorb restarts in place without a rebuild: reload.rs restart_in_place). A running app
//! offers the update ([`offer`]): each landing built makepad in every app on the person's machine,
//! whether or not they meant to restart (96 min of builds in 13 h, 11-04). The person's restart,
//! or the next `cargo run`, builds it; a dock app's sync is offered too, devhub's deploy having built
//! it already (sync/build.rs prebuild), so that cargo finds makepad current. A live test session
//! builds at once.
//! The loader is rebuilt with cargo while the app keeps running the code it has (at low priority
//! when nobody waits for it, at the person's when they asked for the restart: [`Priority`], and
//! their build goes before the low ones: [`Gate`]), then the process truly restarts: the rebuilt binary replaces it (exec) with the same command line, and an app that
//! restarts with its state (std::relax::restart_supported) is asked first, at its next safe point
//! (it may postpone for unsaved work), and gets its state back in the new process. A failed
//! rebuild keeps the running app and says why; the next such change builds again. From the click
//! until the restart the ring says what happens ([`restart_asked`], [`build_progress`]) and what a
//! click would do before it ([`route`]).
//!
//! One rebuild at a time; a change during it builds once more after it. The new binary is the
//! one cargo leaves at the loader's own path, which a JIT devhub picked by its inputs' content has
//! not ([`picked`]): its run picks again. Its codegen identity (codegen_id.rs) keys every cache
//! it uses: a rebuild that changed what generates code starts from no stored code; one that changed
//! only the rest of the binary (devhub, platform glue) keeps every stored build.
use relax_session::sync::Mutex;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The cargo package of the running loader and its manifest (tools/run for `makepad`,
/// tools/run/runner for `relax`), supplied by the linked host.
static PACKAGE: Mutex<Option<(&'static str, &'static str)>> = Mutex::new(None);

pub fn set_loader_package(package: &'static str, manifest: &'static str) {
    *PACKAGE.lock().unwrap_or_else(|e| e.into_inner()) = Some((package, manifest));
}

fn loader_package() -> Option<(&'static str, &'static str)> {
    relax_base::host::init();
    *PACKAGE.lock().unwrap_or_else(|e| e.into_inner())
}

type SaveWait = fn(Vec<PathBuf>, std::time::SystemTime) -> Result<(), String>;
static SAVE_WAIT: std::sync::OnceLock<SaveWait> = std::sync::OnceLock::new();

pub fn set_save_wait(wait: SaveWait) {
    SAVE_WAIT.set(wait).expect("the runner's save wait was already registered");
}

pub fn wait_for_save(dirs: Vec<PathBuf>, since: std::time::SystemTime) -> Result<(), String> {
    relax_base::host::init();
    SAVE_WAIT.get().ok_or("no runner registered to wait for a save")?(dirs, since)
}

pub(crate) enum TestSave {
    Tree(std::time::SystemTime),
    Overlay { ledger: PathBuf, before: Option<crate::vfs::FileStat> },
}

impl TestSave {
    pub(crate) fn at_boot(since: std::time::SystemTime) -> Self {
        if let Some(ledger) = crate::vfs::edits_record().filter(|_| crate::vfs::in_store(&crate::run::workspace_dir())) {
            // The ledger's identity changes at rename, even if the staged file predates this boot.
            let before = crate::vfs::file_stat(&ledger.to_string_lossy());
            Self::Overlay { ledger, before }
        } else {
            Self::Tree(since)
        }
    }

    pub(crate) fn wait(&self, dirs: Vec<PathBuf>) -> Result<(), String> {
        let (ledger, before) = match self {
            Self::Tree(since) => return wait_for_save(dirs, *since),
            Self::Overlay { ledger, before } => (ledger, before),
        };
        let path = ledger.to_string_lossy();
        let arm = || super::watch_events::Watch::new(std::iter::once(path.as_ref()));
        let mut watch = arm();
        // Arm before checking for a publication made during the failed compile. A staged source,
        // a whiteout or a watcher kick leaves the published ledger in place.
        while !crate::vfs::file_stat(&path).is_some_and(|now| Some(now) != *before) {
            if let Some(w) = &mut watch {
                w.wait(None);
                if w.changed().is_none() { watch = arm(); }
            } else {
                // The live watcher's fallback on hosts without native events.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        Ok(())
    }
}

/// Snapshot the loader file at runtime startup, after the launcher has set its path and
/// before a later build can replace the file this process runs ([`loader_replaced`]).
pub fn snapshot_loader() {
    let _ = loader();
}

/// The loader binary (RELAX_LOADER, set by the runner; else this executable), as it was
/// at startup: cargo replaces the file, and Linux's current_exe then names a deleted inode.
pub(crate) fn loader() -> Option<PathBuf> {
    static LOADER: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    LOADER.get_or_init(|| {
        let _k = crate::zone_alloc::kept();
        // (never a run's own executable: dirs::loader_exe)
        let p = crate::dirs::loader_exe().ok();
        // what this process runs: a rebuild that leaves the same file changed nothing it runs
        let _ = LOADED.set(p.as_deref().and_then(identity));
        p
    }).clone()
}

/// The loader file this process started from (`identity`), taken with its path.
static LOADED: std::sync::OnceLock<Option<(u64, u64, std::time::SystemTime)>> = std::sync::OnceLock::new();

/// A build replaced the loader file since this process started from it: another file is at its
/// path (a deployment's build of the tree, another run's rebuild), whether or not this process saw
/// a change of what it is built from. Its restart then goes into that file, built first so cargo
/// finds it current ([`route`], [`relaunch`]); a restart of the run alone would keep the replaced
/// code. False while the path, or the file it held at startup, is unknown. One `stat`.
pub fn loader_replaced() -> bool {
    loader().is_some_and(|p| replaced(LOADED.get().copied().flatten(), &p))
}

/// Whether this process may rebuild its cargo loader in place. None for an external loader
/// (a deployment's copy or a JIT picked by content): a replacement is ready as it is.
/// The loader's location stays. Its write access can change when the app enters confinement.
fn loader_buildable() -> Option<bool> {
    static BUILDABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // (with no linked package nothing is known, and off unix no restart goes into another file:
    // the route stays build-first, as it was)
    if !cfg!(unix) || loader_package().is_none() { return Some(true); }
    let in_target = *BUILDABLE.get_or_init(|| cargo_command(Priority::Background).is_ok());
    // A build reports unrelated I/O errors through its normal failure path.
    in_target.then(|| !rebuild_access(false).as_ref().is_err_and(rebuild_denied))
}

/// `path` holds another file than the one whose identity was `loaded`.
fn replaced(loaded: Option<(u64, u64, std::time::SystemTime)>, path: &Path) -> bool {
    loaded.is_some_and(|id| identity(path).is_some_and(|now| now != id))
}

/// A file's identity: device, inode, modification time (cargo writes a new binary as a new file).
fn identity(p: &Path) -> Option<(u64, u64, std::time::SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino(), m.modified().ok()?))
    }
    #[cfg(not(unix))]
    Some((0, m.len(), m.modified().ok()?))
}

/// The cargo target directory the loader was built into (cargo keeps `.rustc_info.json` at its
/// root, and its build lock `.cargo-lock` in each profile directory), and the `--target` triple
/// between it and the profile directory, if any. Not `.fingerprint`: cargo 1.100's build
/// directory keeps fingerprints under `build/<package>/<hash>/`, so a target directory it made
/// has none, and its loader could never rebuild itself ("not in a cargo target directory").
fn layout(exe: &Path) -> Option<(PathBuf, String, Option<String>)> {
    let profile_dir = exe.parent()?;
    if !profile_dir.join(".cargo-lock").is_file() { return None; }
    let profile = profile_dir.file_name()?.to_string_lossy().into_owned();
    let root = |d: &Path| d.join(".rustc_info.json").is_file() || d.join("CACHEDIR.TAG").is_file();
    let up = profile_dir.parent()?;
    if root(up) {
        return Some((up.to_path_buf(), profile, None));
    }
    let root_dir = up.parent()?;
    if !root(root_dir) { return None; }
    let root = root_dir;
    Some((root.to_path_buf(), profile, Some(up.file_name()?.to_string_lossy().into_owned())))
}

pub(crate) fn target_dir(exe: &Path) -> Option<PathBuf> {
    layout(exe).map(|l| l.0)
}

/// A JIT devhub picked by the content of its inputs for the tree it runs (`makepad.jit-<key>`:
/// lease/loaders.rs, lease/jitstore.rs). Cargo never writes that file, and the checkout its
/// target builds is not that tree: a lane's session on the box's binary rebuilt the box's
/// checkout for 79 s and ran the same binary again, its lane's own JIT sources never built
/// (W3752, 11-06). It cannot rebuild itself; the run that picked it picks again for the tree.
pub(crate) fn picked(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| n.to_string_lossy().starts_with("makepad.jit-"))
}

/// How a build of the loader runs.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Priority {
    /// Nobody waits for it: the app keeps running while it builds (a landing that changed makepad,
    /// a live test session). On macOS at background QoS (efficiency cores, throttled I/O; cargo's
    /// rustc inherit it, and nothing can lift that clamp from a running process), never at full
    /// width beside the app the person works in: three running apps' rebuilds after a landing took
    /// rustc to ~1080% of a core on the person's Mac while they tweaked an app (11-03). Elsewhere,
    /// nice 10.
    Background,
    /// A boot waits for it: nice 10.
    Boot,
    /// The person asked for the restart it leads to and looks at the ring until it comes: their
    /// own priority, on all cores (the clamp held rustc at ~230% for over six minutes; 63 s at ~840%).
    Asked,
}

/// The cargo command that rebuilds the loader in place, or why there is none. Apps that start
/// their rebuilds at once build
/// once: cargo's lock on the profile's build directory keeps the others waiting for that build,
/// and their cargo then finds makepad current.
fn command(priority: Priority) -> Result<(std::process::Command, String), String> {
    let cmd = cargo_command(priority)?;
    rebuild_access(true).map_err(|e| format!("cannot prepare the loader rebuild: {e}"))?;
    Ok(cmd)
}

fn cargo_command(priority: Priority) -> Result<(std::process::Command, String), String> {
    if !cfg!(unix) {
        return Err(format!("this platform cannot replace a running {tool} binary", tool = crate::tool_name()));
    }
    let exe = loader().ok_or_else(|| format!("the {tool} binary's path is unknown", tool = crate::tool_name()))?;
    if picked(&exe) {
        return Err(format!("{} was picked for this tree by its inputs' content: cargo never writes it, and its run picks the JIT again", exe.display()));
    }
    let (package, manifest) = loader_package().ok_or("no loader package")?;
    let (target, profile, triple) = layout(&exe).ok_or_else(|| format!("{} is not in a cargo target directory", exe.display()))?;
    if !Path::new(manifest).is_file() {
        return Err(format!("{manifest} is missing"));
    }
    let bin = exe.file_stem().ok_or("no binary name")?.to_string_lossy().into_owned();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut args: Vec<String> = vec![cargo, "build".into(), "--manifest-path".into(), manifest.into(), "-p".into(), package.into(), "--bin".into(), bin];
    match profile.as_str() {
        "debug" => {}
        "release" => args.push("--release".into()),
        p => { args.push("--profile".into()); args.push(p.into()); }
    }
    args.push("--target-dir".into());
    args.push(target.to_string_lossy().into_owned());
    if let Some(t) = triple { args.push("--target".into()); args.push(t); }
    let shown = args.join(" ");
    let low: &[&str] = match priority {
        Priority::Asked => &[],
        Priority::Background if cfg!(target_os = "macos") => &["/usr/sbin/taskpolicy", "-c", "background"],
        Priority::Background | Priority::Boot => &["nice", "-n", "10"],
    };
    let line: Vec<&str> = low.iter().copied().chain(args.iter().map(String::as_str)).collect();
    let mut cmd = std::process::Command::new(line[0]);
    cmd.args(&line[1..]).env_remove("RELAX_RESTORE").env_remove("RELAX_RESTART_T0").stdin(std::process::Stdio::null());
    Ok((cmd, shown))
}

fn rebuild_denied(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem)
}

fn confined() -> bool {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).confined
}

fn rebuild_access(check_creation: bool) -> io::Result<()> {
    if confined() { return Err(io::ErrorKind::PermissionDenied.into()); }
    let exe = loader().ok_or_else(|| io::Error::other("unknown loader path"))?;
    let profile = exe.parent().ok_or_else(|| io::Error::other("unknown loader profile directory"))?;
    Gate::probe(profile, check_creation).inspect_err(|e| {
        if rebuild_denied(e) { STATE.lock().unwrap_or_else(|e| e.into_inner()).confined = true; }
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Idle,
    /// cargo builds the new binary
    Building,
    /// built; the restart waits for the app's next safe point (or its permission)
    Restarting,
    /// the last rebuild failed: the app runs the previous code
    Failed,
}

/// What cargo said last of the running build: the ring's progress and tooltip.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct BuildProgress {
    /// units finished, of how many (0 of 0: cargo has not said yet)
    pub done: u32,
    pub total: u32,
    /// the first of what it builds now, in cargo's words
    pub building: String,
    /// what another cargo holds that this one waits for (empty: it does not wait)
    pub waiting: String,
}

/// What a click on the ring's dot (`session relaunch`) does now, so the dot can say it.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Route {
    /// The program's run starts again on this JIT.
    Plain,
    /// The JIT's own inputs changed: it builds first, then the restart.
    BuildFirst,
    /// The new JIT builds already: the restart follows it.
    Building,
    /// The new JIT is built: the restart goes into it.
    Built,
    /// The JIT's own inputs changed, and this process cannot build it (Windows cannot replace a
    /// running binary): the restart stays on this JIT.
    CannotBuild,
}

struct State {
    phase: Phase,
    since: Option<Instant>,
    /// what changed (the newest request), and every input whose change needs this
    why: String,
    paths: Vec<String>,
    /// changed again while building: build once more
    again: bool,
    /// the failure's message
    failed: String,
    /// A source-check mismatch waits for the same rebuild/restart action as a watched edit.
    provided: Option<crate::provided::ProvidedChange>,
    /// A change of what makepad is built from waits for the person's restart ([`offer`]).
    offered: bool,
    /// A change of the JIT's own inputs came and this process cannot build it.
    cannot_build: bool,
    /// Why this loader cannot rebuild itself (empty while it can): cached for the update view,
    /// which never probes or starts a process on the UI thread ([`cannot_build_reason`]).
    cannot_build_reason: String,
    /// A rebuild was denied in this process, even if an earlier offer could build.
    confined: bool,
    /// A cold boot rebuilds the loader by itself, no app domain started yet ([`boot_auto_update`]).
    boot_auto: bool,
    /// A boot's provided-source check already passed in this process: `REBUILT_ENV` only guards
    /// the first boot of a rebuilt process, never a later in-process run ([`boot_sources_current`]).
    rebuilt_guard_spent: bool,
    /// What makepad is built from changed since the binary this process runs (a change the
    /// watcher saw, the boot's source check), and no rebuild has shown makepad unchanged by it:
    /// set whether or not this process can build it, kept through the build and its failure
    /// ([`inputs_changed`]).
    stale: bool,
    progress: BuildProgress,
    /// the low-priority cargo running now: its process and where it is marked ([`Gate`])
    low_cargo: Option<(u32, PathBuf)>,
    update_message: Option<std::sync::Arc<str>>,
}

static STATE: Mutex<State> = Mutex::new(State { phase: Phase::Idle, since: None, why: String::new(), paths: Vec::new(), again: false, failed: String::new(), provided: None, offered: false, cannot_build: false, cannot_build_reason: String::new(), confined: false, boot_auto: false, rebuilt_guard_spent: false, stale: false, low_cargo: None, progress: BuildProgress { done: 0, total: 0, building: String::new(), waiting: String::new() }, update_message: None });

/// Best effort, once on the compiler worker when the mismatch is found. Group paths by their
/// repository (a worktree's .git may be a file); removed inputs still name a commit in git log.
fn landed_change(files: &[String]) -> Option<String> {
    let mut repos = std::collections::BTreeMap::<PathBuf, Vec<&Path>>::new();
    for file in files {
        let path = Path::new(file);
        let Some(root) = path.ancestors().skip(1).find(|p| p.join(".git").exists()) else { continue };
        repos.entry(root.to_path_buf()).or_default().push(path.strip_prefix(root).ok()?);
    }
    repos.into_iter().filter_map(|(root, paths)| {
        let out = std::process::Command::new("git").current_dir(root)
            .args(["--literal-pathspecs", "log", "-1", "--format=%ct%x00%h %s", "--"])
            .args(paths).stdin(std::process::Stdio::null()).output().ok()?;
        if !out.status.success() { return None; }
        let text = String::from_utf8(out.stdout).ok()?;
        let (time, subject) = text.trim().split_once('\0')?;
        Some((time.parse::<u64>().ok()?, subject.to_string()))
    }).max_by_key(|(time, _)| *time).map(|(_, subject)| subject)
}

/// The loader's build phase or cargo's progress changed: the run's window reads it again
/// ([`ui_phase`], [`build_progress`]). Never called under the state lock.
fn notify_host_update() {
    if crate::run_state::observed() {
        crate::run_state::emit(crate::run_state::Event::HostUpdate);
    }
}

const CONFINED_REASON: &str = "this process is confined and cannot write to its build directory";

/// What a provided-crate mismatch says: (the offer, "... -- Restart to update"; the cold boot's
/// own rebuild, "... -- Updating…"). Both start with `The JIT itself changed (<crate>`, which the
/// logs' readers match.
fn provided_messages(change: &crate::provided::ProvidedChange) -> (String, String) {
    let mut what = format!("The JIT itself changed ({}", change.crate_name);
    if !change.features.is_empty() { what.push_str(&format!("; {}", change.features.join("; "))); }
    what.push(')');
    let landed = landed_change(&change.files).map(|l| format!(" · {l}")).unwrap_or_default();
    (format!("{what} -- Restart to update{landed}"), format!("{what} -- Updating…{landed}"))
}

pub(crate) fn offer_provided(change: crate::provided::ProvidedChange, domain: Option<u32>) {
    let _k = crate::zone_alloc::kept();
    let message = provided_messages(&change).0;
    let paths = change.files.clone();
    let provided = Some(change.clone());
    let update_message = Some(std::sync::Arc::<str>::from(message.as_str()));
    let why = message.clone();
    let cannot_build_reason = command(Priority::Background).err().unwrap_or_default();
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.paths = paths;
        st.why = why;
        st.provided = provided;
        st.cannot_build = !cannot_build_reason.is_empty();
        st.cannot_build_reason = cannot_build_reason;
        st.stale = true;
        st.update_message = update_message;
        if st.phase == Phase::Building { st.again = true; }
    }
    super::offer_restart(&message);
    crate::run::report("update", &message);
    crate::run_state::emit(crate::run_state::Event::UpdateReady { domain, message });
}

/// This process is already the rebuilt loader of this boot ([`REBUILT_ENV`]): building again
/// cannot change what it is built from. Only the first boot of a process counts: the variable
/// stays in its environment, and a later run in the same process whose provided crates changed
/// again builds again ([`boot_sources_current`]).
fn already_rebuilt_at_boot() -> bool {
    !STATE.lock().unwrap_or_else(|e| e.into_inner()).rebuilt_guard_spent
        && std::env::var(REBUILT_ENV).ok().and_then(|v| v.parse::<u32>().ok()) == Some(restart_key())
}

/// A boot's provided-source check passed: this loader is what the sources build.
pub(crate) fn boot_sources_current() {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).rebuilt_guard_spent = true;
}

/// Cold boot with a visible live window and a provided-crate mismatch.
/// If this loader can rebuild itself and has not already rebuilt during this boot,
/// starts the Cargo rebuild immediately at `Priority::Asked` while keeping the boot
/// Ignition Field active, then replaces the process seamlessly on completion.
/// Falls back to `offer_provided(change, None)` (showing `Mode::Update`) when
/// rebuilding is impossible or already attempted in this boot.
pub(crate) fn boot_auto_update(change: crate::provided::ProvidedChange) {
    let _k = crate::zone_alloc::kept();
    // a fresher loader of the canonical profile is already built: the run goes on in it
    #[cfg(unix)]
    try_sibling_handoff(&change, true);
    if already_rebuilt_at_boot() {
        let reason = format!("the rebuilt {tool} differs from the program's copy too ({tool} is built from other sources than the program uses)", tool = crate::tool_name());
        offer_provided(change, None);
        {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            st.cannot_build = true;
            st.cannot_build_reason = reason.clone();
        }
        crate::run_state::diagnostic(None, crate::diag::Diagnostic::new("host rebuild", "", 0, 0, reason));
        notify_host_update();
        return;
    }
    // Windows, a confined or read-only target directory, a JIT picked by content, a binary
    // outside any cargo target directory: the offer says why, with no button that cannot work
    if command(Priority::Asked).is_err() {
        return offer_provided(change, None);
    }
    let (offered, updating) = provided_messages(&change);
    let paths = change.files.clone();
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.paths = paths.clone();
        st.why = offered.clone();
        st.provided = Some(change);
        st.boot_auto = true;
        st.cannot_build = false;
        st.cannot_build_reason.clear();
        st.stale = true;
        // (what the update view says if this build fails; its presence also tells the run's
        // window that the compile ended for an update, not with a failure)
        st.update_message = Some(std::sync::Arc::from(offered.as_str()));
    }
    // the person waits for it at the boot field: their priority, before any low build
    RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::run_state::emit(crate::run_state::Event::BootUpdating { message: updating.clone() });
    crate::run::report("update", &updating);
    eprintln!("relax: {updating} (rebuilding automatically)");
    if let Err(e) = start_build(offered, paths) {
        RESTART_AFTER_BUILD.store(false, std::sync::atomic::Ordering::SeqCst);
        // (`fail` ends the boot's own update: the update view takes over, with the error)
        fail(e);
    }
}

/// True while an automatic cold-boot rebuild is in flight (no app domain has started).
pub fn boot_updating() -> bool {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).boot_auto
}

/// Guard against bouncing more than once to a sibling profile binary in a single boot.
/// Distinct from `REBUILT_ENV`: if the sibling `host/makepad` is itself stale, the sibling
/// skips sibling handoff and still performs one normal Cargo rebuild of `host/makepad`.
#[cfg(unix)]
const SIBLING_TRIED_ENV: &str = "RELAX_BOOT_SIBLING_TRIED";

#[cfg(unix)]
fn sibling_already_tried() -> bool {
    std::env::var(SIBLING_TRIED_ENV).ok().and_then(|v| v.parse::<u32>().ok()) == Some(restart_key())
}

#[cfg(unix)]
fn current_euid() -> u32 {
    extern "C" { fn geteuid() -> u32; }
    // SAFETY: a plain syscall that cannot fail.
    unsafe { geteuid() }
}

/// True when this process can recover from a cold-boot loader mismatch without leaving the user
/// at a dead error screen: either a fresher canonical `target/host/<bin>` sibling is already
/// built, or this binary sits in a writable Cargo target directory and can rebuild itself once.
pub(crate) fn can_recover_at_boot(change: &crate::provided::ProvidedChange) -> bool {
    if already_rebuilt_at_boot() { return false; }
    #[cfg(unix)]
    if loader().and_then(|exe| fresh_sibling_host_loader(&exe, change)).is_some() {
        return true;
    }
    command(Priority::Boot).is_ok()
}

/// Checks whether the canonical sibling `host` profile binary inside the *same* Cargo target
/// directory as `exe` exists, passes ownership/permission checks, and is strictly fresher than
/// both the current executable and every existing changed input file in `change.files`.
#[cfg(unix)]
fn fresh_sibling_host_loader(exe: &Path, change: &crate::provided::ProvidedChange) -> Option<PathBuf> {
    sibling_host_loader(exe, LOADED.get().copied().flatten(), change, sibling_already_tried())
}

/// [`fresh_sibling_host_loader`] of a loader started from the file `loaded`; `tried`: this boot
/// already went to a sibling. Never looks at `$PATH`, the working directory or any directory but
/// the target directory `exe` is in. A few `stat`s and one `--version` run of the candidate.
#[cfg(unix)]
fn sibling_host_loader(exe: &Path, loaded: Option<(u64, u64, std::time::SystemTime)>, change: &crate::provided::ProvidedChange, tried: bool) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    if picked(exe) || tried { return None; }
    let (target, profile, triple) = layout(exe)?;
    // one way, toward the canonical profile: never host -> release
    if profile == "host" { return None; }
    let bin_name = exe.file_name()?;
    let host_dir = match triple {
        Some(t) => target.join(t).join("host"),
        None => target.join("host"),
    };
    let candidate = host_dir.join(bin_name);
    // a real directory and a real file (no symlink), this user's, that nobody else can write
    let euid = current_euid();
    let dir_meta = std::fs::symlink_metadata(&host_dir).ok()?;
    if !dir_meta.file_type().is_dir() || dir_meta.uid() != euid || dir_meta.mode() & 0o022 != 0 { return None; }
    let cand_meta = std::fs::symlink_metadata(&candidate).ok()?;
    if !cand_meta.file_type().is_file() || cand_meta.uid() != euid || cand_meta.mode() & 0o022 != 0 || cand_meta.mode() & 0o100 == 0 { return None; }
    let loaded = loaded?;
    // (a hard link to the file this process runs is that file)
    if identity(&candidate) == Some(loaded) { return None; }
    let cand_mtime = cand_meta.modified().ok()?;
    if cand_mtime <= loaded.2 { return None; }
    // built after every changed input that is still there (a removed one is skipped: SIBLING_TRIED_ENV
    // keeps it to one hop if the sibling is stale too)
    for file in &change.files {
        if std::fs::metadata(file).and_then(|m| m.modified()).is_ok_and(|changed| cand_mtime < changed) { return None; }
    }
    // it starts at all
    let probe = std::process::Command::new(&candidate).arg("--version").stdin(std::process::Stdio::null()).output().ok()?;
    probe.status.success().then_some(candidate)
}

/// A stale loader of another profile whose canonical sibling (`target/host/<bin>`) is already
/// built and fresher: the process becomes that binary with the same command line, and this does
/// not return. False: there is none, or it could not be started (the rebuild goes on as before).
/// `visible`: the run has its window, which the new process takes over at the boot field.
#[cfg(unix)]
fn try_sibling_handoff(change: &crate::provided::ProvidedChange, visible: bool) -> bool {
    let Some(exe) = loader() else { return false };
    let Some(candidate) = fresh_sibling_host_loader(&exe, change) else { return false };
    let profile = exe.parent().and_then(Path::file_name).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let mut cmd = std::process::Command::new(&candidate);
    cmd.args(std::env::args_os().skip(1)).env(SIBLING_TRIED_ENV, restart_key().to_string());
    if let (name, Some(value)) = crate::harness::test_package_env() { cmd.env(name, value); }
    for name in super::NATIVE_RECEIPTS { cmd.env_remove(name); }
    eprintln!("relax: {tool} ({profile}) is stale; switching to fresher sibling {}", candidate.display(), tool = crate::tool_name());
    if visible {
        cmd.env("RELAX_RESTART_T0", super::RESTART_SAVED_MS.load(std::sync::atomic::Ordering::Relaxed).to_string());
        super::hand_over(&mut cmd);
    }
    // fd 2 back to the terminal before the process is replaced (the transcript tee is a thread of this one)
    crate::tui::exit_code(0);
    crate::tui::finish(false);
    let e = crate::restart_parent::replace(&mut cmd);
    if visible { super::hand_back(); }
    eprintln!("relax: cannot start {}: {e}; {tool} builds again instead", candidate.display(), tool = crate::tool_name());
    false
}

/// The pid of a process that became the rebuilt makepad at boot (`apply_at_boot`): a process
/// started by the program has another pid, and rebuilds for its own boot.
const REBUILT_ENV: &str = "RELAX_BOOT_REBUILT";

/// A boot whose provided crates changed, with nobody to take the offer: no run window, a hidden
/// one, or a run that is no live session (a command-line program, a test's child). The update is
/// applied before the program runs: makepad builds again in the foreground (cargo's output shows)
/// and the process becomes the rebuilt makepad with the same command line. Returns only when that
/// cannot happen, having said why, with the run's exit code (1: the program did not run), so a
/// stale makepad never ends a run with 0 and nothing done.
pub(crate) fn apply_at_boot(change: &crate::provided::ProvidedChange) -> i32 {
    let _k = crate::zone_alloc::kept();
    let mut what = format!("The JIT itself changed ({}: {}", change.crate_name, change.files.iter().take(3).map(String::as_str).collect::<Vec<_>>().join(", "));
    if change.files.len() > 3 { what.push_str(&format!(" and {} more", change.files.len() - 3)); }
    if !change.features.is_empty() { what.push_str(&format!("; {}", change.features.join("; "))); }
    what.push(')');
    let failed = |e: String| -> i32 {
        let message = format!("{what}: {e}; the program did not run");
        eprintln!("relax: {message}");
        crate::run::report_failed(&message, 1);
        1
    };
    // a fresher loader of the canonical profile is already built: the run goes on in it
    #[cfg(unix)]
    try_sibling_handoff(change, false);
    // this process is that rebuild already (the restart below keeps the run's parent: its parent
    // process's pid, or its terminal's through an exec in place): makepad is built from other
    // sources than the program's copy of the crate, and building again cannot change that
    if already_rebuilt_at_boot() {
        return failed(format!("the rebuilt {tool} differs from the program's copy too ({tool} is built from other sources than the program uses)", tool = crate::tool_name()));
    }
    let (mut cmd, shown) = match command(Priority::Boot) {
        Ok(c) => c,
        Err(e) => return failed(format!("this {tool} cannot rebuild itself ({e}): build it again, then run", tool = crate::tool_name())),
    };
    eprintln!("relax: {what}: {tool} builds again first (`{shown}`), then runs this", tool = crate::tool_name());
    let t0 = Instant::now();
    match cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::inherit()).status() {
        Ok(s) if s.success() => {}
        Ok(s) => return failed(format!("rebuilding {tool} FAILED ({s})", tool = crate::tool_name())),
        Err(e) => return failed(format!("cannot start `{shown}`: {e}")),
    }
    let Some(exe) = loader() else { return failed(format!("the {tool} binary's path is unknown", tool = crate::tool_name())) };
    // cargo left the binary this process runs: running it again would find the same change
    if LOADED.get().copied().flatten().is_some_and(|id| identity(&exe) == Some(id)) {
        return failed(format!("rebuilding {tool} changed nothing (cargo builds it from other sources than the program uses)", tool = crate::tool_name()));
    }
    eprintln!("relax: {tool} rebuilt in {:.0} s; the program runs on it", t0.elapsed().as_secs_f64(), tool = crate::tool_name());
    #[cfg(unix)]
    {
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(std::env::args_os().skip(1)).env(REBUILT_ENV, restart_key().to_string());
        // a test target of `makepad test` stays one on the rebuilt loader (the name was taken out
        // of this process's environment at its start)
        if let (name, Some(value)) = crate::harness::test_package_env() { cmd.env(name, value); }
        // the rebuilt loader builds the program's native packages as a restart does (NATIVE_RECEIPTS)
        for name in super::NATIVE_RECEIPTS { cmd.env_remove(name); }
        // fd 2 back to the terminal before the restart (the transcript tee is a thread of this process)
        crate::tui::exit_code(0);
        crate::tui::finish(false);
        let e = crate::restart_parent::replace(&mut cmd);
        failed(format!("cannot start the rebuilt {tool}: {e}", tool = crate::tool_name()))
    }
    #[cfg(not(unix))]
    failed(format!("this platform cannot start the rebuilt {tool} in place", tool = crate::tool_name()))
}

/// What stays the same across a restart of this run, its process's parent: the run's parent
/// process (restart_parent.rs), or through an exec in place the process's own parent. A program the
/// restarted run starts has another.
fn restart_key() -> u32 {
    #[cfg(unix)]
    return std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    std::process::id()
}

/// Cached text only: no manifest scan or git process on the UI thread.
pub fn update_message() -> Option<std::sync::Arc<str>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).update_message.clone()
}

/// The ring button and `session relaunch` both arrive here. A source-check offer starts the
/// existing background build; a build already running finishes before requesting a safe point.
pub(super) fn relaunch() -> Option<Result<String, String>> {
    // Filesystem probes run outside the state lock.
    let replaced = loader_replaced();
    let needs_probe = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        matches!(st.phase, Phase::Idle | Phase::Failed) && !st.cannot_build
            && (replaced || st.offered || st.provided.is_some())
    };
    let buildable = if needs_probe { loader_buildable() } else { Some(true) };
    #[cfg(unix)]
    let loader_path = loader();
    let (phase, why, paths) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if st.phase == Phase::Idle && st.provided.is_none() && !st.offered && !replaced { return None; }
        if st.why.is_empty() && replaced { st.why = format!("a build replaced the {tool} binary this run started from", tool = crate::tool_name()); }
        if st.phase == Phase::Building {
            RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
            // a build nobody waited for: it goes on at the person's priority now
            end_low_cargo(&mut st);
            return Some(Ok(format!("rebuild {tool}, then restart with the program's state", tool = crate::tool_name())));
        }
        // a replaced loader nothing here can build (a deployment's copy, outside any cargo target
        // directory): the restart goes into the file at its path as it is, as into a rebuilt one
        let route = route_of(st.phase, st.cannot_build, st.offered || st.provided.is_some(), || replaced, || buildable);
        if route == Route::CannotBuild { return None; } // relaunch_pending restarts the run on this JIT
        #[cfg(unix)]
        if st.phase != Phase::Restarting && route == Route::Built {
            if let Some(loader) = loader_path {
                let stamps = stamps(&st.paths);
                *HANDOVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handover { loader, stamps });
                st.phase = Phase::Restarting;
            }
        }
        (st.phase, st.why.clone(), st.paths.clone())
    };
    if phase == Phase::Restarting { return Some(apply_ready(why)); }
    RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
    Some(start_build(why, paths).map(|()| format!("rebuild {tool}, then restart with the program's state", tool = crate::tool_name())).map_err(|e| {
        RESTART_AFTER_BUILD.store(false, std::sync::atomic::Ordering::SeqCst);
        fail(e.clone());
        e
    }))
}

/// `session relaunch process=1`: the run starts again on the loader binary it runs, nothing
/// rebuilt, as it restarts into a rebuilt one (macOS: a new process behind the run's parent; an
/// exec elsewhere): an app that restarts with its state hands it over at its next safe point. A
/// way into that restart that waits for no build (the tray example's restart_process test; an app
/// whose process went bad). A rebuilt binary that waits is taken instead, and a build that runs is
/// waited for.
pub(super) fn relaunch_process() -> Result<String, String> {
    #[cfg(unix)]
    {
        let loader = loader().ok_or_else(|| format!("the {tool} binary's path is unknown", tool = crate::tool_name()))?;
        let why = "a restart as a new process (`session relaunch process=1`)".to_string();
        {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            match st.phase {
                Phase::Building => {
                    RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
                    end_low_cargo(&mut st);
                    return Ok(format!("rebuild {tool}, then restart with the program's state", tool = crate::tool_name()));
                }
                Phase::Restarting => {}
                Phase::Idle | Phase::Failed => {
                    let stamps = stamps(&st.paths);
                    *HANDOVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handover { loader, stamps });
                    st.phase = Phase::Restarting;
                }
            }
        }
        apply_ready(why)
    }
    #[cfg(not(unix))]
    Err(format!("this platform restarts a run as a new process only into a rebuilt {tool}", tool = crate::tool_name()))
}

fn apply_ready(why: String) -> Result<String, String> {
    {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        // Another landing can supersede the ready binary between the click and this call.
        if st.phase == Phase::Building {
            RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(format!("rebuild {tool}, then restart with the program's state", tool = crate::tool_name()));
        }
    }
    super::RESTART_CONFIRMED.store(true, std::sync::atomic::Ordering::SeqCst);
    *super::RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()) = why.clone();
    if super::pinned() { return Ok("restart waits until unpinned".into()); }
    if super::RESTART_SUPPORTED.load(std::sync::atomic::Ordering::SeqCst) {
        match super::handover_blocked() {
            // This asks AppMain::can_restart and the unsaved registry at the next app event.
            None => return super::restart_in_place(why).map(str::to_string),
            Some(blocked) => eprintln!("relax live: the restart into the rebuilt {tool} does not wait for the app's state: {blocked}", tool = crate::tool_name()),
        }
    }
    let h = take().ok_or_else(|| format!("the rebuilt {tool} is not ready", tool = crate::tool_name()))?;
    // (an app before its first event: the state its run was started with)
    restart(h, super::start_state().as_deref().map(str::as_bytes));
    Ok(format!("restart into the rebuilt {tool}", tool = crate::tool_name()))
}

/// A built binary waiting for the program's safe point: the stamps it was built against.
struct Handover {
    /// (live-rebuild handover is unix-only: the restart execs this in place)
    #[cfg(unix)]
    loader: PathBuf,
    stamps: Vec<super::inputs::Stamp>,
}

static HANDOVER: Mutex<Option<Handover>> = Mutex::new(None);

/// A live test session's rebuilt makepad (the reason): the watcher restarts the tests into it
/// between runs, as for any edit that needs a restart (`take_harness_restart`).
static HARNESS_RESTART: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn take_harness_restart() -> Option<String> {
    HARNESS_RESTART.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The person asked for the restart, and its binary had to be built again first (sources changed
/// before it): the restart follows the build without asking again.
static RESTART_AFTER_BUILD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The ring's view: the phase and how long it has lasted.
pub fn status() -> (Phase, std::time::Duration) {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    (st.phase, st.since.map_or(std::time::Duration::ZERO, |t| t.elapsed()))
}

/// The update view's read, the state lock only (no probe, no file, no process: it runs on the
/// UI thread each turn): the phase, how long it has lasted, and whether this process cannot
/// build its loader (an offer that found no way, a confinement that denied one).
pub fn ui_phase() -> (Phase, std::time::Duration, bool, bool) {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    (st.phase, st.since.map_or(std::time::Duration::ZERO, |t| t.elapsed()), st.cannot_build, st.confined)
}

/// Cached reason why this loader cannot rebuild itself (empty if buildable).
pub fn cannot_build_reason() -> String {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).cannot_build_reason.clone()
}

/// What a click on the dot would do now. Probe write access only for a pending loader update.
pub fn route() -> Route {
    let (phase, cannot_build, offered) = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        (st.phase, st.cannot_build, st.offered || st.provided.is_some())
    };
    route_of(phase, cannot_build, offered, loader_replaced, loader_buildable)
}

/// [`route`] of a `phase`: `offered`, an update of the JIT's inputs waits for the restart;
/// `replaced`, whether a build replaced the loader file ([`loader_replaced`]); `buildable`, whether
/// this process can build its loader ([`loader_buildable`]); each asked only where it decides the
/// route. A replaced loader is built first (cargo finds it current, then the restart goes into
/// it); one nothing can build is gone into as it is (a deployment's copy the run started from).
fn route_of(phase: Phase, cannot_build: bool, offered: bool, replaced: impl Fn() -> bool, buildable: impl Fn() -> Option<bool>) -> Route {
    match phase {
        Phase::Building => Route::Building,
        Phase::Restarting => Route::Built,
        Phase::Idle | Phase::Failed if cannot_build => Route::CannotBuild,
        Phase::Idle | Phase::Failed if offered || replaced() => match buildable() {
            Some(true) => Route::BuildFirst,
            None if !offered => Route::Built,
            _ => Route::CannotBuild,
        },
        Phase::Idle | Phase::Failed => Route::Plain,
    }
}

/// The restart was asked for and is on its way (the new JIT builds first, or the program's next
/// safe point takes it): nothing is left to click, and a repeat of the request changes nothing.
pub fn restart_asked() -> bool {
    let phase = STATE.lock().unwrap_or_else(|e| e.into_inner()).phase;
    use std::sync::atomic::Ordering::SeqCst;
    match phase {
        Phase::Building => RESTART_AFTER_BUILD.load(SeqCst),
        Phase::Restarting => super::RESTART_CONFIRMED.load(SeqCst),
        Phase::Idle => super::RESTART_CONFIRMED.load(SeqCst) && super::RESTART_REQUESTED.load(SeqCst),
        Phase::Failed => false,
    }
}

/// A restart that waits for the app to be unpinned.
pub fn restart_pinned() -> bool {
    super::pinned()
}

/// Where the ring's dot is in the window (points), while it shows: `session pending` says, so an
/// agent clicks where the person does.
static DOT: Mutex<Option<[f32; 4]>> = Mutex::new(None);

pub fn note_dot(place: Option<[f32; 4]>) {
    *DOT.lock().unwrap_or_else(|e| e.into_inner()) = place;
}

pub fn dot() -> Option<[f32; 4]> {
    *DOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// What cargo said last of the running build.
pub fn build_progress() -> BuildProgress {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).progress.clone()
}

/// A change of the JIT's own inputs that this process cannot build (the watcher: [`offer`] said so).
pub(super) fn note_cannot_build() {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.cannot_build = true;
    st.stale = true;
}

/// What makepad is built from changed since the binary this process runs: a provided crate's
/// item an edit names can be in its sources and not in this makepad (reload.rs provided_lacks).
/// Unlike [`route`], it stays while no build runs, the rebuild failed, or this process cannot
/// build makepad (a dock app's devhub sync, 11-10: its E0425 on a new `makepad_hal` op stood as
/// the edit's own error).
pub fn inputs_changed() -> bool {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).stale
}

/// Notes a change of what makepad is built from, before whatever answers it can fail.
fn note_stale() {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).stale = true;
}

/// The last failure's message (empty without one).
pub fn failure() -> String {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).failed.clone()
}

fn stamps(paths: &[String]) -> Vec<super::inputs::Stamp> {
    paths.iter().map(|p| super::stamp(p)).collect()
}

/// The watcher: `why` changed, which needs a new process. Starts the rebuild (or one more after
/// the running one). Err: this run cannot rebuild itself (the caller says how to restart).
/// A change of what makepad is built from, in a running app: offered on the ring, and built when
/// the person restarts ([`relaunch`]). Err: this makepad cannot rebuild itself.
pub(super) fn offer(why: String, paths: Vec<String>) -> Result<(), String> {
    let _k = crate::zone_alloc::kept();
    note_stale();
    if let Err(e) = command(Priority::Background) {
        if !confined() { return Err(e); }
    }
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.why = why.clone();
        st.paths = paths;
        st.offered = true;
        match st.phase {
            // the build the person asked for takes it too
            Phase::Building => st.again = true,
            // older than this change: the click builds first
            Phase::Restarting => {
                HANDOVER.lock().unwrap_or_else(|e| e.into_inner()).take();
                st.phase = Phase::Idle;
            }
            // the failed build is answered by this change: the dot offers it again
            Phase::Failed => {
                st.phase = Phase::Idle;
                st.failed.clear();
            }
            Phase::Idle => {}
        }
    }
    super::offer_restart(&why);
    Ok(())
}

pub(crate) fn request(why: String, paths: Vec<String>) -> Result<(), String> {
    let _k = crate::zone_alloc::kept();
    note_stale();
    command(Priority::Background)?;
    start_build(why, paths)
}

fn start_build(why: String, paths: Vec<String>) -> Result<(), String> {
    let _k = crate::zone_alloc::kept();
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.stale = true;
    st.why = why;
    st.paths = paths;
    st.offered = false;
    match st.phase {
        Phase::Building => {
            st.again = true;
            eprintln!("relax live: {}; {tool} builds again once the running build ends", st.why, tool = crate::tool_name());
            return Ok(());
        }
        // a newer change than the binary waiting for the app's safe point: build again first
        Phase::Restarting => { HANDOVER.lock().unwrap_or_else(|e| e.into_inner()).take(); }
        Phase::Idle | Phase::Failed => {}
    }
    st.phase = Phase::Building;
    st.since = Some(Instant::now());
    st.again = false;
    st.failed.clear();
    drop(st);
    notify_host_update();
    std::thread::Builder::new().name("run-rebuild".into()).spawn(|| { let _k = crate::zone_alloc::kept(); build_loop() }).map(|_| ()).map_err(|e| e.to_string())
}

fn fail(message: String) {
    let _at_the_run = crate::run_threads::process_work();
    let asked = RESTART_AFTER_BUILD.swap(false, std::sync::atomic::Ordering::SeqCst);
    eprintln!("relax live: {message}");
    super::note_restart_pending(&message);
    super::live_log(&format!("{{\"event\":\"host_rebuild\",\"ok\":false,\"message\":{}}}", super::json_str(&message)));
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.phase = Phase::Failed;
    st.since = Some(Instant::now());
    st.failed = message.clone();
    let update = st.provided.is_some();
    let why = st.why.clone();
    // a cold boot's own rebuild ends here: the update view takes the window from the boot field
    let boot_offer = std::mem::take(&mut st.boot_auto).then(|| st.update_message.as_deref().map_or_else(|| why.clone(), str::to_string));
    drop(st);
    // the edit's last verdict: refused, saying what failed (a build's first error lines)
    let lines: Vec<String> = message.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    super::patch_refused_event(&why, true, &lines);
    // A boot waiting for this update has no running app's ring yet. Show a genuine rebuild
    // failure in its run view too, retaining the update button so the person can retry. A build
    // the person asked for: the view the failed dot opens has cargo's errors.
    if let Some(message) = boot_offer {
        crate::run_state::emit(crate::run_state::Event::UpdateReady { domain: None, message });
    }
    if update || asked {
        crate::run_state::diagnostic(crate::run::app_domain(), crate::diag::Diagnostic::new("host rebuild", "", 0, 0, message));
    }
    notify_host_update();
}

/// The error lines of cargo's output (else its last lines).
fn errors(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let mut picked: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("error") || l.trim_start().starts_with("--> ")).take(12).collect();
    if picked.is_empty() { picked = lines[lines.len().saturating_sub(10)..].to_vec(); }
    picked.join("\n  ")
}

/// A line of cargo's stderr.
#[derive(PartialEq, Debug)]
enum CargoLine<'a> {
    /// `    Building [===>    ] 12/345: a, b(build), c`
    Progress { done: u32, total: u32, building: &'a str },
    /// `    Blocking waiting for file lock on build directory`
    Waiting(&'a str),
    Other,
}

fn cargo_line(line: &str) -> CargoLine<'_> {
    let line = line.trim();
    if let Some(what) = line.strip_prefix("Blocking waiting for file lock on ") {
        return CargoLine::Waiting(what);
    }
    let parsed = (|| {
        let (_, rest) = line.strip_prefix("Building [")?.split_once("] ")?;
        let (count, names) = rest.split_once(": ").unwrap_or((rest, ""));
        let (done, total) = count.split_once('/')?;
        let building = names.split(", ").next().unwrap_or("").trim();
        Some(CargoLine::Progress { done: done.parse().ok()?, total: total.parse().ok()?, building })
    })();
    parsed.unwrap_or(CargoLine::Other)
}

/// The builds of one profile directory, across the makepad processes that run from it: cargo's
/// lock lets one build at a time, and a low-priority one can hold it for minutes. So the person's
/// build goes first: it ends the low-priority ones, which build again after it (their cargo then
/// finds makepad current). In `<profile dir>/.relax-rebuilds`: `turn`, locked by the person's
/// build while it runs and by a low-priority build until its cargo has started and is marked;
/// `low.<pid>` per low-priority cargo, locked while the makepad that started it lives (unlocked
/// is left behind by a crash, its pid no longer ours to signal), removed by whoever ends it.
struct Gate {
    dir: PathBuf,
    turn: Option<std::fs::File>,
    low: Option<(PathBuf, std::fs::File)>,
}

impl Gate {
    /// Exercise creation under the same policy as cargo and the gate, including when both
    /// directories already exist. Never lock, truncate or remove another build's turn file.
    fn probe(profile: &Path, check_creation: bool) -> io::Result<()> {
        fn probe_dir(dir: &Path, lock: &str, check_creation: bool) -> io::Result<()> {
            // Opening an existing lock for writing exercises Seatbelt without taking the lock
            // or changing its contents. For the ring, also check the directory permissions.
            // The build command checks creation itself, as does a ring with no lock file yet.
            match std::fs::OpenOptions::new().write(true).open(dir.join(lock)) {
                Ok(_) if !check_creation => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::ffi::OsStrExt;
                        extern "C" { fn access(path: *const std::ffi::c_char, mode: i32) -> i32; }
                        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
                        const W_OK: i32 = 2;
                        return if unsafe { access(path.as_ptr(), W_OK) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let pid = std::process::id();
            let mut n = 0u64;
            loop {
                let path = dir.join(format!(".relax-probe-{pid}-{n}"));
                match std::fs::File::create_new(&path) {
                    Ok(_) => return std::fs::remove_file(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                    Err(e) => return Err(e),
                }
            }
        }
        probe_dir(profile, ".cargo-lock", check_creation)?;
        let dir = profile.join(".relax-rebuilds");
        std::fs::create_dir_all(&dir)?;
        probe_dir(&dir, "turn", check_creation)
    }

    fn enter(dir: &Path, asked: bool, waits: impl FnOnce()) -> std::io::Result<Gate> {
        std::fs::create_dir_all(dir)?;
        let turn = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("turn"))?;
        if asked {
            if turn.try_lock().is_err() {
                waits();
                turn.lock()?;
            }
            for entry in std::fs::read_dir(dir)?.flatten() {
                let name = entry.file_name();
                let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("low.")).and_then(|p| p.parse::<u32>().ok()) else { continue };
                let held = std::fs::File::open(entry.path()).is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
                let _ = std::fs::remove_file(entry.path());
                if held { end_group(pid); }
            }
        } else if turn.try_lock_shared().is_err() {
            waits();
            turn.lock_shared()?;
        }
        Ok(Gate { dir: dir.to_path_buf(), turn: Some(turn), low: None })
    }

    /// A low-priority cargo started: marked, where the person's build finds it.
    fn mark_low(&mut self, pid: u32) -> Option<PathBuf> {
        let path = self.dir.join(format!("low.{pid}"));
        let marker = std::fs::File::create(&path).ok()?;
        marker.lock().ok()?;
        self.low = Some((path.clone(), marker));
        self.turn = None;
        Some(path)
    }

    /// The build is over: whether it was ended for a build the person waits for.
    fn ended_for_asked(self) -> bool {
        let Some((path, _marker)) = self.low else { return false };
        if !path.exists() { return true; }
        let _ = std::fs::remove_file(&path);
        false
    }
}

/// `pid` leads a process group (`run_cargo`, the runner's O3 precompile): the group ends.
pub fn end_group(pid: u32) {
    #[cfg(unix)]
    {
        extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
        const SIGTERM: i32 = 15;
        // (never -1, which is every process)
        if pid > 1 && pid <= i32::MAX as u32 {
            // SAFETY: a plain syscall on the group this process started.
            unsafe { kill(-(pid as i32), SIGTERM) };
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// The person asked while their own process's low-priority build runs: it ends, and `build_loop`
/// starts it again at their priority.
fn end_low_cargo(st: &mut State) {
    if let Some((pid, path)) = st.low_cargo.take() {
        let _ = std::fs::remove_file(&path);
        end_group(pid);
        st.progress = BuildProgress::default();
    }
}

/// Cargo's progress reaches the run's window at most this often (cargo rewrites its progress line
/// far faster); a build's last unit and a wait for another build are said at once.
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(150);

/// One line of the running cargo's stderr: the state follows it, the log keeps what is no
/// progress, and the run's window hears of a change (`last_emit`: when it last did).
fn take_cargo_line(text: &str, log: &mut String, last_emit: &mut Option<Instant>) {
    // Some(at once): the progress changed
    let changed = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        match cargo_line(text) {
            CargoLine::Progress { done, total, building } => {
                let next = BuildProgress { done, total, building: building.to_string(), waiting: String::new() };
                let advanced = st.progress != next;
                st.progress = next;
                advanced.then_some(done == total)
            }
            CargoLine::Waiting(what) => {
                st.progress.waiting = what.to_string();
                drop(st);
                eprintln!("relax live: its cargo waits for another build (file lock on {what})");
                Some(true)
            }
            CargoLine::Other if !text.trim().is_empty() => {
                st.progress.waiting.clear();
                log.push_str(text);
                log.push('\n');
                None
            }
            CargoLine::Other => None,
        }
    };
    // (outside the state lock)
    if changed.is_some_and(|at_once| at_once || last_emit.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY)) {
        *last_emit = Some(Instant::now());
        notify_host_update();
    }
}

/// Runs the build, the state following what cargo says. Its status, and its output without the
/// progress lines (a pipe is no terminal: cargo shows progress only when told, at a given width).
fn run_cargo(cmd: &mut std::process::Command, started: impl FnOnce(u32)) -> std::io::Result<(std::process::ExitStatus, String)> {
    use std::io::Read;
    cmd.env("CARGO_TERM_PROGRESS_WHEN", "always").env("CARGO_TERM_PROGRESS_WIDTH", "200").env("CARGO_TERM_COLOR", "never");
    // (a process group of its own: ending this build ends its rustc too)
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let mut child = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).spawn()?;
    started(child.id());
    let mut err = child.stderr.take().ok_or_else(|| std::io::Error::other("cargo has no stderr pipe"))?;
    let (mut log, mut line, mut buf) = (String::new(), Vec::new(), [0u8; 4096]);
    let mut last_emit = None;
    let mut take = |line: &mut Vec<u8>| {
        take_cargo_line(&String::from_utf8_lossy(line), &mut log, &mut last_emit);
        line.clear();
    };
    loop {
        let n = match err.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &b in &buf[..n] {
            if b == b'\n' || b == b'\r' { take(&mut line); } else { line.push(b); }
        }
    }
    take(&mut line);
    Ok((child.wait()?, log))
}

/// Confinement took effect after the offer. Keep the edit pending and consume a click that
/// arrived at any point during the build, including while the gate was waiting.
fn build_denied(why: String) {
    let at_the_run = crate::run_threads::process_work();
    let (asked, boot_offer) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.confined = true;
        st.cannot_build = true;
        st.cannot_build_reason = CONFINED_REASON.into();
        st.phase = Phase::Idle;
        st.since = None;
        st.failed.clear();
        st.progress = BuildProgress::default();
        st.low_cargo = None;
        // a cold boot's own rebuild: no app domain runs that a restart in place could restart
        let boot_offer = std::mem::take(&mut st.boot_auto).then(|| st.update_message.as_deref().map_or_else(|| why.clone(), str::to_string));
        (RESTART_AFTER_BUILD.swap(false, std::sync::atomic::Ordering::SeqCst), boot_offer)
    };
    super::offer_restart(&why);
    drop(at_the_run);
    if let Some(message) = boot_offer {
        // the update view takes the window from the boot field and says why nothing builds
        crate::run_state::emit(crate::run_state::Event::UpdateReady { domain: None, message });
    } else if asked {
        if let Err(e) = super::restart_in_place(why) {
            eprintln!("relax live: the relaunch cannot restart the app: {e}");
        }
    }
    notify_host_update();
}

fn build_io<T>(result: std::io::Result<T>, why: &str, failure: impl FnOnce(std::io::Error) -> String) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(e) => {
            if rebuild_denied(&e) { build_denied(why.to_string()); } else { fail(failure(e)); }
            None
        }
    }
}

fn build_loop() {
    loop {
        let (why, paths) = {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            st.again = false;
            st.progress = BuildProgress::default();
            (st.why.clone(), st.paths.clone())
        };
        let before = stamps(&paths);
        let asked = RESTART_AFTER_BUILD.load(std::sync::atomic::Ordering::SeqCst);
        let (mut cmd, shown) = match command(if asked { Priority::Asked } else { Priority::Background }) {
            Ok(c) => c,
            Err(_) if confined() => return build_denied(why),
            Err(e) => return fail(format!("{why}; cannot rebuild {tool}: {e}; the app runs the previous code -- restart it by hand", tool = crate::tool_name())),
        };
        let Some(dir) = loader().as_deref().and_then(Path::parent).map(|d| d.join(".relax-rebuilds")) else { return fail(format!("the {tool} binary's path is unknown", tool = crate::tool_name())) };
        let waits = || {
            STATE.lock().unwrap_or_else(|e| e.into_inner()).progress.waiting = "another restart's build".into();
            notify_host_update();
        };
        let Some(mut gate) = build_io(Gate::enter(&dir, asked, waits), &why, |e|
            format!("{why}; cannot rebuild {tool}: {}: {e}; the app runs the previous code", dir.display(), tool = crate::tool_name())
        ) else { return };
        STATE.lock().unwrap_or_else(|e| e.into_inner()).progress.waiting.clear();
        notify_host_update();
        eprintln!("relax live: {why}; restarting {tool}: it builds first in the background (`{shown}`, a no-op when {tool} is current); the app keeps running the previous code", tool = crate::tool_name());
        super::live_log(&format!("{{\"event\":\"host_rebuild\",\"started\":true,\"why\":{}}}", super::json_str(&why)));
        let t0 = Instant::now();
        let started = |pid: u32| {
            if asked { return; }
            let Some(path) = gate.mark_low(pid) else { return };
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            st.low_cargo = Some((pid, path));
            // (the click came while this cargo started)
            if RESTART_AFTER_BUILD.load(std::sync::atomic::Ordering::SeqCst) { end_low_cargo(&mut st); }
        };
        let result = run_cargo(&mut cmd, started);
        STATE.lock().unwrap_or_else(|e| e.into_inner()).low_cargo = None;
        let ended_for_asked = gate.ended_for_asked();
        let Some((status, log)) = build_io(result, &why, |e|
            format!("rebuilding {tool}: cannot start `{shown}`: {e}; the app runs the previous code", tool = crate::tool_name())
        ) else { return };
        if ended_for_asked {
            eprintln!("relax live: a restart was asked for: its build goes first, at the person's priority");
            continue;
        }
        if !status.success() {
            // Cargo itself may have reached the denied write after it successfully spawned.
            if rebuild_access(true).as_ref().is_err_and(rebuild_denied) { return build_denied(why); }
            return fail(format!("rebuilding {tool} FAILED ({status}); the app runs the previous code; fix and save to build again:\n  {}", errors(&log), tool = crate::tool_name()));
        }
        if STATE.lock().unwrap_or_else(|e| e.into_inner()).again || stamps(&paths) != before {
            eprintln!("relax live: sources changed during the build; building again");
            continue;
        }
        let Some(loader) = loader() else { return fail(format!("the {tool} binary's path is unknown", tool = crate::tool_name())) };
        // the new binary starts at all (its own codegen identity and provenance)
        match std::process::Command::new(&loader).arg("--version").stdin(std::process::Stdio::null()).output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => return fail(format!("the rebuilt {tool} does not start ({}): {}; the app runs the previous code", o.status, String::from_utf8_lossy(&o.stderr).trim(), tool = crate::tool_name())),
            Err(e) => return fail(format!("the rebuilt {tool} does not start: {e}; the app runs the previous code", tool = crate::tool_name())),
        }
        let secs = t0.elapsed().as_secs_f64();
        let at_the_run = crate::run_threads::process_work();
        let is_provided = STATE.lock().unwrap_or_else(|e| e.into_inner()).provided.is_some();
        let unchanged = LOADED.get().copied().flatten().is_some_and(|id| identity(&loader).is_some_and(|now| now == id));
        // a provided crate's mismatch, and cargo left the binary this process runs: a restart
        // into it would find the same mismatch (and build, and restart, without end)
        if is_provided && unchanged {
            drop(at_the_run);
            return fail(format!("rebuilding {tool} changed nothing (cargo builds it from other sources than the program uses)", tool = crate::tool_name()));
        }
        // the same binary as this process runs: the change did not reach makepad (a no-op
        // build), so there is nothing to restart into
        if !is_provided && unchanged {
            let what = format!("rebuild produced no change: cargo left the {tool} this process runs as it was (the edit is not in what {tool} is built from, or was undone)", tool = crate::tool_name());
            // a live test session's tests already ran on this binary: no run answers it but this
            if crate::harness::live::enabled() { super::patch_refused_event(&why, true, std::slice::from_ref(&what)); }
            else { super::patch_verified_event(&format!("{why}: {what}"), 0, &[], &[]); }
            super::live_log(&format!("{{\"event\":\"host_rebuild\",\"ok\":true,\"s\":{secs:.1},\"unchanged\":true}}"));
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if st.again { drop(st); continue; }
            st.phase = Phase::Idle;
            st.since = Some(Instant::now());
            // this makepad is what the sources build
            st.stale = false;
            let asked = RESTART_AFTER_BUILD.swap(false, std::sync::atomic::Ordering::SeqCst);
            drop(st);
            // makepad's own change: nothing is left to update to. The edits that wait for the
            // app's restart still wait (a struct's layout, a const in a type).
            super::drop_restart_pending(&why);
            if !asked {
                eprintln!("relax live: {why}: {tool} is unchanged (built in {secs:.0} s); no restart", tool = crate::tool_name());
                return;
            }
            // the relaunch the person asked for restarts the app, as one with no makepad change
            let rest = super::restart_pending().join("; ");
            let rest = if rest.is_empty() { "session relaunch".to_string() } else { rest };
            eprintln!("relax live: {why}: {tool} is unchanged (built in {secs:.0} s); restarting the app as asked ({rest})", tool = crate::tool_name());
            drop(at_the_run);
            if let Err(e) = super::restart_in_place(rest) { fail(format!("the relaunch cannot restart the app: {e}")); }
            return;
        }
        super::live_log(&format!("{{\"event\":\"host_rebuild\",\"ok\":true,\"s\":{secs:.1}}}"));
        let asked = {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            if st.again { drop(st); continue; }
            *HANDOVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handover { #[cfg(unix)] loader, stamps: before });
            let asked = RESTART_AFTER_BUILD.swap(false, std::sync::atomic::Ordering::SeqCst);
            // (under the lock: the ring never sees the asked restart as one still to ask for)
            if asked { super::RESTART_CONFIRMED.store(true, std::sync::atomic::Ordering::SeqCst); }
            st.phase = Phase::Restarting;
            st.since = Some(Instant::now());
            asked
        };
        notify_host_update();
        let reason = format!("{tool} was rebuilt ({why})", tool = crate::tool_name());
        // a live test session restarts its tests into it at once (its verdict: the restarted run)
        if crate::harness::live::enabled() {
            eprintln!("relax live: {tool} rebuilt in {secs:.0} s; the tests restart into it", tool = crate::tool_name());
            *HARNESS_RESTART.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
            super::watch_events::kick();
            return;
        }
        if !asked {
            // a running app restarts into it when the person says so (`session relaunch`)
            *super::RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()) = reason.clone();
            super::offer_restart(&reason);
            super::patch_refused_event(&reason, false, std::slice::from_ref(&reason));
            return;
        }
        eprintln!("relax live: {tool} rebuilt in {secs:.0} s; applying the requested restart", tool = crate::tool_name());
        drop(at_the_run);
        if let Err(e) = apply_ready(reason) { fail(e); }
        return;
    }
}

/// The built binary, when one waits for the program's restart.
fn take() -> Option<Handover> {
    HANDOVER.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The program's safe point (std::relax::restart_now): with a rebuilt binary waiting, the process
/// restarts into it with `state`, and does not return. False: no binary waits. A pinned or
/// unconfirmed handover consumes the request too: it must never fall through to a domain
/// relaunch against the stale provided libraries.
pub(super) fn restart_now(state: &[u8]) -> bool {
    let handover = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let handover = take();
        if handover.is_none() && (st.phase == Phase::Building || (st.provided.is_some() && !st.cannot_build && !st.confined)) {
            // A newer landing may have started another build after the app was asked. Keep
            // its running domain and ask for a fresh snapshot only when that build finishes.
            if st.phase == Phase::Building && super::RESTART_CONFIRMED.swap(false, std::sync::atomic::Ordering::SeqCst) {
                RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            super::RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
            return true;
        }
        handover
    };
    match handover {
        Some(h) if super::pinned() || !super::RESTART_CONFIRMED.swap(false, std::sync::atomic::Ordering::SeqCst) => {
            // a restart into a rebuilt makepad waits for the person (`session relaunch`)
            *HANDOVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            super::RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
            eprintln!("relax live: the app reached a restart point; the rebuilt {tool} waits for `session relaunch`", tool = crate::tool_name());
            true
        }
        Some(h) => { restart(h, Some(state)); true }
        None => false,
    }
}

/// Unpinned: a rebuilt makepad that waited takes over now.
pub(super) fn unpinned() {
    if !super::RESTART_CONFIRMED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if HANDOVER.lock().unwrap_or_else(|e| e.into_inner()).is_none() { return; }
    let why = super::RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Err(e) = apply_ready(why) { fail(e); }
}

fn restart(h: Handover, state: Option<&[u8]>) {
    // pinned: the binary waits for the unpin
    if super::pinned() {
        *HANDOVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
        return;
    }
    let _k = crate::zone_alloc::kept();
    super::RESTART_REQUESTED.store(false, std::sync::atomic::Ordering::SeqCst);
    // changed since the build: that binary is already stale (a provided crate would refuse it)
    let (why, paths) = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        (st.why.clone(), st.paths.clone())
    };
    if stamps(&paths) != h.stamps {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).phase = Phase::Idle;
        // asked for (a dock app restarts only so): restart once the binary is current
        RESTART_AFTER_BUILD.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Err(e) = start_build(format!("{why} (and changed again before the restart)"), paths) { fail(e); }
        return;
    }
    #[cfg(unix)]
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        let mut cmd = std::process::Command::new(&h.loader);
        cmd.args(&args);
        match state {
            Some(st) => match super::restart_state_file(st) {
                Ok(path) => { cmd.env("RELAX_RESTORE", &path); }
                Err(e) => return fail(format!("restart into the rebuilt {tool}: {e}; the app runs the previous code", tool = crate::tool_name())),
            },
            None => { cmd.env_remove("RELAX_RESTORE"); }
        }
        let reason = super::RESTART_REASON.lock().unwrap_or_else(|e| e.into_inner()).clone();
        cmd.env("RELAX_RESTART_T0", super::RESTART_SAVED_MS.load(std::sync::atomic::Ordering::Relaxed).to_string());
        // the restart compiles the edited inputs: no native build this run took or made stands
        // for the next one (NATIVE_RECEIPTS)
        for name in super::NATIVE_RECEIPTS { cmd.env_remove(name); }
        // a provided crate's update: the new process knows it is the rebuilt loader, and stops
        // with a diagnostic if it still differs instead of building and restarting again; a
        // test target of `makepad test` stays one on it
        if STATE.lock().unwrap_or_else(|e| e.into_inner()).provided.is_some() {
            cmd.env(REBUILT_ENV, restart_key().to_string());
            if let (name, Some(value)) = crate::harness::test_package_env() { cmd.env(name, value); }
        }
        super::restart_begins();
        // the run ends as at exit (neither an exec nor the parent's request runs the exit
        // handlers); fd 2 goes back to the terminal now (the transcript tee is a thread of this
        // process: the new one starts its own), so the line below and the new process's output
        // are not lost in the old pipe
        crate::run::summary("restart");
        // a restart is a clean end of this process (its transcript is not kept)
        crate::tui::exit_code(0);
        crate::tui::finish(false);
        eprintln!("relax live: restarting: {reason}");
        super::hand_over(&mut cmd);
        // (the run's parent starts it as a new process on macOS: an exec there keeps a pid whose
        // window-server session the system has marked as exiting, restart_parent.rs)
        let e = crate::restart_parent::replace(&mut cmd);
        super::hand_back();
        fail(format!("restart into the rebuilt {tool} failed: {e}; the app runs the previous code", tool = crate::tool_name()));
    }
    #[cfg(not(unix))]
    {
        let _ = (h, state);
        fail(format!("this platform cannot restart into a rebuilt {tool}; restart it by hand", tool = crate::tool_name()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reload_host_confined_restart() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering::SeqCst;
        const CHILD: &str = "RELAX_TEST_CONFINED_REBUILD";
        let Some(profile) = std::env::var_os(CHILD).map(PathBuf::from) else {
            // The loader, its access latch and the app's safe point belong to a whole process.
            let root = std::env::temp_dir().join(format!("relax-confined-test-{}", std::process::id()));
            let profile = root.join("release");
            fs::create_dir_all(&profile).unwrap();
            fs::write(root.join("CACHEDIR.TAG"), "").unwrap();
            fs::write(root.join("Cargo.toml"), "").unwrap();
            fs::write(profile.join(".cargo-lock"), "").unwrap();
            let loader = profile.join("loader");
            fs::write(&loader, "").unwrap();
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "reload::host::tests::reload_host_confined_restart", "--nocapture"])
                .current_dir(&root).env(CHILD, &profile).env("RELAX_LOADER", loader));
            if profile.join(".relax-rebuilds").exists() {
                fs::set_permissions(profile.join(".relax-rebuilds"), fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::remove_dir_all(root).unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
            return;
        };
        set_loader_package("loader", "Cargo.toml");
        let dir = profile.join(".relax-rebuilds");
        assert!(loader_buildable().unwrap(), "the loader can build before confinement");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "a probe left files in the new gate directory");
        assert_eq!(fs::read_dir(&profile).unwrap().count(), 3, "a probe left files in the profile");
        let change = crate::provided::ProvidedChange { crate_name: "test".into(), files: Vec::new(), features: Vec::new() };
        offer_provided(change, None);
        assert_eq!(route(), Route::BuildFirst);

        let readonly = profile.with_file_name("readonly");
        fs::create_dir(&readonly).unwrap();
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
        let turn = dir.join("turn");
        fs::write(&turn, "held").unwrap();
        assert_eq!(route(), Route::BuildFirst);
        assert_eq!(fs::read_to_string(&turn).unwrap(), "held", "the probe truncated the turn file");
        fs::set_permissions(&turn, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        // A privileged test runner would bypass the fixture's mode bits. Drop that privilege
        // only in this isolated child, after it has exercised the writable case.
        extern "C" { fn geteuid() -> u32; fn seteuid(uid: u32) -> i32; }
        if unsafe { geteuid() } == 0 { assert_eq!(unsafe { seteuid(65534) }, 0); }
        assert!(rebuild_denied(&Gate::probe(&readonly, true).unwrap_err()), "a read-only profile cannot build");
        assert!(rebuild_denied(&Gate::probe(&profile, true).unwrap_err()), "an existing read-only gate cannot build");
        assert_eq!(route(), Route::CannotBuild, "the offer must recheck pre-confinement access");
        assert_eq!(loader_buildable(), Some(false));
        assert!(command(Priority::Asked).is_err());
        assert!(relaunch().is_none(), "the click must take relaunch_pending's in-place path");

        // A background spawn denied after preflight leaves the update available to click.
        let spawn = run_cargo(&mut std::process::Command::new(profile.join("loader")), |_| panic!("the file is not executable"));
        assert!(spawn.as_ref().is_err_and(rebuild_denied));
        STATE.lock().unwrap().phase = Phase::Building;
        assert!(build_io(spawn, "JIT edit", |_| panic!("spawn denial reported as a build failure")).is_none());
        assert_eq!(status().0, Phase::Idle);
        assert!(!restart_asked());

        // The worker already passed preflight when the gate became read-only.
        STATE.lock().unwrap().phase = Phase::Building;
        super::super::RESTART_SUPPORTED.store(true, SeqCst);
        RESTART_AFTER_BUILD.store(true, SeqCst);
        let gate = Gate::enter(&dir, true, || panic!("a denied open never waits"));
        assert!(gate.as_ref().is_err_and(rebuild_denied));
        assert!(build_io(gate, "JIT edit", |_| panic!("permission denial reported as a build failure")).is_none());
        assert_eq!(status().0, Phase::Idle);
        assert!(failure().is_empty());
        assert_eq!(route(), Route::CannotBuild);
        assert!(restart_asked(), "the click must reach the app's safe point");
        assert!(!restart_now(&[]), "a pending provided update must let the app restart on this JIT");
        assert!(rebuild_denied(&std::io::Error::from_raw_os_error(1)), "EPERM");
        assert!(rebuild_denied(&std::io::ErrorKind::ReadOnlyFilesystem.into()));
    }

    /// The next run takes none of this run's native builds: a run's end in place forgets the
    /// native libraries it noted (they stay loaded; run.rs reset_statics), and a restart into a
    /// rebuilt loader hands it neither receipt (reload.rs NATIVE_RECEIPTS) and the rest of the
    /// environment as it was. This test runs again as the child that does both, and restarts into
    /// a loader that prints what it was given. That loader replaced the one the run started from at
    /// its path, as a build does: a click on the restart then builds first and goes into it, never
    /// a restart of the run alone on the replaced code (a deployment's build left apps on a
    /// replaced loader, their click restarting only the run, 11-21).
    #[cfg(unix)]
    #[test]
    fn the_next_run_takes_none_of_the_run_s_native_builds() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "RELAX_TEST_RESTART_LOADER";
        if let Some(dir) = std::env::var_os(CHILD) {
            // a handle no library has stands for one: noting it loads nothing
            crate::run::note_native_bundle(usize::MAX, "/relax-test/libnative.so");
            let noted = crate::run::native_bundle_count();
            unsafe { crate::run::reset_statics() };
            println!("native libraries noted {noted}, after the run's end {}", crate::run::native_bundle_count());
            std::env::set_var("RELAX_RUN_NATIVE", "run-native");
            std::env::set_var(crate::unitgraph::BIN_NATIVE_RECEIPT, "bin-native");
            std::env::set_var("RELAX_TEST_RESTART_KEPT", "kept");
            restart(Handover { loader: PathBuf::from(dir).join("loader"), stamps: Vec::new() }, None);
            panic!("the restart did not exec the rebuilt loader");
        }
        let dir = std::env::temp_dir().join(format!("relax-restart-loader-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let loader = dir.join("loader");
        // the loader a run started from, then replaced at its path by a build (a new file, as cargo
        // writes it): a click on the restart builds first, and the restart goes into the new file
        std::fs::write(&loader, "#!/bin/sh\necho the replaced loader\n").unwrap();
        let started = identity(&loader);
        assert!(!replaced(started, &loader) && !replaced(None, &loader), "the file the run started from, or an unknown start: nothing replaced");
        assert_eq!(route_of(Phase::Idle, false, false, || replaced(started, &loader), || panic!("not asked")), Route::Plain, "nothing replaced, nothing offered: the run alone restarts");
        let built = dir.join("loader.new");
        std::fs::write(&built, "#!/bin/sh\necho \"loader got [${RELAX_RUN_NATIVE-}] [${RELAX_BIN_NATIVE_RECEIPT-}] [${RELAX_TEST_RESTART_KEPT-}]\"\n").unwrap();
        std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&built, &loader).unwrap();
        assert!(replaced(started, &loader), "a build put a new file at the loader's path");
        for phase in [Phase::Idle, Phase::Failed] {
            assert_eq!(route_of(phase, false, false, || replaced(started, &loader), || Some(true)), Route::BuildFirst, "a replaced loader: the click builds first, then restarts into it ({phase:?})");
            // the jitlegs relaunch gate's `swap` case: a run from a copy outside any cargo target
            // directory, the copy replaced under it, found nothing to restart into (11-22)
            assert_eq!(route_of(phase, false, false, || replaced(started, &loader), || None), Route::Built, "a replaced loader nothing can build: the restart goes into the file as it is, nothing built ({phase:?})");
            assert_eq!(route_of(phase, false, true, || panic!("not asked"), || Some(true)), Route::BuildFirst, "an offered update builds first, the loader's file aside ({phase:?})");
            assert_eq!(route_of(phase, true, false, || panic!("not asked"), || panic!("not asked")), Route::CannotBuild, "a process that cannot build stays on its loader ({phase:?})");
        }
        assert_eq!(route_of(Phase::Building, false, false, || panic!("not asked"), || panic!("not asked")), Route::Building);
        assert_eq!(route_of(Phase::Restarting, false, false, || panic!("not asked"), || panic!("not asked")), Route::Built);
        let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "reload::host::tests::the_next_run_takes_none_of_the_run_s_native_builds", "--nocapture"])
            .env(CHILD, &dir));
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "the restarting child: {stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.contains("native libraries noted 1, after the run's end 0"), "a run's end in place kept the native libraries it noted: {stdout}");
        assert!(stdout.contains("loader got [] [] [kept]"), "the rebuilt loader got a native build of the run, or lost the rest of its environment: {stdout}");
    }

    /// The gate's locks are flock locks, which a forked process holds with its parent until its
    /// exec or exit. Among the suite's tests, another test's child forked while the low build held
    /// the turn kept it held past mark_low, and the person's build found it taken ("the low build
    /// gave the turn up", once under the full suite's load). So the gate runs in a child of this
    /// test binary that runs this test alone: its only forks are its own children, whose spawn
    /// returns after their exec closed the gate's files (opened close-on-exec).
    #[cfg(unix)]
    #[test]
    fn the_person_s_build_ends_the_low_ones_and_goes_first() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        const CHILD: &str = "RELAX_TEST_GATE_ALONE";
        if std::env::var_os(CHILD).is_none() {
            let out = crate::test_child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "reload::host::tests::the_person_s_build_ends_the_low_ones_and_goes_first", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1"));
            let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && stdout.contains(" 1 passed;"), "the gate's run alone: {stdout}\n{stderr}");
            return;
        }
        let dir = std::env::temp_dir().join(format!("relax-gate-test-{}", std::process::id()));
        // a process that lives until it is ended (`cat` on a pipe this test keeps open), not for a
        // time: a `sleep 30` could end on its own under load before the checks below
        let sleep = || std::process::Command::new("cat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).process_group(0).spawn().unwrap();
        // a low-priority build, marked, and a marker a crashed makepad left behind
        let mut low = Gate::enter(&dir, false, || panic!("nothing holds the turn")).unwrap();
        let mut running = sleep();
        // (held here: `wait` would close it, and the build must end by the person's signal alone)
        let _running_input = running.stdin.take();
        low.mark_low(running.id()).unwrap();
        let mut unrelated = sleep();
        std::fs::write(dir.join(format!("low.{}", unrelated.id())), "").unwrap();
        let asked = Gate::enter(&dir, true, || panic!("the low build gave the turn up")).unwrap();
        assert_eq!(running.wait().unwrap().signal(), Some(15));
        assert!(low.ended_for_asked(), "the low build sees why it ended");
        assert_eq!(unrelated.try_wait().unwrap(), None, "a stale marker's pid is not ours to signal");
        assert!(!dir.join(format!("low.{}", unrelated.id())).exists());
        // a low build waits for the person's before it starts, and its cargo then finds it current
        let (done, entered) = std::sync::mpsc::channel();
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let gate = Gate::enter(&dir, false, || {}).unwrap();
                done.send(()).unwrap();
                gate.ended_for_asked()
            })
        };
        assert!(entered.recv_timeout(std::time::Duration::from_millis(30)).is_err());
        drop(asked);
        entered.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(!waiter.join().unwrap(), "unmarked: nothing ended it");
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// This test again, alone in a child of the test binary (`env`: its marker and what it runs
    /// with): the loader's state, the run's observer and the loader's own file belong to a process.
    #[cfg(unix)]
    fn alone(test: &str, cmd: &mut std::process::Command) {
        let out = crate::test_child::output(cmd.args(["--exact", &format!("reload::host::tests::{test}"), "--nocapture"]));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    }

    /// A loader in a cargo target directory of its own: (the directory, the loader).
    #[cfg(unix)]
    fn loader_fixture(name: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("relax-{name}-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let profile = root.join("release");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(root.join("CACHEDIR.TAG"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        std::fs::write(profile.join(".cargo-lock"), "").unwrap();
        let loader = profile.join("loader");
        // (it starts: the rebuilt loader's `--version`)
        std::fs::write(&loader, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&loader, std::fs::Permissions::from_mode(0o700)).unwrap();
        (root, loader)
    }

    /// The update view and the boot field hear of a build as it goes: its start, cargo's progress
    /// (no more often than PROGRESS_EVERY, its last unit and a wait at once), and its failure.
    /// Before, nothing woke the run's window: its Restart button looked dead for the whole build.
    #[cfg(unix)]
    #[test]
    fn cargo_progress_emits_host_update_event() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        const CHILD: &str = "RELAX_TEST_HOST_UPDATE_EVENTS";
        if std::env::var_os(CHILD).is_none() {
            return alone("cargo_progress_emits_host_update_event", std::process::Command::new(std::env::current_exe().unwrap()).env(CHILD, "1"));
        }
        static EVENTS: AtomicU32 = AtomicU32::new(0);
        crate::run_state::set_observer(|event| {
            if matches!(event, crate::run_state::Event::HostUpdate) { EVENTS.fetch_add(1, SeqCst); }
        });
        let events = || EVENTS.load(SeqCst);
        assert_eq!(ui_phase(), (Phase::Idle, std::time::Duration::ZERO, false, false), "offered: nothing builds");
        {
            let mut st = STATE.lock().unwrap();
            st.phase = Phase::Building;
            st.since = Some(Instant::now());
        }
        let (mut log, mut last) = (String::new(), None);
        take_cargo_line("    Building [=>          ] 1/3: relax-session(build), relax-base", &mut log, &mut last);
        assert_eq!(events(), 1, "cargo's first progress");
        assert_eq!(build_progress(), BuildProgress { done: 1, total: 3, building: "relax-session(build)".into(), waiting: String::new() });
        take_cargo_line("    Building [=====>      ] 2/3: relax-base", &mut log, &mut last);
        take_cargo_line("    Building [=====>      ] 2/3: relax-base", &mut log, &mut last);
        assert_eq!((events(), build_progress().done), (1, 2), "progress within PROGRESS_EVERY of the last event: the state has it, no event floods the window");
        take_cargo_line("    Building [===========>] 3/3", &mut log, &mut last);
        assert_eq!(events(), 2, "the last unit is said at once");
        take_cargo_line("    Blocking waiting for file lock on build directory", &mut log, &mut last);
        assert_eq!((events(), build_progress().waiting.as_str()), (3, "build directory"), "a wait for another build is said at once");
        take_cargo_line("error[E0308]: mismatched types", &mut log, &mut last);
        assert_eq!((events(), log.as_str(), build_progress().waiting.as_str()), (3, "error[E0308]: mismatched types\n", ""), "what is no progress goes to the log");
        assert_eq!(ui_phase().0, Phase::Building);
        fail("rebuilding FAILED".into());
        assert_eq!((events(), ui_phase().0, failure().as_str()), (4, Phase::Failed, "rebuilding FAILED"), "the failure reaches the window");
        assert!(cannot_build_reason().is_empty() && !boot_updating());
    }

    /// A provided crate's update whose cargo leaves the loader as it is (it builds from another
    /// checkout than the program uses) fails saying so. A restart into the same binary would find
    /// the same mismatch: with the boot building by itself, a rebuild-and-restart loop without end.
    #[cfg(unix)]
    #[test]
    fn provided_unchanged_build_fails_instead_of_restarting() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering::SeqCst;
        const CHILD: &str = "RELAX_TEST_PROVIDED_UNCHANGED";
        if std::env::var_os(CHILD).is_none() {
            let (root, loader) = loader_fixture("provided-unchanged");
            // this fixture's cargo: it succeeds and writes nothing
            let cargo = root.join("cargo");
            std::fs::write(&cargo, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700)).unwrap();
            alone("provided_unchanged_build_fails_instead_of_restarting", std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(&root).env(CHILD, "1").env("RELAX_LOADER", loader).env("CARGO", cargo));
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        set_loader_package("loader", "Cargo.toml");
        assert!(loader().is_some() && LOADED.get().copied().flatten().is_some(), "the loader this process started from");
        {
            let mut st = STATE.lock().unwrap();
            st.provided = Some(crate::provided::ProvidedChange { crate_name: "test".into(), files: Vec::new(), features: Vec::new() });
            st.why = "The JIT itself changed (test)".into();
            st.phase = Phase::Building;
        }
        // (the person's build: cargo runs as it is, not through the low-priority wrapper)
        RESTART_AFTER_BUILD.store(true, SeqCst);
        build_loop();
        assert_eq!(status().0, Phase::Failed, "{}", failure());
        assert!(failure().contains("changed nothing"), "{}", failure());
        assert!(HANDOVER.lock().unwrap().is_none(), "the unchanged binary waits as one to restart into");
        assert!(!restart_asked() && !RESTART_AFTER_BUILD.load(SeqCst), "a restart is still on its way");
    }

    /// A boot that is already this boot's rebuilt loader (RELAX_BOOT_REBUILT names the run) and
    /// still differs from the program's copy builds nothing more: the update view says why, with no
    /// build to click for. The guard is this boot's only: once a boot's sources matched, a later
    /// change builds again.
    #[cfg(unix)]
    #[test]
    fn boot_auto_update_respects_rebuilt_env_guard() {
        const CHILD: &str = "RELAX_TEST_BOOT_REBUILT_GUARD";
        if std::env::var_os(CHILD).is_none() {
            // (a loader outside any cargo target directory: this test never builds or hands off)
            let dir = std::env::temp_dir().join(format!("relax-boot-rebuilt-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("loader"), "").unwrap();
            alone("boot_auto_update_respects_rebuilt_env_guard", std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1").env("RELAX_LOADER", dir.join("loader")).env(REBUILT_ENV, std::process::id().to_string()));
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        crate::run_state::set_observer(|event| {
            use crate::run_state::Event;
            let said = match event {
                Event::UpdateReady { domain: None, message } => format!("update ready: {message}"),
                Event::Diagnostic { record, .. } => format!("diagnostic: {}", record.message),
                Event::BootUpdating { .. } => "boot updating".into(),
                _ => return,
            };
            EVENTS.lock().unwrap().push(said);
        });
        assert!(already_rebuilt_at_boot(), "the child's parent is the run's key");
        boot_auto_update(crate::provided::ProvidedChange { crate_name: "test".into(), files: Vec::new(), features: Vec::new() });
        let (phase, _, cannot_build, _) = ui_phase();
        assert_eq!((phase, cannot_build, boot_updating()), (Phase::Idle, true, false), "the rebuilt loader built again");
        assert!(cannot_build_reason().contains("differs from the program's copy too"), "{}", cannot_build_reason());
        let events = EVENTS.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].starts_with("update ready: The JIT itself changed (test) -- Restart to update"), "{events:?}");
        assert!(events[1].starts_with("diagnostic: the rebuilt ") && events[1].contains("differs from the program's copy too"), "{events:?}");
        assert!(update_message().is_some(), "the run's window takes the compile's end for a failure");
        boot_sources_current();
        assert!(!already_rebuilt_at_boot(), "a later run of this process, whose provided crates changed again, never builds");
    }

    /// A stale `target/release/makepad` beside a `target/host/makepad` that a deployment built
    /// already: (the target directory, the stale loader, the sibling, the change, the stale
    /// loader's identity). The sibling is newer than the stale loader and the changed source.
    #[cfg(unix)]
    fn sibling_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf, crate::provided::ProvidedChange, Option<(u64, u64, std::time::SystemTime)>) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("relax-sibling-{name}-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let target = root.join("target");
        let mode = |p: &Path, mode: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        for profile in ["release", "host"] {
            std::fs::create_dir_all(target.join(profile)).unwrap();
            std::fs::write(target.join(profile).join(".cargo-lock"), "").unwrap();
            // (whatever the umask of the test's run)
            mode(&target.join(profile), 0o755);
        }
        std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        let (exe, host, source) = (target.join("release/makepad"), target.join("host/makepad"), root.join("lib.rs"));
        std::fs::write(&exe, "stale").unwrap();
        std::fs::write(&host, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(&source, "// changed").unwrap();
        mode(&exe, 0o755);
        mode(&host, 0o755);
        let base = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
        set_mtime(&exe, base);
        set_mtime(&source, base + std::time::Duration::from_secs(10));
        set_mtime(&host, base + std::time::Duration::from_secs(20));
        let change = crate::provided::ProvidedChange { crate_name: "test".into(), files: vec![source.to_string_lossy().into_owned(), root.join("removed.rs").to_string_lossy().into_owned()], features: Vec::new() };
        let loaded = identity(&exe);
        (root, exe, host, change, loaded)
    }

    #[cfg(unix)]
    fn set_mtime(path: &Path, to: std::time::SystemTime) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(to).unwrap();
    }

    /// The user's `makepad` was `target/release/makepad` while a deployment had built
    /// `target/host/makepad` minutes before: it rebuilt for 25 s beside a current binary.
    #[cfg(unix)]
    #[test]
    fn sibling_host_loader_accepts_fresher_regular_file() {
        let (root, exe, host, change, loaded) = sibling_fixture("accepts");
        assert_eq!(sibling_host_loader(&exe, loaded, &change, false), Some(host), "a fresher sibling (a removed input is no reason against it)");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Each reason alone turns the sibling down; the rebuild then goes on as before.
    #[cfg(unix)]
    #[test]
    fn sibling_host_loader_rejects_symlink_and_group_writable() {
        use std::os::unix::fs::PermissionsExt;
        let (root, exe, host, change, loaded) = sibling_fixture("rejects");
        let sibling = |exe: &Path, tried: bool| sibling_host_loader(exe, loaded, &change, tried);
        let mode = |p: &Path, mode: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        let base = std::fs::metadata(&exe).unwrap().modified().unwrap();
        let fresh = base + std::time::Duration::from_secs(20);
        assert_eq!(sibling(&exe, false), Some(host.clone()), "the fixture's sibling is taken as it is");
        assert_eq!(sibling(&exe, true), None, "this boot already went to a sibling (RELAX_BOOT_SIBLING_TRIED)");
        assert_eq!(sibling(&host, false), None, "the canonical profile never goes to another");
        assert_eq!(sibling_host_loader(&exe, None, &change, false), None, "what this process started from is unknown");
        // a symlink to a fresh executable elsewhere
        let real = root.join("elsewhere");
        std::fs::rename(&host, &real).unwrap();
        std::os::unix::fs::symlink(&real, &host).unwrap();
        assert_eq!(sibling(&exe, false), None, "a symlink is followed");
        std::fs::remove_file(&host).unwrap();
        std::fs::rename(&real, &host).unwrap();
        assert_eq!(sibling(&exe, false), Some(host.clone()));
        for (file_mode, why) in [(0o775, "a file its group can write"), (0o757, "a file anyone can write"), (0o644, "a file that is not executable")] {
            mode(&host, file_mode);
            assert_eq!(sibling(&exe, false), None, "{why}");
        }
        mode(&host, 0o755);
        mode(host.parent().unwrap(), 0o775);
        assert_eq!(sibling(&exe, false), None, "a directory its group can write (the file could be swapped)");
        mode(host.parent().unwrap(), 0o755);
        // older than the changed source, though newer than the stale loader
        set_mtime(&host, base + std::time::Duration::from_secs(5));
        assert_eq!(sibling(&exe, false), None, "a sibling built before the change is as stale");
        set_mtime(&host, base);
        assert_eq!(sibling(&exe, false), None, "a sibling no newer than this loader");
        set_mtime(&host, fresh);
        // it does not start
        std::fs::write(&host, "#!/bin/sh\nexit 3\n").unwrap();
        set_mtime(&host, fresh);
        assert_eq!(sibling(&exe, false), None, "a sibling whose --version fails");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn what_cargo_says_is_read_from_its_own_lines() {
        assert_eq!(
            cargo_line("    Building [========>                    ] 1/3: relax-session(build), relax-base                    "),
            CargoLine::Progress { done: 1, total: 3, building: "relax-session(build)" },
        );
        assert_eq!(cargo_line("    Building [==========================>] 790/790"), CargoLine::Progress { done: 790, total: 790, building: "" });
        assert_eq!(cargo_line("    Blocking waiting for file lock on build directory"), CargoLine::Waiting("build directory"));
        for other in ["   Compiling relax-session v0.1.0 (/x)", "    Finished `release` profile [optimized] target(s) in 0.87s", "error[E0308]: mismatched types", "    Building something else", ""] {
            assert_eq!(cargo_line(other), CargoLine::Other, "{other}");
        }
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&DOT, Mutex::new(None));
}
