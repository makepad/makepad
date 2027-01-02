//! Inputs whose identity cannot be replaced by a live body transaction. Snapshot before
//! loading, so a checkout during load/parse is still observed when the watcher starts.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) type Stamp = Option<(std::time::SystemTime, u64)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Source,
    SourceDirectory(String),
    Provided,
    Build,
    Manifest,
    Std,
    /// a source of the running makepad binary itself (cargo's dep-info of the loader)
    Runner,
}

/// How the app's Cargo graph was resolved at boot, and what it resolved to.
#[derive(Clone)]
struct ResolvedGraph {
    workspace: String,
    package: String,
    flags: Vec<String>,
    /// the loader's features its provided closures were resolved with (run.rs unify_for)
    unify: Vec<crate::unitgraph::Unify>,
    shape: u64,
}

#[derive(Default, Clone)]
pub struct Inputs {
    pub(super) paths: BTreeMap<String, (Stamp, Kind)>,
    graph: Option<ResolvedGraph>,
    /// the folders of the graph's packages, downloaded ones aside
    packages: BTreeSet<String>,
    provided_dirs: BTreeSet<String>,
    /// Start of collection overlapped with loading the program.
    pub(super) deferred_since: Option<std::time::SystemTime>,
    /// Edits-ledger stamp captured before collection (`None` only for `Inputs::default()`).
    pub(super) edits_ledger: Option<Stamp>,
    pub(super) provided_check: Option<(std::sync::Arc<Vec<crate::srchash::SrcPkg>>, Option<&'static str>)>,
    /// the checkouts the inputs are in, each with the commit its HEAD named when they were
    /// stamped (the workspace's own first: Repositories::heads), and when (unix ms): the
    /// sources the run reads are these (None outside git, or during a git operation)
    pub(super) heads: Option<(Vec<(String, String)>, u64)>,
}

pub struct PendingInputs {
    state: PendingInputsState,
}

enum PendingInputsState {
    Ready(Inputs),
    Running(Option<std::thread::JoinHandle<Inputs>>),
}

impl PendingInputs {
    pub fn ready(inputs: Inputs) -> Self {
        Self { state: PendingInputsState::Ready(inputs) }
    }

    pub fn start(
        graph: &crate::unitgraph::Graph,
        std_dir: &str,
        workspace: &str,
        package: &str,
        cargo_flags: &[String],
        units: &crate::unitgraph::Units,
        unify: Vec<crate::unitgraph::Unify>,
        provided_check: Option<(std::sync::Arc<Vec<crate::srchash::SrcPkg>>, Option<&'static str>)>,
    ) -> Self {
        let (mut seed, dirs) = Inputs::collect_sync_head(graph, workspace);
        seed.deferred_since = Some(std::time::SystemTime::now());
        seed.provided_check = provided_check;
        seed.set_graph(workspace, package, cargo_flags, units, unify);
        let std_dir = std_dir.to_owned();
        let workspace = workspace.to_owned();
        let collect = move || {
            seed.collect_deferred_tail(dirs, &std_dir, &workspace);
            seed
        };
        // Hand off only after spawn succeeds, so a failed spawn uses the same stamps.
        let (send, recv) = std::sync::mpsc::channel();
        match crate::run_threads::spawn("run-watch-inputs", move || {
            let _z = crate::zone_alloc::compiler_thread();
            let job: Box<dyn FnOnce() -> Inputs + Send> = recv.recv().expect("watch inputs job");
            job()
        }) {
            Ok(handle) => {
                send.send(Box::new(collect)).expect("watch inputs worker");
                Self { state: PendingInputsState::Running(Some(handle)) }
            }
            Err(_) => Self::ready(collect()),
        }
    }

    pub fn finish(mut self) -> Inputs {
        match &mut self.state {
            PendingInputsState::Ready(seed) => std::mem::take(seed),
            PendingInputsState::Running(handle) => handle.take().unwrap().join().unwrap_or_else(|e| std::panic::resume_unwind(e)),
        }
    }
}

impl Drop for PendingInputs {
    fn drop(&mut self) {
        if let PendingInputsState::Running(handle) = &mut self.state {
            if let Some(h) = handle.take() { let _ = h.join(); }
        }
    }
}

/// Whether `path` lies in another OS's source tree (`src/backend/linux/..`, `src/os/windows/..`):
/// such a file is no input of this app. Build scripts declare whole crates as their inputs, so
/// cargo's dep-info lists these too; only the directory names tell them apart.
fn other_os(path: &Path) -> bool {
    const OURS: &[&str] = if cfg!(target_vendor = "apple") { &["apple", "macos", "ios"] }
        else if cfg!(target_os = "windows") { &["windows"] }
        else if cfg!(target_os = "android") { &["android", "linux"] }
        else { &["linux"] };
    path.iter().filter_map(|c| c.to_str()).skip_while(|c| *c != "src")
        .any(|c| matches!(c, "apple" | "macos" | "ios" | "linux" | "windows" | "android") && !OURS.contains(&c))
}

/// What a resolved graph is: its units (packages with their versions, targets, features and
/// dependency edges). A lockfile or manifest change that leaves this alone is not this app's.
fn graph_shape(units: &crate::unitgraph::Units) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{units:?}").hash(&mut h);
    h.finish()
}

impl Inputs {
    fn insert(&mut self, path: &Path, kind: Kind) {
        if other_os(path) { return; }
        let path = path.to_string_lossy().into_owned();
        let stamp = super::stamp(&path);
        self.paths.insert(path, (stamp, kind));
    }

