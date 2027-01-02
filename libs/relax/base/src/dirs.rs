//! Where makepad run keeps what it writes: like cargo's build output, everything for a workspace
//! lives in `<target dir>/relax` (the "run dir"), where the target dir is what `cargo metadata`
//! reports as `target_directory` (resolve::target_dir: CARGO_TARGET_DIR, then cargo config's
//! `build.target-dir`, then `<workspace root>/target`). `cargo clean` removes it with the rest of
//! the build output, and a fresh checkout is cold. There is no per-user cache.
//!
//! Inside the run dir:
//!   cache/                  the store files (code, front images, graph certificates,
//!                           the collected program image): store.rs
//!   registry/               crates.io packages downloaded for this workspace (registry.rs)
//!   git.lock                the commits git dependencies were pinned to when Cargo.lock does not
//!                           list them (resolve.rs; their stores are the run home's, gitstore.rs)
//!   startup/<pkg>.startup   the startup manifest of `makepad run --ahead=aot-max|aot-min`
//!   build-scripts/<hex>/, build/<crate>-<hex>/out   build script units and OUT_DIRs (as deep
//!                           as cargo's: scripts find the workspace 5 folders above OUT_DIR)
//!   serve/                  the `makepad serve` endpoint
//!
//! A git store run (the loader's `run <git url>`) has no workspace on disk: its workspace is
//! virtual (vfs.rs, `<run home>/vfs/<label>`). Its run dir is
//! `<run home>/target/<8 hex of the virtual workspace root>`, next to the loader's git stores
//! in the same per-user folder the loader installs to.
//!
//! RELAX_CACHE_DIR replaces the whole run dir: for tests and measurement only. A run
//! that starts another run for the same program (a build script) hands its run dir over
//! with `makepad run --run-dir <dir>` (set_relax_dir).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

static SET: OnceLock<PathBuf> = OnceLock::new();
static SET_WORKSPACE: OnceLock<String> = OnceLock::new();
static DEFAULT: OnceLock<PathBuf> = OnceLock::new();

// A producer's writers run on the Relax pool. Keep their path identity separate
// from where the producer actually writes files, including its build scripts.
static TARGET_ANCHORS: std::sync::RwLock<Option<Anchors>> = std::sync::RwLock::new(None);
static HAS_TARGET_ANCHORS: AtomicBool = AtomicBool::new(false);

/// Change only between loads, with all writers quiescent. Returns the previous
/// override so a caller can restore it without changing the process defaults.
pub fn set_target_anchors_override(target: Option<Anchors>) -> Option<Anchors> {
    let mut slot = TARGET_ANCHORS.write().unwrap_or_else(|e| e.into_inner());
    let old = std::mem::replace(&mut *slot, target);
    HAS_TARGET_ANCHORS.store(slot.is_some(), Ordering::Release);
    old
}

fn with_target_anchors<T>(f: impl FnOnce(&Anchors) -> T) -> Option<T> {
    if !HAS_TARGET_ANCHORS.load(Ordering::Acquire) { return None; }
    TARGET_ANCHORS.read().unwrap_or_else(|e| e.into_inner()).as_ref().map(f)
}

/// An absolute, lexically normalized anchor directory.
fn absolute_dir(dir: &str) -> String {
    let path = std::path::absolute(dir).unwrap_or_else(|_| PathBuf::from(dir));
    crate::vfs::normalize_path(&path.to_string_lossy())
}

/// The anchors fixed once per process, before std is located. A cache opened with
/// Anchors::current also anchors an installed std outside these directories.
fn anchors() -> &'static [(&'static str, String)] {
    static ANCHORS: OnceLock<Vec<(&'static str, String)>> = OnceLock::new();
    ANCHORS.get_or_init(|| crate::zone_alloc::kept_with(|| {
        let mut v = vec![("run", absolute_dir(&relax_dir().to_string_lossy())), ("cargo", absolute_dir(&crate::git::cargo::home().to_string_lossy()))];
        if let Ok(root) = crate::resolve::find_root(&workspace_dir()) { v.push(("ws", absolute_dir(&root))); }
        v
    }))
}

/// The longest normalized containing anchor, with component-wise containment on every OS.
fn anchor_from<'a>(path: &str, anchors: impl Iterator<Item = (&'a str, &'a str)>) -> Option<String> {
    let path = crate::vfs::normalized_path(path);
    anchors.filter_map(|(tag, dir)| {
        let dir = crate::vfs::normalized_path(dir);
        crate::vfs::relative(&path, &dir).map(|rel| (dir.len(), tag, rel))
    }).max_by_key(|(len, _, _)| *len).map(|(_, tag, rel)| format!("\0{tag}\0{rel}"))
}

