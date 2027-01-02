//! The shared app registry: one table (`apps.json`) of every Makepad app,
//! read by the WM (its menu and launch table) and Stage (an app run
//! names its app by registry id).
//!
//! The table is embedded (`apps.json`, read at first use by table.rs), so
//! `apps()` is a static slice and the lookups never allocate. The rest of the crate answers the checkout
//! questions every reader asks, the one way the WM always answered them:
//! where the sources are, whether an app's release binary is there, and the
//! command that builds it.
//!
//! Notes the JSON cannot carry:
//! - code is the local coding agent: a chat window over the AI Hub's model
//!   that reads, searches, edits and runs in a chosen folder, with diffs
//!   and approvals.
//! - amp is the music player over the music systems installed on the
//!   machine (Spotify, local files) with MilkDrop visuals.
//! - photos is the picture wall over a baked library. finance is the ledger
//!   (accounts, imports, charts over its own database).
//! - video, image and pdf are hidden viewers opened through Files and previews.
//!   Each is `always_new` so previews never steal each other's window.
//! - aichat is the assistant the WM seats in its pane slot, never a menu
//!   row or a tile: the Runner's list names it a `companion`, which it
//!   compiles and installs beside the WM (an agent app, out of the Dock), so
//!   an installed WM seats its compiled build. splash and counter are the
//!   WM's pacing/protocol rigs.
//! - The open apps, including Terminal, Code and Score, live in the optional
//!   makepad/apps checkout at apps/apps.
//! - scope and stage come from the optional private checkout of
//!   makepad/commercial at apps/commercial (Scope at scope/, Stage's app at
//!   stage/app, or a release's slice of it holding
//!   only the licensed app): present, they are members of this workspace and
//!   build into its target/; absent, `is_available` is false and the WM
//!   drops the row.
//! - studio (apps/studio) is absent in this checkout today; its row stays
//!   and is filtered out the same way.
//! - wm, wm-all and ai-hub are in the Runner's list (`runner_apps.json`) but are not
//!   windows the WM hosts (`wm_launchable: false`).
//! - `"android": true` marks the Runner's apps whose sources pass the Android check: the
//!   Runner's phone APK packs them as source beside the phone WM, which offers the `mobile` ones
//!   on its home screen and the rest in its drawer. flow and browser are not marked until their
//!   Android build is fixed; box3d and counter are rigs the phone never shows, so not packed.
//! - dso as a window is a viewer of the scope on its own machine (`--stream-tcp`): on the
//!   instrument the resident scope alone owns the acquisition hardware. Without arguments it is
//!   the instrument.
//! - desklink is the viewer of the WM's remote desktop (apps/wm/src/desk_link): desktop only, so
//!   the Runner's list does not mark it `android`.
//! - runner is the Runner itself (apps/commercial/runner, `makepad` with no arguments): a
//!   Mac's dock, never a WM window. Its row lets a node's launches name it like any app.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What a second launch of an app does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchPolicy {
    /// Every launch starts a new instance (the terminal, the viewers).
    AlwaysNew,
    /// A running instance is focused; otherwise one starts.
    OrFocus,
}

/// One app of the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppEntry {
    /// Registry id: what the WM, the Runner and Stage name the app by.
    pub id: &'static str,
    /// The name a human reads in a menu or picker.
    pub label: &'static str,
    /// Cargo package: what `cargo build -p` gets.
    pub package: &'static str,
    /// Package directory relative to the checkout root.
    pub dir: &'static str,
    /// The binary cargo builds and the WM starts. Unique in the table.
    pub bin: &'static str,
    /// A crate outside the root workspace names its own manifest, relative
    /// to the checkout root.
    pub manifest: Option<&'static str>,
    /// Arguments every launch passes.
    pub args: &'static [&'static str],
    pub policy: LaunchPolicy,
    /// A row of the WM's app menu; a hidden app (the viewers, the
    /// assistant, test rigs) opens only by id.
    pub menu_visible: bool,
    /// A window the WM hosts as a client. Runner-only rows (the WM itself,
    /// the AI hub, Stage) are not runnable windows: an app picker filters
    /// on this.
    pub wm_launchable: bool,
    /// The Runner's release feature set for it (it builds with
    /// `--no-default-features --features <these>`; `build_argv` builds
    /// with the package's default features).
    pub features: &'static [&'static str],
    /// Runs on a phone: starts, draws and is usable by touch at phone size (checked on the Pixel).
    /// The phone WM's home, drawer and app lists offer only these; the desktop ignores it.
    pub mobile: bool,
    /// A row of this machine's own apps (`machine::local_apps_path`), not the shared table:
    /// every launch of it builds with its `features` (added to the package's defaults).
    pub local: bool,
    /// About how many functions a whole O3 precompile of it reaches (`o3_expected_fns`, measured):
    /// the Runner's progress estimate until a pass of its own has counted them. None: unknown.
    pub o3_expected_fns: Option<u64>,
}

mod table;
mod launch;
pub mod child_env;
pub mod machine;

pub use launch::{cargo_progress, launch_argv, read_output, AppLaunch, BuildPolicy, ChildMode, LaunchEvent, LaunchKind, ProcessOutput, Runner};