    fn protected(&mut self, path: &Path, root: &Path, kind: Kind) {
        self.insert(path, kind.clone());
        // Watch directories below a package root: unrelated root-file replacements must not
        // restart makepad. Std retains its whole-tree watch. Outside includes get no parents.
        let mut parent = path.parent();
        while let Some(dir) = parent.filter(|p| p.starts_with(root) && (*p != root || kind == Kind::Std)) {
            if self.paths.contains_key(dir.to_string_lossy().as_ref()) { break; }
            self.insert(dir, if kind == Kind::Manifest { Kind::Provided } else { kind.clone() });
            parent = dir.parent();
        }
    }

    pub fn collect(graph: &crate::unitgraph::Graph, std_dir: &str, workspace: &str) -> Self {
        let (mut inputs, dirs) = Self::collect_sync_head(graph, workspace);
        inputs.collect_deferred_tail(dirs, std_dir, workspace);
        inputs
    }

    fn collect_sync_head(graph: &crate::unitgraph::Graph, workspace: &str) -> (Self, Vec<(String, bool)>) {
        let mut inputs = Self::default();
        inputs.edits_ledger = Some(crate::vfs::edits_ledger_stamp());
        let mut dirs = Vec::new();
        // A provided crate's source identity includes its compiled dependencies too.
        let mut pending: Vec<_> = graph.pkg.iter().enumerate().filter(|(_, (_, name, _))| crate::provided::registered(name)).map(|(i, _)| i).collect();
        let mut seen = BTreeSet::new();
        while let Some(i) = pending.pop() {
            if !seen.insert(i) { continue; }
            if let Some((dir, _, _)) = graph.pkg.get(i) { inputs.provided_dirs.insert(dir.clone()); }
            if let Some(krate) = graph.crates.get(i) { pending.extend(krate.deps.iter().map(|d| d.0)); }
        }
        for (dir, _, _) in graph.pkg.iter().chain(graph.raw.iter().map(|u| &u.pkg)) {
            if dir.is_empty() || dir.contains("/.cargo/registry/") || dir.contains("/.cargo/git/") || !inputs.packages.insert(dir.clone()) { continue; }
            let provided = inputs.provided_dirs.contains(dir);
            dirs.push((dir.clone(), provided));
            inputs.insert(&Path::new(dir).join("Cargo.toml"), Kind::Manifest);
            if !provided { inputs.insert(&Path::new(dir).join("Cargo.lock"), Kind::Manifest); }
        }
        for script in &graph.build_scripts { inputs.insert(Path::new(&script.src_path), Kind::Build); }
        for name in ["Cargo.toml", "Cargo.lock"] { inputs.insert(&Path::new(workspace).join(name), Kind::Manifest); }
        (inputs, dirs)
    }