/// Chooses an anchored spelling from an explicit list, independent of process state.
fn anchor_in(path: &str, anchors: &[(&'static str, String)]) -> Option<String> {
    anchor_from(path, anchors.iter().map(|(tag, dir)| (*tag, dir.as_str())))
}

/// The persisted spelling of a path under its longest anchor; unrelated paths stay borrowed.
pub fn anchored(path: &str) -> std::borrow::Cow<'_, str> {
    with_target_anchors(|a| a.anchored(path)).unwrap_or_else(|| anchor_in(path, anchors()))
        .map_or(std::borrow::Cow::Borrowed(path), std::borrow::Cow::Owned)
}

/// The absolute anchor locations as one key input (the worktree).
pub fn anchors_key() -> u128 {
    with_target_anchors(Anchors::key).unwrap_or_else(|| key_of(anchors()))
}

fn key_of(anchors: &[(&'static str, String)]) -> u128 {
    let mut h = crate::sip::Sip128::new();
    h.str("relax-anchors");
    for (tag, dir) in anchors { h.str(tag); h.str(dir); }
    h.finish128()
}

/// The anchors a code cache is opened against, held as a value (two checkouts in one test are two
/// values): the process's (`run`, `cargo`, `ws`), and where the sources no checkout owns lie --
/// the cargo home, and std's sources when no checkout anchor holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchors {
    /// (tag, absolute normalized dir), as anchors() has them
    dirs: Vec<(&'static str, String)>,
    /// std's sources (absolute, normalized)
    std: String,
    /// (tag, the folder as this checkout's own paths print it), for an anchor whose printed
    /// spelling is not its normalized one (Windows: `C:\ws` for `c:/ws`): `learn_printed`
    printed: Vec<(&'static str, String)>,
}

/// The tag suffix of a marker that names an anchor's printed folder (`Anchors::anchored_printed`):
/// the rest after it is as printed, its separator first.
const PRINTED: &str = ":p";

impl Anchors {
    /// This process's: anchors() and `std`, std's source folder.
    pub fn current(std: &str) -> Anchors {
        with_target_anchors(Clone::clone).unwrap_or_else(|| {
            let mut dirs = anchors().to_vec();
            let std = absolute_dir(std);
            if !std.is_empty() && !dirs.iter().any(|(_, dir)| crate::vfs::is_under_normalized(&std, dir)) {
                dirs.push(("std", std.clone()));
            }
            Anchors { dirs, std, printed: Vec::new() }
        })
    }

    /// The anchors `dirs` (each made absolute) with std at `std`.
    pub fn of(dirs: &[(&'static str, &str)], std: &str) -> Anchors {
        Anchors { dirs: dirs.iter().map(|(tag, dir)| (*tag, absolute_dir(dir))).collect(), std: absolute_dir(std), printed: Vec::new() }
    }

    /// Learns how this checkout's own paths (its program's files, as it spells them) print each
    /// anchor's folder, where not as its normalized spelling: a path less as many trailing
    /// components as its part under the anchor has, when that normalizes to the anchor's folder.
    /// The first such path decides. A path with neither a `\` nor a drive's colon is spelled as
    /// it normalizes (near enough: a `./` in one stays unlearned): skipped unread.
    pub fn learn_printed<'a>(&mut self, paths: impl IntoIterator<Item = &'a str>) {
        let mut open: Vec<usize> = (0..self.dirs.len()).filter(|&k| self.printed_of(self.dirs[k].0).is_none()).collect();
        for p in paths {
            if open.is_empty() { break; }
            if !p.contains('\\') && p.as_bytes().get(1) != Some(&b':') { continue; }
            let n = crate::vfs::normalize_path(p);
            let mut learned = Vec::new();
            open.retain(|&k| {
                let (tag, dir) = (self.dirs[k].0, self.dirs[k].1.as_str());
                if n == p || !crate::vfs::is_under_normalized(&n, dir) { return true; }
                let drop = n[dir.len()..].split('/').filter(|c| !c.is_empty()).count();
                let mut end = p.len();
                for _ in 0..drop {
                    let Some(i) = p[..end].rfind(['/', '\\']) else { return true };
                    end = i;
                }
                if crate::vfs::normalize_path(&p[..end]) != dir { return true; }
                learned.push((tag, p[..end].to_string()));
                false
            });
            self.printed.extend(learned);
        }
    }

    /// The anchors' printed folders that differ from their normalized ones: (tag, folder).
    pub fn printed(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.printed.iter().map(|(tag, dir)| (*tag, dir.as_str()))
    }

    fn printed_of(&self, tag: &str) -> Option<&str> {
        self.printed.iter().find(|(t, _)| *t == tag).map(|(_, dir)| dir.as_str())
    }

    /// `path` under the longest printed folder that starts it (`learn_printed`): that anchor's
    /// printed marker, then the rest exactly as `path` has it, its separator first. Read back, it
    /// is the reading checkout's printed folder and that rest. None: no printed folder starts it.
    pub fn anchored_printed(&self, path: &str) -> Option<String> {
        self.printed.iter().filter(|(_, dir)| path.strip_prefix(dir.as_str()).is_some_and(|rest| rest.starts_with(['/', '\\'])))
            .max_by_key(|(_, dir)| dir.len())
            .map(|(tag, dir)| format!("\0{tag}{PRINTED}\0{}", &path[dir.len()..]))
    }

    /// anchors_key() of these anchors.
    pub fn key(&self) -> u128 {
        key_of(&self.dirs)
    }

    /// The anchors: (tag, absolute normalized folder).
    pub fn dirs(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.dirs.iter().map(|(tag, dir)| (*tag, dir.as_str()))
    }

    /// `path` in its anchored spelling under these anchors (as `anchored` spells it). None: it lies
    /// under none of them.
    pub fn anchored(&self, path: &str) -> Option<String> {
        anchor_in(path, &self.dirs)
    }

    /// Hashes the same length and bytes as `str(anchored(path))`, directly from slices.
    pub fn hash_anchored(&self, h: &mut crate::sip::Sip128, path: &str) {
        // Most inputs are already normalized absolute paths. Their relative tail is one slice.
        if crate::vfs::plain_absolute(path) {
            if let Some((tag, dir)) = self.dirs().filter(|(_, dir)| crate::vfs::is_under_normalized(path, dir))
                .max_by_key(|(_, dir)| dir.len()) {
                let rel = path[dir.len()..].trim_start_matches('/');
                h.u64((tag.len() + 2 + rel.len()) as u64);
                h.u8(0); h.write(tag.as_bytes()); h.u8(0); h.write(rel.as_bytes());
            } else { h.str(path); }
            return;
        }

        // Match the root spelling of vfs::normalize_path, including verbatim Windows paths.
        fn split_root(mut p: &str) -> (&str, &str) {
            let sep = |b| matches!(b, b'/' | b'\\');
            let drive = |s: &str| s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && s.as_bytes().get(1) == Some(&b':');
            let b = p.as_bytes();
            if b.len() >= 4 && sep(b[0]) && sep(b[1]) && b[2] == b'?' && sep(b[3]) {
                let v = &p[4..];
                if v.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("UNC")) && v.as_bytes().get(3).copied().is_some_and(sep) {
                    return ("//", &v[4..]);
                }
                if drive(v) { p = v; }
            }
            let b = p.as_bytes();
            if drive(p) {
                let end = if b.get(2).copied().is_some_and(sep) { 3 } else { 2 };
                return p.split_at(end);
            }
            if b.first().copied().is_some_and(sep) {
                if b.get(1).copied().is_some_and(sep) { return ("//", &p[2..]); }
                return ("/", &p[1..]);
            }
            ("", p)
        }
        let (root, rest) = split_root(path);
        let mut root_bytes = [0; 3];
        for (out, b) in root_bytes.iter_mut().zip(root.bytes()) {
            *out = if b == b'\\' { b'/' } else { b.to_ascii_lowercase() };
        }
        let root = &root_bytes[..root.len()];
        let rooted = root.ends_with(b"/");
        let floor = if root == b"//" { 2 } else { 0 };
        // With parent components, look ahead from a component to see whether a later '..'
        // cancels it. Only the exceptional prefix before the last '..' needs that scan.
        let parent_end = rest.rmatch_indices("..").next().map_or(0, |(i, _)| i + 2);
        let mut components = rest.split(['/', '\\']);
        let mut depth = 0usize;
        let mut consumed = 0;
        let parts = std::iter::from_fn(move || {
            while let Some(p) = components.next() {
                consumed += p.len() + 1;
                match p {
                    "" | "." => continue,
                    ".." => {
                        if depth > floor { depth -= 1; }
                        else if !rooted { return Some(p); }
                        continue;
                    }
                    _ => depth += 1,
                }
                if depth > floor && consumed < parent_end {
                    let mut nested = 0;
                    let popped = components.clone().any(|q| match q {
                        ".." if nested == 0 => true,
                        ".." => { nested -= 1; false }
                        "." | "" => false,
                        _ => { nested += 1; false }
                    });
                    if popped { continue; }
                }
                return Some(p);
            }
            None
        });
        let found = self.dirs().filter_map(|(tag, dir)| {
            let (prefix, tail) = split_root(dir);
            if prefix.as_bytes() != root { return None; }
            let mut relative = parts.clone();
            for c in tail.split('/').filter(|c| !c.is_empty()) {
                if relative.next() != Some(c) { return None; }
            }
            Some((dir.len(), tag, relative))
        }).max_by_key(|(len, _, _)| *len);
        let Some((_, tag, relative)) = found else { h.str(path); return };
        let len = relative.clone().map(|p| p.len() + 1).sum::<usize>().saturating_sub(1);
        h.u64((tag.len() + 2 + len) as u64);
        h.u8(0); h.write(tag.as_bytes()); h.u8(0);
        for (i, p) in relative.enumerate() {
            if i != 0 { h.u8(b'/'); }
            h.write(p.as_bytes());
        }
    }

    /// The path an anchored spelling names under these anchors: its anchor's folder, then the
    /// rest. Any other path as it is. None: the marker of an anchor these do not have.
    pub fn unanchored<'a>(&self, path: &'a str) -> Option<std::borrow::Cow<'a, str>> {
        let Some(marked) = path.strip_prefix('\0') else { return Some(std::borrow::Cow::Borrowed(path)) };
        let (tag, rel) = marked.split_once('\0')?;
        if let Some(tag) = tag.strip_suffix(PRINTED) {
            return Some(std::borrow::Cow::Owned(format!("{}{rel}", self.printed_of(tag)?)));
        }
        let dir = self.dir_of(tag)?;
        Some(std::borrow::Cow::Owned(if rel.is_empty() { dir.to_string() } else { format!("{}/{rel}", dir.trim_end_matches('/')) }))
    }

    /// `text` with each anchor's marker in it (`\0tag\0`, which an anchored path's rest follows)
    /// read as that anchor's folder and a `/`. None: a NUL that starts no marker of these anchors.
    pub fn unanchored_text<'a>(&self, text: &'a str) -> Option<std::borrow::Cow<'a, str>> {
        if !text.contains('\0') { return Some(std::borrow::Cow::Borrowed(text)); }
        let mut out = String::with_capacity(text.len() + 64);
        let mut rest = text;
        while let Some(i) = rest.find('\0') {
            out.push_str(&rest[..i]);
            let (tag, after) = rest[i + 1..].split_once('\0')?;
            if let Some(tag) = tag.strip_suffix(PRINTED) {
                out.push_str(self.printed_of(tag)?);
            } else {
                out.push_str(self.dir_of(tag)?.trim_end_matches('/'));
                out.push('/');
            }
            rest = after;
        }
        out.push_str(rest);
        Some(std::borrow::Cow::Owned(out))
    }

    fn dir_of(&self, tag: &str) -> Option<&str> {
        self.dirs.iter().find(|(t, _)| *t == tag).map(|(_, dir)| dir.as_str())
    }

    /// The key of the places no checkout owns (the cargo home, std's folder): what a sealed
    /// crate's code is keyed by in place of key(), the same in every checkout over them.
    pub fn machine_key(&self) -> u128 {
        let mut h = crate::sip::Sip128::new();
        h.str("relax-sealed-anchors");
        for (tag, dir) in self.dirs.iter().filter(|(tag, _)| *tag == "cargo") { h.str(tag); h.str(dir); }
        h.str("std");
        h.str(&self.std);
        h.finish128()
    }

    /// The places no checkout owns (the cargo home, std's folder), absolute: where a late input of
    /// a shared code store's ledger may lie.
    pub fn machine_dirs(&self) -> impl Iterator<Item = &str> {
        self.dirs.iter().filter(|(tag, _)| *tag == "cargo").map(|(_, dir)| dir.as_str()).chain(std::iter::once(self.std.as_str()))
    }

    /// The folders of sources no checkout owns, absolute: std's sources and the cargo home's
    /// registry and git folders, each unless it lies in a folder of the checkout (its paths are
    /// then the checkout's). A path inside one is that folder's, whatever its name shares with
    /// the checkout's (a checkout `.../s` beside std at `.../std`).
    pub fn shared_roots(&self) -> Vec<String> {
        let mut roots: Vec<String> = self.dirs.iter().filter(|(tag, _)| *tag == "cargo")
            .flat_map(|(_, dir)| ["registry", "git"].map(|sub| format!("{}/{sub}", dir.trim_end_matches('/'))))
            .chain(std::iter::once(self.std.clone()))
            .collect();
        roots.retain(|r| !self.checkout_dirs().any(|dir| crate::vfs::is_under_normalized(r, dir)));
        roots
    }

    /// The checkout's folders (the workspace, the run dir), absolute: text a sealed entry never
    /// holds.
    pub fn checkout_dirs(&self) -> impl Iterator<Item = &str> {
        self.dirs.iter().filter(|(tag, _)| matches!(*tag, "ws" | "run")).map(|(_, dir)| dir.as_str())
    }

    /// Whether `path` is a source no checkout owns: under the cargo home or std's folder, and in
    /// no folder of the checkout, the workspace or the run dir (a cargo home inside the workspace
    /// is the checkout's, and so are packages downloaded into the run dir).
    pub fn sealed_source(&self, path: &str) -> bool {
        let p = crate::vfs::normalize_path(path);
        let under = |tags: &[&str]| self.dirs.iter().any(|(tag, dir)| tags.contains(tag) && crate::vfs::is_under_normalized(&p, dir));
        (under(&["cargo"]) || crate::vfs::is_under_normalized(&p, &self.std)) && !under(&["ws", "run"])
    }
}

