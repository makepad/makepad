//! Client processes and the app-launching model, behavior read from
//! omarchy's source:
//!
//! - the terminal is ALWAYS a fresh instance, opened in the cwd of the
//!   focused terminal (omarchy-launch-terminal + omarchy-cmd-terminal-cwd;
//!   our children report pwd over OSC 7 -> Layer B custom message),
//! - other apps use launch-or-focus: `\b<pattern>\b` case-insensitive
//!   against window class OR title focuses an existing window, else spawns
//!   (bin/omarchy-launch-or-focus).
//!
//! On Linux, each app asks the WM socket for its window. Its pid identifies the
//! launch slot on the hub. Elsewhere, apps connect to the hub as `--stdin-loop`
//! children using `STUDIO_HOST` and `STUDIO_BUILD`.
//!
//! **wm compiles nothing behind the person's back.** A child is always an
//! existing binary: out of a checkout the release binary
//! cargo built, else the sibling of an installed wm. The warm pool, the
//! AI pane at startup and previews start only apps that are built and up
//! to date, so no build of wm's own ever holds cargo's lock. The person
//! OPENING an app (a click, F10 for the pane) builds it when it is missing
//! or out of date: one hidden `cargo build`, its crate count on the tile,
//! and the app starts in that tile when the build is done.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use crate::host;

use makepad_widgets::makepad_platform::thread::{SignalToUI, TaskPool, ThreadSpawner, ThreadOptions};

use makepad_app_host::ClientId;
use makepad_app_registry::{AppEntry, AppLaunch, BuildPolicy, ChildMode, LaunchEvent, LaunchKind, ProcessOutput, Runner};
use makepad_app_registry::machine::{Launcher, LAUNCHED_BY_ENV};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchPolicy {
    /// Every invocation spawns a new instance (the terminal, viewers).
    AlwaysNew,
    /// Focus a running instance of this app if one exists, else spawn.
    OrFocus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppDef {
    /// Registry id, also the launch-or-focus window pattern.
    pub id: String,
    /// The name a human reads in the menu.
    pub label: String,
    /// Binary name, for the installed (no checkout) fallback.
    pub bin: String,
    /// Cargo package name — what `cargo build -p` gets.
    pub package: String,
    /// Package directory relative to the checkout root.
    pub dir: String,
    /// A crate outside the root workspace (its own workspace root) needs
    /// its manifest named explicitly; relative to the checkout root.
    pub manifest: Option<String>,
    /// WM arguments appended after the registry defaults.
    pub args: Vec<String>,
    pub policy: LaunchPolicy,
}

impl AppDef {
    fn app(
        id: &str,
        label: &str,
        package: &str,
        dir: &str,
        bin: &str,
        policy: LaunchPolicy,
    ) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            bin: bin.to_string(),
            package: package.to_string(),
            dir: dir.to_string(),
            manifest: None,
            args: Vec::new(),
            policy,
        }
    }

    /// Its build/run identity, for the shared registry's checkout helpers.
    pub fn target(&self) -> makepad_app_registry::AppTarget<'_> {
        makepad_app_registry::AppTarget {
            id: &self.id,
            package: &self.package,
            dir: &self.dir,
            bin: &self.bin,
            manifest: self.manifest.as_deref(),
            profile: "release",
        }
    }

    /// Its binary exists: starting it runs it, no compile.
    pub fn is_built(&self) -> bool {
        built_binary(self, repo_root().as_deref()).is_some()
    }

    /// When its binary was built (None: not built).
    pub fn built_at(&self) -> Option<std::time::SystemTime> {
        std::fs::metadata(built_binary(self, repo_root().as_deref())?).and_then(|m| m.modified()).ok()
    }

    /// Its binary exists and is up to date: out of a checkout, newer than
    /// every source file cargo's dep-info lists for it; an installed binary
    /// is what it is. Stats every source of the app (a thousand files or
    /// so): asked on an open and before a warm spawn, never per frame.
    pub fn is_current(&self) -> bool {
        let root = repo_root();
        match built_binary(self, root.as_deref()) {
            Some(binary) if root.is_some() => binary_is_current(&binary),
            Some(_) => true,
            None => false,
        }
    }

    /// The arguments of a launch as a domain, in [`AppLaunch`]'s order: the registry's, the WM's
    /// own, then the launch's `extra`.
    pub fn domain_args(&self, extra: &[String]) -> Vec<String> {
        let registry = makepad_app_registry::find(&self.id).map_or(&[][..], |entry| entry.args);
        registry.iter().map(|arg| arg.to_string()).chain(self.args.iter().chain(extra).cloned()).collect()
    }

    /// True when this app can actually be started right now — the honest
    /// filter behind the menu (no row that cannot run). Out of a checkout
    /// that includes a deck app that is not built yet: opening it builds it.
    pub fn is_available(&self) -> bool {
        match repo_root() {
            // An image may mount an app elsewhere than its checkout folder.
            #[cfg(makepad_os)]
            Some(root) => makepad_app_registry::find(&self.id).is_some_and(|entry| in_image(entry, &root)),
            #[cfg(not(makepad_os))]
            Some(root) => makepad_app_registry::has_sources(&self.target(), &root),
            None => resolve_bin(&self.bin).is_some(),
        }
    }
}

/// A shared registry entry as the WM launches it: its launch model plus the
/// WM's own runtime defaults on top.
fn registry_app(entry: &AppEntry) -> AppDef {
    let policy = match entry.policy {
        makepad_app_registry::LaunchPolicy::AlwaysNew => LaunchPolicy::AlwaysNew,
        makepad_app_registry::LaunchPolicy::OrFocus => LaunchPolicy::OrFocus,
    };
    let mut app = AppDef::app(
        entry.id,
        entry.label,
        entry.package,
        entry.dir,
        entry.bin,
        policy,
    );
    app.manifest = entry.manifest.map(str::to_string);
    match entry.id {
        // Recording default: the menu opens the demo VFS, unless the
        // person explicitly asks to browse the real disk.
        "files" if std::env::var("MAKEPAD_WM_FILES_REAL").is_err() => {
            app.args.push("--demo".to_string());
        }
        "fab" => {
            // Children run from the checkout; use the built-in demo house
            // when the converted model is not there.
            let house = "local/fab/models/woodside.glb";
            if repo_root().map(|r| r.join(house).exists()).unwrap_or(false) {
                app.args.push("--open".to_string());
                app.args.push(house.to_string());
            }
        }
        _ => {}
    }
    app
}

/// The registry id of the supervised service the WM keeps (the node's AI Hub, `hub_app.rs`): the
/// launcher offers it (starting it again after its Quit), the dock never shows it.
pub const HUB_SERVICE_APP: &str = "aihub";
/// The registry id of the node's devhub, the other supervised service (`devhub_link.rs`): tray
/// only (no launcher row, no dock item); its off slot in the tray area starts it after its Quit.
pub const DEVHUB_SERVICE_APP: &str = "devhub";

/// Whether a source image mounted at `root` holds `entry`: at its checkout folder, or where the
/// image's catalog mounts it (the scope's app comes in the commercial pack). Its manifest alone
/// does not say so: an image packs the workspace's manifests whole, for cargo's resolution.
#[cfg(any(makepad_os, test))]
fn in_image(entry: &AppEntry, root: &Path) -> bool {
    let has_code = |manifest: &str| root.join(manifest).with_file_name("src").is_dir();
    has_code(&makepad_app_registry::package_manifest(&entry.target()))
        || makepad_os_abi::jit_prewarm::find_prewarm_app(entry.package)
            .and_then(|spec| spec.manifest_path.strip_prefix("/src/"))
            .is_some_and(has_code)
}

#[cfg(any(makepad_os, test))]
fn image_clients(entries: &[AppEntry], root: &Path) -> Vec<AppEntry> {
    entries.iter()
        .filter(|entry| entry.wm_launchable && in_image(entry, root))
        .copied()
        .collect()
}

/// Domain hosting treats registry apps as linked. MakepadOS can start only the
/// packages in its mounted source image. Check once for both menus and id lookups.
fn client_entries() -> impl Iterator<Item = &'static AppEntry> {
    #[cfg(makepad_os)]
    {
        static IMAGE: OnceLock<Vec<AppEntry>> = OnceLock::new();
        IMAGE.get_or_init(|| {
            let root = repo_root().unwrap_or_else(|| PathBuf::from("/src"));
            image_clients(makepad_app_registry::apps(), &root)
        }).iter()
    }
    #[cfg(not(makepad_os))]
    makepad_app_registry::apps().iter().filter(|entry| entry.wm_launchable)
}

/// The curated applications, in menu order: the menu rows of the shared
/// registry (`libs/app_registry/apps.json`). Every one of these is a real
/// window we host; servers and headless tools are deliberately absent.
fn curated() -> Vec<AppDef> {
    client_entries()
        .filter(|entry| entry.menu_visible)
        .map(registry_app)
        .collect()
}

/// One `name = "..."` value out of a Cargo.toml `[package]` table.
#[cfg(test)]
fn manifest_value(manifest: &str, key: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        return Some(v.trim().trim_matches('"').to_string());
    }
    None
}

/// The app registry: the applications this WM is built around, in menu
/// order. Curated on purpose — every row is one we run and verify, not a
/// scan of whatever the workspace happens to contain.
pub fn registry() -> &'static [AppDef] {
    static REGISTRY: OnceLock<Vec<AppDef>> = OnceLock::new();
    REGISTRY.get_or_init(curated)
}

/// Resolve an app id for LAUNCHING: the curated menu first, then hidden
/// test-only entries (protocol/pacing rigs via MAKEPAD_WM_TEST_APP) that never
/// appear in a menu.
pub fn find_app(id: &str) -> Option<AppDef> {
    if let Some(app) = registry().iter().find(|a| a.id == id) {
        return Some(app.clone());
    }
    // A binary name (`makepad-app-terminal`, as a standalone app's sibling
    // spawn or a process list names it) resolves to its curated entry too.
    if let Some(app) = registry().iter().find(|a| a.bin == id) {
        return Some(app.clone());
    }
    // The hidden entries, by id only: the file viewers (previews, Open
    // With), the pacing/protocol rigs (splash, counter) and the assistant,
    // which the WM seats in the pane slot through its own path, never
    // `launch_app` (AlwaysNew keeps launch-or-focus from "focusing" a
    // pane). Runner-only entries are not WM clients.
    client_entries()
        .find(|entry| !entry.menu_visible && entry.id == id)
        .map(registry_app)
}