    fn collect_deferred_tail(&mut self, dirs: Vec<(String, bool)>, std_dir: &str, workspace: &str) {
        for (dir, provided) in dirs {
            let root = Path::new(&dir);
            if provided {
                for (_, path) in crate::srchash::compiled_files(root) {
                    if !self.paths.contains_key(path.to_string_lossy().as_ref()) {
                        self.protected(&path, root, Kind::Provided);
                    }
                }
                let build = root.join("build.rs");
                if !self.paths.contains_key(build.to_string_lossy().as_ref()) && crate::vfs::is_file(&build) {
                    self.insert(&build, Kind::Provided);
                }
            } else {
                self.collect_non_provided_dir(root, &dir, true);
            }
        }
        let mut files = Vec::new();
        crate::srchash::files(Path::new(std_dir), "", &mut files);
        for (_, path) in files {
            if !matches!(self.paths.get(path.to_string_lossy().as_ref()), Some((_, Kind::Manifest | Kind::Build))) {
                self.protected(&path, Path::new(std_dir), Kind::Std);
            }
        }
        self.read_heads(workspace);
    }

    /// The commits the watched files' checkouts are at now.
    pub(super) fn read_heads(&mut self, workspace: &str) {
        let mut repos = super::git::Repositories::default();
        repos.include(self.paths.keys().map(String::as_str));
        self.heads = repos.heads(workspace).map(|h| (h, super::unix_ms(std::time::SystemTime::now()) as u64));
    }

    fn collect_non_provided_dir(&mut self, dir: &Path, package: &str, is_root: bool) {
        if other_os(dir) { return; }
        self.insert(dir, Kind::SourceDirectory(package.to_owned()));
        let Ok(entries) = crate::vfs::read_dir(dir) else { return };
        for (name, is_dir) in entries {
            if name.starts_with('.') || name == "target" { continue; }
            let child = dir.join(&name);
            if is_dir {
                if !crate::vfs::is_file(child.join("Cargo.toml")) {
                    self.collect_non_provided_dir(&child, package, false);
                }
            } else if is_root && (name == "Cargo.toml" || name == "Cargo.lock") {
                continue; // Manifest and build-script stamps belong to collect_sync_head.
            } else if child.extension().is_some_and(|ext| ext == "rs") && !self.paths.contains_key(child.to_string_lossy().as_ref()) {
                self.insert(&child, Kind::Source);
            }
        }
    }

    /// Classifies a loaded source that disappeared before the deferred directory walk.
    pub(super) fn missing_loaded_kind(&self, path: &str, std_dir: &str) -> Kind {
        if !std_dir.is_empty() && crate::vfs::relative_path(path, std_dir).is_some() {
            Kind::Std
        } else if self.provided_dirs.iter().any(|dir| crate::vfs::relative_path(path, dir).is_some()) {
            Kind::Provided
        } else {
            Kind::Source
        }
    }

    /// Directory stamps catch new modules even before a `mod` declaration is
    /// saved. Walk children only when discovering a directory; later scans read
    /// just the directories whose identities changed, including empty ones.
    fn discover_source_dir(&mut self, dir: &Path, package: &str, added: &mut Vec<String>) {
        if other_os(dir) { return; }
        let path = dir.to_string_lossy().into_owned();
        if !self.paths.contains_key(&path) {
            self.insert(dir, Kind::SourceDirectory(package.into()));
            added.push(path);
        }
        let Ok(entries) = crate::vfs::read_dir(dir) else { return };
        for (name, is_dir) in entries {
            if name.starts_with('.') || name == "target" { continue; }
            let child = dir.join(name);
            if other_os(&child) { continue; }
            let path = child.to_string_lossy().into_owned();
            if self.paths.contains_key(&path) { continue; }
            if is_dir {
                if !crate::vfs::is_file(child.join("Cargo.toml")) {
                    self.discover_source_dir(&child, package, added);
                }
            } else if child.extension().is_some_and(|e| e == "rs") {
                self.insert(&child, Kind::Source);
                added.push(path);
            }
        }
    }

    pub(super) fn discover_sources<'a>(&mut self, changed: impl Iterator<Item = &'a str>) -> Vec<String> {
        let dirs: Vec<_> = changed.filter_map(|path| match self.paths.get(path).map(|p| &p.1) {
            Some(Kind::SourceDirectory(package)) if self.paths[path].0 != super::stamp(path) => Some((path.to_string(), package.clone())),
            _ => None,
        }).collect();
        let mut added = Vec::new();
        for (dir, package) in dirs {
            self.paths.get_mut(&dir).unwrap().0 = super::stamp(&dir);
            self.discover_source_dir(Path::new(&dir), &package, &mut added);
        }
        added
    }