/// The run dir handed over by a parent run (`makepad run --run-dir`). Set before anything
/// asks for relax_dir().
pub fn set_relax_dir(dir: PathBuf) {
    // OUT_DIR and include! paths must be absolute, as Cargo's are.
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    let _ = SET.set(crate::zone_alloc::kept_clone(&dir));
}

/// The workspace dir handed over by a parent run (`makepad run --workspace-dir`), leaving the
/// process's OS working directory unchanged.
pub fn set_workspace_dir(dir: String) {
    let _ = SET_WORKSPACE.set(crate::zone_alloc::kept_clone(&dir));
}

/// The workspace: `--workspace-dir` (`set_workspace_dir`), else RELAX_WORKSPACE (a git run's
/// virtual folder, vfs.rs; it does not exist on disk, so it cannot be the current folder), else
/// the current folder.
pub fn workspace_dir() -> String {
    if let Some(w) = SET_WORKSPACE.get() {
        return w.clone();
    }
    if let Some(w) = std::env::var_os("RELAX_WORKSPACE").filter(|w| !w.is_empty()) {
        return w.to_string_lossy().into_owned();
    }
    std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".to_string())
}

/// The loader's executable, for a spawn of the loader by itself (a build script's run, cargo's
/// wrapper, a check, the check server, a test target's run): RELAX_LOADER, which the runner sets at
/// its start, else this process's executable. Never a run's own executable (relax-compiler
/// selfexe.rs): a launch of that is its program again, so a run started from one (a test's run of
/// itself) ran its build scripts as its test program, which waited for the build script lock its
/// parent held (11-13), and a program that relaunched itself with a cleared environment exported
/// its link as the loader, whose every spawn of "the loader" ran the program again, without end.
/// RELAX_LOADER naming a run's executable is an error, not a spawn; this process running from one
/// spawns the loader recorded beside it (`RUN_LOADER`).
pub fn loader_exe() -> std::io::Result<PathBuf> {
    match std::env::var_os("RELAX_LOADER") {
        Some(p) if !p.is_empty() => {
            let p = PathBuf::from(p);
            if is_run_link(&p) {
                return Err(std::io::Error::other(format!("RELAX_LOADER names {}, a run's own executable (a launch of it runs that run's program), not the loader", p.display())));
            }
            Ok(p)
        }
        _ => {
            let exe = std::env::current_exe()?;
            if !is_run_link(&exe) {
                return Ok(exe);
            }
            recorded_loader(&exe).ok_or_else(|| std::io::Error::other(format!("{} is a run's own executable and no loader is recorded beside it (RELAX_LOADER is not set)", exe.display())))
        }
    }
}