/// `bin/omarchy-launch-or-focus`'s window test, verbatim:
/// `test("\\b" + pattern + "\\b"; "i")` — a case-insensitive WHOLE-WORD
/// match, where a word boundary is any non-alphanumeric/underscore.
pub fn word_match(haystack: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let hay = haystack.to_lowercase();
    let pat = pattern.to_lowercase();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let bytes: Vec<char> = hay.chars().collect();
    let needle: Vec<char> = pat.chars().collect();
    if needle.len() > bytes.len() {
        return false;
    }
    for start in 0..=bytes.len() - needle.len() {
        if bytes[start..start + needle.len()] != needle[..] {
            continue;
        }
        let before_ok = start == 0 || !word(bytes[start - 1]);
        let end = start + needle.len();
        let after_ok = end == bytes.len() || !word(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// `sheet` with the own artwork (`<dir>/resources/icon.svg`) of every registry app the
/// style has no bundled icon for (Stage, an app added later): the dock, the taskbars and
/// the launcher draw the app's icon, not the generic one. Children get it with the sheet.
#[cfg_attr(target_arch = "wasm32", allow(unused_mut))] // the web has no registry dirs to read artwork from
pub fn with_app_artwork(mut sheet: makepad_widgets::desktop_style::StyleSheet) -> makepad_widgets::desktop_style::StyleSheet {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(root) = repo_root() {
        for app in registry() {
            let name = makepad_widgets::app_icon::canonical_name(&app.id);
            if sheet.icons.iter().any(|a| a.name == name) {
                continue;
            }
            if let Ok(svg) = std::fs::read_to_string(root.join(&app.dir).join("resources/icon.svg")) {
                sheet.icons.push(makepad_widgets::app_icon::IconAsset { name: name.into(), svg });
            }
        }
    }
    sheet
}

/// The checkout root (`makepad_app_registry::repo_root`: `MAKEPAD_WM_ROOT`,
/// else the checkout above the
/// running exe or at/above the cwd). The WM and Stage share this answer.
pub fn repo_root() -> Option<PathBuf> {
    makepad_app_registry::repo_root()
}

/// The binary that starts `app` without compiling anything: what the WM's launch of it
/// ([`makepad_app_registry::launched_binary`]: an installed sibling, or the release build in
/// the checkout's own target/, which that launch's cargo builds) starts. None: not built.
pub fn built_binary(app: &AppDef, root: Option<&Path>) -> Option<PathBuf> {
    makepad_app_registry::launched_binary(&app.target(), root, std::env::var_os("CARGO_TARGET_DIR").as_deref())
}

/// Newer than every file in the dep-info cargo writes beside it
/// (`target/release/<bin>.d`: "<binary>: <source> <source> …", spaces in
/// paths escaped as `\ `). No dep-info, or a source gone or newer: stale.
fn binary_is_current(binary: &Path) -> bool {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let (Some(built), Ok(deps)) = (modified(binary), std::fs::read_to_string(binary.with_extension("d"))) else {
        return false;
    };
    let Some((_, sources)) = deps.lines().next().and_then(|line| line.split_once(": ")) else {
        return false;
    };
    let current = dep_info_paths(sources).all(|source| modified(Path::new(&source)).is_some_and(|at| at <= built));
    current
}

/// The paths of a dep-info rule's right-hand side.
fn dep_info_paths(sources: &str) -> impl Iterator<Item = String> + '_ {
    let mut rest = sources.trim();
    std::iter::from_fn(move || {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let bytes = rest.as_bytes();
        let end = (0..bytes.len()).find(|&i| bytes[i] == b' ' && (i == 0 || bytes[i - 1] != b'\\')).unwrap_or(bytes.len());
        let path = rest[..end].replace("\\ ", " ");
        rest = &rest[end..];
        Some(path)
    })
}

/// Resolve a sibling binary of the running wm executable (`.exe` on
/// Windows, where a bare name never exists).
pub fn resolve_bin(bin: &str) -> Option<PathBuf> {
    {
        makepad_app_registry::installed_binary(bin)
    }
}


// ======================================================================
// The warm-instance pool
// ======================================================================

/// How many DORMANT instances of an app the pool keeps standing by, so a
/// new window is a swap instead of a launch. The user's sizing: terminals
/// get two (people burst-open them), the rest one each. An app that is not
/// in this table is never pre-spawned.
///
/// This is the whole registry of warmable apps — `is_warm_app` and the
/// startup top-up both read it, so adding an app here is the only edit an
/// app needs to join the pool.
pub const WARM_CAPACITY: &[(&str, usize)] = &[
    ("terminal", 2),
    ("browser", 1),
    ("files", 1),
    ("task", 1),
];

/// The env a warm instance is spawned with. `makepad_wm_api::warm_start()` reads
/// exactly this: the app boots its window and draws once, then IDLES — no
/// samplers, no refresh timers, no polling — until `WmEvent::Adopted`
/// arrives. Without it a cached task manager would sit there sampling
/// every process on the machine for nothing.
pub const WARM_ENV: (&str, &str) = ("MAKEPAD_WM_WARM_START", "1");

/// Crash budget: this many UNEXPECTED warm deaths per app inside
/// `WARM_CRASH_WINDOW`, after which the pool gives that app up quietly and
/// every launch takes the cold path (which always works). Adoption
/// replacements are NOT crashes and are never capped — capping those would
/// switch the pool off for anyone who opens four terminals in a minute,
/// which is exactly who it exists for.
pub const WARM_CRASH_LIMIT: usize = 3;
pub const WARM_CRASH_WINDOW: f64 = 60.0;

/// What the WM knows about one pooled instance right now, handed to
/// `WarmPool::adopt` so the pool itself stays free of WM state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmStatus {
    pub client: ClientId,
    /// Still in the client table: the process has not been reaped.
    pub alive: bool,
    /// Connected to the hub AND past `CreateWindow` — it has a framebuffer
    /// and a drawn frame, so a tile can show it this instant. A warm
    /// instance that is still building (or still starting) is not one.
    pub connected: bool,
}

/// The pool: per app, the ids of the instances standing by.
///
/// Deliberately a plain state machine over ids — no processes, no cx, no
/// layout — so the rules that matter (adopt clears and tops back up, a
/// dead instance falls back to a cold spawn, a cwd override skips the pool,
/// MAKEPAD_WM_NO_WARM turns it off, crash loops give up) are unit-testable
/// without a running window manager.
#[derive(Debug)]
pub struct WarmPool {
    enabled: bool,
    /// Appearance in which browser pages were warmed. A loaded page may
    /// choose its theme only once, so a media-query update is not sufficient.
    browser_dark: Option<bool>,
    /// app id -> the warm clients of that app, oldest first.
    ready: HashMap<String, Vec<ClientId>>,
    /// app id -> when (platform seconds) its warm instances died unexpectedly, newest last.
    crashes: HashMap<String, Vec<f64>>,
    /// app id -> the build time of a binary found out of date: not warmed
    /// (warming never compiles) until a new build replaces it.
    stale: HashMap<String, std::time::SystemTime>,
}

impl Default for WarmPool {
    /// Before the build is read: the platform's capability alone. The
    /// startup replaces it with `from_env(App::processes())`.
    fn default() -> Self {
        Self::from_env(host::processes_available())
    }
}

/// MAKEPAD_WM_NO_WARM disables the pool entirely. An empty or `0` value is not a
/// request — `MAKEPAD_WM_NO_WARM=` in a stale profile should not silently cost
/// everyone the feature.
pub fn warm_enabled(no_warm: Option<&str>) -> bool {
    match no_warm {
        None => true,
        Some(v) => matches!(v.trim(), "" | "0"),
    }
}

impl WarmPool {
    /// `processes` is the host's answer (`App::processes`): a build without
    /// processes has nothing to keep warm.
    pub fn from_env(processes: bool) -> Self {
        Self::new(processes && warm_enabled(std::env::var("MAKEPAD_WM_NO_WARM").ok().as_deref()))
    }

    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            browser_dark: None,
            ready: HashMap::new(),
            crashes: HashMap::new(),
            stale: HashMap::new(),
        }
    }

    /// `app` may be warmed: built and up to date. An out-of-date binary is
    /// remembered, so the check (a stat of every source) runs once per
    /// build, not on every tick that tops the pool up.
    pub fn warmable(&mut self, app: &AppDef) -> bool {
        let Some(at) = app.built_at() else { return false };
        if self.known_stale(app) {
            return false;
        }
        if app.is_current() {
            return true;
        }
        self.stale.insert(app.id.clone(), at);
        false
    }

    /// Found out of date before, and not rebuilt since.
    pub fn known_stale(&self, app: &AppDef) -> bool {
        app.built_at().is_some_and(|at| self.stale.get(&app.id) == Some(&at))
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// How many instances of this app the pool wants standing by; 0 for an
    /// app that is not pooled at all.
    pub fn capacity(app: &str) -> usize {
        WARM_CAPACITY
            .iter()
            .find(|(id, _)| *id == app)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    pub fn is_warm_app(app: &str) -> bool {
        Self::capacity(app) > 0
    }

    /// How many instances of this app are currently held.
    pub fn held(&self, app: &str) -> usize {
        self.ready.get(app).map(|v| v.len()).unwrap_or(0)
    }

    /// Retire only unused browsers on a light/dark change. Removing them
    /// from the adoption pool is immediate; the host closes their processes
    /// and refills after they exit. Deliberate retirement is not a crash.
    /// The dark/light the WM gives browsers and apps (None before the first).
    pub fn browser_appearance(&self) -> Option<bool> {
        self.browser_dark
    }
    pub fn set_browser_appearance(&mut self, dark: bool) -> Vec<ClientId> {
        let previous = self.browser_dark.replace(dark);
        if previous.is_some_and(|previous| previous != dark) {
            self.ready.remove("browser").unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    /// Every warm client, whatever the app — the shutdown / close-all
    /// paths walk this so no pooled process is ever left behind.
    /// No standby instance at all.
    pub fn is_empty(&self) -> bool {
        self.ready.values().all(|v| v.is_empty())
    }

    pub fn clients(&self) -> Vec<ClientId> {
        let mut all: Vec<ClientId> = self.ready.values().flatten().copied().collect();
        all.sort_unstable();
        all
    }

    pub fn holds(&self, client: ClientId) -> bool {
        self.ready.values().any(|v| v.contains(&client))
    }

    /// True while this app is under capacity and inside its crash budget:
    /// the WM may spawn one more standby instance now.
    pub fn wants(&self, app: &str, now: f64) -> bool {
        self.enabled
            && self.held(app) < Self::capacity(app)
            && self.recent_crashes(app, now) < WARM_CRASH_LIMIT
    }

    /// The next app that is short an instance, in table order — the tick
    /// tops the pool up ONE spawn at a time. Only an app that is `built`
    /// (and not known out of date): warming never compiles, an app that is
    /// not built stays cold until the person opens it.
    pub fn next_missing(&self, now: f64, built: impl Fn(&str) -> bool) -> Option<String> {
        WARM_CAPACITY
            .iter()
            .map(|(app, _)| *app)
            .find(|app| self.wants(app, now) && built(app))
            .map(str::to_string)
    }

    /// A standby instance was spawned for `app`.
    pub fn note_spawned(&mut self, app: &str, client: ClientId) {
        self.ready.entry(app.to_string()).or_default().push(client);
    }

    /// A warm instance died on its own. Counted against the crash budget;
    /// a DELIBERATE close (WM shutdown, close-all) calls `forget` instead.
    pub fn note_crash(&mut self, app: &str, now: f64) {
        self.crashes.entry(app.to_string()).or_default().push(now);
    }

    fn recent_crashes(&self, app: &str, now: f64) -> usize {
        self.crashes
            .get(app)
            .map(|v| {
                v.iter()
                    .filter(|t| now - **t < WARM_CRASH_WINDOW)
                    .count()
            })
            .unwrap_or(0)
    }

    /// Drop a client from the pool however it left (died, was closed with
    /// everything else). Returns the app it was standing by for, which is
    /// the app the caller then tops back up.
    pub fn forget(&mut self, client: ClientId) -> Option<String> {
        let mut which = None;
        for (app, ids) in self.ready.iter_mut() {
            if let Some(pos) = ids.iter().position(|c| *c == client) {
                ids.remove(pos);
                which = Some(app.clone());
                break;
            }
        }
        which
    }

    /// THE decision, for one launch of `app`.
    ///
    /// `Some(client)` = adopt that instance into a real tile (it leaves the
    /// pool; the caller tops the app back up immediately). `None` = spawn
    /// cold exactly as before. Dead entries are pruned on the way past, so
    /// a crashed instance both falls back cleanly AND frees its slot for
    /// the next respawn.
    ///
    /// THE CWD CARVE-OUT (omarchy's rule, `omarchy-cmd-terminal-cwd`): a
    /// new terminal opens in the FOCUSED terminal's directory. A warm
    /// terminal's shell started long ago, in the default directory — it
    /// cannot be moved after the fact without lying about where it is — so
    /// when a cwd is being inherited the pool stands aside and the launch
    /// goes cold. Correct beats instant; the instant path is what you get
    /// from the desktop, the bar and any non-terminal focus.
    pub fn adopt(
        &mut self,
        app: &str,
        cwd_override: bool,
        status: &[WarmStatus],
    ) -> Option<ClientId> {
        if !self.enabled {
            return None;
        }
        let ids = self.ready.get_mut(app)?;
        ids.retain(|id| {
            status
                .iter()
                .any(|s| s.client == *id && s.alive)
        });
        if cwd_override {
            return None;
        }
        let pos = ids.iter().position(|id| {
            status
                .iter()
                .any(|s| s.client == *id && s.connected)
        })?;
        Some(ids.remove(pos))
    }
}

/// Whether the WM's shutdown asks an app to close (`CloseRequested`, then the protocol's Kill):
/// every app when the WM closes them; when it leaves them waiting (`adopt::leaves_apps`), only the
/// WM's own: a warm standby instance (`warm`) or the AI pane's child (`pane`), never the person's,
/// which its next WM starts again as it needs. (A pane's child left waiting came back to the next
/// WM as an app of its own beside that WM's own pane, and took the keyboard, 11-22.)
pub fn closes_at_shutdown(leave: bool, warm: bool, pane: bool) -> bool {
    !leave || warm || pane
}

pub struct ClientSlot {
    #[allow(dead_code)]
    pub id: ClientId,
    /// Registry id of the app this client runs.
    pub app: String,
    pub title: String,
    /// The app's own background (a module's `theme.color_bg_app`): what
    /// the host clears the app's texture to, as the app's own window would.
    pub ground: Option<makepad_widgets::Vec4f>,
    pub child: Option<Child>,
    task_pool: Option<TaskPool>,
    pub sender: Option<Sender<makepad_app_host::hub::WebSocketOut>>,
    pub input_peer: Option<makepad_app_host::hub::InputPeer>,
    pub socket: Option<u64>,
    /// The child's main window id in the studio protocol (0 until
    /// CreateWindow says otherwise).
    pub window_id: usize,
    /// CreateWindow arrived: the child is ready for a swapchain.
    pub ready: bool,
    /// Launch is still compiling or waiting for the app's first frame (not a JIT load screen).
    pub starting: bool,
    /// The app's own first frame reached the WM: `HostedAppFrame`, or the first frame of a
    /// client not run under the JIT.
    pub app_drawn: bool,
    /// Working directory reported by the child (terminals, via OSC 7).
    pub pwd: Option<PathBuf>,
    /// Opened as a Quick-Look preview: a centered float that Escape or
    /// Space dismisses.
    pub is_preview: bool,
    /// A DORMANT warm-pool instance (see `WarmPool`): the process is up,
    /// connected and drawing into its own off-desk framebuffer, but it has
    /// NO tile. Everything the desk enumerates works off the LAYOUT, which
    /// a warm client is never in, so this flag is only needed where the WM
    /// walks the client table itself — launch-or-focus matching, and the
    /// tile plumbing that must stay away until adoption.
    pub warm: bool,
    /// When this client was opened as a real window (launched cold, or
    /// adopted out of the pool) and whether that open was the warm path —
    /// the pair behind the "first frame in Nms" log line that measures the
    /// pool honestly.
    pub open_at: Option<f64>,
    pub opened_warm: bool,
    /// FOCUS RULE: a Quick-Look preview never takes key focus — keys keep
    /// flowing to the requesting tile (files). `focus_client` refuses to
    /// focus a client with this false; every normal client defaults true.
    pub takes_focus: bool,
    pub launch: Option<AppLaunch>,
    launch_cwd: Option<PathBuf>,
    /// The newest line the child (or cargo) wrote, shown on the tile
    /// under "starting…" until the first frame arrives.
    pub status: String,
    /// cargo has finished linking and handed over: the child's first exec
    /// is the one macOS scans.
    pub linked: bool,
    pub linked_at: Option<f64>,
    /// A polite close was sent at this instant (omarchy's
    /// `hl.dsp.window.close()`); the hard kill is only the fallback.
    pub closing: Option<f64>,
    /// The aichat child seated in the AI pane: not in the layout, no tile.
    pub pane: bool,
    /// Came to the WM by itself through its socket (adopt.rs): the pid that asked. Its
    /// launcher owns the process; the tile ends when its hub socket closes, when that pid
    /// asks again (its earlier admission is void) or when the pid is gone (`reap_exited`:
    /// an app that never connected its hub, or died before, has no socket to close).
    pub external: Option<u32>,
    /// One of an app's later windows (`client_windows.rs`): the app's client. No process
    /// of its own; its sender is the app's.
    pub parent: Option<ClientId>,
    /// A service the WM supervises (the node's AI Hub app, hub_app.rs): it came to the socket
    /// like any app but has no tile and is in no layout, no dock and no alt-tab. Its one window
    /// is a tray dropdown (`dropdown.rs`) that shows as a flyout under its tray item.
    pub service: bool,
    /// A lane's test instance (it came to the socket with `lane=`, devhub's lease runs): its
    /// title says `TEST: lane <name>`, and it is never the dock's instance of its app (a dock
    /// launch neither focuses it nor counts it as running).
    pub test_lane: Option<String>,
    /// Started under the JIT although this WM is an installed one, whose apps run their compiled
    /// builds: none of this app is beside it. The WM says so once (`say_jit_fallbacks`).
    pub jit_note: Option<String>,
}

impl ClientSlot {
    /// Writes a forwarded batch using the version of this socket.
    pub fn send_input_batch(&self, messages: Vec<makepad_studio_protocol::StudioToApp>) {
        if let Some(sender) = &self.sender {
            makepad_app_host::hub::InputPeer::send(self.input_peer.as_ref(), sender, messages);
        }
    }

    /// The slot of an IN-PROCESS module instance (aicontrol §3): a window
    /// in the layout like any other — the bar, alt-tab and the `os` service
    /// see it — with no process behind it: no child, no socket, no build.
    pub fn module(id: ClientId, app: &str, title: &str) -> ClientSlot {
        ClientSlot {
            id,
            app: app.to_string(),
            title: title.to_string(),
            ground: None,
            child: None,
            task_pool: None,
            sender: None,
            input_peer: None,
            socket: None,
            window_id: 0,
            ready: true,
            starting: false,
            app_drawn: false,
            pwd: None,
            is_preview: false,
            warm: false,
            open_at: Some(host::now()),
            opened_warm: false,
            takes_focus: true,
            launch: None,
            launch_cwd: None,
            status: String::new(),
            linked: false,
            linked_at: None,
            closing: None,
            pane: false,
            external: None,
            parent: None,
            service: false,
            test_lane: None,
            jit_note: None,
        }
    }

    /// The slot of `window_id`, a later window of the app in `owner` (client `parent`):
    /// a window on the desk with the app's sender and no process.
    pub fn later_window(id: ClientId, parent: ClientId, owner: &ClientSlot, window_id: usize) -> ClientSlot {
        let mut slot = ClientSlot::module(id, &owner.app, owner.display_title());
        slot.sender = owner.sender.clone();
        slot.input_peer = owner.input_peer.clone();
        slot.window_id = window_id;
        slot.ground = owner.ground;
        slot.parent = Some(parent);
        slot
    }
}

impl ClientSlot {
    /// The slot of an app the WM socket admitted: a window like a launched one, without a
    /// process handle (adopt.rs).
    pub fn adopted(id: ClientId, app: &str, pid: u32) -> ClientSlot {
        let mut slot = ClientSlot::module(id, app, "");
        slot.ready = false;
        slot.starting = true;
        slot.app_drawn = false;
        slot.external = Some(pid);
        slot.status = "starting…".into();
        slot
    }

    /// The slot of a supervised service the WM socket admitted (`service`): the same client as
    /// an adopted app, without a tile.
    pub fn adopted_service(id: ClientId, app: &str, pid: u32) -> ClientSlot {
        let mut slot = ClientSlot::adopted(id, app, pid);
        slot.service = true;
        // Never the keyboard's target: its dropdown takes pointer input only.
        slot.takes_focus = false;
        slot
    }

    /// The title the app gave its window; a test instance's always says whose test it is.
    pub fn set_title(&mut self, title: &str) {
        self.title = match &self.test_lane {
            Some(lane) => format!("TEST: lane {lane} · {title}"),
            None => title.to_string(),
        };
    }

    /// The dock's own instance of its app: what a launch-or-focus finds and focuses.
    pub fn is_dock_instance(&self) -> bool {
        self.test_lane.is_none()
    }

    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            &self.app
        } else {
            &self.title
        }
    }
}

/// One line of a child's output, on its way to the tile.
#[derive(Clone, Debug)]
pub struct ClientLine {
    pub client: ClientId,
    pub output: ProcessOutput,
}

/// Read a child stream into the log file and the UI channel, one line per
/// `\n` or `\r`: cargo redraws its progress bar ("Building [==>  ] 73/88:
/// …") with carriage returns, and each redraw is the tile's next status.
fn pump<R: std::io::Read + Send + 'static>(
    spawner: &ThreadSpawner,
    client: ClientId,
    stream: R,
    log: Option<std::fs::File>,
    lines: Sender<ClientLine>,
) -> Result<(), String> {
    // Each pipe lives for the child's entire lifetime. A blocking reader
    // must not occupy a finite pool worker: enough open apps would starve
    // new compile logs and even process cleanup.
    let submitted = spawner.spawn_worker(ThreadOptions {
        name: Some(format!("wm-client-{client}-output").into()),
        ..Default::default()
    }, move || {
        makepad_app_registry::read_output(stream, log, |output| {
            if lines.send(ClientLine { client, output }).is_err() {
                return false;
            }
            SignalToUI::set_ui_signal();
            true
        });
    });
    submitted.map_err(|error| format!("client output: {error}"))?.detach();
    Ok(())
}