impl AppEntry {
    /// What the checkout helpers need to know about it.
    pub fn target(&self) -> AppTarget<'static> {
        AppTarget { id: self.id, package: self.package, dir: self.dir, bin: self.bin, manifest: self.manifest, profile: "release" }
    }

    /// The cargo features a build of its own binary adds to the package's defaults: a machine's
    /// own app's (`local`), none for the shared table's.
    pub fn build_features(&self) -> String {
        if self.local { self.features.join(",") } else { String::new() }
    }
}

/// The build/run identity of an app, borrowed: from an `AppEntry`, or from
/// a reader's own copy of one (the WM's `AppDef`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppTarget<'a> {
    pub id: &'a str,
    pub package: &'a str,
    pub dir: &'a str,
    pub bin: &'a str,
    pub manifest: Option<&'a str>,
    /// The cargo profile it is built with: `release` for an app, `host` for the JIT tool (the
    /// workspace's native-CPU profile every launcher of `makepad run` uses).
    pub profile: &'a str,
}

/// The `makepad` tool that runs apps from source (`makepad run`, tools/run). Every launcher
/// builds and starts it the one way, `cargo run --profile host -p makepad-run --bin makepad`
/// in the checkout, so the JIT that runs an app is always the checkout's own.
pub const MAKEPAD_RUN: AppTarget<'static> =
    AppTarget { id: "makepad-run", package: "makepad-run", dir: "tools/run", bin: "makepad", manifest: None, profile: "host" };

/// Every app: the menu rows first, in menu order (table.rs enforces it),
/// then the hidden ones.
pub fn apps() -> &'static [AppEntry] {
    table::apps()
}

/// The app with registry id `id`.
pub fn find(id: &str) -> Option<&'static AppEntry> {
    table::apps().iter().find(|entry| entry.id == id)
}

/// The app whose binary is `bin` (file associations name binaries).
pub fn find_by_bin(bin: &str) -> Option<&'static AppEntry> {
    table::apps().iter().find(|entry| entry.bin == bin)
}

// ----------------------------------------------------------------------
// The checkout
// ----------------------------------------------------------------------

/// The checkout root: `MAKEPAD_WM_ROOT`, else (under the JIT) the checkout this
/// program's sources are in, else the checkout above the running exe (`target/<profile>/<bin>`), else the checkout at or above the
/// current directory — started from the repo root with its target dir
/// elsewhere (CARGO_TARGET_DIR) is still running out of a checkout — else the checkout this
/// program was compiled from, while it is there: a compiled app started from its installed copy
/// (a Dock entry: an app bundle elsewhere, the cwd `/`) still lists and starts the apps of the
/// tree it was built from. None: an installed layout without sources.
pub fn repo_root() -> Option<PathBuf> {
    if let Ok(root) = std::env::var("MAKEPAD_WM_ROOT") {
        return Some(PathBuf::from(root));
    }
    // Under the JIT the executable is the loader, whose checkout need not be the one this
    // program was compiled from (a CI tree run by a box's loader): the program's own sources are.
    #[cfg(relax)]
    if let Some(root) = checkout_at_or_above(Path::new(env!("CARGO_MANIFEST_DIR"))) {
        return Some(root);
    }
    let from_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .and_then(|dir| checkout_at_or_above(&dir));
    from_exe
        .or_else(|| std::env::current_dir().ok().and_then(|cwd| checkout_at_or_above(&cwd)))
        .or_else(|| checkout_at_or_above(Path::new(env!("CARGO_MANIFEST_DIR"))))
}

/// The nearest directory at or above `start` that is a makepad checkout: the
/// workspace `Cargo.toml` with the WM's crate in it. Every ancestor is
/// checked (crates sit as deep as apps/apps/story/libs/app_run).
pub fn checkout_at_or_above(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| dir.join("Cargo.toml").exists() && dir.join("apps/wm/Cargo.toml").exists()).map(Path::to_path_buf)
}

/// The manifest that holds `app`'s package, relative to the checkout root.
pub fn package_manifest(app: &AppTarget) -> String {
    app.manifest.map(str::to_string).unwrap_or_else(|| format!("{}/Cargo.toml", app.dir))
}

/// Its crate is in the checkout at `root`.
pub fn has_sources(app: &AppTarget, root: &Path) -> bool {
    root.join(package_manifest(app)).exists()
}

/// The release binary a checkout's cargo builds for `app`: under
/// `CARGO_TARGET_DIR` when set, else the workspace's own `target/`.
pub fn checkout_binary(app: &AppTarget, root: &Path, target_dir: Option<&OsStr>) -> PathBuf {
    let workspace = app
        .manifest
        .and_then(|manifest| root.join(manifest).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| root.to_path_buf());
    // A relative target dir is cargo's, relative to where it runs: here.
    let target = target_dir.map(|dir| workspace.join(dir)).unwrap_or_else(|| workspace.join("target"));
    let mut path = target.join(app.profile).join(app.bin);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    path
}