/// The files beside a run's own executable (relax-compiler selfexe.rs): names no link has (a link
/// keeps a name's letters, digits, `-`, `_` and `.`). The folder of the runs of the links there
/// (`+run/<pid>`: each run's command line, RELAX_SELF_EXEC's words, and where a launch of the link
/// by a shell finds its build environment, progenv `build_wire`; on Unix the descriptor of a file
/// without a name, never the environment itself), the loader the links were made of, the folder
/// of the links a process starts runs from, and on Windows the command lines of a test's package
/// binaries.
pub const RUN_ENTRIES: &str = "+run";
pub const RUN_LOADER: &str = "+loader";
pub const LAUNCH_DIR: &str = "+launch";
pub const BIN_LINES: &str = "+bin";

/// Whether `exe` is a run's own executable (its runs' folder beside it), a link a run was started
/// from (in a `+launch` folder), or a package binary above a test's `deps/` (its line in `+bin`):
/// none is the loader's own path. A launch of a run's link runs that run's program, as one of a
/// package binary runs that binary.
pub fn is_run_link(exe: &std::path::Path) -> bool {
    exe.parent().is_some_and(|d| {
        d.join(RUN_ENTRIES).is_dir() || d.file_name().is_some_and(|n| n == LAUNCH_DIR) || exe.file_name().is_some_and(|f| d.join(BIN_LINES).join(f).is_file())
    })
}