/// Client `id`'s log at `path`, made anew with who opened it (`by`) as its first line, as the
/// child's own stdout and stderr: both append to it, and the tile follows it from the returned
/// offset ([`follow`]). None where a child's end cannot be told without reaping it
/// ([`child_exited`]), or when the log cannot be made: the caller pipes both streams instead.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn child_log(path: &Path, by: Option<&Launcher>) -> Option<(std::fs::File, std::fs::File, u64)> {
    use std::io::Write;
    let mut head = std::fs::File::create(path).ok()?;
    if let Some(by) = by {
        writeln!(head, "{}", by.line()).ok()?;
    }
    let start = head.metadata().ok()?.len();
    drop(head);
    let out = std::fs::OpenOptions::new().append(true).open(path).ok()?;
    let err = out.try_clone().ok()?;
    Some((out, err, start))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn child_log(_path: &Path, _by: Option<&Launcher>) -> Option<(std::fs::File, std::fs::File, u64)> {
    None
}

/// The tile's lines of client `client`, from its log at `path` past `start`, as its process `pid`
/// writes them ([`Follow`]), on a thread of its own as [`pump`]'s are. The log stands for both
/// streams: a build's launch waits for two closed ones before it asks for the exit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn follow(spawner: &ThreadSpawner, client: ClientId, path: &Path, start: u64, pid: u32, lines: Sender<ClientLine>) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|e| format!("client output {}: {e}", path.display()))?;
    file.seek(SeekFrom::Start(start)).map_err(|e| format!("client output {}: {e}", path.display()))?;
    let submitted = spawner.spawn_worker(ThreadOptions {
        name: Some(format!("wm-client-{client}-output").into()),
        ..Default::default()
    }, move || {
        let mut closed = false;
        makepad_app_registry::read_output(Follow::new(file, pid), None, |output| {
            closed |= matches!(output, ProcessOutput::Closed);
            if lines.send(ClientLine { client, output }).is_err() {
                return false;
            }
            SignalToUI::set_ui_signal();
            true
        });
        if closed && lines.send(ClientLine { client, output: ProcessOutput::Closed }).is_ok() {
            SignalToUI::set_ui_signal();
        }
    });
    submitted.map_err(|error| format!("client output: {error}"))?.detach();
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn follow(_spawner: &ThreadSpawner, _client: ClientId, _path: &Path, _start: u64, _pid: u32, _lines: Sender<ClientLine>) -> Result<(), String> {
    Err("no client log to follow here".into())
}