    /// The graph `units` the app was resolved to (`graph_moved` resolves it again).
    pub fn set_graph(&mut self, workspace: &str, package: &str, flags: &[String], units: &crate::unitgraph::Units, unify: Vec<crate::unitgraph::Unify>) {
        self.graph = Some(ResolvedGraph { workspace: workspace.into(), package: package.into(), flags: flags.to_vec(), unify, shape: graph_shape(units) });
    }

    /// Whether `path` is a manifest or lockfile of the app's graph.
    pub(super) fn is_manifest(&self, path: &str) -> bool {
        matches!(self.paths.get(path).map(|x| &x.1), Some(Kind::Manifest))
    }

    /// Whether the app's resolved graph differs from the one it runs (resolved again from the
    /// manifests and the lockfile as they are now; one that does not resolve differs).
    pub(super) fn graph_moved(&self, sess: &std::sync::Arc<crate::Session>) -> bool {
        let Some(g) = &self.graph else { return true };
        crate::unitgraph::unit_graph(sess, &g.workspace, &g.package, &g.flags, false, &g.unify).map_or(true, |units| graph_shape(&units) != g.shape)
    }

    /// The loader binary's own sources ([`runner_paths`]). Outside the target directory only. A
    /// file newer than the binary has no stamp: the binary is already older than it, so the first
    /// scan sees it as changed. Read once per process.
    pub(super) fn add_runner(&mut self) {
        static RUNNER: std::sync::OnceLock<Vec<(String, Stamp)>> = std::sync::OnceLock::new();
        let workspace = self.graph.as_ref().map(|g| g.workspace.clone()).unwrap_or_else(crate::run::workspace_dir);
        let runner = RUNNER.get_or_init(|| {
            let _k = crate::zone_alloc::kept();
            let Some(exe) = super::host::loader() else { return Vec::new() };
            let built = std::fs::metadata(&exe).and_then(|m| m.modified()).ok();
            let target = super::host::target_dir(&exe);
            let picked = super::host::picked(&exe);
            let mut out = Vec::new();
            for path in runner_paths(&exe, &workspace) {
                if target.as_ref().is_some_and(|t| Path::new(&path).starts_with(t)) { continue; }
                // the devhub linked into the binary (its CLI) is no part of a running app: no
                // "Update ready" on every app for a devhub landing
                if path.contains("/libs/devhub/") { continue; }
                // a file newer than this binary: an edit it was built before, so its first look
                // says changed. Not for a binary picked by the content of its inputs: there the
                // time only says a checkout rewrote the file (CI flips a tree between pins, and
                // every leg offered a restart for sources its JIT was built from)
                let stamp = super::stamp(&path).filter(|s| picked || built.is_none_or(|b| s.0 <= b));
                out.push((path, stamp));
            }
            out
        });
        for (path, stamp) in runner {
            if other_os(Path::new(path)) { continue; }
            self.paths.entry(path.clone()).or_insert((*stamp, Kind::Runner));
        }
    }

    /// The inputs whose change needs a new makepad process (not a patch): provided crates,
    /// std, makepad's own sources, the Cargo graph and build scripts.
    pub(super) fn process_paths(&self, keep: &dyn Fn(&str) -> bool) -> Vec<String> {
        self.paths.iter().filter(|(p, (_, k))| !matches!(k, Kind::Source | Kind::SourceDirectory(_)) && keep(p)).map(|(p, _)| p.clone()).collect()
    }

    /// The folder workspace-relative paths start at (the graph's workspace, else the run's).
    pub(super) fn workspace(&self) -> String {
        crate::vfs::normalize_path(&self.graph.as_ref().map(|g| g.workspace.clone()).unwrap_or_else(crate::run::workspace_dir))
    }