/// The loader a run's link (or a launch link) was made of, as its maker wrote it beside it; None
/// when none is there or it names a run's link itself.
pub fn recorded_loader(exe: &std::path::Path) -> Option<PathBuf> {
    let bytes = std::fs::read(exe.parent()?.join(RUN_LOADER)).ok()?;
    #[cfg(unix)]
    let loader = PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(bytes));
    #[cfg(not(unix))]
    let loader = PathBuf::from(String::from_utf8(bytes).ok()?);
    (loader.is_file() && !is_run_link(&loader)).then_some(loader)
}

/// The cargo of a build, as cargo names itself to what it builds (CARGO, an absolute path): the one
/// this process was started with when that names a cargo by an absolute path (a run under cargo:
/// its toolchain's), else the first `cargo` on PATH; None without one.
pub fn cargo_exe() -> Option<String> {
    static CARGO: OnceLock<Option<String>> = OnceLock::new();
    CARGO
        .get_or_init(|| {
            let cargo = |p: &Path| p.is_absolute() && p.is_file() && p.file_stem().is_some_and(|s| s == "cargo");
            if let Some(c) = std::env::var_os("CARGO").map(PathBuf::from).filter(|c| cargo(c)) {
                return Some(c.display().to_string());
            }
            let name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
            std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|c| cargo(c)).map(|c| c.display().to_string())
        })
        .clone()
}

/// This process's relax dir: the handed-over one, else RELAX_CACHE_DIR, else the workspace's
/// (relax_dir_for(workspace_dir())).
pub fn relax_dir() -> PathBuf {
    if let Some(d) = SET.get() {
        return d.clone();
    }
    if let Some(d) = override_dir() {
        return d;
    }
    DEFAULT.get_or_init(|| crate::zone_alloc::kept_with(|| relax_dir_for(&workspace_dir()))).clone()
}

/// A git store run's workspace before its stores are mounted (`root`: its outer mount to be, the
/// virtual `<run home>/vfs/<label>`): an app's start opens its window first, and the window keeps
/// its geometry and boot timings in the run dir, which is then the one the mounted run has.
pub fn preset_virtual_workspace(root: &str) {
    let _ = DEFAULT.set(crate::zone_alloc::kept_with(|| virtual_dir(&crate::vfs::normalize_path(root))));
}

/// The run dir of a virtual workspace whose outer mount is `root`.
fn virtual_dir(root: &str) -> PathBuf {
    // FNV-1a: short (Windows' 260-character path limit; build outputs nest below it)
    let mut h: u64 = 0xcbf29ce484222325;
    for b in root.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    crate::gitstore::relax_home().join("target").join(format!("{:08x}", h as u32))
}

/// RELAX_CACHE_DIR when set (tests and measurement).
pub fn override_dir() -> Option<PathBuf> {
    std::env::var_os("RELAX_CACHE_DIR").filter(|d| !d.is_empty()).map(|dir| {
        let dir = PathBuf::from(dir);
        std::path::absolute(&dir).unwrap_or(dir)
    })
}

/// The relax dir of the workspace holding `start` (no override): `<cargo target dir>/relax`; a
/// folder with no Cargo.toml at or above it: `<start>/target/relax`; a virtual (git store)
/// workspace: `<relax home>/target/<8 hex>`.
pub fn relax_dir_for(start: &str) -> PathBuf {
    if crate::vfs::is_virtual(start) {
        return virtual_dir(&crate::vfs::outer_root(start).unwrap_or_else(|| crate::vfs::normalize_path(start)));
    }
    let target = crate::resolve::target_dir(start).unwrap_or_else(|_| format!("{}/target", crate::vfs::normalize_path(start)));
    Path::new(&target).join("relax")
}

/// The store files' folder: `<relax dir>/cache`.
pub fn cache_dir() -> PathBuf {
    relax_dir().join("cache")
}

/// Desktop v2 storage. Only the v2 opener consults this override. In particular
/// it must never redirect v1 stores, build outputs or the run's source anchors.
pub fn pool_root(cache: &Path, checkout: &Path, create: bool) -> std::io::Result<PathBuf> {
    let isolated = std::env::var_os("MAKEPAD_JIT_CACHE_DIR").filter(|p| !p.is_empty()).map(PathBuf::from);
    pool_partition(isolated.as_deref().unwrap_or(cache), checkout, crate::compile_time::policy(), create)
}