/// A child's log, read as a stream that ends with the child: a read at its end waits for more
/// while the process runs, pausing longer the longer it stays quiet (a busy log, cargo's progress,
/// is read within a few ms; an idle app's costs a read a second at most), and once the process
/// has exited it takes what was written last and ends.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Follow {
    file: std::fs::File,
    pid: u32,
    ended: bool,
    pause: std::time::Duration,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Follow {
    const QUICK: std::time::Duration = std::time::Duration::from_millis(20);
    const QUIET: std::time::Duration = std::time::Duration::from_millis(640);

    fn new(file: std::fs::File, pid: u32) -> Self {
        Follow { file, pid, ended: false, pause: Self::QUICK }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl std::io::Read for Follow {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.file.read(buf)?;
            if n > 0 || self.ended {
                self.pause = Self::QUICK;
                return Ok(n);
            }
            // nothing new: once the process has exited, one more read takes its last words
            if child_exited(self.pid) {
                self.ended = true;
                continue;
            }
            std::thread::sleep(self.pause);
            self.pause = (self.pause * 2).min(Self::QUIET);
        }
    }
}

/// Whether child process `pid` of this process has exited, without reaping it (`waitid` with
/// `WNOWAIT`): its `Child` is still waited on by its owner, and a build's launch reaps it only
/// after its output has closed. True too when it is no child here any more (reaped).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn child_exited(pid: u32) -> bool {
    extern "C" {
        fn waitid(idtype: i32, id: u32, info: *mut u64, options: i32) -> i32;
    }
    const P_PID: i32 = 1;
    const WNOHANG: i32 = 1;
    const WEXITED: i32 = 4;
    #[cfg(target_os = "linux")]
    const WNOWAIT: i32 = 0x0100_0000;
    #[cfg(target_os = "macos")]
    const WNOWAIT: i32 = 0x20;
    loop {
        // siginfo_t (128 bytes); its first field, si_signo, stays 0 while the child runs
        let mut info = [0u64; 16];
        if unsafe { waitid(P_PID, pid, info.as_mut_ptr(), WEXITED | WNOHANG | WNOWAIT) } == 0 {
            return unsafe { *(info.as_ptr() as *const i32) } != 0;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return true;
        }
    }
}

/// The log of client `id`'s process, or of its build.
pub fn client_log(id: ClientId, build: bool) -> PathBuf {
    host::homeless_root().join(format!("wm-client-{}{}.log", id, if build { "-build" } else { "" }))
}

/// Who opened each client the WM starts a process for ([`note_launcher`]): its process's log
/// starts with that line, and an agent's launch carries its mark in the process's environment
/// (`makepad_app_registry::machine::Launcher`), for devhub to tell a person's app from an agent's.
static LAUNCHERS: std::sync::Mutex<Vec<(ClientId, Launcher)>> = std::sync::Mutex::new(Vec::new());

/// Client `id`'s process is opened by `by`: its log says so, and an agent's carries the mark.
pub fn note_launcher(id: ClientId, by: Launcher) {
    let mut list = LAUNCHERS.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|(c, _)| *c != id);
    list.push((id, by));
}

/// A warm instance (`client`) opened by `by`: a later line of its log names who opened it.
pub fn note_opened(client: ClientId, by: Launcher) {
    use std::io::Write;
    note_launcher(client, by.clone());
    if let Ok(mut log) = std::fs::OpenOptions::new().append(true).open(client_log(client, false)) {
        let _ = writeln!(log, "{}", by.line());
    }
}

/// Client `id` is gone: its launcher with it.
pub fn forget_launcher(id: ClientId) {
    LAUNCHERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(c, _)| *c != id);
}

fn launcher_of(id: ClientId) -> Option<Launcher> {
    LAUNCHERS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(c, _)| *c == id).map(|(_, by)| by.clone())
}

/// The nice level of every client process and build the WM starts.
#[cfg(unix)]
const CHILD_NICE: i32 = 5;

#[cfg(any(target_os = "linux", test))]
fn wm_app_cpu_weight_for(cores: u32) -> u32 {
    cores.max(1).saturating_mul(100).clamp(100, 10_000)
}

#[cfg(target_os = "linux")]
fn wm_app_cpu_weight() -> u32 {
    wm_app_cpu_weight_for(std::thread::available_parallelism().map_or(1, |n| n.get() as u32))
}

#[cfg(target_os = "linux")]
fn app_scope(epoch: &str, id: ClientId) -> String {
    format!("makepad-wm-app-{epoch}-{id}")
}

#[cfg(target_os = "linux")]
fn scoped_command(command: Command, unit: &str) -> Command {
    let mut scoped = Command::new(crate::hub_app::SYSTEMD_RUN);
    scoped.args(["--user", "--scope", "--quiet", "--collect", "-p"]).arg(format!("CPUWeight={}", wm_app_cpu_weight()))
        .arg(format!("--unit={unit}")).arg(command.get_program()).args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => scoped.env(key, value),
            None => scoped.env_remove(key),
        };
    }
    if let Some(dir) = command.get_current_dir() {
        scoped.current_dir(dir);
    }
    scoped
}