    /// Files that can produce a reload event: unloaded sources are read only when loaded.
    /// Keep absent inputs too (a deleted source or a lockfile that has not been created yet).
    /// `keep` picks paths before any is looked at (a live session asks about its few saves).
    pub(super) fn source_paths(&self, loaded: impl Iterator<Item = String>, keep: &dyn Fn(&str) -> bool) -> Vec<String> {
        let workspace = self.workspace();
        let roots: Vec<_> = Path::new(&workspace).ancestors().map(|p| p.to_string_lossy().into_owned()).collect();
        let paths = self.process_paths(keep).into_iter().chain(loaded).chain(crate::native_macros::paths().into_iter().filter(|p| keep(p)));
        paths.filter(|p| !crate::vfs::is_dir(p)).map(|p| {
            // Dependencies outside the workspace use ../; another drive has no relative path.
            roots.iter().enumerate().find_map(|(up, root)| {
                crate::vfs::relative_path(&p, root).map(|rel| format!("{}{rel}", "../".repeat(up)))
            }).unwrap_or_else(|| crate::vfs::normalize_path(&p))
        }).collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// Whether a workspace-relative path lies in no package of the app's graph, nor in std: no
    /// crate's own folder holds it (a lane's scratch file in its worktree).
    pub(super) fn outside_packages(&self, rel: &str, std_dir: &str) -> bool {
        let path = format!("{}/{rel}", self.workspace());
        !self.packages.iter().map(String::as_str).chain([std_dir]).any(|dir| crate::vfs::relative_path(&path, dir).is_some())
    }

    /// Native bindings and the compile unit's std are shared by every domain. A fresh app
    /// domain cannot replace them; keep the current app and report the host restart instead.
    /// An input of makepad's own process (not a program source a patch can take).
    pub(super) fn process_input(&self, path: &str) -> bool {
        matches!(self.paths.get(path).map(|x| &x.1), Some(Kind::Provided | Kind::Std | Kind::Runner | Kind::Manifest | Kind::Build))
    }

    pub(super) fn host_restart_required<'a>(&self, paths: impl Iterator<Item = &'a str>) -> bool {
        paths.into_iter().any(|path| matches!(self.paths.get(path).map(|x| &x.1), Some(Kind::Provided | Kind::Std | Kind::Runner)))
    }

    pub(super) fn restart_reason<'a>(&self, paths: impl Iterator<Item = &'a str>) -> Option<&'static str> {
        let mut reason = None;
        for path in paths {
            match self.paths.get(path).map(|x| &x.1) {
                Some(Kind::Provided) => return Some("the Splash VM or other provided sources changed"),
                Some(Kind::Std) => reason = Some("Relax's std changed"),
                Some(Kind::Runner) => { if reason.is_none() { reason = Some("Relax's own sources changed"); } }
                Some(Kind::Manifest) => { if reason.is_none() { reason = Some("the Cargo graph changed"); } }
                Some(Kind::Build) => { if reason.is_none() { reason = Some("a build script changed"); } }
                Some(Kind::Source | Kind::SourceDirectory(_)) | None => {}
            }
        }
        // The watcher settles the whole tree, including git operations. Batch
        // size alone is never a reason to refuse a source transaction.
        reason
    }
}

/// The files the loader `exe` runs: for a cargo build, its dep-info `<exe>.d` (every file the
/// binary was built from); for a JIT devhub picked by its inputs' content ([`super::host::picked`]),
/// its `<exe>.inputs` (repo-relative, lease/loaders.rs) in the workspace it was picked for. The
/// `makepad.d` beside a picked binary is another build's, of another checkout: a lane's session
/// watched the box's checkout, and its lane's own JIT sources were no input of it (W3752,
/// 11-06). None for a binary with neither.
fn runner_paths(exe: &Path, workspace: &str) -> Vec<String> {
    if super::host::picked(exe) {
        let Some(name) = exe.file_name() else { return Vec::new() };
        let Ok(text) = std::fs::read_to_string(exe.with_file_name(format!("{}.inputs", name.to_string_lossy()))) else { return Vec::new() };
        return text.lines().filter(|l| !l.is_empty()).map(|rel| crate::vfs::normalize_path(&format!("{workspace}/{rel}"))).collect();
    }
    std::fs::read_to_string(exe.with_extension("d")).map(|text| dep_info_paths(&text)).unwrap_or_default()
}