/// Bind `cache/code` to one checkout, with separate roots for open and sandboxed
/// producers. A virtual workspace must supply its trusted on-disk lane directory,
/// never a display label or the short hash used to locate the v1 run dir.
/// A read-only probe creates nothing. An incomplete first claim is a miss.
pub fn pool_partition(cache: &Path, checkout: &Path, policy: crate::compile_time::Policy, create: bool) -> std::io::Result<PathBuf> {
    #[cfg(not(unix))]
    {
        let _ = (cache, checkout, policy, create);
        Err(std::io::ErrorKind::Unsupported.into())
    }
    #[cfg(unix)]
    {
        use std::fs;
        use std::io::{Error, ErrorKind};
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        unsafe extern "C" { fn geteuid() -> u32; }
        // SAFETY: geteuid takes no arguments and returns the effective user id.
        let uid = unsafe { geteuid() };
        let denied = || Error::new(ErrorKind::PermissionDenied, "untrusted JIT pool directory or checkout");
        let check = |path: &Path, ancestor: bool| -> std::io::Result<_> {
            let m = fs::symlink_metadata(path)?;
            // System-owned ancestors and sticky temporary directories can
            // contain private roots. The root itself must be this user's.
            if !m.is_dir() || (m.uid() != uid && !(ancestor && m.uid() == 0))
                || (m.mode() & 0o022 != 0 && !(ancestor && m.mode() & 0o1000 != 0)) {
                return Err(denied());
            }
            Ok(m)
        };
        let checkout = fs::canonicalize(checkout)?;
        let owner = check(&checkout, false)?;
        let mut identity = b"relax-desktop-pool-v2\0".to_vec();
        identity.extend(owner.dev().to_le_bytes());
        identity.extend(owner.ino().to_le_bytes());
        identity.extend(checkout.as_os_str().as_encoded_bytes());
        let scope = crate::sha256::sha256_hex(&identity);

        let cache = std::path::absolute(cache)?;
        if cache.components().any(|c| c == std::path::Component::ParentDir) { return Err(denied()); }
        let mkdir = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path);
        for dir in cache.ancestors().collect::<Vec<_>>().into_iter().rev() {
            match check(dir, dir != cache) {
                Err(e) if create && e.kind() == ErrorKind::NotFound => {
                    match mkdir(dir) {
                        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
                        _ => { check(dir, false)?; }
                    }
                }
                other => { other?; }
            }
        }
        let code = cache.join("code");
        let partition = code.join(scope);
        // Only the creator may bind the directory. A losing writer must find
        // its own binding already present, even when the winner is still busy.
        if create {
            match mkdir(&code) {
                Ok(()) => mkdir(&partition)?,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        check(&code, false)?;
        check(&partition, false).map_err(|e| if e.kind() == ErrorKind::NotFound { denied() } else { e })?;
        let root = partition.join(match policy {
            crate::compile_time::Policy::Open => "open",
            crate::compile_time::Policy::Sandboxed => "sandboxed",
        });
        if create {
            if let Err(e) = mkdir(&root) {
                if e.kind() != ErrorKind::AlreadyExists { return Err(e); }
            }
        }
        check(&root, false)?;
        for dir in ["indices", "packs", "leases", "staging", "slabs"] {
            if let Err(e) = check(&root.join(dir), false) {
                if e.kind() != ErrorKind::NotFound { return Err(e); }
            }
        }
        Ok(root)
    }
}

/// Generated wrappers and staged source for run-time modules, shared by runs.
pub fn modules_dir() -> PathBuf {
    relax_dir().join("modules")
}

/// Where published crates' sources live: the cargo home's `registry/` and the relax dir's
/// (registry.rs).
pub fn registry_dirs() -> [PathBuf; 2] {
    [crate::git::cargo::home().join("registry"), relax_dir().join("registry")]
}

/// Files the loader continues to use after the running program confines itself.
/// Store mounts are already covered by the run home's git stores.
pub fn confine_roots() -> Vec<(u8, PathBuf)> {
    let workspace = workspace_dir();
    let mut roots = Vec::new();
    if crate::vfs::is_virtual(&workspace) {
        roots.extend(crate::vfs::folder_mount_paths().into_iter().map(|disk| (b'r', disk)));
    } else {
        let root = crate::resolve::find_root(&workspace).unwrap_or(workspace);
        roots.push((b'r', PathBuf::from(root)));
    }
    if let Some(edits) = crate::vfs::edits_dir() {
        roots.push((b'r', edits));
    }
    let cargo = crate::git::cargo::home();
    roots.extend([
        (b'w', relax_dir()),
        (b'w', crate::gitstore::relax_home()),
        (b'r', cargo.join("registry")),
        (b'r', cargo.join("git")),
    ]);
    roots
}

/// The volume holding `path`: (bytes this user may still write there, the volume's size). None
/// where the system does not say. (The calls as platform/src/storage.rs makes them.)
pub fn volume_space(path: &Path) -> Option<(u64, u64)> {
    volume::space(path)
}

/// Where the kernel mounted the volume holding `path`, whatever root this process sees, and whether
/// it is the one the machine booted.
#[cfg(target_vendor = "apple")]
pub fn mounted_on(path: &Path) -> Option<(Vec<u8>, bool)> {
    volume::mounted_on(path)
}

#[cfg(all(unix, target_pointer_width = "64", not(target_vendor = "apple")))]
mod volume {
    use std::os::unix::ffi::OsStrExt;
    /// `struct statvfs` (64-bit Linux and the BSDs' layout), with room to spare.
    #[repr(C)]
    struct StatVfs {
        block_size: usize,
        fragment_size: usize,
        blocks: u64,
        blocks_free: u64,
        blocks_available: u64,
        files: u64,
        files_free: u64,
        files_available: u64,
        filesystem_id: usize,
        flags: usize,
        name_max: usize,
        spare: [u64; 32],
    }
    unsafe extern "C" {
        fn statvfs(path: *const std::ffi::c_char, out: *mut StatVfs) -> std::ffi::c_int;
    }
    pub(super) fn space(path: &std::path::Path) -> Option<(u64, u64)> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: plain data, filled by the call
        let mut s: StatVfs = unsafe { std::mem::zeroed() };
        if unsafe { statvfs(path.as_ptr(), &mut s) } != 0 {
            return None;
        }
        // the counts are in fragments (f_frsize); a system that leaves it 0 counts in blocks
        let unit = if s.fragment_size > 0 { s.fragment_size } else { s.block_size } as u64;
        Some((unit.saturating_mul(s.blocks_available), unit.saturating_mul(s.blocks)))
    }
}