/// Whether the live process `pid` runs the program `binary` holds now: the same file, or one with
/// the same bytes (a relink that changed nothing). A service (the AI Hub, the devhub) restarts
/// only for a program it does not run: a start that built first wrote its state before the
/// build, and a restart reloads its models. None: no way to tell here (only Linux names a
/// process's program, `/proc/<pid>/exe`, also once the file was replaced).
pub fn runs_binary(pid: u32, binary: &Path) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        Some(same_program(Path::new(&format!("/proc/{pid}/exe")), binary))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, binary);
        None
    }
}

/// The same file, or two files with the same bytes.
pub fn same_program(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (ma.dev(), ma.ino()) == (mb.dev(), mb.ino()) {
            return true;
        }
    }
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else { return false };
    let fill = |f: &mut std::fs::File, buf: &mut [u8]| -> Option<usize> {
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..]).ok()? {
                0 => break,
                k => n += k,
            }
        }
        Some(n)
    };
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let (Some(na), Some(nb)) = (fill(&mut fa, &mut ba), fill(&mut fb, &mut bb)) else { return false };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

/// `bin` beside the running executable (`.exe` on Windows, where a bare
/// name never exists), else in an app bundle beside the running one: an installed layout's apps
/// (a folder of bundles, as the Runner's Applications/Makepad holds its compiled apps).
pub fn installed_binary(bin: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let mut path = dir.join(bin);
    if cfg!(windows) {
        path.set_extension("exe");
    }
    if path.exists() {
        return Some(path);
    }
    bundle_sibling(dir, bin)
}

/// `bin` as the executable of an app bundle beside the running one (a Mac's folder of installed
/// apps, as the Runner's Applications/Makepad holds its compiled builds): None elsewhere.
pub fn bundled_sibling(bin: &str) -> Option<PathBuf> {
    bundle_sibling(std::env::current_exe().ok()?.parent()?, bin)
}

/// The folder of app bundles the running executable's bundle sits in (a Mac's Applications/Makepad
/// of the Runner's compiled builds): an installed app expects its siblings compiled there. None
/// when the executable is not a bundle's (a checkout's build, the JIT).
pub fn installed_folder() -> Option<PathBuf> {
    bundle_folder(std::env::current_exe().ok()?.parent()?).map(Path::to_path_buf)
}

/// The folder holding the app bundle whose `Contents/MacOS` is `dir`.
fn bundle_folder(dir: &Path) -> Option<&Path> {
    let contents = dir.parent().filter(|_| dir.file_name().is_some_and(|n| n == "MacOS"))?;
    let bundle = contents.parent().filter(|_| contents.file_name().is_some_and(|n| n == "Contents"))?;
    bundle.parent().filter(|_| bundle.extension().is_some_and(|e| e == "app"))
}

/// `bin` as the executable of an app bundle beside the one whose `Contents/MacOS` is `dir`: a
/// compiled app's own file (a live entry's executable is a link to the JIT loader, never one).
fn bundle_sibling(dir: &Path, bin: &str) -> Option<PathBuf> {
    let folder = bundle_folder(dir)?;
    let mut bundles: Vec<PathBuf> = std::fs::read_dir(folder).ok()?.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "app")).collect();
    bundles.sort();
    bundles.into_iter().map(|b| b.join("Contents/MacOS").join(bin)).find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()))
}

/// The binary that starts `app` without compiling anything: a sibling of the
/// running executable, else the checkout's release build (`root`) under this process's
/// `CARGO_TARGET_DIR`, where a launcher whose cargo keeps that variable builds it (Code's runs).
/// A registry launch's is [`launched_binary`]. None: not built.
pub fn built_binary(app: &AppTarget, root: Option<&Path>) -> Option<PathBuf> {
    built_under(app, root, std::env::var_os("CARGO_TARGET_DIR").as_deref())
}

fn built_under(app: &AppTarget, root: Option<&Path>, target_dir: Option<&OsStr>) -> Option<PathBuf> {
    // Beside the running executable first: whatever target directory this
    // build used, its sibling binaries are right there.
    if let Some(path) = installed_binary(app.bin) {
        return Some(path);
    }
    Some(checkout_binary(app, root?, target_dir)).filter(|path| path.is_file())
}

/// The binary a registry launch of `app` ([`AppLaunch`]) starts with nothing left to compile: an
/// installed app's compiled sibling, else, from a checkout with its sources, the release build in
/// the checkout's own `target/`, which the launch's `cargo run` builds and runs (its cargo never
/// sees the launcher's `CARGO_TARGET_DIR`, [`child_env::scrub_lane`]), else the binary it starts
/// as it is ([`launch_argv`]: under `target_dir`, the launcher's `CARGO_TARGET_DIR`). A lane's
/// WM looked in its lane's target dir: it found no app built and warmed none, and its Quick Look
/// refused every app as not built, while its launches built them in the checkout's `target/`
/// (11-22). None: not built.
pub fn launched_binary(app: &AppTarget, root: Option<&Path>, target_dir: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(sibling) = bundled_sibling(app.bin) {
        return Some(sibling);
    }
    match root {
        Some(root) if has_sources(app, root) => Some(checkout_binary(app, root, None)).filter(|path| path.is_file()),
        _ => built_under(app, root, target_dir),
    }
}