/// Start `program` as client `id`'s process: hidden, stdin closed, both
/// output streams into `log` and onto its tile.
fn spawn_process(
    pool: &TaskPool,
    spawner: &ThreadSpawner,
    id: ClientId,
    kind: LaunchKind,
    mut cmd: Command,
    what: &str,
    lines: Sender<ClientLine>,
) -> Result<Child, String> {
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    let scope = crate::adopt::KEEP_APPS.get().and_then(Option::as_deref)
        .filter(|_| kind != LaunchKind::Build).map(|epoch| app_scope(epoch, id));
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    if let Some(unit) = &scope {
        cmd = scoped_command(cmd, unit);
    }
    // Give the process its own group (unix), so `kill_child_group` reaches
    // whatever it starts (a build's rustc). Windows: cargo holds its
    // children in a job object of its own; killing cargo ends them.
    #[cfg(unix)]
    makepad_app_host::launch::own_process_group(&mut cmd);
    // apps and their builds below the WM: its compositing and Desk Link stream keep the CPU
    #[cfg(unix)]
    makepad_app_host::launch::lower_priority(&mut cmd, CHILD_NICE);
    host::no_console_window(&mut cmd);
    // Separate builds and unscoped clients end when the WM's spawning thread goes.
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    if scope.is_none() {
        makepad_app_host::launch::exit_with_parent(&mut cmd);
    }
    let by = launcher_of(id);
    if let Some(agent @ Launcher::Agent(_)) = &by {
        cmd.env(LAUNCHED_BY_ENV, agent.env_value());
    }
    // Child output goes to a per-client log (silent children are undebuggable), and its newest
    // line reaches the tile: cargo talks on stderr. Where it can ([`child_log`]) the child writes
    // the log itself, both streams, and the tile follows the file: no pipe to the WM is left for a
    // write to break once the WM is gone (`eprintln!` panics on EPIPE, cargo and rustc die of
    // SIGPIPE), the first thing an app that outlives a WM restart needs. Elsewhere both streams
    // are piped to the WM, which writes the log.
    let log_path = client_log(id, kind == LaunchKind::Build);
    let follow_from = child_log(&log_path, by.as_ref()).map(|(out, err, start)| {
        cmd.stdin(Stdio::null()).stdout(out).stderr(err);
        start
    });
    if follow_from.is_none() {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    let spawned = if kind == LaunchKind::Build {
        cmd.spawn()
    } else {
        crate::adopt::spawn_expected(id, || cmd.spawn())
    };
    #[cfg(any(not(target_os = "linux"), makepad_os))]
    let spawned = cmd.spawn();
    let mut child = spawned.map_err(|e| format!("spawn {what}: {e}"))?;
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    if let Some(unit) = scope {
        crate::adopt::record_scope(format!("{unit}.scope"));
    }
    #[cfg(windows)]
    makepad_app_host::launch::exit_with_parent(&child);
    let result = match follow_from {
        Some(start) => follow(spawner, id, &log_path, start, child.id(), lines),
        None => (|| {
            let log = std::fs::File::create(&log_path).ok();
            if let (Some(mut file), Some(by)) = (log.as_ref(), &by) {
                use std::io::Write;
                let _ = writeln!(file, "{}", by.line());
            }
            if let Some(out) = child.stdout.take() {
                pump(spawner, id, out, log.as_ref().and_then(|file| file.try_clone().ok()), lines.clone())?;
            }
            if let Some(err) = child.stderr.take() {
                pump(spawner, id, err, log, lines)?;
            }
            Ok::<(), String>(())
        })(),
    };
    if let Err(error) = result {
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        if kind != LaunchKind::Build {
            crate::adopt::forget(id);
        }
        makepad_app_host::launch::reap_child_group(child, makepad_app_host::launch::GROUP_KILL_GRACE, pool);
        return Err(error);
    }
    Ok(child)
}

fn client_slot(pool: &TaskPool, id: ClientId, app: &AppDef, child: Child, warm: bool) -> ClientSlot {
    ClientSlot {
        id,
        ground: None,
        app: app.id.to_string(),
        title: String::new(),
        child: Some(child),
        task_pool: Some(pool.clone()),
        sender: None,
        input_peer: None,
        socket: None,
        window_id: 0,
        ready: false,
        starting: true,
        app_drawn: false,
        pwd: None,
        is_preview: false,
        warm,
        open_at: (!warm).then(host::now),
        opened_warm: false,
        // A warm instance is not a window yet: nothing may focus it until
        // adoption hands it a tile.
        takes_focus: !warm,
        launch: None,
        launch_cwd: None,
        status: String::new(),
        linked: false,
        linked_at: None,
        closing: None,
        pane: false,
        external: None,
        parent: None,
        service: false,
        test_lane: None,
        jit_note: None,
    }
}

const WM_CHILD_MODE: ChildMode = if cfg!(target_os = "linux") { ChildMode::Window } else { ChildMode::Wire };

/// Start a registry app through the shared build/launch state machine.
/// The WM supplies its hub, environment, log streams and stale-source policy.
pub fn spawn_client(
    pool: &TaskPool,
    spawner: &ThreadSpawner,
    app: &AppDef,
    id: ClientId,
    hub_port: u16,
    cwd: Option<&PathBuf>,
    term_colors: Option<&str>,
    // `extra_args` is appended after the app's own args: the file to open,
    // with `--preview` in front of it for a Quick-Look popup.
    extra_args: &[String],
    // A DORMANT warm-pool instance: same launch in every other way — same
    // binary, same env, same log — plus `WARM_ENV`, which tells the app to
    // come up and then idle until it is adopted.
    warm: bool,
    policy: BuildPolicy,
    // Its release binary, or the JIT (`AppRegistry::runner`: `id: Jit` in apps.splash).
    runner: Runner,
    // Every output line the child writes is forwarded here.
    lines: Sender<ClientLine>,
) -> Result<ClientSlot, String> {
    let entry = makepad_app_registry::find(&app.id).ok_or_else(|| format!("unknown app: {}", app.id))?;
    // without a checkout or the JIT's tool, an installed build runs as itself
    let runner = runner.available(entry, repo_root().as_deref());
    // An installed WM runs its apps' compiled builds (bundles beside its own); an app with none
    // there still starts, under the JIT from the checkout, and the WM says so rather than
    // silently (a warm instance once it is adopted).
    let jit_note = (runner == Runner::Jit).then(makepad_app_registry::installed_folder).flatten().map(|folder| {
        format!("{} has no compiled build in {}: it runs under Relax from the checkout", app.label, folder.display())
    });
    let mut extra: Vec<String> = app.args.iter().chain(extra_args).cloned().collect();
    // Under the JIT the terminal's start folder belongs after the tool's `--`.
    if let (Runner::Jit, Some(cwd)) = (runner, cwd) {
        extra.push("--cwd".to_string());
        extra.push(cwd.to_string_lossy().into_owned());
    }
    let (launch, child) = AppLaunch::start(entry, runner, WM_CHILD_MODE, repo_root(), extra, policy, false, |cmd, kind| {
        spawn_for_client(pool, spawner, id, &app.bin, cwd, term_colors, warm, hub_port, runner, cmd, kind, lines.clone())
    })?;
    let mut slot = client_slot(pool, id, app, child, warm);
    slot.status = launch.status().to_string();
    slot.launch = Some(launch);
    slot.launch_cwd = cwd.cloned();
    slot.jit_note = jit_note;
    Ok(slot)
}

/// Host-specific configuration; both initial launch and build completion use it.
fn spawn_for_client(
    pool: &TaskPool,
    spawner: &ThreadSpawner,
    id: ClientId,
    bin: &str,
    cwd: Option<&PathBuf>,
    term_colors: Option<&str>,
    warm: bool,
    hub_port: u16,
    runner: Runner,
    mut cmd: Command,
    kind: LaunchKind,
    lines: Sender<ClientLine>,
) -> Result<Child, String> {
    if kind != LaunchKind::Build {
        configure_client(&mut cmd, id, bin, cwd, term_colors, warm, hub_port, runner, kind);
    }
    spawn_process(pool, spawner, id, kind, cmd, bin, lines)
}

/// Configure an app or its checkout run. The Linux shell gets its hub identity from the
/// WM socket when the process asks for its window.
fn configure_client(
    cmd: &mut Command,
    id: ClientId,
    bin: &str,
    cwd: Option<&PathBuf>,
    term_colors: Option<&str>,
    warm: bool,
    hub_port: u16,
    runner: Runner,
    kind: LaunchKind,
) {
    if WM_CHILD_MODE == ChildMode::Wire {
        makepad_app_host::launch::configure(cmd, hub_port, id, bin);
    } else {
        // Per-app and JIT settings are applied after the registry scrubs the parent's identity.
        for key in makepad_app_registry::child_env::HOSTED_IDENTITY_ENV {
            cmd.env_remove(key);
        }
    }
    // The app owns any controls it embeds in its caption. Keep that content
    // inside the tile; the WM still supplies the outer window decorations.
    cmd.env("MAKEPAD_WM_CAPTION_CONTENT", "1");
    terminal_env(cmd, term_colors);
    if runner == Runner::Jit && WM_CHILD_MODE == ChildMode::Wire {
        // The wire-hosted JIT runs in its checkout, with --cwd among its app arguments.
        return;
    }
    if let Some(cwd) = cwd {
        // The terminal's Omarchy behavior: open where the focused one is. A `cargo run` stays in
        // the checkout: cargo reads the workspace's .cargo/config.toml (its rustflags) from its
        // working directory, and from elsewhere it builds the whole app again with other flags.
        if runner == Runner::Native {
            cmd.arg("--cwd").arg(cwd);
        }
        if kind == LaunchKind::App {
            cmd.current_dir(cwd);
        }
    }
    // MAKEPAD_WIDGET_STYLE is inherited at spawn; makepad_style events
    // deliver live changes to the WM's system stylesheet.
    if warm {
        cmd.env(WARM_ENV.0, WARM_ENV.1);
    }
}

/// The terminal's colours and translucency, from the WM's theme.
fn terminal_env(cmd: &mut Command, term_colors: Option<&str>) {
    if let Some(colors) = term_colors {
        cmd.env("MAKEPAD_TERMINAL_COLORS", colors);
        // Truly translucent terminals over the wallpaper (the user's
        // default; omarchy gets this from ghostty background-opacity —
        // its window rule alone, 0.985/0.96, reads as opaque).
        // "focused unfocused"; MAKEPAD_WM_TERM_OPACITY overrides.
        let opacity = std::env::var("MAKEPAD_WM_TERM_OPACITY")
            .unwrap_or_else(|_| "0.78 0.70".to_string());
        cmd.env("MAKEPAD_TERMINAL_OPACITY", opacity);
    }
}

impl ClientSlot {
    pub fn is_building(&self) -> bool {
        self.launch.as_ref().is_some_and(AppLaunch::is_building)
    }

    pub fn poll_launch(
        &mut self,
        spawner: &ThreadSpawner,
        hub_port: u16,
        term_colors: Option<&str>,
        lines: Sender<ClientLine>,
    ) -> Result<Option<LaunchEvent>, String> {
        let Some(launch) = &mut self.launch else { return Ok(None) };
        let id = self.id;
        let app = &self.app;
        let cwd = self.launch_cwd.as_ref();
        let warm = self.warm;
        let pool = self.task_pool.as_ref().ok_or("no task pool for the client")?;
        let runner = launch.runner();
        launch.poll(&mut self.child, |cmd, kind| {
            let entry = makepad_app_registry::find(app).ok_or_else(|| format!("unknown app: {app}"))?;
            spawn_for_client(pool, spawner, id, entry.bin, cwd, term_colors, warm, hub_port, runner, cmd, kind, lines.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_app_registry::{cargo_progress, launch_argv};

    #[test]
    fn cargo_progress_keeps_the_build_stage_readable() {
        assert_eq!(cargo_progress("   Compiling makepad-app-photos v0.1.0 (/a/checkout)"), Some(("compiling makepad-app-photos v0.1.0…".into(), false)));
        assert_eq!(cargo_progress("Blocking waiting for file lock on build directory"), Some(("waiting for another build…".into(), false)));
        assert_eq!(cargo_progress("    Finished `release` profile in 2s"), Some(("launching…".into(), true)));
        assert_eq!(cargo_progress("     Running `/a/checkout/target/release/makepad-app-photos`"), Some(("launching…".into(), true)));
        assert!(cargo_progress("warning: unused variable").is_none());
        assert!(cargo_progress(" --> /a/checkout/src/main.rs:2").is_none());
        assert!(cargo_progress("app: first frame").is_none());
        assert_eq!(cargo_progress("error[E0308]: type mismatch"), Some(("build failed — see the app log".into(), false)));
        // the lines reach the tile from the client's log, which the child writes itself, both
        // streams and no pipe: its writes outlive the WM's reader. The follow ends with the child
        // and leaves it unreaped, for the launch's own wait.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let path = std::env::temp_dir().join(format!("wm-client-follow-{}.log", std::process::id()));
            let (out, err, start) = child_log(&path, Some(&Launcher::Person("at the WM".into()))).unwrap();
            let mut child = Command::new("sh").args(["-c", "printf '   Compiling makepad-app-photos v0.1.0\\n'; printf 'error: oops\\n' >&2"]).stdin(Stdio::null()).stdout(out).stderr(err).spawn().unwrap();
            let mut file = std::fs::File::open(&path).unwrap();
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start)).unwrap();
            let mut seen = Vec::new();
            makepad_app_registry::read_output(Follow::new(file, child.id()), None, |o| {
                seen.push(match o { ProcessOutput::Line(l) => l, ProcessOutput::Closed => "(closed)".into() });
                true
            });
            assert_eq!(seen, ["Compiling makepad-app-photos v0.1.0", "error: oops", "(closed)"], "both streams, past the launcher's line, then the end");
            assert!(child.try_wait().unwrap().is_some_and(|s| s.success()), "the child is left for its owner to reap");
            assert!(std::fs::read_to_string(&path).unwrap().starts_with("wm: launched by person: at the WM\n"), "the log names who opened it first");
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn wm_child_nice_and_scope_weight_stay_above_background_tests() {
        #[cfg(unix)]
        {
            assert_eq!(CHILD_NICE, 5);
            assert!(CHILD_NICE > 0 && CHILD_NICE < 10);
        }
        assert_eq!(wm_app_cpu_weight_for(16), 1600);
        assert_eq!(wm_app_cpu_weight_for(128), 10_000);
        #[cfg(target_os = "linux")]
        {
            let cmd = scoped_command(Command::new("app"), "u");
            let weight = format!("CPUWeight={}", wm_app_cpu_weight());
            assert!(cmd.get_args().collect::<Vec<_>>().windows(2).any(|w| w == ["-p", weight.as_str()]));
        }
    }

    #[test]
    fn children_are_always_release_never_debug() {
        // USER LAW: a hosted app is a release build, always.
        let app = curated().into_iter().find(|a| a.id == "terminal").unwrap();
        let root = std::path::PathBuf::from("/checkout");
        let (program, args) = makepad_app_registry::build_argv(&app.target(), &root);
        assert!(program.to_string_lossy().ends_with("cargo"), "{:?}", program);
        assert_eq!(&args[..2], &["build", "--release"], "{:?}", args);
        assert!(args.contains(&"/checkout/Cargo.toml".to_string()), "{:?}", args);
        assert!(args.windows(2).any(|w| w == ["-p", "makepad-app-terminal"]), "{:?}", args);
        assert!(args.windows(2).any(|w| w == ["--bin", "makepad-app-terminal"]), "{:?}", args);
        // Starting it runs the release binary in the checkout's target (under a
        // CARGO_TARGET_DIR, where a cargo that keeps one builds it).
        let binary = makepad_app_registry::checkout_binary(&app.target(), &root, None);
        let exe = if cfg!(windows) { "makepad-app-terminal.exe" } else { "makepad-app-terminal" };
        assert_eq!(binary, root.join("target/release").join(exe));
        let shared = makepad_app_registry::checkout_binary(&app.target(), &root, Some(std::ffi::OsStr::new("/shared/target")));
        assert_eq!(shared, std::path::Path::new("/shared/target/release").join(exe));
        let missing = std::env::temp_dir().join(format!("wm-release-test-{}", std::process::id()));
        // A checkout without the build has nothing to start, unless an absolute CARGO_TARGET_DIR
        // (a target shared by checkouts) already holds the binary: then that one starts.
        let shared_build = makepad_app_registry::checkout_binary(&app.target(), &missing, std::env::var_os("CARGO_TARGET_DIR").as_deref());
        match launch_argv(makepad_app_registry::find(&app.id).unwrap(), WM_CHILD_MODE, Some(&missing), &app.args) {
            Ok((program, _)) => assert!(shared_build.is_file() && program == shared_build, "{program:?}"),
            Err(e) => assert_eq!(e, "not built yet: makepad-app-terminal"),
        }
        // A checkout with its sources starts what its launch's `cargo run` builds: the release
        // binary in its own target/, whatever CARGO_TARGET_DIR the WM has (its launches never
        // pass one on). A lane's WM looked in its lane's target dir: it warmed nothing and its
        // Quick Look refused every app as not built (11-22).
        let target = app.target();
        let checkout = std::env::temp_dir().join(format!("wm-release-checkout-{}", std::process::id()));
        let manifest = checkout.join(target.manifest.map(str::to_string).unwrap_or_else(|| format!("{}/Cargo.toml", target.dir)));
        let built = checkout.join("target/release").join(exe);
        for file in [&manifest, &built] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let lane_target = Some(std::ffi::OsStr::new("/lane/target"));
        assert_eq!(makepad_app_registry::launched_binary(&target, Some(&checkout), lane_target), Some(built.clone()), "the lane's target dir is not where its launch builds");
        assert_eq!(built_binary(&app, Some(&checkout)), Some(built.clone()), "the WM's warm pool and Quick Look find it, whatever its CARGO_TARGET_DIR");
        std::fs::remove_file(&built).unwrap();
        assert_eq!(makepad_app_registry::launched_binary(&target, Some(&checkout), lane_target), None, "not built yet");
        let _ = std::fs::remove_dir_all(&checkout);
        #[cfg(target_os = "linux")]
        {
            let client = 17;
            let mut cmd = Command::new(&app.bin);
            let keys = ["STUDIO_HOST", "STUDIO_BUILD", "STUDIO_CRATE", "MAKEPAD_STDIN_LOOP"];
            for key in keys {
                cmd.env(key, "1");
            }
            configure_client(&mut cmd, client, &app.bin, None, None, false, 1234, Runner::Native, LaunchKind::App);
            for key in keys {
                assert!(cmd.get_envs().any(|(k, v)| k == key && v.is_none()), "the Linux native launch clears {key} so the shell discovers the WM");
            }
            assert!(cmd.get_envs().any(|(k, v)| k == "MAKEPAD_WM_CAPTION_CONTENT" && v.is_some_and(|v| v == "1")), "the Linux native app keeps its caption content");

            let unit = app_scope("0123456789abcdef", client);
            cmd.arg("two words").arg("--extra").current_dir(&checkout);
            let scoped = scoped_command(cmd, &unit);
            assert_eq!(scoped.get_program(), "/usr/bin/systemd-run", "the user manager starts the scoped app");
            assert_eq!(scoped.get_args().collect::<Vec<_>>(), [
                "--user", "--scope", "--quiet", "--collect", "-p", &format!("CPUWeight={}", wm_app_cpu_weight()),
                "--unit=makepad-wm-app-0123456789abcdef-17", &app.bin, "two words", "--extra"
            ], "the app runs in its epoch and client scope with its original program and argument boundaries");
            assert_eq!(scoped.get_current_dir(), Some(checkout.as_path()), "the scoped app keeps its working directory");
            assert!(keys.iter().all(|key| scoped.get_envs().any(|(k, v)| k == *key && v.is_none())),
                "the scoped app keeps the removals that select the socket transport");
            assert!(scoped.get_envs().any(|(k, v)| k == "MAKEPAD_WM_CAPTION_CONTENT" && v.is_some_and(|v| v == "1")),
                "the scoped app keeps the environment values set by the launcher");
            let units = [format!("{unit}.scope"), "makepad-wm-app-0123456789abcdef-23.scope".into()];
            let stop = crate::adopt::stop_scopes_command(&units).unwrap();
            assert_eq!(stop.get_program(), "systemctl", "the user manager handles scope shutdown");
            assert_eq!(stop.get_args().collect::<Vec<_>>(), ["--user", "stop", "--no-block", &units[0], &units[1]],
                "quit stops exactly the recorded scopes in one non-blocking request");
            assert!(crate::adopt::stop_scopes_command(&[]).is_none(), "quit needs no systemctl request without recorded scopes");

            let mut child = crate::adopt::spawn_expected(client, || {
                assert!(matches!(crate::adopt::EXPECTED.try_lock(), Err(std::sync::TryLockError::WouldBlock)), "socket admission waits throughout the spawn");
                Command::new("true").spawn()
            }).unwrap();
            let recorded = crate::adopt::pid_of(client);
            crate::adopt::forget(client);
            child.wait().unwrap();
            assert_eq!(recorded, Some(child.id()), "the child's pid identifies the reserved client as soon as spawn returns");
        }
    }

    #[test]
    fn dep_info_paths_keep_escaped_spaces() {
        let paths: Vec<String> = dep_info_paths(r"C:\b\makepad-runner\ (2)\a.rs /x/b.rs  C:\c.rs").collect();
        assert_eq!(paths, [r"C:\b\makepad-runner (2)\a.rs", "/x/b.rs", r"C:\c.rs"]);
    }

    #[test]
    fn a_binary_older_than_a_source_is_stale() {
        let dir = std::env::temp_dir().join(format!("wm-stale-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src dir")).unwrap();
        let source = dir.join("src dir/main.rs");
        let binary = dir.join("app");
        std::fs::write(&source, "").unwrap();
        assert!(!binary_is_current(&binary), "not built");
        std::fs::write(&binary, "").unwrap();
        assert!(!binary_is_current(&binary), "no dep-info");
        let escaped = source.to_string_lossy().replace(' ', "\\ ");
        std::fs::write(dir.join("app.d"), format!("{}: {escaped}\n\n{escaped}:\n", binary.display())).unwrap();
        assert!(binary_is_current(&binary));
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&source).unwrap().set_modified(later).unwrap();
        assert!(!binary_is_current(&binary), "a source changed after the build");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cargo_progress_bar_is_a_crate_count() {
        assert_eq!(
            cargo_progress("Building [=====================>     ] 73/88: windows, makepad-script"),
            Some(("compiling 73/88 crates · windows, makepad-script…".into(), false))
        );
        assert_eq!(cargo_progress("Building [>   ] 0/88"), Some(("compiling 0/88 crates…".into(), false)));
    }

    #[test]
    fn a_source_without_local_is_a_checkout() {
        // The workspace with apps/wm in it, and no developer's local/.
        let root = std::env::temp_dir().join(format!("wm-checkout-test-{}", std::process::id()));
        let app = root.join("apps/terminal/src");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("apps/wm")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(makepad_app_registry::checkout_at_or_above(&app), None, "a workspace without wm is not one");
        std::fs::write(root.join("apps/wm/Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(makepad_app_registry::checkout_at_or_above(&app), Some(root.clone()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_installed_fallback_execs_the_sibling_binary() {
        // No checkout: run the binary next to the running wm, which for
        // a release wm is target/release/<bin>.
        let app = curated().into_iter().find(|a| a.id == "terminal").unwrap();
        let entry = makepad_app_registry::find(&app.id).unwrap();
        match launch_argv(entry, WM_CHILD_MODE, None, &app.args) {
            Ok((program, args)) => {
                let exe = std::env::current_exe().unwrap();
                assert_eq!(program, exe.with_file_name(format!("{}{}", entry.bin, std::env::consts::EXE_SUFFIX)), "the installed WM launches the registry binary beside it");
                let expected: &[&str] = if cfg!(target_os = "linux") { &[] } else { &["--stdin-loop"] };
                assert_eq!(args, expected, "an installed WM app uses the socket on Linux and the host wire elsewhere");
            }
            // The test binary does not sit next to terminal; the law that
            // matters is that it resolves a SIBLING or fails, never cargo.
            Err(e) => assert!(e.contains("binary not found"), "{}", e),
        }
    }

    #[test]
    fn launch_or_focus_matches_whole_words_either_side() {
        // `\bfiles\b`, case-insensitive, over class OR title.
        assert!(word_match("files", "files"));
        assert!(word_match("Files", "files"));
        assert!(word_match("~/Pictures — files", "FILES"));
        assert!(word_match("makepad-app-files - files (2)", "files"));
        // Not a word boundary: no match.
        assert!(!word_match("makepadfiles", "files"));
        assert!(!word_match("filesystem", "files"));
        assert!(!word_match("", "files"));
        assert!(!word_match("files", ""));
        // A dot/dash counts as a boundary, like the regex \b.
        assert!(word_match("org.omarchy.btop", "btop"));
        assert!(word_match("btop-tui", "btop"));
    }

    #[test]
    fn image_clients_keep_sourced_apps_and_hidden_viewers_in_registry_order() {
        let root = std::env::temp_dir().join(format!("wm-image-clients-{}", std::process::id()));
        let manifest = |dir: &str| {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("Cargo.toml"), "[package]\n").unwrap();
        };
        let install = |dir: &str| {
            manifest(dir);
            std::fs::create_dir_all(root.join(dir).join("src")).unwrap();
        };
        let entry = |id| *makepad_app_registry::find(id).unwrap();
        let entries = [
            entry("browser"), entry("sandbox"), entry("files"), entry("terminal"), entry("wm"),
            entry("sheets"), AppEntry { manifest: Some("apps/not-in-image/Cargo.toml"), ..entry("pdf") }, entry("image"),
        ];
        install("apps/browser");
        install("apps/wm");
        assert_eq!(image_clients(&entries, &root).iter().map(|app| app.id).collect::<Vec<_>>(), ["browser"]);

        for dir in ["files", "terminal", "sheets", "image"] {
            install(&format!("apps/apps/{dir}"));
        }
        let clients = image_clients(&entries, &root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(clients.iter().map(|app| app.id).collect::<Vec<_>>(),
            ["browser", "files", "terminal", "sheets", "image"]);
        assert!(!clients.last().unwrap().menu_visible);
    }

    /// The scope's image mounts its app from the commercial pack, a checkout has it in apps/apps:
    /// either way it is one row, and its window views the resident scope over loopback.
    #[test]
    fn the_scopes_app_is_a_client_where_its_image_mounts_it() {
        let root = std::env::temp_dir().join(format!("wm-image-dso-{}", std::process::id()));
        let dso = *makepad_app_registry::find("dso").unwrap();
        for dir in ["apps/commercial/dso", "apps/apps/dso"] {
            assert!(image_clients(&[dso], &root).is_empty());
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("Cargo.toml"), "[package]\n").unwrap();
            assert!(image_clients(&[dso], &root).is_empty(), "{dir}: a manifest alone starts nothing");
            std::fs::create_dir_all(root.join(dir).join("src")).unwrap();
            assert_eq!(image_clients(&[dso], &root), [dso], "{dir}");
            std::fs::remove_dir_all(&root).unwrap();
        }
        assert_eq!(registry_app(&dso).domain_args(&["--web-port=0".into()]), ["--stream-tcp", "127.0.0.1", "--web-port=0"]);
    }

    /// The scope's packages: every workspace manifest is in the image, the sources of only some
    /// apps are. The launcher and the dock offer those, and no app that could not start.
    #[test]
    fn a_scopes_image_offers_the_apps_whose_sources_it_packs() {
        let root = std::env::temp_dir().join(format!("wm-image-scope-{}", std::process::id()));
        for entry in makepad_app_registry::apps().iter().filter(|entry| entry.manifest.is_none() && !entry.dir.starts_with("apps/apps")) {
            std::fs::create_dir_all(root.join(entry.dir)).unwrap();
            std::fs::write(root.join(entry.dir).join("Cargo.toml"), "[package]\n").unwrap();
        }
        let offered = || image_clients(makepad_app_registry::apps(), &root).iter().filter(|app| app.menu_visible).map(|app| app.id).collect::<Vec<_>>();
        let dock = |ids: Vec<&'static str>| crate::dock_layout::DockSettings::for_apps(ids.into_iter()).dock_pinned;
        assert!(offered().is_empty());
        // `dso-wm`, then `dso-wm-browser`.
        for dir in ["apps/settings", "apps/commercial/dso"] {
            std::fs::create_dir_all(root.join(dir).join("src")).unwrap();
        }
        let without_browser = offered();
        std::fs::create_dir_all(root.join("apps/browser/src")).unwrap();
        let with_browser = offered();
        std::fs::remove_dir_all(&root).unwrap();
        for id in ["settings", "dso"] {
            assert!(without_browser.contains(&id) && with_browser.contains(&id), "{id}");
        }
        assert_eq!((without_browser.len(), with_browser.len()), (2, 3));
        assert_eq!(dock(without_browser.clone()), without_browser);
        assert_eq!(dock(with_browser)[0], "browser");
    }

    /// A MakepadOS image's launcher offers the registry apps whose sources its packs hold
    /// (`jit-wm-apps` and the nested `apps-msh`). Each is in the prewarm catalog, under the same
    /// id, package and folder, so it opens from the pool; the catalog names no other child.
    #[test]
    fn every_app_a_wm_image_offers_is_in_the_prewarm_catalog() {
        use makepad_os_abi::jit_prewarm::{find_prewarm_app, SHIPPED_PREWARM_APPS};
        let manifest = include_str!("../../../os/sparse-manifest.toml");
        let profile = |name: &str| {
            let (_, rest) = manifest.split_once(&format!("\n[profiles.{name}]\n")).expect(name);
            rest.split("\n[profiles.").next().unwrap()
        };
        let (base, nested) = (["jit-wm", "jit-wm-apps"].map(profile), profile("apps-msh"));
        let packed = |dir: &str| match dir.strip_prefix("apps/apps/") {
            Some(dir) => nested.contains(&format!("\n    \"{dir}/**\",")),
            None => base.iter().any(|p| p.contains(&format!("\n    \"{dir}/**\","))),
        };
        let mut offered = Vec::new();
        for app in makepad_app_registry::apps().iter().filter(|app| app.wm_launchable && packed(app.dir)) {
            let spec = find_prewarm_app(app.id).unwrap_or_else(|| panic!("{} has no prewarm entry", app.id));
            assert_eq!((spec.app_id, spec.package_name), (app.id, app.package));
            assert_eq!(spec.manifest_path, format!("/src/{}/Cargo.toml", app.dir));
            offered.push(app.id);
        }
        // The scope's app comes in its own pack.
        for spec in SHIPPED_PREWARM_APPS.iter().filter(|spec| !spec.is_primary_wm && spec.app_id != "makepad-dso") {
            assert!(offered.contains(&spec.app_id), "{} is prewarmed but not packed or not launchable", spec.app_id);
        }
        for id in ["terminal", "msh", "files", "mail", "browser", "settings", "codedb", "devhub", "aihub"] {
            assert!(offered.contains(&id), "{id}");
        }
    }

    #[test]
    fn the_curated_list_is_distinct_and_honest() {
        let apps = curated();
        let mut ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        ids.sort_unstable();
        let len = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), len, "duplicate registry ids");
        // The terminal and the per-file viewers are the always-new ones.
        // The delisted viewers stay launchable through find_app.
        for id in ["image", "pdf", "video"] {
            assert!(!ids.contains(&id), "{id} is a file viewer");
            let app = find_app(id).expect(id);
            assert_eq!(app.policy, LaunchPolicy::AlwaysNew, "{}", id);
            assert!(!app.package.is_empty() && !app.dir.is_empty());
        }
        // Builder-only registry rows are not WM clients, and hidden entries
        // resolve by id only, never by binary.
        for id in ["wm", "wm-all", "ai-hub"] {
            assert!(find_app(id).is_none(), "{} must not be launchable by the WM", id);
        }
        assert!(find_app("splash").is_some());
        assert!(find_app("makepad-example-splash").is_none());
        for (id, policy) in [
            ("terminal", LaunchPolicy::AlwaysNew),
            ("fab", LaunchPolicy::OrFocus),
        ] {
            let app = apps.iter().find(|a| a.id == id).expect(id);
            assert_eq!(app.policy, policy, "{}", id);
            assert!(!app.package.is_empty() && !app.dir.is_empty());
        }
    }

    #[test]
    fn the_association_table_resolves_by_binary_name() {
        // Binary names (what a standalone app spawns as a sibling) resolve
        // to their curated entries, as do the registry ids
        // `makepad_wm_api::viewer_for` answers.
        for (bin, id) in [
            ("makepad-app-terminal", "terminal"),
            ("makepad-app-browser", "browser"),
            ("makepad-app-sheets", "sheets"),
        ] {
            assert_eq!(find_app(bin).expect(bin).id, id);
        }
        // Registry ids still win over bin names.
        assert_eq!(find_app("terminal").expect("terminal").id, "terminal");
    }

    #[test]
    fn every_curated_app_names_a_real_crate() {
        // The no-fake-UI law: a menu row must be startable. In a checkout
        // that means the package directory really is there.
        let root = repo_root().expect("the test checkout is available");
        for app in curated() {
            let manifest = app
                .manifest
                .clone()
                .unwrap_or_else(|| format!("{}/Cargo.toml", app.dir));
            let path = root.join(&manifest);
            if !path.exists() {
                // is_available() filters out apps from absent repositories.
                assert!(!app.is_available(), "{} claims to be available", app.id);
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                manifest_value(&text, "name").as_deref(),
                Some(app.package.as_str()),
                "{} points at the wrong package",
                app.id
            );
            assert!(app.is_available(), "{} should be available", app.id);
        }
    }

    // ------------------------------------------------------------------
    // The warm pool
    // ------------------------------------------------------------------

    /// A pool holding `ids` for `app`, every one of them live and ready.
    fn pool_with(app: &str, ids: &[ClientId]) -> (WarmPool, Vec<WarmStatus>) {
        let mut pool = WarmPool::new(true);
        for id in ids {
            pool.note_spawned(app, *id);
        }
        let status = ids
            .iter()
            .map(|id| WarmStatus {
                client: *id,
                alive: true,
                connected: true,
            })
            .collect();
        (pool, status)
    }

    #[test]
    fn appearance_retires_only_unused_browsers_and_never_counts_as_a_crash() {
        let (mut pool,status)=pool_with("browser", &[40,41]);
        pool.note_spawned("files",42);
        assert!(pool.set_browser_appearance(true).is_empty());
        assert_eq!(pool.adopt("browser",false,&status),Some(40));
        assert!(pool.set_browser_appearance(true).is_empty());
        assert_eq!(pool.set_browser_appearance(false),vec![41]);
        assert_eq!(pool.adopt("browser",false,&status),None);
        assert!(pool.holds(42));
        // Reaping intentional retirements cannot charge the crash budget.
        assert_eq!(pool.forget(41),None);
        for dark in [true,false,true,false] {assert!(pool.set_browser_appearance(dark).is_empty());}
        assert!(pool.wants("browser",0.0));
        pool.note_spawned("browser",43);
        assert!(pool.set_browser_appearance(false).is_empty());
        assert!(pool.holds(43));
    }

    #[test]
    fn appearance_changes_do_not_enable_a_disabled_pool() {
        let mut pool=WarmPool::new(false);
        pool.set_browser_appearance(true);
        pool.set_browser_appearance(false);
        assert!(!pool.wants("browser",0.0));
    }

    #[test]
    fn the_pool_sizes_are_the_users_two_terminals_and_one_of_the_rest() {
        assert_eq!(WarmPool::capacity("terminal"), 2);
        for app in ["browser", "files", "task"] {
            assert_eq!(WarmPool::capacity(app), 1, "{}", app);
        }
        // Everything else launches cold, as it always did.
        for app in ["vj", "fab", "image", "nonesuch"] {
            assert_eq!(WarmPool::capacity(app), 0, "{}", app);
            assert!(!WarmPool::is_warm_app(app), "{}", app);
        }
        // Every pooled app is a real registry entry we can actually spawn.
        for (app, _) in WARM_CAPACITY {
            assert!(find_app(app).is_some(), "{} is not in the registry", app);
        }
    }

    #[test]
    fn adopting_clears_the_slot_and_asks_for_a_respawn() {
        let (mut pool, status) = pool_with("browser", &[7]);
        // Fill the rest of the shelf, so a full pool asks for nothing and
        // the top-up below names exactly the app that was adopted.
        pool.note_spawned("terminal", 1);
        pool.note_spawned("terminal", 2);
        pool.note_spawned("files", 3);
        pool.note_spawned("task", 4);
        assert!(!pool.wants("browser", host::now()), "already full");
        assert_eq!(pool.next_missing(host::now(), |_| true), None, "nothing missing");
        assert_eq!(pool.adopt("browser", false, &status), Some(7));
        // Out of the pool, and the pool now wants its replacement.
        assert_eq!(pool.held("browser"), 0);
        assert!(!pool.holds(7));
        assert!(pool.wants("browser", host::now()));
        assert_eq!(pool.next_missing(host::now(), |_| true).as_deref(), Some("browser"));
        // The same instance can never be adopted twice.
        assert_eq!(pool.adopt("browser", false, &status), None);
    }

    #[test]
    fn two_terminals_stand_by_and_both_open_instantly() {
        let (mut pool, status) = pool_with("terminal", &[3, 4]);
        assert_eq!(pool.held("terminal"), 2);
        assert!(!pool.wants("terminal", host::now()));
        // Back-to-back opens: both are swaps, oldest first.
        assert_eq!(pool.adopt("terminal", false, &status), Some(3));
        assert_eq!(pool.held("terminal"), 1);
        assert_eq!(pool.adopt("terminal", false, &status), Some(4));
        assert_eq!(pool.held("terminal"), 0);
        // A third open in the same breath falls back to cold, and the pool
        // is two short — one spawn per tick, so it tops up twice.
        assert_eq!(pool.adopt("terminal", false, &status), None);
        assert!(pool.wants("terminal", host::now()));
        pool.note_spawned("terminal", 9);
        assert!(pool.wants("terminal", host::now()));
        pool.note_spawned("terminal", 10);
        assert!(!pool.wants("terminal", host::now()));
        assert_eq!(pool.next_missing(host::now(), |_| true).as_deref(), Some("browser"));
    }

    #[test]
    fn a_dead_or_unconnected_warm_instance_falls_back_to_a_cold_spawn() {
        // Killed behind our back: not in the client table any more.
        let (mut pool, _) = pool_with("terminal", &[3, 4]);
        let gone = [
            WarmStatus { client: 3, alive: false, connected: false },
            WarmStatus { client: 4, alive: true, connected: true },
        ];
        assert_eq!(pool.adopt("terminal", false, &gone), Some(4));
        // The dead one was pruned on the way past, so the pool asks for
        // two replacements rather than counting a corpse.
        assert_eq!(pool.held("terminal"), 0);

        // Still building / still starting: alive but not connected. No
        // adoption (there is no frame to show), and it KEEPS its slot —
        // it will be ready for the next launch.
        let (mut pool, _) = pool_with("browser", &[5]);
        let starting = [WarmStatus { client: 5, alive: true, connected: false }];
        assert_eq!(pool.adopt("browser", false, &starting), None);
        assert_eq!(pool.held("browser"), 1);
        assert!(!pool.wants("browser", host::now()));

        // An app with nothing standing by: cold, quietly.
        let mut empty = WarmPool::new(true);
        assert_eq!(empty.adopt("terminal", false, &[]), None);
    }

    #[test]
    fn a_cwd_override_skips_adoption_and_keeps_the_instance() {
        // THE CARVE-OUT: a new terminal must open in the focused
        // terminal's cwd, and the warm shell already started elsewhere.
        let (mut pool, status) = pool_with("terminal", &[3, 4]);
        assert_eq!(pool.adopt("terminal", true, &status), None);
        // Nothing was consumed: the next launch WITHOUT an override is
        // still instant.
        assert_eq!(pool.held("terminal"), 2);
        assert_eq!(pool.adopt("terminal", false, &status), Some(3));
    }

    #[test]
    fn wm_no_warm_turns_the_pool_off_entirely() {
        assert!(warm_enabled(None));
        // An empty or 0 value is not a request.
        assert!(warm_enabled(Some("")));
        assert!(warm_enabled(Some("0")));
        assert!(!warm_enabled(Some("1")));
        assert!(!warm_enabled(Some("yes")));

        let mut off = WarmPool::new(false);
        assert!(!off.enabled());
        // Nothing is ever spawned…
        assert!(!off.wants("terminal", host::now()));
        assert_eq!(off.next_missing(host::now(), |_| true), None);
        // …and even a hand-fed instance is never adopted.
        off.note_spawned("terminal", 1);
        let status = [WarmStatus { client: 1, alive: true, connected: true }];
        assert_eq!(off.adopt("terminal", false, &status), None);
    }

    #[test]
    fn a_crash_loop_gives_up_quietly_after_three_a_minute() {
        let now = host::now();
        let mut pool = WarmPool::new(true);
        for i in 0..WARM_CRASH_LIMIT {
            assert!(pool.wants("browser", now), "attempt {}", i);
            pool.note_spawned("browser", i as ClientId);
            // Up, then dead before anyone could adopt it.
            let app = pool.forget(i as ClientId).expect("pooled");
            pool.note_crash(&app, now);
        }
        assert!(!pool.wants("browser", now), "the budget should be spent");
        assert_eq!(pool.next_missing(now, |_| true).as_deref(), Some("terminal"));
        // The budget is per app…
        assert!(pool.wants("terminal", now));
        // …and it is a WINDOW: a minute later the app is tried again.
        assert!(pool.wants("browser", now + WARM_CRASH_WINDOW + 1.0));
    }

    #[test]
    fn a_deliberate_close_costs_no_budget_and_tops_back_up() {
        // CTRL+ALT+DELETE closes the warm instances with everything else;
        // that is not a crash, so the pool refills at once instead of
        // spending the loop budget on the user's own gesture.
        let now = host::now();
        let mut pool = WarmPool::new(true);
        for id in 0..6 {
            pool.note_spawned("terminal", id);
            assert_eq!(pool.forget(id).as_deref(), Some("terminal"));
        }
        assert!(pool.wants("terminal", now));
        assert_eq!(pool.forget(99), None, "an unknown client is not ours");
    }

    #[test]
    fn every_warm_client_is_reachable_for_shutdown() {
        let mut pool = WarmPool::new(true);
        pool.note_spawned("terminal", 3);
        pool.note_spawned("terminal", 4);
        pool.note_spawned("browser", 1);
        assert_eq!(pool.clients(), vec![1, 3, 4]);
        assert!(pool.holds(4) && !pool.holds(5));
    }

    #[test]
    fn the_warm_env_is_the_one_the_apps_read() {
        // The contract with `makepad_wm_api::warm_start()`: a dormant app idles
        // (no samplers, no refresh) until `WmEvent::Adopted`. If these two
        // ever drift, a warm task manager silently burns a core.
        assert!(!makepad_wm_api::warm_start(), "MAKEPAD_WM_WARM_START leaked in");
        std::env::set_var(WARM_ENV.0, WARM_ENV.1);
        assert!(makepad_wm_api::warm_start());
        std::env::remove_var(WARM_ENV.0);
        assert!(!makepad_wm_api::warm_start());
    }

    #[test]
    fn manifest_values_come_from_the_package_table_only() {
        let toml = "[package]\nname = \"a\"\n\n[dependencies]\nname = \"b\"\n";
        assert_eq!(manifest_value(toml, "name").as_deref(), Some("a"));
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        // Ask the app to go first over its own socket (it may be a wrapper's
        // child), then reap the process we hold. A later window's slot holds the
        // app's sender: it never ends the app.
        if self.parent.is_some() {
            return;
        }
        if let Some(sender) = self.sender.take() {
            makepad_app_host::send_to_app(
                &sender,
                vec![makepad_studio_protocol::StudioToApp::Kill],
            );
        }
        if let Some(mut child) = self.child.take() {
            if let Some(pool) = &self.task_pool {
                makepad_app_host::launch::reap_child_group(child, makepad_app_host::launch::GROUP_KILL_GRACE, pool);
            } else {
                let _ = child.kill();
            }
        }
    }
}