#[cfg(target_vendor = "apple")]
mod volume {
    use std::os::unix::ffi::OsStrExt;
    /// `struct statfs`, the 64-bit inode layout.
    #[repr(C)]
    struct StatFs {
        block_size: u32,
        io_size: i32,
        blocks: u64,
        blocks_free: u64,
        blocks_available: u64,
        files: u64,
        files_free: u64,
        filesystem_id: [i32; 2],
        owner: u32,
        filesystem_type: u32,
        flags: u32,
        filesystem_subtype: u32,
        filesystem_type_name: [u8; 16],
        mount_on_name: [u8; 1024],
        mount_from_name: [u8; 1024],
        flags_ext: u32,
        reserved: [u32; 7],
    }
    unsafe extern "C" {
        // on x86_64 the plain name is the 32-bit inode layout's
        #[cfg_attr(target_arch = "x86_64", link_name = "statfs$INODE64")]
        fn statfs(path: *const std::ffi::c_char, out: *mut StatFs) -> std::ffi::c_int;
    }
    fn stat(path: &std::path::Path) -> Option<StatFs> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: plain data, filled by the call
        let mut s: StatFs = unsafe { std::mem::zeroed() };
        (unsafe { statfs(path.as_ptr(), &mut s) } == 0).then_some(s)
    }
    pub(super) fn mounted_on(path: &std::path::Path) -> Option<(Vec<u8>, bool)> {
        const MNT_ROOTFS: u32 = 0x4000;
        let s = stat(path)?;
        let end = s.mount_on_name.iter().position(|&b| b == 0)?;
        Some((s.mount_on_name[..end].to_vec(), s.flags & MNT_ROOTFS != 0))
    }
    pub(super) fn space(path: &std::path::Path) -> Option<(u64, u64)> {
        let s = stat(path)?;
        let unit = s.block_size as u64;
        Some((unit.saturating_mul(s.blocks_available), unit.saturating_mul(s.blocks)))
    }
}

#[cfg(windows)]
mod volume {
    use std::os::windows::ffi::OsStrExt;
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(directory: *const u16, available: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    }
    pub(super) fn space(path: &std::path::Path) -> Option<(u64, u64)> {
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, &mut total, &mut free) } == 0 {
            return None;
        }
        Some((available, total))
    }
}