/// The cargo to launch with: the one the environment names. The one running us (`CARGO`),
/// else the first on PATH (a terminal's, or the toolchain a devhub run puts there: rustup's
/// proxy refuses on a box with no default toolchain), else rustup's in `~/.cargo/bin` (only
/// where PATH has none: a Dock/GUI-launched process), else a bare `cargo`.
pub fn cargo_bin() -> PathBuf {
    cargo_in(std::env::var_os("CARGO"), std::env::var_os("PATH"), std::env::var_os("HOME"))
}

/// [`cargo_bin`] of the given `CARGO`, `PATH` and `HOME`.
fn cargo_in(cargo: Option<std::ffi::OsString>, path: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    if let Some(cargo) = cargo.filter(|c| !c.is_empty()) {
        return PathBuf::from(cargo);
    }
    let exe = format!("cargo{}", std::env::consts::EXE_SUFFIX);
    let rustup = home.filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".cargo").join("bin"));
    let path = path.unwrap_or_default();
    // (an empty PATH entry is the cwd: never a launcher's cargo)
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .chain(rustup)
        .map(|dir| dir.join(&exe))
        .find(|cargo| cargo.is_file())
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// The build of `app` in the checkout at `root`: `cargo build --release`
/// of exactly its package and binary, with the package's default features
/// (children are ALWAYS release builds, never debug). `--manifest-path`
/// keeps it independent of the cwd.
pub fn build_argv(app: &AppTarget, root: &Path) -> (PathBuf, Vec<String>) {
    build_argv_features(app, root, "")
}

/// [`build_argv`] with cargo features (`--features a,b`; empty: the package's defaults).
pub fn build_argv_features(app: &AppTarget, root: &Path, features: &str) -> (PathBuf, Vec<String>) {
    cargo_argv(app, root, features)
}

/// `cargo run` of `app` from the checkout `root` with `app_args` after `--`: cargo
/// recompiles what changed (nothing, when fresh) and then starts the app in its place
/// (Unix: the same process). How a checkout launches a hosted app: it never starts a
/// binary older than its sources. Release (the JIT tool: the `host` profile), always.
pub fn run_argv(app: &AppTarget, root: &Path, app_args: &[String]) -> (PathBuf, Vec<String>) {
    run_argv_features(app, root, "", app_args)
}

/// [`run_argv`] with cargo features. A service the WM supervises starts this way with the
/// features its deploy built (`makepad-cargo build --features <the same> <app>`), so the start
/// compiles nothing.
pub fn run_argv_features(app: &AppTarget, root: &Path, features: &str, app_args: &[String]) -> (PathBuf, Vec<String>) {
    let (program, mut args) = cargo_argv(app, root, features);
    args[0] = "run".to_string();
    args.push("--".to_string());
    args.extend(app_args.iter().cloned());
    (program, args)
}

/// Variables that change what cargo compiles (the profile, rustc flags, the
/// build options platform/build.rs reads, values `option_env!` bakes into a
/// crate) and that a launcher's environment may carry from wherever it was
/// started (a lane shell's CARGO_INCREMENTAL=0, a packaging tool's bundle
/// name). [`cargo_env`] clears them so every launcher builds a package with
/// the user's plain `cargo run --release -p <pkg>` fingerprint: the WM, Code,
/// DECK, the deploy script and a terminal share one set of artifacts and
/// never recompile each other's.
pub const CARGO_SPLIT_ENV: &[&str] = &[
    "CARGO_INCREMENTAL",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "RUSTDOCFLAGS",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_TARGET",
    "MAKEPAD_BUILD",
    "MAKEPAD_PACKAGE_DIR",
    "MAKEPAD_BUNDLE_NAME",
    "MAKEPAD_BUNDLE_IDENTIFIER",
    "MAKEPAD_APP_ICON_32",
    "MAKEPAD_APP_ICON_64",
    "MAKEPAD_APP_ICON_128",
    "MAKEPAD_APP_ICON_256",
    "MAKEPAD_APP_ICON_512",
    "MAKEPAD_APP_ICON_1024",
];

/// The environment of every cargo a launcher starts: [`CARGO_SPLIT_ENV`] and
/// any `CARGO_PROFILE_*` override cleared (the workspace's Cargo.toml profile
/// decides) and cargo's progress as plain lines the hosts parse
/// (cargo_progress). Leaves `CARGO_TARGET_DIR` (where the binary is, see
/// `checkout_binary`) and the host's own scrub (child_env) to the host.
pub fn cargo_env(command: &mut Command) {
    for key in CARGO_SPLIT_ENV {
        command.env_remove(key);
    }
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("CARGO_PROFILE_")) {
            command.env_remove(key);
        }
    }
    command
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TERM_PROGRESS_WHEN", "always")
        .env("CARGO_TERM_PROGRESS_WIDTH", "100")
        .env("MAKEPAD_BUILD_PROGRESS_LINES", "1");
}

/// `program args` (a [`build_argv`] / [`run_argv`]) as a command in `root`
/// with [`cargo_env`]: how every launcher starts cargo.
pub fn cargo_command(program: &Path, args: &[String], root: &Path) -> Command {
    let mut command = Command::new(program);
    command.args(args).current_dir(root);
    cargo_env(&mut command);
    command
}