/// The prerequisites of a cargo dep-info file (`target: a b\ c ...`; `\ ` is a space in a
/// path), one rule per line.
fn dep_info_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(at) = line.find(": ") else { continue };
        let mut cur = String::new();
        let mut chars = line[at + 2..].chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&' ') => { cur.push(' '); chars.next(); }
                ' ' => { if !cur.is_empty() { out.push(std::mem::take(&mut cur)); } }
                c => cur.push(c),
            }
        }
        if !cur.is_empty() { out.push(cur); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pass_collect_matches_reference_paths_and_kinds() {
        let dir = std::env::temp_dir().join(format!("relax-watch-collect-{}", std::process::id()));
        let std = dir.join("std");
        let app = dir.join("app");
        let dep = dir.join("dep");
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(&dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n");
        write(&app.join("Cargo.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = { path = \"../dep\" }\n");
        write(&dep.join("Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        let os_file = if cfg!(target_os = "windows") { "src/os/linux/a.rs" } else { "src/os/windows/a.rs" };
        for path in ["src/lib.rs", "src/more/a.rs", "nested/Cargo.toml", "nested/src/lib.rs", ".git/a.rs", "target/debug/a.rs", "src/more/Cargo.lock", os_file] {
            write(&app.join(path), "");
        }
        write(&dep.join("src/lib.rs"), "");
        write(&dep.join("build.rs"), "fn main() {}");
        write(&std.join("core/lib.rs"), "");
        let workspace = dir.to_str().unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let units = crate::unitgraph::unit_graph(&session, workspace, "app", &[], false, &[]).unwrap();
        let graph = crate::unitgraph::load(&units, false, false).unwrap();
        let sync = Inputs::collect(&graph, std.to_str().unwrap(), workspace);
        let start = || PendingInputs::start(&graph, std.to_str().unwrap(), workspace, "app", &[], &units, vec![], None);
        let result = start().finish();
        assert_eq!(sync.paths, result.paths);
        assert_eq!(sync.packages, result.packages);
        assert_eq!(sync.deferred_since, None);
        assert!(result.deferred_since.is_some());
        for (path, kind) in [(dep.join("build.rs"), Kind::Build), (app.join("Cargo.lock"), Kind::Manifest),
            (dir.join("Cargo.lock"), Kind::Manifest), (app.join("src/more/a.rs"), Kind::Source),
            (dep.join("src/lib.rs"), Kind::Source), (std.join("core/lib.rs"), Kind::Std)] {
            assert_eq!(result.paths.get(path.to_str().unwrap()).map(|x| &x.1), Some(&kind), "{}", path.display());
        }
        for skipped in ["nested", "nested/src/lib.rs", ".git/a.rs", "target/debug/a.rs", "src/more/Cargo.lock", os_file] {
            assert!(!result.paths.contains_key(app.join(skipped).to_str().unwrap()), "{skipped}");
        }
        drop(start());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconcile_deferred_stamps_catches_mid_boot_source_edit() {
        use super::super::{build_watch_files_from_prog, stamp, DEFERRED_INVALID_STAMP};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("relax-mid-boot-{}", std::process::id()));
        let app = dir.join("pkg/src");
        let std = dir.join("std");
        let core = std.join("core/src");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&core).unwrap();
        let paths = ["lib", "edited", "deleted_missing", "deleted_in_inputs", "untouched_recent", "untouched_old"]
            .map(|name| app.join(format!("{name}.rs")).to_str().unwrap().to_string());
        std::fs::write(&paths[0], "mod edited; mod deleted_missing; mod deleted_in_inputs; mod untouched_recent; mod untouched_old;").unwrap();
        for p in &paths[1..] { std::fs::write(p, "pub const A: u8 = 1;").unwrap(); }
        let std_lib = core.join("lib.rs");
        let gone = core.join("gone.rs").to_str().unwrap().to_string();
        let synth = dir.join("synth.rs");
        std::fs::write(&std_lib, "mod gone;").unwrap();
        std::fs::write(&gone, "").unwrap();
        std::fs::write(&synth, "").unwrap();
        let session = std::sync::Arc::new(crate::Session::default());
        let mut prog = crate::program::Program::new(&session);
        for (name, path) in [("app", paths[0].as_str()), ("core", std_lib.to_str().unwrap()), ("synth", synth.to_str().unwrap())] {
            prog.load_crate(name, path, 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        }
        let loaded = prog.current_source_files(|_| true);
        prog.file_paths[loaded[synth.to_str().unwrap()] as usize] = "memory/synth.rs".into();
        let mut inputs = Inputs { deferred_since: Some(SystemTime::now()), ..Default::default() };
        std::fs::write(&paths[1], "pub const A: u8 = 2;").unwrap();
        for p in [&paths[2], &paths[3], &gone] { std::fs::remove_file(p).unwrap(); }
        for i in [0, 1, 3, 4, 5] { inputs.insert(Path::new(&paths[i]), Kind::Source); }
        inputs.insert(&std_lib, Kind::Std);
        let old = Some((UNIX_EPOCH + Duration::from_secs(1), 20));
        inputs.paths.get_mut(&paths[5]).unwrap().0 = old;
        let mut control = inputs.clone();
        control.deferred_since = None;
        let std_dir = std.to_str().unwrap();
        let files = build_watch_files_from_prog(&prog, &mut inputs, std_dir);
        let get = |p: &str| files.iter().find(|f| f.0 == p).unwrap();
        for p in [&paths[1], &paths[2], &paths[3], &gone] {
            assert_eq!(get(p).2, DEFERRED_INVALID_STAMP, "{p}");
            assert_ne!(get(p).2, stamp(p), "{p}");
        }
        for p in [&paths[2], &gone] { assert_eq!(get(p).1, loaded[p], "{p} loaded identity"); }
        assert_eq!(inputs.paths[&paths[2]].1, Kind::Source);
        assert_eq!(inputs.restart_reason(std::iter::once(paths[2].as_str())), None);
        assert_eq!(inputs.paths[&gone].1, Kind::Std);
        assert!(inputs.process_input(&gone));
        assert_eq!(inputs.restart_reason(std::iter::once(gone.as_str())), Some("Relax's std changed"));
        assert_eq!(get(&paths[4]).2, inputs.paths[&paths[4]].0);
        assert_eq!(get(&paths[5]).2, old);
        assert!(!inputs.paths.contains_key("memory/synth.rs"));
        assert!(!files.iter().any(|f| f.0 == "memory/synth.rs"));
        let sync = build_watch_files_from_prog(&prog, &mut control, std_dir);
        for p in [&paths[2], &gone] {
            assert!(!sync.iter().any(|f| &f.0 == p) && !control.paths.contains_key(p));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn deferred_mounted_store_save_before_watch_registration_is_caught_on_first_round() {
        isolated_test!(deferred_mounted_store_save_before_watch_registration_is_caught_on_first_round);
        use super::super::{build_watch_files_from_prog, initial_ledger, Look, Virtual, DEFERRED_INVALID_STAMP};
        use crate::value_tests::vfs_store::Fixture;
        use std::time::{SystemTime, UNIX_EPOCH};

        let rel = "app/src/lib.rs";
        let fixture = Fixture::new(&[(rel, b"pub fn v() -> u32 { 1 }\n")]);
        let root = "/relax-boot-ledger/vfs/m";
        crate::vfs::mount(root, fixture.store.clone(), &fixture.commit).unwrap();
        let edits = std::env::temp_dir().join(format!("relax-boot-ledger-{}", std::process::id()));
        std::fs::create_dir_all(edits.join("app/src")).unwrap();
        crate::vfs::set_edits(Some(edits.clone()));
        let path = format!("{root}/{rel}");
        let load = || {
            let session = std::sync::Arc::new(crate::Session::default());
            let mut prog = crate::program::Program::new(&session);
            prog.load_crate("app", &path, 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
            prog
        };
        let head = || Inputs {
            deferred_since: Some(SystemTime::now()),
            edits_ledger: Some(crate::vfs::edits_ledger_stamp()),
            ..Default::default()
        };
        let store_stamp = Some((UNIX_EPOCH, 0));
        let prog = load();
        let mut inputs = head();
        assert_eq!(inputs.edits_ledger, Some(None));
        inputs.insert(Path::new(&path), Kind::Source);
        assert_eq!(inputs.paths[&path].0, store_stamp);
        let files = build_watch_files_from_prog(&prog, &mut inputs, "");
        let k = files.iter().position(|f| f.0 == path).unwrap();
        assert_eq!(files[k].2, store_stamp);

        std::fs::write(edits.join(rel), b"pub fn v() -> u32 { 2 }\n").unwrap();
        let record = edits.join(".makepad-run-edits");
        std::fs::write(&record, b"app/src/lib.rs\tnew\n").unwrap();
        let mut ledger = initial_ledger(&inputs, &files);
        let virt = Virtual::of(&files);
        let after = crate::vfs::edits_ledger_stamp();
        assert!(after.is_some());
        assert!(ledger.round(after, true, None, &[], &virt.is).contains(&k));
        assert_ne!(Look::new().stamp(&virt, k, &path), files[k].2);
        assert!(!ledger.round(after, true, None, &[], &virt.is).contains(&k));

        // The program read the overlay before a take-back, and the walk saw the base.
        let overlay = load();
        let mut inputs = head();
        assert_eq!(inputs.edits_ledger, Some(after));
        std::fs::remove_file(edits.join(rel)).unwrap();
        std::fs::remove_file(record).unwrap();
        inputs.insert(Path::new(&path), Kind::Source);
        assert_eq!(inputs.paths[&path].0, store_stamp);
        let files = build_watch_files_from_prog(&overlay, &mut inputs, "");
        assert_eq!(files.iter().find(|f| f.0 == path).unwrap().2, DEFERRED_INVALID_STAMP);
        assert_eq!(initial_ledger(&inputs, &files).0, DEFERRED_INVALID_STAMP);
        crate::vfs::set_edits(None);
        std::fs::remove_dir_all(edits).unwrap();
    }

    #[test]
    fn package_boundary_and_non_patchable_inputs() {
        let mut inputs = Inputs::default();
        inputs.insert(Path::new("app/a.rs"), Kind::Source);
        inputs.insert(Path::new("app/b.rs"), Kind::Source);
        inputs.insert(Path::new("dep/c.rs"), Kind::Source);
        assert_eq!(inputs.restart_reason(["app/a.rs", "app/b.rs"].into_iter()), None);
        // a multi-package edit (app + its library) is patched
        assert_eq!(inputs.restart_reason(["app/a.rs", "dep/c.rs"].into_iter()), None);
        // a settled checkout-sized batch patches together too
        let many: Vec<String> = (0..32).map(|i| format!("bulk/{i}.rs")).collect();
        for p in &many { inputs.insert(Path::new(p), Kind::Source); }
        assert_eq!(inputs.restart_reason(many.iter().map(|s| s.as_str())), None);
        let pkgs: Vec<String> = (0..8).map(|i| format!("p{i}/a.rs")).collect();
        for p in &pkgs { inputs.insert(Path::new(p), Kind::Source); }
        assert_eq!(inputs.restart_reason(pkgs.iter().map(|s| s.as_str())), None);
        for kind in [Kind::Provided, Kind::Build, Kind::Manifest, Kind::Std, Kind::Runner] {
            inputs.insert(Path::new("changed"), kind);
            assert!(inputs.restart_reason(["changed"].into_iter()).is_some());
        }
    }

    #[test]
    fn a_picked_jit_runs_the_sources_of_the_tree_it_was_picked_for() {
        let dir = std::env::temp_dir().join(format!("relax-runner-paths-{}", std::process::id()));
        let host = dir.join("target/host");
        std::fs::create_dir_all(&host).unwrap();
        // the target's own build is of the box's checkout; the picked binary is the lane tree's
        std::fs::write(host.join("makepad.d"), format!("{}/makepad: /box/libs/relax/base/src/vfs.rs\n", host.display())).unwrap();
        std::fs::write(host.join("makepad.jit-0123456789abcdef01234567.inputs"), "libs/relax/base/src/vfs.rs\ntools/run/src/main.rs\n").unwrap();
        let picked = host.join("makepad.jit-0123456789abcdef01234567");
        assert!(super::super::host::picked(&picked));
        assert_eq!(runner_paths(&picked, "/lane"), ["/lane/libs/relax/base/src/vfs.rs", "/lane/tools/run/src/main.rs"]);
        let built = host.join("makepad");
        assert!(!super::super::host::picked(&built));
        assert_eq!(runner_paths(&built, "/lane"), ["/box/libs/relax/base/src/vfs.rs"], "cargo's own build runs what its dep-info names");
        // a store's binary keeps no inputs file: it names none
        assert!(runner_paths(&dir.join("makepad.jit-89abcdef0123456789abcdef"), "/lane").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dep_info() {
        let d = "/t/release/makepad: /w/a.rs /w/my\\ dir/b.rs /w/Cargo.toml\n\n/w/a.rs:\n";
        assert_eq!(dep_info_paths(d), ["/w/a.rs", "/w/my dir/b.rs", "/w/Cargo.toml"]);
    }
}