#[cfg(not(any(windows, target_vendor = "apple", all(unix, target_pointer_width = "64"))))]
mod volume {
    pub(super) fn space(_path: &std::path::Path) -> Option<(u64, u64)> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn pool_partitions_reject_other_checkouts_links_and_writable_roots() {
        use super::pool_partition;
        use crate::compile_time::Policy::{Open, Sandboxed};
        use std::fs;
        use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
        let tmp = std::env::temp_dir().canonicalize().unwrap().join(format!("relax-pool-scope-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&tmp).unwrap();
        let cache = tmp.join("isolated");
        let checkouts = [tmp.join("a"), tmp.join("b")];
        for dir in &checkouts { fs::DirBuilder::new().mode(0o700).create(dir).unwrap(); }
        assert!(pool_partition(&cache, &checkouts[0], Open, false).is_err());
        assert!(!cache.exists());
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|s| {
            let run = |dir: &std::path::Path| {
                start.wait();
                pool_partition(&cache, dir, Open, true)
            };
            let second = &checkouts[1];
            let other = s.spawn(move || run(second));
            [run(&checkouts[0]), other.join().unwrap()]
        });
        assert_ne!(results[0].is_ok(), results[1].is_ok());
        let i = usize::from(results[1].is_ok());
        let root = results[i].as_ref().unwrap();
        let probe = |create| pool_partition(&cache, &checkouts[i], Open, create);
        assert_eq!(&probe(false).unwrap(), root);
        assert_ne!(&pool_partition(&cache, &checkouts[i], Sandboxed, true).unwrap(), root);
        for create in [true, false] {
            assert!(pool_partition(&cache, &checkouts[1 - i], Open, create).is_err());
        }
        assert_eq!(fs::read_dir(cache.join("code")).unwrap().count(), 1);
        symlink(&cache, tmp.join("link")).unwrap();
        assert!(pool_partition(&tmp.join("link"), &checkouts[i], Open, true).is_err());
        fs::set_permissions(root, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(probe(true).is_err());
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&tmp, root.join("packs")).unwrap();
        assert!(probe(false).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }

    /// The volume query reads the system's struct right: a folder's volume has a size, at most
    /// all of it free, and a missing path has none.
    #[test]
    fn a_folders_volume_has_a_size_and_at_most_all_of_it_free() {
        if cfg!(any(windows, all(unix, target_pointer_width = "64"))) {
            let (free, size) = super::volume_space(&std::env::temp_dir()).expect("the temp folder's volume");
            assert!(size > 0 && free <= size, "free {free} of {size} bytes");
            assert_eq!(super::volume_space(std::path::Path::new("/no/such/folder/here")), None);
        }
    }

    /// Anchors use normalized components, prefer nested roots and recognize Windows drives.
    #[test]
    fn paths_choose_the_longest_anchor() {
        let anchors = [("ws", "/a/./ws/".to_string()), ("run", "/a/ws/target/run".to_string())];
        assert_eq!(super::anchor_in("/a/ws/f.rs", &anchors).as_deref(), Some("\0ws\0f.rs"));
        assert_eq!(super::anchor_in("/a/ws/target/run/f.rs", &anchors).as_deref(), Some("\0run\0f.rs"));
        assert_eq!(super::anchor_in("/a/ws/std/core/lib.rs", &anchors).as_deref(), Some("\0ws\0std/core/lib.rs"));
        assert_eq!(super::anchor_in("/b/f.rs", &anchors), None);
        assert_eq!(super::anchor_in("/a/wsx/f.rs", &anchors), None);
        assert_eq!(super::anchor_in("C:/a/ws/f.rs", &[("ws", "C:/a/ws".to_string())]).as_deref(), Some("\0ws\0f.rs"));
        // read back under another checkout's anchors: its own folders
        // (made absolute: on Windows on the current drive, `c:/b/ws`)
        let other = super::Anchors::of(&[("ws", "/b/ws"), ("run", "/b/ws/target/run")], "/s");
        let b = super::absolute_dir("/b/ws");
        assert_eq!(other.unanchored("\0ws\0src/f.rs").as_deref(), Some(format!("{b}/src/f.rs").as_str()), "a path");
        assert_eq!(other.unanchored("\0run\0").as_deref(), Some(format!("{b}/target/run").as_str()), "an anchor's own folder");
        assert_eq!(other.unanchored("/b/f.rs").as_deref(), Some("/b/f.rs"), "an unanchored path");
        assert_eq!(other.unanchored("\0cargo\0f.rs"), None, "an anchor it lacks");
        assert_eq!(other.unanchored_text("\0ws\0f.rs:3:9: warning: x\n  --> \0run\0g.rs:1:2").as_deref(), Some(format!("{b}/f.rs:3:9: warning: x\n  --> {b}/target/run/g.rs:1:2").as_str()), "a text");
        assert_eq!((other.unanchored_text("a \0 b"), other.unanchored_text("\0cargo\0f.rs")), (None, None), "a NUL that starts no marker of its anchors");
        // a checkout whose own paths print its folder otherwise (Windows: `C:\b\ws` for `c:/b/ws`):
        // learned from its first path that does, stored with the rest as printed, read back in
        // the reading checkout's own printed folder
        let windows = |ws: &str, paths: &[&str]| {
            let mut a = super::Anchors { dirs: vec![("ws", ws.to_string()), ("run", format!("{ws}/target/run"))], std: "c:/s".into(), printed: Vec::new() };
            a.learn_printed(paths.iter().copied());
            a
        };
        let b = windows("c:/b/ws", &["c:/b/ws/inc.txt", "C:\\b\\ws\\src/f.rs", "C:\\x\\y.rs"]);
        assert_eq!(b.printed().collect::<Vec<_>>(), [("ws", "C:\\b\\ws")], "a normalized path and a path under no anchor teach nothing");
        let stored = b.anchored_printed("C:\\b\\ws\\src/f.rs").unwrap();
        assert_eq!(stored, "\0ws:p\0\\src/f.rs");
        let d = windows("d:/c/ws", &["D:\\c\\ws\\lib.rs"]);
        assert_eq!(d.unanchored(&stored).as_deref(), Some("D:\\c\\ws\\src/f.rs"), "a path");
        assert_eq!(d.unanchored_text(&format!("{stored}:3:9: warning: x")).as_deref(), Some("D:\\c\\ws\\src/f.rs:3:9: warning: x"), "a text");
        assert_eq!(windows("d:/c/ws", &[]).unanchored(&stored), None, "a checkout that printed no such folder");
        let anchors = super::Anchors {
            dirs: vec![("ws", "/a/ws".into()), ("run", "/a/ws/run".into()),
                ("drive", "c:/a/ws".into()), ("unc", "//server/share/ws".into())],
            std: String::new(), printed: Vec::new(),
        };
        for path in ["/a/ws", "/a/ws/file", "/a/ws/run/f", "/a/wsx/f", "relative/../path",
            "/a//ws/./run/src/../f", "/a/ws/run/../..", "/a/ws/été",
            r"C:\a\ws\f", r"\\?\C:\a\b\..\ws\f", r"\\?\UNC\server\share\ws\..\ws\f"] {
            let mut reference = crate::sip::Sip128::new();
            reference.str(anchors.anchored(path).as_deref().unwrap_or(path));
            let mut actual = crate::sip::Sip128::new();
            anchors.hash_anchored(&mut actual, path);
            assert_eq!(actual.finish128(), reference.finish128(), "{path}");
        }
    }

    /// A run's link (its runs' folder beside it) and a launch link are no loader; each names the
    /// loader it was made of, and a record that names a run's link is none.
    #[test]
    fn a_runs_link_names_the_loader_it_was_made_of() {
        use super::{is_run_link, recorded_loader, LAUNCH_DIR, RUN_ENTRIES, RUN_LOADER};
        let root = std::env::temp_dir().join(format!("relax-run-link-{}", std::process::id()));
        let file = |p: &std::path::Path, text: &[u8]| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let loader = root.join("bin/relax");
        let (run, again, launch) = (root.join("exe/k1/run/app"), root.join("exe/k2/run/app"), root.join("exe/k1").join(LAUNCH_DIR).join("app"));
        file(&loader, b"");
        for link in [&run, &again, &launch] {
            file(link, b"");
        }
        std::fs::create_dir_all(root.join("exe/k1/run").join(RUN_ENTRIES)).unwrap();
        std::fs::create_dir_all(root.join("exe/k2/run").join(RUN_ENTRIES)).unwrap();
        file(&root.join("exe/k1/run").join(RUN_LOADER), loader.as_os_str().as_encoded_bytes());
        file(&root.join("exe/k1").join(LAUNCH_DIR).join(RUN_LOADER), loader.as_os_str().as_encoded_bytes());
        file(&root.join("exe/k2/run").join(RUN_LOADER), run.as_os_str().as_encoded_bytes());
        let got = [is_run_link(&loader), is_run_link(&run), is_run_link(&launch)];
        let recorded = [recorded_loader(&run), recorded_loader(&launch), recorded_loader(&again), recorded_loader(&loader)];
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, [false, true, true], "which is a link: loader, run's, launch");
        assert_eq!(recorded, [Some(loader.clone()), Some(loader), None, None], "the recorded loader: run's, launch, one naming a run's link, the loader's own");
    }
}