fn cargo_argv(app: &AppTarget, root: &Path, features: &str) -> (PathBuf, Vec<String>) {
    let manifest = root.join(app.manifest.unwrap_or("Cargo.toml"));
    let manifest = manifest.to_string_lossy();
    let mut args: Vec<String> = vec!["build".to_string()];
    match app.profile {
        "release" => args.push("--release".to_string()),
        profile => args.extend(["--profile".to_string(), profile.to_string()]),
    }
    args.extend(["--manifest-path", &manifest, "-p", app.package, "--bin", app.bin].iter().map(|arg| arg.to_string()));
    if !features.trim().is_empty() {
        args.extend(["--features".to_string(), features.trim().to_string()]);
    }
    (cargo_bin(), args)
}

// ----------------------------------------------------------------------
// Per entry, against the current checkout
// ----------------------------------------------------------------------

/// Where its binary is or will be: the checkout's release path, or an
/// installed sibling (None: none there).
pub fn binary_path(entry: &AppEntry) -> Option<PathBuf> {
    match repo_root() {
        Some(root) => Some(checkout_binary(&entry.target(), &root, std::env::var_os("CARGO_TARGET_DIR").as_deref())),
        None => installed_binary(entry.bin),
    }
}

/// Its binary exists: starting it compiles nothing.
pub fn is_built(entry: &AppEntry) -> bool {
    built_binary(&entry.target(), repo_root().as_deref()).is_some()
}

/// It can be started now: out of a checkout its crate is there (opening it
/// builds it when needed), installed its binary is.
pub fn is_available(entry: &AppEntry) -> bool {
    match repo_root() {
        Some(root) => has_sources(&entry.target(), &root),
        None => installed_binary(entry.bin).is_some(),
    }
}

/// The command that builds `entry`: `build_argv` in the checkout root with
/// the launchers' cargo environment (`cargo_command`), so a build from a tool
/// (Stage's app runs) leaves what the WM, Code and DECK find fresh. Err
/// outside a checkout, and in one cargo cannot read ([`on_disk`]).
pub fn build_command(entry: &AppEntry) -> Result<Command, String> {
    let root = repo_root().ok_or("no Makepad checkout to build in")?;
    on_disk(&root)?;
    let (program, args) = build_argv_features(&entry.target(), &root, &entry.build_features());
    Ok(cargo_command(&program, &args, &root))
}

/// Err when `root` lies in the JIT's virtual source tree (its mount table, RELAX_VFS: a
/// devhub overlay run, or a run of a git repository). The JIT process reads its files, but cargo
/// runs as a process of its own and finds only the disk, where that tree is not: under an overlay
/// an app run's build failed with "manifest path `<work>/dev/src/Cargo.toml` does not exist"
/// (11-08).
pub fn on_disk(root: &Path) -> Result<(), String> {
    match virtual_mount(root, &std::env::var("RELAX_VFS").unwrap_or_default()) {
        Some(at) => Err(format!(
            "{} is in the JIT's virtual source tree (mounted at {at}): only the JIT process reads it, so cargo finds no checkout there. \
             Build from a checkout on disk: in devhub, the lane's tree (`devhub test <lane> <package> --tree`, \
             or `[package.metadata.makepad] test-tree = \"<why>\"` in the package's Cargo.toml)",
            root.display()
        )),
        None => Ok(()),
    }
}

/// The mount of a mount table (`root\tstore\tcommit..` per line) that `path` lies in.
fn virtual_mount<'a>(path: &Path, mounts: &'a str) -> Option<&'a str> {
    mounts.lines().filter_map(|line| line.split('\t').next()).find(|at| !at.is_empty() && path.starts_with(at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_strict_json::Value;

    /// An installed app finds a compiled app in a bundle beside its own, never a live entry's
    /// link to the loader, and only from inside a bundle.
    #[cfg(unix)]
    #[test]
    fn an_installed_app_finds_its_compiled_siblings() {
        let dir = std::env::temp_dir().join(format!("app-registry-bundles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let macos = |name: &str| dir.join(format!("{name}.app/Contents/MacOS"));
        for (bundle, exe) in [("WM", "wm"), ("Terminal", "terminal")] {
            std::fs::create_dir_all(macos(bundle)).unwrap();
            std::fs::write(macos(bundle).join(exe), b"").unwrap();
        }
        std::fs::create_dir_all(macos("Notes")).unwrap();
        std::os::unix::fs::symlink(macos("WM").join("wm"), macos("Notes").join("makepad")).unwrap();
        assert_eq!(bundle_sibling(&macos("WM"), "terminal"), Some(macos("Terminal").join("terminal")), "a compiled sibling");
        assert_eq!(bundle_sibling(&macos("WM"), "makepad"), None, "a live entry's loader link is no app build");
        assert_eq!(bundle_sibling(&macos("WM"), "calculator"), None, "an app not beside it");
        assert_eq!(bundle_sibling(&dir, "terminal"), None, "outside a bundle there are no bundle siblings");
        assert_eq!(bundle_folder(&macos("WM")), Some(dir.as_path()), "an installed app's folder of bundles");
        assert_eq!(bundle_folder(&dir), None, "outside a bundle there is no folder of bundles");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_program_is_the_same_file_or_the_same_bytes() {
        let dir = std::env::temp_dir().join(format!("app-registry-program-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        std::fs::write(&a, b"program").unwrap();
        std::fs::write(&b, b"program").unwrap();
        std::fs::write(&c, b"programs").unwrap();
        assert!(same_program(&a, &a), "the same file");
        assert!(same_program(&a, &b), "a relink that changed nothing");
        assert!(!same_program(&a, &c), "a new build");
        std::fs::write(&c, b"PROGRAM").unwrap();
        assert!(!same_program(&a, &c), "a new build of the same size");
        assert!(!same_program(&a, &dir.join("gone")));
        #[cfg(target_os = "linux")]
        assert_eq!(runs_binary(std::process::id(), &std::env::current_exe().unwrap()), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A root in the JIT's virtual source tree is no checkout cargo can build in: an overlay's
    /// root, a nested repository mounted in it and any folder under them. A folder beside them
    /// is the disk's.
    #[test]
    fn a_root_in_the_jits_virtual_tree_is_no_checkout_for_cargo() {
        let mounts = "/w/dev/src\t/w/dev/stores/makepad\tab12\n/w/dev/src/apps/x\t/w/dev/stores/x\tcd34\t0+10\n";
        assert_eq!(virtual_mount(Path::new("/w/dev/src"), mounts), Some("/w/dev/src"));
        assert_eq!(virtual_mount(Path::new("/w/dev/src/apps/x/libs/y"), mounts), Some("/w/dev/src"));
        assert_eq!(virtual_mount(Path::new("/w/dev/srcs"), mounts), None, "a folder whose name starts like the root's");
        assert_eq!(virtual_mount(Path::new("/w/tree"), mounts), None);
        assert_eq!(virtual_mount(Path::new("/w/dev/src"), ""), None, "no mounts: every folder is the disk's");
    }

    /// The checkout these tests were compiled in.
    fn test_root() -> PathBuf {
        checkout_at_or_above(Path::new(env!("CARGO_MANIFEST_DIR"))).expect("tests run in a checkout")
    }

    fn runner_apps() -> Vec<Value> {
        match makepad_strict_json::parse(include_bytes!("../runner_apps.json")).expect("runner_apps.json parses") {
            Value::Arr(rows) => rows,
            _ => panic!("runner_apps.json is not an array"),
        }
    }

    fn field<'a>(row: &'a Value, key: &str) -> &'a str {
        row.get(key).and_then(Value::as_str).unwrap_or_else(|| panic!("Runner row without {key}: {row:?}"))
    }

    #[test]
    fn every_runner_app_is_in_the_registry_and_agrees_with_it() {
        for row in runner_apps() {
            let id = field(&row, "id");
            let entry = find(id).unwrap_or_else(|| panic!("the Runner's {id} is not in the registry"));
            assert_eq!(entry.package, field(&row, "package"), "{id}: package");
            assert_eq!(entry.bin, field(&row, "binary"), "{id}: binary");
            assert_eq!(field(&row, "workspace"), format!("makepad/{}", entry.dir), "{id}: dir");
            let features: Vec<&str> = match row.get("features") {
                Some(Value::Arr(items)) => items.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            assert_eq!(
                entry.features,
                features.as_slice(),
                "{id}: features differ from the Runner's (order included: a drift alarm)"
            );
            assert_eq!(entry.o3_expected_fns, row.get("o3_expected_fns").and_then(Value::as_u64), "{id}: o3_expected_fns differs from the Runner's");
            // `android`: its sources pass the Android check, so the Runner's phone APK packs it
            // and the phone WM offers it, which only a window the WM hosts can be
            if row.get("android").and_then(Value::as_bool) == Some(true) {
                assert!(entry.wm_launchable, "{id}: an app the phone APK packs must be launchable by the WM");
            }
        }
    }

    /// Where a manifest's tables start: `(header, lines until the next)`.
    fn tables(manifest: &str) -> Vec<(&str, Vec<&str>)> {
        let mut out: Vec<(&str, Vec<&str>)> = vec![("", Vec::new())];
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('[') {
                out.push((line, Vec::new()));
            } else {
                out.last_mut().unwrap().1.push(line);
            }
        }
        out
    }

    /// `key = "value"` in a table's lines.
    fn value<'a>(lines: &[&'a str], key: &str) -> Option<&'a str> {
        lines.iter().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"'))
        })
    }

    #[test]
    fn every_app_names_a_real_package_and_binary() {
        let root = test_root();
        for entry in apps() {
            let target = entry.target();
            let manifest = root.join(package_manifest(&target));
            if !manifest.is_file() {
                // Optional repositories and absent apps.
                assert!(!has_sources(&target, &root), "{} claims to be available", entry.id);
                continue;
            }
            assert!(has_sources(&target, &root), "{} should be available", entry.id);
            let text = std::fs::read_to_string(&manifest).unwrap();
            let tables = tables(&text);
            let package = tables.iter().find(|(h, _)| *h == "[package]").and_then(|(_, l)| value(l, "name"));
            assert_eq!(package, Some(entry.package), "{}: wrong package", entry.id);
            // A named [[bin]], an auto-discovered src/bin/<bin>.rs, or the
            // package's own src/main.rs when no [[bin]] claims that path.
            let bins: Vec<&Vec<&str>> = tables.iter().filter(|(h, _)| *h == "[[bin]]").map(|(_, l)| l).collect();
            let dir = manifest.parent().unwrap();
            let main_claimed = bins.iter().any(|l| value(l, "path") == Some("src/main.rs"));
            let builds = bins.iter().any(|l| value(l, "name") == Some(entry.bin))
                || dir.join("src/bin").join(format!("{}.rs", entry.bin)).is_file()
                || (entry.bin == entry.package && dir.join("src/main.rs").is_file() && !main_claimed);
            assert!(builds, "{}: {} builds no binary {}", entry.id, entry.package, entry.bin);
        }
    }

    #[test]
    fn file_viewers_launch_by_id_and_fabric_is_absent() {
        for id in ["video", "image", "pdf"] {
            let viewer = find(id).expect(id);
            assert!(!viewer.menu_visible && viewer.wm_launchable, "{id}");
            assert_eq!(viewer.policy, LaunchPolicy::AlwaysNew, "{id}");
        }
        assert!(!apps().iter().any(|e| !e.local && e.id == "fabric"));
        assert!(!runner_apps().iter().any(|row| field(row, "id") == "fabric"));
    }

    #[test]
    fn ids_bins_and_menu_rows_are_consistent() {
        let mut ids: Vec<&str> = apps().iter().map(|e| e.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), apps().len(), "duplicate ids");
        let first_hidden = apps().iter().position(|e| !e.menu_visible).unwrap_or(apps().len());
        assert!(apps()[first_hidden..].iter().all(|e| !e.menu_visible), "a menu row after a hidden app");
        assert_eq!(find("terminal").unwrap().policy, LaunchPolicy::AlwaysNew);
        assert_eq!(find_by_bin("makepad-app-mixer").unwrap().id, "mixer");
        assert!(find("nonesuch").is_none() && find_by_bin("nonesuch").is_none());
        let stage = find("stage").unwrap();
        assert!(stage.menu_visible && stage.wm_launchable);
        let amp = find("amp").unwrap();
        assert!(amp.menu_visible && amp.wm_launchable);
        assert_eq!(find_by_bin("makepad-app-amp").unwrap().id, "amp");
        // The commercial repository's apps sit in its checkout inside Makepad, the open apps
        // repository's in its own.
        for id in ["scope", "stage", "sandbox"] {
            assert!(find(id).unwrap().target().dir.starts_with("apps/commercial/"), "{id}");
        }
        for id in ["synth", "fab", "dso", "story", "terminal", "code", "score", "calculator"] {
            assert!(find(id).unwrap().target().dir.starts_with("apps/apps/"), "{id}");
        }
        // A row builds its binary with `--no-default-features` and its features: the features its
        // `[[bin]]` requires are among them, or no launcher can build it (Stage's `stage`).
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for e in apps() {
            let t = e.target();
            let Ok(manifest) = std::fs::read_to_string(root.join(t.dir).join("Cargo.toml")) else { continue };
            for bin in manifest.split("[[bin]]").skip(1).map(|b| b.split("\n[").next().unwrap_or(b)) {
                if !bin.lines().any(|l| l.replace(' ', "") == format!("name=\"{}\"", t.bin)) { continue; }
                let required = bin.lines().find_map(|l| l.trim().strip_prefix("required-features")).unwrap_or("");
                for f in required.split('"').skip(1).step_by(2) {
                    assert!(e.features.contains(&f), "{}: its binary {} requires the feature {f}", e.id, t.bin);
                }
            }
        }
    }

    #[test]
    fn an_absent_private_checkout_is_not_available() {
        let root = std::env::temp_dir().join(format!("app-registry-absent-{}", std::process::id()));
        assert!(!has_sources(&find("stage").unwrap().target(), &root));
        assert!(!has_sources(&find("scope").unwrap().target(), &root));
    }

    /// A launcher builds with the cargo its environment names: a devhub run's toolchain on
    /// PATH, not rustup's proxy in `~/.cargo/bin`, which refuses on a box with no default
    /// toolchain (11-13: no hosted app of a WM started on a node ever built).
    #[test]
    fn the_cargo_is_cargo_then_path_then_rustups() {
        let dir = std::env::temp_dir().join(format!("app-registry-cargo-{}", std::process::id()));
        let exe = format!("cargo{}", std::env::consts::EXE_SUFFIX);
        let (toolchain, home) = (dir.join("toolchain"), dir.join("home"));
        let rustup = home.join(".cargo").join("bin");
        for bin in [&toolchain, &rustup] {
            std::fs::create_dir_all(bin).unwrap();
            std::fs::write(bin.join(&exe), b"").unwrap();
        }
        let os = |p: &Path| Some(p.as_os_str().to_os_string());
        let path = std::env::join_paths([dir.join("empty"), toolchain.clone()]).unwrap();
        assert_eq!(cargo_in(None, Some(path.clone()), os(&home)), toolchain.join(&exe), "PATH's cargo goes ahead of ~/.cargo/bin");
        assert_eq!(cargo_in(os(Path::new("/given/cargo")), Some(path), os(&home)), PathBuf::from("/given/cargo"), "CARGO goes first");
        assert_eq!(cargo_in(None, os(&dir.join("empty")), os(&home)), rustup.join(&exe), "~/.cargo/bin only where PATH has no cargo");
        assert_eq!(cargo_in(Some("".into()), None, None), PathBuf::from("cargo"), "nothing named: a bare cargo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cargo_build_is_a_release_build_of_exactly_the_binary() {
        let root = PathBuf::from("/checkout");
        let (program, args) = cargo_argv(&find("route").unwrap().target(), &root, "");
        assert!(program.to_string_lossy().ends_with("cargo"), "{program:?}");
        let manifest = root.join("Cargo.toml").to_string_lossy().into_owned();
        assert_eq!(
            args,
            ["build", "--release", "--manifest-path", manifest.as_str(), "-p", "makepad-app-route", "--bin", "makepad-app-route"]
        );
        let own = AppTarget { manifest: Some("apps/x/Cargo.toml"), ..find("notes").unwrap().target() };
        let (_, args) = cargo_argv(&own, &root, "");
        assert_eq!(args[3], root.join("apps/x/Cargo.toml").to_string_lossy());
    }

    /// A service the WM runs with features (the AI Hub: `node`) is built by the deploy with the
    /// same list, so `cargo run` of it is a no-op: the two commands differ only in the verb.
    #[test]
    fn a_feature_run_and_the_deploys_feature_build_share_every_input() {
        let root = Path::new("/checkout");
        let hub = find("aihub").unwrap().target();
        let (_, build) = build_argv_features(&hub, root, "node");
        let (_, run) = run_argv_features(&hub, root, "node", &[]);
        assert_eq!(build[0], "build");
        assert_eq!(run[0], "run");
        assert_eq!(build[1..], run[1..run.len() - 1]);
        assert_eq!(&build[build.len() - 2..], ["--features", "node"]);
        assert_eq!(run.last().map(String::as_str), Some("--"));
        // no features: the package's defaults, as every launcher builds
        let (_, plain) = build_argv_features(&hub, root, "");
        assert!(!plain.iter().any(|a| a == "--features"));
    }

    /// Every launcher's cargo builds with the workspace profile and no
    /// inherited flags: a lane's CARGO_INCREMENTAL=0, RUSTFLAGS, a profile
    /// override or a packaging tool's MAKEPAD_BUILD would each give the same
    /// package another fingerprint and recompile it for the next launcher.
    #[test]
    fn every_launcher_builds_with_the_same_cargo_environment() {
        let root = Path::new("/checkout");
        let (program, args) = build_argv(&MAKEPAD_RUN, root);
        let command = cargo_command(&program, &args, root);
        let envs: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
            .collect();
        for key in CARGO_SPLIT_ENV {
            assert!(envs.contains(&(key.to_string(), None)), "{key} passes to cargo");
        }
        assert!(!envs.iter().any(|(k, _)| k == "MAKEPAD"), "the runtime MAKEPAD is not a build input");
        assert!(!envs.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"), "the target dir stays the launcher's");
        assert_eq!(command.get_current_dir(), Some(root));
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..3], ["build", "--profile", "host"], "the JIT tool builds with the host profile");
    }

    /// From a checkout an app starts as `cargo run --release` of exactly its binary, the
    /// app's own arguments after `--`: cargo compiles what changed, then runs it.
    #[test]
    fn a_checkout_launch_is_a_release_cargo_run_with_the_apps_arguments() {
        let root = PathBuf::from("/checkout");
        let app_args = vec!["--stdin-loop".to_string(), "--demo".to_string()];
        let (program, args) = run_argv(&find("route").unwrap().target(), &root, &app_args);
        assert!(program.to_string_lossy().ends_with("cargo"), "{program:?}");
        let manifest = root.join("Cargo.toml").to_string_lossy().into_owned();
        assert_eq!(
            args,
            ["run", "--release", "--manifest-path", manifest.as_str(), "-p", "makepad-app-route", "--bin", "makepad-app-route", "--", "--stdin-loop", "--demo"]
        );
    }

    #[test]
    fn binary_paths_follow_the_workspace_and_target_dir() {
        let root = Path::new("/checkout");
        let notes = find("notes").unwrap().target();
        let exe = |p: &str| if cfg!(windows) { format!("{p}.exe") } else { p.to_string() };
        assert_eq!(checkout_binary(&notes, root, None), PathBuf::from(exe("/checkout/target/release/makepad-app-notes")));
        assert_eq!(checkout_binary(&notes, root, Some("/t".as_ref())), PathBuf::from(exe("/t/release/makepad-app-notes")));
        let own = AppTarget { manifest: Some("apps/x/Cargo.toml"), ..notes };
        assert_eq!(checkout_binary(&own, root, None), PathBuf::from(exe("/checkout/apps/x/target/release/makepad-app-notes")));
    }
}
