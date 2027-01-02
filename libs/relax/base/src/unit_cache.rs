//! Disk-backed workspace resolution. The thread performing a miss records the inputs it
//! actually consulted, including unsuccessful probes. Hits validate those inputs before
//! returning either the graph or the test command's target discovery.
use crate::resolve::{self, GraphUnit, LibTarget, ProfileChecks, ScriptFolders, TestTargets, Unified, Unify, Units};
use crate::sip::Sip128;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use relax_session::sync::Mutex;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs};

pub const UNIT_CACHE_MAGIC: [u8; 8] = *b"RLXUG002";

/// Unit-graph cache files read or written by this process (`unit-graph-<16hex>.bin`).
/// Pruners preserve these while sweeping superseded unit-graph files from earlier builds/commits.
static LIVE_UNIT_GRAPHS: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Matches a resolved unit-graph cache file written by [`UnitCache`]: `unit-graph-<16hex>.bin`.
pub fn is_unit_graph_file(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("unit-graph-").and_then(|s| s.strip_suffix(".bin")) else {
        return false;
    };
    hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Matches a temporary unit-graph file staged by [`UnitCache`]: `unit-graph-*.tmp`.
pub fn is_unit_graph_tmp(name: &str) -> bool {
    name.starts_with("unit-graph-") && name.ends_with(".tmp")
}

/// Marks `path` as an active unit-graph cache file for this process.
pub fn mark_unit_graph_live(path: &Path) {
    LIVE_UNIT_GRAPHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(path.to_path_buf());
}

/// Unit-graph cache files actively used by this process.
pub fn live_unit_graph_files() -> HashSet<PathBuf> {
    LIVE_UNIT_GRAPHS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&LIVE_UNIT_GRAPHS, Mutex::new(None));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub path: String,
    pub exists: bool,
    pub len: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirStamp {
    pub path: String,
    pub exists: bool,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub entry_hash: u64,
}

#[derive(Clone, Debug)]
pub struct CachedResolve<T = resolve::ResolvedWorkspace> {
    pub key: u128,
    pub tree_key: Option<[u8; 32]>,
    pub trusted_roots: Vec<PathBuf>,
    pub files: Vec<FileStamp>,
    pub dirs: Vec<DirStamp>,
    pub env_vars: Vec<(String, Option<String>)>,
    pub units: T,
}

/// The caller vouches for the contents and directory membership under these roots.
pub type TreeCertificate<'a> = ([u8; 32], &'a [&'a str]);

pub fn under_trusted_roots(path: &Path, roots: &[PathBuf]) -> bool {
    !roots.is_empty() && path.is_absolute()
        && !path.components().any(|c| c == std::path::Component::ParentDir)
        && roots.iter().any(|root| root.is_absolute() && path.starts_with(root))
}

type Time = (i64, u32);

fn timestamp(t: SystemTime) -> Option<Time> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((d.as_secs().try_into().ok()?, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let sec: i64 = d.as_secs().try_into().ok()?;
            Some(if d.subsec_nanos() == 0 { (-sec, 0) } else { (-sec - 1, 1_000_000_000 - d.subsec_nanos()) })
        }
    }
}

fn mature(mtime: Time, at: Time) -> bool {
    (mtime.0.saturating_add(2), mtime.1) <= at
}

fn absent(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

fn metadata(path: &Path) -> Option<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(m) => Some(Some(m)),
        Err(e) if absent(&e) => Some(None),
        _ => None,
    }
}

fn file_stat(path: &Path) -> Option<(bool, u64, Time)> {
    match metadata(path)? {
        Some(m) if m.is_file() => Some((true, m.len(), timestamp(m.modified().ok()?)?)),
        _ => Some((false, 0, (0, 0))),
    }
}

fn dir_stat(path: &Path) -> Option<(bool, Time)> {
    match metadata(path)? {
        Some(m) if m.is_dir() => Some((true, timestamp(m.modified().ok()?)?)),
        _ => Some((false, (0, 0))),
    }
}

// Include the kind: a directory replacing foo.rs under the same name changes autobins.
fn entry_hash(sorted: &[(String, bool)]) -> u64 {
    let mut hash = Sip128::new();
    for (name, dir) in sorted {
        hash.str(name);
        hash.u8(*dir as u8);
    }
    hash.finish128() as u64
}

fn disk_entries(path: &Path) -> io::Result<Vec<(String, bool)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        entries.push((entry.file_name().to_string_lossy().into_owned(), entry.file_type()?.is_dir()));
    }
    entries.sort();
    Ok(entries)
}

#[derive(Default)]
struct ResolveRecorder {
    files: BTreeMap<String, FileStamp>,
    dirs: BTreeMap<String, DirStamp>,
    trusted_roots: Option<Vec<PathBuf>>,
    // For a file read in its timestamp tick, metadata alone cannot detect an equal-size
    // rewrite in that tick. Outside a certified tree this witness never expires.
    recent_files: BTreeMap<String, u64>,
    started: Time,
    uncacheable: bool,
}

thread_local! {
    static RECORDER: RefCell<Option<ResolveRecorder>> = const { RefCell::new(None) };
}

fn recording(f: impl FnOnce(&mut ResolveRecorder)) {
    RECORDER.with(|r| {
        if let Some(r) = r.borrow_mut().as_mut() {
            if !r.uncacheable { f(r); }
        }
    });
}

pub(crate) fn uncacheable() {
    recording(|r| r.uncacheable = true);
}

impl ResolveRecorder {
    fn uncovered(&self, path: &Path) -> bool {
        self.trusted_roots.as_ref().is_some_and(|roots| !under_trusted_roots(path, roots))
    }

    fn record_file(&mut self, path: &Path) -> Option<&FileStamp> {
        let name = path.to_str()?;
        if !self.files.contains_key(name) {
            let (exists, len, (mtime_sec, mtime_nsec)) = file_stat(path)?;
            if crate::vfs::is_virtual(name) { return None; }
            self.files.insert(name.to_owned(), FileStamp { path: name.to_owned(), exists, len, mtime_sec, mtime_nsec });
        }
        self.files.get(name)
    }

    fn file(&mut self, path: &Path) {
        if self.record_file(path).is_none() { self.uncacheable = true; }
    }

    fn contents(&mut self, path: &Path, read: &io::Result<String>) {
        let Some(f) = path.to_str().and_then(|p| self.files.get(p)) else { return };
        match read {
            Ok(text) if f.exists && f.len == text.len() as u64 => {
                if self.uncovered(path) || !mature((f.mtime_sec, f.mtime_nsec), self.started) {
                    let sum = sum64(text.as_bytes());
                    if self.recent_files.insert(f.path.clone(), sum).is_some_and(|old| old != sum) {
                        self.uncacheable = true;
                    }
                }
            }
            Err(e) if !f.exists && absent(e) => {}
            _ => self.uncacheable = true,
        }
    }

    fn config_file(&mut self, path: &Path) {
        let started = self.started;
        let uncovered = self.uncovered(path);
        let Some(f) = self.record_file(path) else { self.uncacheable = true; return };
        if f.exists && (uncovered || !mature((f.mtime_sec, f.mtime_nsec), started)) {
            self.contents(path, &fs::read_to_string(path));
        }
    }

    fn record_dir(&mut self, path: &Path, stat: Option<(bool, Time)>, entries: &io::Result<Vec<(String, bool)>>) {
        let Some((name, (exists, (mtime_sec, mtime_nsec)))) = path.to_str().zip(stat) else {
            self.uncacheable = true;
            return;
        };
        let hash = match entries {
            Ok(list) if exists => entry_hash(list),
            Err(e) if !exists && absent(e) => 0,
            _ => { self.uncacheable = true; return; }
        };
        if crate::vfs::is_virtual(name) { self.uncacheable = true; return; }
        let stamp = DirStamp { path: name.to_owned(), exists, mtime_sec, mtime_nsec, entry_hash: hash };
        if self.dirs.get(name).is_some_and(|old| old != &stamp) {
            self.uncacheable = true;
        } else {
            self.dirs.insert(name.to_owned(), stamp);
        }
    }
}

fn read_text(path: &Path, read: impl FnOnce(&Path) -> io::Result<String>) -> io::Result<String> {
    recording(|r| r.file(path));
    let result = read(path);
    recording(|r| r.contents(path, &result));
    result
}

pub(crate) fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    read_text(path.as_ref(), |p| crate::vfs::read_to_string(p))
}

pub(crate) fn read_disk_to_string(path: &Path) -> io::Result<String> {
    read_text(path, |p| fs::read_to_string(p))
}

pub(crate) fn is_file(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let found = crate::vfs::is_file(path);
    recording(|r| {
        if r.record_file(path).map(|s| s.exists) != Some(found) { r.uncacheable = true; }
    });
    found
}

pub(crate) fn is_dir(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let found = crate::vfs::is_dir(path);
    recording(|r| {
        if let Some(d) = path.to_str().and_then(|p| r.dirs.get(p)) {
            if d.exists != found { r.uncacheable = true; }
            return;
        }
        let stat = dir_stat(path);
        if stat.map(|s| s.0) != Some(found) { r.uncacheable = true; return; }
        r.record_dir(path, stat, &disk_entries(path));
    });
    found
}

pub(crate) fn read_dir(path: impl AsRef<Path>) -> io::Result<Vec<(String, bool)>> {
    let path = path.as_ref();
    let mut stat = None;
    recording(|_| stat = dir_stat(path));
    let result = crate::vfs::read_dir(path);
    recording(|r| r.record_dir(path, stat, &result));
    result
}

/// Preserve Cargo home lookup's native enumeration order. If two roots have the same
/// package, a sorted directory stamp cannot establish which one the next resolve will pick.
pub(crate) fn registry_package(src: &str, name: &str, version: &str) -> Option<String> {
    let path = Path::new(src);
    let mut capture = false;
    let mut stat = None;
    recording(|_| { capture = true; stat = dir_stat(path); });
    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            recording(|r| r.record_dir(path, stat, &Err(e)));
            return None;
        }
    };
    let mut chosen = None;
    let mut entries = Vec::new();
    for entry in rd {
        let Ok(entry) = entry else { uncacheable(); continue };
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        let dir = format!("{src}/{entry_name}/{name}-{version}");
        let manifest = Path::new(&dir).join("Cargo.toml");
        let found = manifest.is_file();
        if capture {
            recording(|r| {
                if r.record_file(&manifest).map(|s| s.exists) != Some(found) { r.uncacheable = true; }
            });
            match entry.file_type() {
                Ok(kind) => entries.push((entry_name, kind.is_dir())),
                Err(_) => uncacheable(),
            }
        }
        if found {
            if !capture { return Some(dir); }
            if chosen.is_some() {
                uncacheable();
                return chosen;
            }
            chosen = Some(dir);
        }
    }
    recording(|r| {
        entries.sort();
        r.record_dir(path, stat, &Ok(entries));
    });
    chosen
}

pub(crate) fn record_toolchain(root: &str) {
    recording(|r| {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            r.config_file(&Path::new(root).join(name));
        }
    });
}

/// git::cargo::offline reads the ancestry and cargo-home config outside resolve.rs.
pub(crate) fn record_offline_config(dir: &str) {
    recording(|r| {
        let Ok(start) = std::path::absolute(dir) else { r.uncacheable = true; return };
        for config in start.ancestors().map(|p| p.join(".cargo")).chain([crate::git::cargo::home()]) {
            for name in ["config", "config.toml"] {
                r.config_file(&config.join(name));
            }
        }
    });
}

fn recorded<T>(started: Time, tree: Option<TreeCertificate<'_>>, fresh: impl FnOnce() -> T) -> (T, ResolveRecorder) {
    struct Restore(Option<ResolveRecorder>);
    impl Drop for Restore {
        fn drop(&mut self) { RECORDER.with(|r| r.replace(self.0.take())); }
    }
    let trusted_roots = tree.map(|(_, roots)| roots.iter().map(PathBuf::from).collect());
    let previous = RECORDER.with(|r| r.replace(Some(ResolveRecorder { started, trusted_roots, ..Default::default() })));
    let _scope = Restore(previous);
    let value = fresh();
    (value, RECORDER.with(|r| r.take().unwrap()))
}

const ENV_KEYS: &[&str] = &["CARGO_HOME", "HOME", "USERPROFILE", "CARGO_TARGET_DIR", "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS", "RELAX_CHECK_TARGET", "RELAX_FEATURES", "RELAX_PROFILE", "RELAX_HOME",
    "CARGO_NET_OFFLINE", "RELAX_OFFLINE", "RELAX_TRACE"];

/// Variable `name` as a resolve input: RELAX_HOME only when it selects another home than the
/// default (gitstore::relax_home_override), every other as set.
pub fn input_var(name: &str) -> Option<std::ffi::OsString> {
    match name {
        "RELAX_HOME" => crate::gitstore::relax_home_override().map(PathBuf::into_os_string),
        _ => env::var_os(name),
    }
}

fn environment() -> Option<Vec<(String, Option<String>)>> {
    ENV_KEYS.iter().map(|&name| {
        let value = match input_var(name).map(std::ffi::OsString::into_string) {
            Some(Ok(s)) => Some(s),
            None => None,
            Some(Err(_)) => return None,
        };
        Some((name.to_owned(), value))
    }).collect()
}

fn resolve_cache_slot(sess: &Arc<crate::Session>, workspace: &str, package: &str, profile: &str,
                      flags: &[String], selection: &impl Hash, vars: &[(String, Option<String>)]) -> Option<u128> {
    let mut h = Sip128::new();
    // The start folder selects ancestor configs even within the same Cargo workspace. Resolved
    // unit paths retain its spelling, including symlinks. Probe the actual root on a miss only.
    h.str(fs::canonicalize(workspace).ok()?.to_str()?);
    h.str(workspace);
    h.str(env::current_dir().ok()?.to_str()?); // relative CARGO_HOME
    h.str(package);
    h.str(profile);
    flags.hash(&mut h);
    selection.hash(&mut h);
    let cfg = crate::cfg::CfgSet::host(sess, &[]);
    h.str(cfg.triple());
    h.str(&format!("{:?}", sess.options.check_target));
    cfg.set.hash(&mut h);
    h.u8((sess.options.allow_c || sess.options.const_fuel) as u8);
    vars.hash(&mut h);
    Some(h.finish128())
}

// Builds share the filename but only accept payloads from their own build and format.
fn build_key(slot128: u128, src_stamp: u128, version: &str) -> u128 {
    let mut h = Sip128::new();
    h.write(&UNIT_CACHE_MAGIC);
    h.u128(src_stamp);
    h.str(version);
    h.u128(slot128);
    h.finish128()
}

pub struct UnitGraphCache {
    dir: PathBuf,
    enabled: bool,
    writable: bool,
    require_tree_match: bool,
    verify: bool,
}

impl UnitGraphCache {
    /// The caller validates both the run directory and its cache directory before opening.
    pub fn from_private_dir_with(cache_dir: PathBuf, var: impl Fn(&str) -> Option<String>) -> Self {
        let mode = var("RELAX_CACHE");
        let mode = mode.as_deref();
        let verify = var("RELAX_UNIT_GRAPH_VERIFY").as_deref() == Some("1");
        Self { dir: cache_dir, require_tree_match: false, enabled: !matches!(mode, Some("off" | "0")),
            writable: mode != Some("readonly"), verify: verify || mode == Some("verify") }
    }

    /// Packed filesystems with synthetic timestamps must resolve afresh across tree generations.
    pub fn require_tree_match(mut self) -> Self {
        self.require_tree_match = true;
        self
    }

    pub fn unit_graph(&self, sess: &Arc<crate::Session>, workspace: &str, package: &str, flags: &[String], check: bool,
                      unify: &[Unify], profile: &str) -> Result<Units, String> {
        self.unit_graph_certified(sess, workspace, package, flags, check, unify, profile, None)
    }

    pub fn unit_graph_certified(&self, sess: &Arc<crate::Session>, workspace: &str, package: &str, flags: &[String], check: bool,
                                unify: &[Unify], profile: &str, tree: Option<TreeCertificate<'_>>) -> Result<Units, String> {
        self.resolve(sess, workspace, package, profile, flags, &("units", check, unify), tree, ||
            resolve::unit_graph_for(sess, workspace, package, flags, check, unify))
    }

    pub fn test_targets(&self, sess: &Arc<crate::Session>, workspace: &str, package: &str, profile: &str,
                        flags: &[String], bins: &[String], tests: &[String], examples: &[String]) -> Result<(String, TestTargets), String> {
        self.resolve(sess, workspace, package, profile, flags, &("discovery", bins, tests, examples), None, ||
            resolve::test_targets_with_dir(sess, workspace, package, flags, bins, tests, examples))
    }

    fn resolve<T: Wire + Debug + Eq>(&self, sess: &Arc<crate::Session>, workspace: &str, package: &str, profile: &str,
                                     flags: &[String], selection: &impl Hash, tree: Option<TreeCertificate<'_>>, fresh: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        if !self.enabled || crate::vfs::recording() || crate::why::enabled() || crate::vfs::is_virtual(workspace)
            || env::var("RELAX_TRACE").is_ok_and(|v| v.split(',').any(|s| s == "units")) {
            return fresh();
        }
        let Some(vars) = environment() else { return fresh() };
        let Some(slot128) = resolve_cache_slot(sess, workspace, package, profile, flags, selection, &vars) else { return fresh() };
        let key = build_key(slot128, crate::SRC_STAMP, env!("CARGO_PKG_VERSION"));
        let path = self.dir.join(format!("unit-graph-{:016x}.bin", slot128 as u64));
        let Some(now) = timestamp(SystemTime::now()) else { return fresh() };
        let previous = read_private(&self.dir, &path).and_then(|bytes| decode::<T>(&bytes, key));
        if let Some((cached, guards)) = previous {
            let roots = match tree {
                Some((key, roots)) if cached.tree_key == Some(key)
                    && cached.trusted_roots.iter().map(PathBuf::as_path).eq(roots.iter().map(Path::new)) => &cached.trusted_roots[..],
                _ => &[],
            };
            let tree_roots = (tree.is_some() || cached.tree_key.is_some()).then_some(roots);
            if (!self.require_tree_match || !roots.is_empty()) && cached.env_vars == vars && validate_cached(&cached, &guards, now, tree_roots) {
                if self.verify {
                    assert_eq!(Ok(&cached.units), fresh().as_ref(), "unit graph cache diverged for {package} ({key:032x})");
                }
                // A just-created workspace only needs content witnesses through its timestamp tick.
                if tree.is_none() && cached.tree_key.is_none() && self.writable && mature(guards.started, now) && (!guards.recent_files.is_empty() ||
                    cached.dirs.iter().any(|d| d.exists && !mature((d.mtime_sec, d.mtime_nsec), guards.started))) {
                    let recent_files = guards.recent_files.into_iter().filter(|(p, _)| cached.files.binary_search_by(|s| s.path.cmp(p)).ok()
                        .is_some_and(|i| !mature((cached.files[i].mtime_sec, cached.files[i].mtime_nsec), now))).collect();
                    let _ = write_atomic(&path, &encode(&cached, &Guards { started: now, recent_files }));
                }
                mark_unit_graph_live(&path);
                return Ok(cached.units);
            }
        }
        if !self.writable { return fresh(); }
        let (units, mut r) = recorded(now, tree, fresh);
        let units = units?;
        if r.uncacheable { return Ok(units); }
        // Existence-only probes did not pass through contents(). They may name binary files.
        if let Some(roots) = &r.trusted_roots {
            for f in r.files.values().filter(|f| f.exists && !under_trusted_roots(Path::new(&f.path), roots)) {
                if !r.recent_files.contains_key(&f.path) {
                    let Ok(bytes) = fs::read(&f.path) else { return Ok(units) };
                    r.recent_files.insert(f.path.clone(), sum64(&bytes));
                }
            }
        }
        let cached = CachedResolve { key, tree_key: tree.map(|(key, _)| key),
            trusted_roots: r.trusted_roots.unwrap_or_default(), files: r.files.into_values().collect(), dirs: r.dirs.into_values().collect(),
            env_vars: vars, units };
        let guards = Guards { started: now, recent_files: r.recent_files.into_iter().collect() };
        if write_atomic(&path, &encode(&cached, &guards)).is_ok() {
            mark_unit_graph_live(&path);
        }
        Ok(cached.units)
    }
}

struct Guards {
    started: Time,
    recent_files: Vec<(String, u64)>,
}

/// Keep two cores for foreground work. Even the smallest grant can run serially.
fn worker_limit(cores: u32) -> u32 {
    cores.saturating_sub(2).max(1)
}

/// CPU share visible to build scripts, independent of changes in available RAM.
pub fn worker_cores() -> usize {
    worker_limit(makepad_cpu_budget::cores()) as usize
}

/// A cgroup v2 scope or any of its parents can throttle a compiler while the host
/// still has free RAM. Inactive file pages can be reclaimed for compiler work.
#[cfg(target_os = "linux")]
fn linux_worker_headroom(mut available: u64, membership: &str, read: impl Fn(&Path) -> Option<String>) -> u64 {
    let Some(relative) = membership.lines().find_map(|s| s.strip_prefix("0::/")) else { return available };
    let relative = Path::new(relative);
    let root = Path::new("/sys/fs/cgroup");
    if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return available; }
    for scope in relative.ancestors() {
        let group = root.join(scope);
        let value = |name| read(&group.join(name))?.trim().parse::<u64>().ok();
        let Some(limit) = [value("memory.high"), value("memory.max")].into_iter().flatten().min() else { continue };
        let Some(used) = value("memory.current") else { continue };
        if limit.saturating_sub(used) >= available { continue; }
        let inactive = read(&group.join("memory.stat")).and_then(|s| {
            s.lines().find_map(|l| l.strip_prefix("inactive_file ")?.trim().parse::<u64>().ok())
        }).unwrap_or(0);
        available = available.min(limit.saturating_sub(used.saturating_sub(inactive)));
    }
    available
}

/// Pages macOS can hand out without swapping, from the words of `vm_statistics64`. Its counters
/// overlap: free_count includes the speculative pages, external_page_count (file-backed) includes
/// them again and spans the active and inactive queues, and purgeable pages sit on those queues
/// among the anonymous ones. So there are two sums that count no page twice, free + inactive and
/// (free - speculative) + file-backed + purgeable, and the larger is the closer lower bound.
#[cfg(any(test, target_os = "macos"))]
fn mac_available_pages(words: &[u32]) -> Option<u64> {
    let at = |i: usize| words.get(i).map(|&n| n as u64);
    let (free, inactive) = (at(0)?, at(2)?);
    let queues = free + inactive;
    // a kernel older than these fields returns fewer words
    let (Some(purgeable), Some(speculative), Some(external)) = (at(22), at(23), at(34)) else { return Some(queues) };
    Some(queues.max(free.saturating_sub(speculative) + external + purgeable))
}

/// Available RAM in bytes at the start of a batch. Without a host probe, account for
/// the process's own footprint against physical memory.
pub fn worker_headroom() -> u64 {
    #[cfg(target_os = "linux")]
    if let Ok(info) = fs::read_to_string("/proc/meminfo") {
        if let Some(kib) = info.lines().find_map(|s| s.strip_prefix("MemAvailable:"))
            .and_then(|s| s.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()) {
            let host = kib.saturating_mul(1024);
            let Ok(group) = fs::read_to_string("/proc/self/cgroup") else { return host };
            return linux_worker_headroom(host, &group, |p| fs::read_to_string(p).ok());
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            static mach_task_self_: u32;
            fn mach_host_self() -> u32;
            fn mach_port_deallocate(task: u32, name: u32) -> i32;
            fn host_statistics64(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
            fn getpagesize() -> i32;
        }
        // HOST_VM_INFO64: vm_statistics64 up to its rev1 fields.
        #[repr(align(8))]
        struct VmStats([u32; 38]);
        let mut stats = VmStats([0; 38]);
        let mut count = stats.0.len() as u32;
        // SAFETY: count bounds the kernel's output in 32-bit words. Release the host send right
        // obtained for this call even if the kernel could not supply statistics.
        let (rc, page) = unsafe {
            let host = mach_host_self();
            let rc = host_statistics64(host, 4, stats.0.as_mut_ptr().cast(), &mut count);
            mach_port_deallocate(mach_task_self_, host);
            (rc, getpagesize())
        };
        if rc == 0 && page > 0 {
            if let Some(pages) = mac_available_pages(&stats.0[..stats.0.len().min(count as usize)]) {
                return pages * page as u64;
            }
        }
    }
    #[cfg(windows)]
    {
        use makepad_windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        // SAFETY: status is writable and its length matches the structure.
        if unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok() { return status.ullAvailPhys; }
    }
    (crate::stack::physical_memory() as u64).saturating_sub(crate::memstat::resident())
}

fn worker_count(cores: u32, available: u64, per_worker: usize) -> usize {
    (worker_limit(cores) as u64).min(available / per_worker as u64).max(1) as usize
}

/// Width for short front-end batches, budgeting a compiler stack per worker.
pub fn frontend_workers() -> usize {
    worker_count(makepad_cpu_budget::cores(), worker_headroom(), crate::run_threads::COMPILER_STACK)
}

/// Body checks retain their allocator chunks and scratch frames throughout a pass.
pub fn check_workers() -> usize {
    worker_count(makepad_cpu_budget::cores(), worker_headroom(), 1536 << 20)
}

fn validate_cached<T>(c: &CachedResolve<T>, guards: &Guards, now: Time, tree: Option<&[PathBuf]>) -> bool {
    let roots = tree.unwrap_or_default();
    let valid_file = |f: &FileStamp| {
        let p = Path::new(&f.path);
        if under_trusted_roots(p, roots) { return true; }
        if crate::vfs::is_virtual(&f.path) || file_stat(p) != Some((f.exists, f.len, (f.mtime_sec, f.mtime_nsec))) { return false; }
        if tree.is_none() || !f.exists { return true; }
        guards.recent_files.binary_search_by(|(path, _)| path.cmp(&f.path)).is_ok_and(|i| {
            fs::read(p).is_ok_and(|bytes| sum64(&bytes) == guards.recent_files[i].1)
        })
    };
    let valid_dir = |d: &DirStamp| {
        let p = Path::new(&d.path);
        if under_trusted_roots(p, roots) { return true; }
        if crate::vfs::is_virtual(&d.path) { return false; }
        let Some((exists, mtime)) = dir_stat(p) else { return false };
        if exists != d.exists { return false; }
        !exists || (tree.is_none() && mtime == (d.mtime_sec, d.mtime_nsec) && mature(mtime, now) && mature(mtime, guards.started))
            || disk_entries(p).is_ok_and(|v| entry_hash(&v) == d.entry_hash)
    };
    let (files, dirs) = (&c.files, &c.dirs);
    let count = files.len() + dirs.len();
    let valid = |i| if i < files.len() { valid_file(&files[i]) } else { valid_dir(&dirs[i - files.len()]) };
    let workers = if files.len() >= 64 { frontend_workers().min(makepad_cpu_budget::pool_cores() as usize) } else { 1 };
    let stamps_ok = if workers == 1 { (0..count).all(valid) } else {
        crate::pool::scope(|s| {
            let chunk = count.div_ceil(workers);
            let mut tasks = Vec::new();
            for start in (chunk..count).step_by(chunk) {
                tasks.push(s.spawn(move || (start..(start + chunk).min(count)).all(valid)));
            }
            (0..chunk).all(valid) && tasks.into_iter().all(|t| t.join().unwrap())
        })
    };
    stamps_ok && (tree.is_some() || guards.recent_files.iter().all(|(p, sum)| fs::read(p).is_ok_and(|bytes| sum64(&bytes) == *sum)))
}

#[cfg(unix)]
fn owned_and_private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    extern "C" { fn getuid() -> u32; }
    meta.uid() == unsafe { getuid() } && meta.permissions().mode() & 0o022 == 0
}

fn dir_is_private(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else { return false };
    if !meta.is_dir() { return false; }
    #[cfg(unix)]
    return owned_and_private(&meta);
    // On Windows the compiler opener verifies the local drive and the directory DACL.
    #[cfg(not(unix))]
    return true;
}

fn read_private(dir: &Path, path: &Path) -> Option<Vec<u8>> {
    if !dir_is_private(dir) { return None; }
    let lmeta = fs::symlink_metadata(path).ok()?;
    if !lmeta.file_type().is_file() { return None; }
    let mut file = fs::File::open(path).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() { return None; }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lmeta.dev(), lmeta.ino()) != (fmeta.dev(), fmeta.ino()) || !owned_and_private(&fmeta) {
            return None;
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if !path.parent().is_some_and(dir_is_private) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "unit graph cache directory is not private"));
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // create_new assigns ownership even if a process or thread reuses the clock tick.
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_nanos();
    for attempt in 0u64.. {
        let tmp = path.with_extension(format!("{}.{}.{}.tmp", std::process::id(), nonce, attempt));
        let mut file = match opts.open(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        let result = file.write_all(bytes);
        drop(file);
        let result = result.and_then(|_| fs::rename(&tmp, path));
        if result.is_err() { let _ = fs::remove_file(tmp); }
        return result;
    }
    unreachable!()
}

// The one-shot form of compiler/store.rs sum64. The final zero-padded block is present
// even when the payload filled the preceding block exactly.
fn sum64(bytes: &[u8]) -> u64 {
    const P: u64 = 0x9e37_79b9_7f4a_7c15;
    const Q: u64 = 0xc2b2_ae3d_27d4_eb4f;
    let mut lanes = [P, Q, P ^ Q, P.rotate_left(17)];
    let mut blocks = bytes.chunks_exact(32);
    let mut tail = [0; 32];
    tail[..blocks.remainder().len()].copy_from_slice(blocks.remainder());
    for block in blocks.by_ref().chain(std::iter::once(tail.as_slice())) {
        for (lane, word) in lanes.iter_mut().zip(block.chunks_exact(8)) {
            *lane = (*lane ^ u64::from_le_bytes(word.try_into().unwrap())).wrapping_mul(Q).rotate_left(29);
        }
    }
    let h = lanes.into_iter().fold((bytes.len() as u64).wrapping_mul(P), |h, lane| (h ^ lane).wrapping_mul(P).rotate_left(31));
    h ^ (h >> 29)
}

// All lengths and indices are fixed-width little-endian. A truncated entry, an unknown
// discriminant or an impossible length is a miss. Cargo JSON drops several of Units' fields.
trait Wire: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(input: &mut &[u8]) -> Option<Self>;
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (a, b) = input.split_at_checked(n)?;
    *input = b;
    Some(a)
}

macro_rules! number {
    ($t:ty) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.to_le_bytes()); }
            fn get(input: &mut &[u8]) -> Option<Self> { Some(Self::from_le_bytes(take(input, size_of::<Self>())?.try_into().ok()?)) }
        }
    };
}
number!(u32);
number!(u64);
number!(u128);
number!(i64);

impl Wire for usize {
    fn put(&self, out: &mut Vec<u8>) { (*self as u64).put(out); }
    fn get(input: &mut &[u8]) -> Option<Self> { u64::get(input)?.try_into().ok() }
}
impl Wire for bool {
    fn put(&self, out: &mut Vec<u8>) { out.push(*self as u8); }
    fn get(input: &mut &[u8]) -> Option<Self> {
        match take(input, 1)? { [0] => Some(false), [1] => Some(true), _ => None }
    }
}
impl Wire for String {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        out.extend_from_slice(self.as_bytes());
    }
    fn get(input: &mut &[u8]) -> Option<Self> {
        let n = usize::get(input)?;
        Some(std::str::from_utf8(take(input, n)?).ok()?.to_owned())
    }
}
impl<T: Wire> Wire for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        for v in self { v.put(out); }
    }
    fn get(input: &mut &[u8]) -> Option<Self> {
        let n = usize::get(input)?;
        if n > input.len() { return None; }
        (0..n).map(|_| T::get(input)).collect()
    }
}
impl<T: Wire> Wire for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        if let Some(v) = self { v.put(out); }
    }
    fn get(input: &mut &[u8]) -> Option<Self> {
        if bool::get(input)? { Some(Some(T::get(input)?)) } else { Some(None) }
    }
}
impl<A: Wire, B: Wire> Wire for (A, B) {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); }
    fn get(input: &mut &[u8]) -> Option<Self> { Some((A::get(input)?, B::get(input)?)) }
}
impl<A: Wire, B: Wire, C: Wire> Wire for (A, B, C) {
    fn put(&self, out: &mut Vec<u8>) { self.0.put(out); self.1.put(out); self.2.put(out); }
    fn get(input: &mut &[u8]) -> Option<Self> { Some((A::get(input)?, B::get(input)?, C::get(input)?)) }
}

macro_rules! record {
    ($t:ty, $($field:ident),+) => {
        impl Wire for $t {
            fn put(&self, out: &mut Vec<u8>) { $(self.$field.put(out);)+ }
            fn get(input: &mut &[u8]) -> Option<Self> { Some(Self { $($field: Wire::get(input)?),+ }) }
        }
    };
}
record!(FileStamp, path, exists, len, mtime_sec, mtime_nsec);
record!(DirStamp, path, exists, mtime_sec, mtime_nsec, entry_hash);
record!(ProfileChecks, debug_assertions, overflow_checks);
record!(ScriptFolders, read, excluded, cwd);
record!(Unified, name, version, dir, host, features);
record!(GraphUnit, pkg_id, kind, name, src_path, edition, host, checks, mode, harness, sysroot, features, deps);
record!(Units, units, roots, workspace_root, bins, script, unified);
record!(LibTarget, path, test, doctest);
record!(TestTargets, lib, bins, tests, examples, all_bins, all_examples);
record!(Guards, started, recent_files);

fn encode<T: Wire>(c: &CachedResolve<T>, guards: &Guards) -> Vec<u8> {
    let mut out = UNIT_CACHE_MAGIC.to_vec();
    c.key.put(&mut out);
    c.tree_key.is_some().put(&mut out);
    if let Some(key) = c.tree_key { out.extend_from_slice(&key); }
    c.trusted_roots.len().put(&mut out);
    for root in &c.trusted_roots {
        // Certificate roots enter through the UTF-8 resolver API.
        let path = root.to_str().expect("UTF-8 resolver root");
        path.len().put(&mut out);
        out.extend_from_slice(path.as_bytes());
    }
    c.files.put(&mut out);
    c.dirs.put(&mut out);
    c.env_vars.put(&mut out);
    guards.put(&mut out);
    c.units.put(&mut out);
    sum64(&out).put(&mut out);
    out
}

fn decode<T: Wire>(bytes: &[u8], key: u128) -> Option<(CachedResolve<T>, Guards)> {
    let (payload, trailer) = bytes.split_at(bytes.len().checked_sub(8)?);
    let mut input = payload.strip_prefix(&UNIT_CACHE_MAGIC)?;
    if u128::get(&mut input)? != key || sum64(payload).to_le_bytes() != trailer { return None; }
    let tree_key = if bool::get(&mut input)? { Some(take(&mut input, 32)?.try_into().ok()?) } else { None };
    let trusted_roots = Vec::<String>::get(&mut input)?.into_iter().map(PathBuf::from).collect();
    let files = Vec::get(&mut input)?;
    let dirs = Vec::get(&mut input)?;
    let env_vars = Vec::get(&mut input)?;
    let guards = Guards::get(&mut input)?;
    let units = T::get(&mut input)?;
    input.is_empty().then_some((CachedResolve { key, tree_key, trusted_roots, files, dirs, env_vars, units }, guards))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[cfg(target_os = "linux")]
    #[test]
    fn compiler_worker_scope_observes_parent_and_reclaimable_memory() {
        let read = |p: &Path| Some(match p.strip_prefix("/sys/fs/cgroup").unwrap().to_str().unwrap() {
            "build/test/memory.high" => "max\n",
            "build/test/memory.max" => "900",
            "build/test/memory.current" => "750",
            "build/memory.high" => "1000",
            "build/memory.max" => "1500",
            "build/memory.current" => "1020",
            "build/memory.stat" => "anon 700\nfile 320\ninactive_file 120\n",
            _ => return None,
        }.to_string());
        assert_eq!(linux_worker_headroom(500, "0::/build/test\n", read), 100);
        assert_eq!(linux_worker_headroom(75, "0::/build/test\n", read), 75);
        assert_eq!(linux_worker_headroom(500, "0::/build/test\n", |p| {
            if p.file_name()? == "memory.stat" { None } else { read(p) }
        }), 0);
        assert_eq!(linux_worker_headroom(500, "1:cpu:/build/test", read), 500);
        assert_eq!(linux_worker_headroom(500, "0::/../build/test", |_| unreachable!()), 500);
    }

    #[test]
    fn mac_headroom_counts_no_page_twice() {
        let mut w = [0u32; 38];
        // free (100 of them speculative), active, inactive, wired
        (w[0], w[1], w[2], w[3]) = (1000, 5000, 2000, 700);
        (w[22], w[23]) = (300, 100);
        // file-backed (the speculative ones too) and anonymous
        (w[34], w[35]) = (900, 6200);
        assert_eq!(w[34] + w[35], w[1] + w[2] + w[23]);
        assert_eq!(mac_available_pages(&w), Some(3000), "free + inactive");
        (w[34], w[35]) = (4000, 3100);
        assert_eq!(mac_available_pages(&w), Some(900 + 4000 + 300), "a large file cache");
        assert_eq!(mac_available_pages(&w[..15]), Some(3000), "an older kernel's words");
        assert_eq!(mac_available_pages(&w[..2]), None);
        #[cfg(target_os = "macos")]
        {
            let headroom = worker_headroom();
            assert!(headroom > 0 && headroom <= crate::stack::physical_memory() as u64, "{headroom}");
        }
    }

    #[test]
    fn compiler_worker_count_scales_with_grant_and_headroom() {
        let per = crate::run_threads::COMPILER_STACK;
        assert_eq!(worker_count(1, u64::MAX, per), 1);
        assert_eq!(worker_count(4, u64::MAX, per), 2);
        assert_eq!(worker_count(16, u64::MAX, per), 14);
        assert_eq!(worker_count(64, u64::MAX, per), 62);
        assert_eq!(worker_count(64, 3 * per as u64 - 1, per), 2);
        assert_eq!(worker_count(64, 0, per), 1);
    }

    struct Workspace {
        root: PathBuf,
        sess: Arc<crate::Session>,
    }

    impl Workspace {
        fn new(case: &str) -> Self {
            let root = env::temp_dir().join(format!("relax-unit-cache-{case}-{}", std::process::id()));
            let ws = Self { root, sess: Arc::new(crate::Session::default()) };
            ws.write("Cargo.toml", "[workspace]\nmembers = [\"app\", \"dep\"]\n");
            ws.write("dep/Cargo.toml", "[package]\nname = \"dep\"\nversion = \"1.0.0\"\n");
            ws.write("dep/src/lib.rs", "");
            ws.write("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2021\"\n[features]\nextra = []\n[dependencies]\ndep = { path = \"../dep\" }\n");
            ws.write("app/src/lib.rs", "");
            ws
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn dir(&self) -> &str { self.root.to_str().unwrap() }

        fn cache(&self, vars: &[(&str, &str)]) -> UnitGraphCache {
            let cache = UnitGraphCache::from_private_dir_with(self.root.join("target/relax/cache"),
                |key| vars.iter().find(|(k, _)| *k == key).map(|p| p.1.to_string()));
            if cache.enabled && cache.writable {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&cache.dir).unwrap();
            }
            cache
        }

        fn graph(&self, cache: &UnitGraphCache, flags: &[String]) -> Units {
            cache.unit_graph(&self.sess, self.dir(), "app", flags, true, &[], "dev").unwrap()
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    #[test]
    fn unit_cache_roundtrip_equals_fresh_resolve() {
        let w = Workspace::new("roundtrip");
        // Missing manifests are also resolver inputs. Exercise the parallel validation
        // threshold with cheap negative probes before the matched workspace member.
        w.write("Cargo.toml", "[workspace]\nmembers = [\"members/*\", \"app\", \"dep\"]\n");
        for i in 0..64 {
            fs::create_dir_all(w.root.join(format!("members/{i}"))).unwrap();
        }
        let cache = w.cache(&[("RELAX_UNIT_GRAPH_VERIFY", "1")]);
        let flags = ["--lib".to_owned()];
        let first = w.graph(&cache, &flags);
        let file = fs::read_dir(&cache.dir).unwrap().next().unwrap().unwrap().path();
        let bytes = fs::read(&file).unwrap();
        let key = u128::from_le_bytes(bytes[8..24].try_into().unwrap());
        let (entry, guards) = decode::<Units>(&bytes, key).unwrap();
        assert_eq!(entry.units, first);
        assert!(entry.files.len() >= 64, "the round trip takes the large-graph validation path");
        assert!(validate_cached(&entry, &guards, timestamp(SystemTime::now()).unwrap(), None));
        assert_eq!(w.graph(&cache, &flags), first);
        assert_eq!(encode(&entry, &guards), bytes, "the codec round trip preserves every field");

        // A hit returns without calling the resolver. Verification calls it exactly once.
        let selection = ("units", true, &[] as &[Unify]);
        let on = w.cache(&[]);
        let hit: Units = on.resolve(&w.sess, w.dir(), "app", "dev", &flags, &selection, None, || panic!("warm graph missed")).unwrap();
        let calls = Cell::new(0);
        let verified = cache.resolve(&w.sess, w.dir(), "app", "dev", &flags, &selection, None, || {
            calls.set(calls.get() + 1);
            resolve::unit_graph_for(&w.sess, w.dir(), "app", &flags, true, &[])
        }).unwrap();
        assert_eq!((calls.get(), verified), (1, hit));

        let mut damaged = bytes;
        damaged[25] ^= 0x80;
        fs::write(&file, damaged).unwrap();
        assert_eq!(w.graph(&cache, &flags), first, "a checksum miss resolves again");
        assert!(decode::<Units>(&fs::read(file).unwrap(), key).is_some());

        w.write("members/63/Cargo.toml", "[package]\nname = \"late\"\n");
        assert!(!validate_cached(&entry, &guards, timestamp(SystemTime::now()).unwrap(), None), "a new member manifest invalidates its negative probe");

        w.write("app/tests/integration.rs", "");
        let discover = || cache.test_targets(&w.sess, w.dir(), "app", "test", &[], &[], &[], &[]).unwrap();
        let (dir, targets) = discover();
        assert_eq!(Path::new(&dir), w.root.join("app"));
        assert_eq!(targets.tests[0].0, "integration");
        assert_eq!(discover(), (dir, targets), "test discovery uses its own projection and oracle");
    }

    #[test]
    fn tree_keyed_hit_skips_trusted_root_stamps() {
        let w = Workspace::new("trusted-hit");
        let cache = w.cache(&[]);
        let roots = [w.dir()];
        let graph = |key| cache.unit_graph_certified(&w.sess, w.dir(), "app", &[], true, &[], "dev", Some((key, &roots)));
        let original = graph([1; 32]).unwrap();
        fs::remove_dir_all(w.root.join("app")).unwrap();
        assert_eq!(graph([1; 32]).unwrap(), original);
        assert!(graph([2; 32]).is_err(), "a different key validates the deleted inputs");
        assert!(!under_trusted_roots(&w.root.join("app/../outside"), &[w.root.clone()]));
    }

    #[test]
    fn tree_keyed_miss_resolves_fresh_and_rewrites() {
        let w = Workspace::new("trusted-rewrite");
        let cache = w.cache(&[]).require_tree_match();
        let roots = [w.dir()];
        let graph = |key| cache.unit_graph_certified(&w.sess, w.dir(), "app", &[], true, &[], "dev", Some((key, &roots)));
        let first = graph([1; 32]).unwrap();
        assert_eq!(graph([8; 32]).unwrap(), first);
        let file = fs::read_dir(&cache.dir).unwrap().next().unwrap().unwrap().path();
        let bytes = fs::read(file).unwrap();
        let key = u128::from_le_bytes(bytes[8..24].try_into().unwrap());
        assert_eq!(decode::<Units>(&bytes, key).unwrap().0.tree_key, Some([8; 32]),
            "a packed tree change rewrites even with identical stamps");
        w.write("app/src/bin/added.rs", "fn main() {}");
        let second = graph([2; 32]).unwrap();
        assert_ne!(first, second);
        fs::remove_dir_all(w.root.join("app")).unwrap();
        assert_eq!(graph([2; 32]).unwrap(), second, "the fresh graph carries the new key");
    }

    #[test]
    fn external_input_still_validated_with_tree_key() {
        let w = Workspace::new("trusted-external");
        let cache = w.cache(&[]);
        let trusted = w.root.join("app");
        let roots = [trusted.to_str().unwrap()];
        let probe = w.root.join(".cargo/config.toml");
        let calls = Cell::new(0);
        let resolve = |roots: &[&str]| cache.resolve(&w.sess, w.dir(), "app", "dev", &[], &"test",
            Some(([3; 32], roots)), || {
                calls.set(calls.get() + 1);
                Ok((is_file(&probe), is_file(trusted.join("src/lib.rs"))))
            }).unwrap();
        assert_eq!(resolve(&roots), (false, true));
        fs::remove_file(trusted.join("src/lib.rs")).unwrap();
        assert_eq!(resolve(&roots), (false, true));
        w.write(".cargo/config.toml", "[net]");
        assert_eq!(resolve(&roots), (true, false));
        w.write("app/src/lib.rs", "");
        assert_eq!(resolve(&[]), (true, true), "changing roots requires full validation");
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn external_same_len_same_mtime_edit_misses_with_tree_key() {
        let w = Workspace::new("external-same-stamp");
        let cache = w.cache(&[]);
        let trusted = w.root.join("app");
        let roots = [trusted.to_str().unwrap()];
        let config = w.root.join(".cargo/config.toml");
        let probe = w.root.join("external/probe");
        let dir = probe.parent().unwrap();
        w.write(".cargo/config.toml", "old");
        w.write("external/probe", "old");
        let old = UNIX_EPOCH + Duration::from_secs(60);
        let stamp = |path: &Path| fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
        stamp(&config);
        stamp(&probe);
        #[cfg(unix)]
        fs::File::open(dir).unwrap().set_modified(old).unwrap();
        let calls = Cell::new(0);
        let resolve = || cache.resolve(&w.sess, w.dir(), "app", "dev", &[], &"external",
            Some(([3; 32], &roots)), || {
                calls.set(calls.get() + 1);
                recording(|r| r.config_file(&config));
                assert!(is_file(&probe));
                Ok(read_dir(dir).unwrap().len())
            }).unwrap();
        assert_eq!(resolve(), 1);
        assert_eq!(resolve(), 1);
        assert_eq!(calls.get(), 1, "unchanged external inputs hit");
        fs::write(&config, "new").unwrap();
        stamp(&config);
        assert_eq!(resolve(), 1);
        assert_eq!(calls.get(), 2, "a mature config edit invalidates its content witness");
        fs::write(&probe, [0xff; 3]).unwrap();
        stamp(&probe);
        assert_eq!(resolve(), 1);
        assert_eq!(calls.get(), 3, "an existence-only probe also has a content witness");
        w.write("external/another", "");
        #[cfg(unix)]
        fs::File::open(dir).unwrap().set_modified(old).unwrap();
        assert_eq!(resolve(), 2, "directory membership is validated even with a mature matching stamp");
    }

    #[test]
    fn unit_cache_invalidates_on_cargo_toml_edit() {
        let w = Workspace::new("manifest");
        let cache = w.cache(&[]);
        let manifest = w.root.join("dep/Cargo.toml");
        let first = w.graph(&cache, &[]);
        let mtime = fs::metadata(&manifest).unwrap().modified().unwrap();
        let text = fs::read_to_string(&manifest).unwrap().replace("1.0.0", "2.0.0");
        fs::write(&manifest, text).unwrap();
        // Force the equal-size, same-timestamp case on fine-grained filesystems as well.
        fs::File::options().write(true).open(&manifest).unwrap().set_modified(mtime).unwrap();
        let changed = w.graph(&cache, &[]);
        assert_ne!(changed, first);
        assert!(changed.units.iter().any(|u| u.name == "dep" && u.pkg_id.contains("2.0.0")));
        let mut file = fs::OpenOptions::new().append(true).open(manifest).unwrap();
        writeln!(file, "[features]\ndefault = [\"new-feature\"]\nnew-feature = []").unwrap();
        drop(file);
        assert!(w.graph(&cache, &[]).units.iter().any(|u| u.name == "dep" && u.features.iter().any(|f| f == "new-feature")));
    }

    #[test]
    fn unit_cache_invalidates_on_new_bin_or_build_rs() {
        let w = Workspace::new("targets");
        let cache = w.cache(&[]);
        let bin = w.root.join("app/src/bin");
        fs::create_dir_all(&bin).unwrap();
        let before = w.graph(&cache, &[]);
        let mtime = fs::metadata(&bin).unwrap().modified().unwrap();
        w.write("app/src/bin/extra.rs", "fn main() {}");
        // Preserve the timestamp to exercise the directory entry hash in the 2-second window.
        #[cfg(unix)]
        fs::File::open(&bin).unwrap().set_modified(mtime).unwrap();
        #[cfg(not(unix))]
        let _ = mtime;
        let with_bin = w.graph(&cache, &[]);
        assert_ne!(with_bin, before);
        assert!(with_bin.units.iter().any(|u| u.name == "extra"));
        w.write("app/build.rs", "fn main() {}");
        let with_script = w.graph(&cache, &[]);
        assert!(with_script.units.iter().any(|u| u.mode == "run-custom-build"));
        fs::remove_file(w.root.join("app/build.rs")).unwrap();
        assert_eq!(w.graph(&cache, &[]), with_bin, "removing build.rs also invalidates");
    }

    #[test]
    fn unit_cache_invalidates_on_env_change() {
        let w = Workspace::new("flags");
        let cache = w.cache(&[]);
        let before = w.graph(&cache, &[]);
        let flags = ["--features".to_string(), "extra".to_string()];
        let enabled = w.graph(&cache, &flags);
        assert_ne!(before, enabled);
        assert!(enabled.units.iter().any(|u| u.name == "app" && u.features.contains(&"extra".to_string())));
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), 2, "feature sets occupy distinct entries");
        let key = |value: &str| {
            let vars = vec![("RUSTFLAGS".to_owned(), Some(value.to_owned()))];
            resolve_cache_slot(&w.sess, w.dir(), "app", "dev", &flags, &"units", &vars).unwrap()
        };
        assert_ne!(key(""), key("--cfg=alternate"), "RUSTFLAGS is part of the key");
    }

    #[test]
    fn unit_cache_overwrites_previous_build_in_place() {
        let w = Workspace::new("rebuild");
        let cache = w.cache(&[]);
        let vars = environment().unwrap();
        let selection = ("units", true, &[] as &[Unify]);
        let slot = resolve_cache_slot(&w.sess, w.dir(), "app", "dev", &[], &selection, &vars).unwrap();
        let path = cache.dir.join(format!("unit-graph-{:016x}.bin", slot as u64));
        let version = env!("CARGO_PKG_VERSION");
        let old_key = build_key(slot, crate::SRC_STAMP ^ 1, version);
        let key = build_key(slot, crate::SRC_STAMP, version);
        let old = CachedResolve { key: old_key, tree_key: None, trusted_roots: Vec::new(), files: Vec::new(), dirs: Vec::new(), env_vars: vars, units: Units::default() };
        let guards = Guards { started: timestamp(SystemTime::now()).unwrap(), recent_files: Vec::new() };
        write_atomic(&path, &encode(&old, &guards)).unwrap();

        let graph = w.graph(&cache, &[]);
        assert_ne!(graph, old.units, "a different compiler build must resolve afresh");
        let bytes = read_private(&cache.dir, &path).unwrap();
        assert_eq!(decode::<Units>(&bytes, key).unwrap().0.units, graph);
        assert!(decode::<Units>(&bytes, old_key).is_none());
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), 1, "both builds use the same filename");
    }

    #[cfg(unix)]
    #[test]
    fn unit_cache_writes_private_file_and_refuses_untrusted_cache() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let w = Workspace::new("file-permissions");
        let cache = w.cache(&[]);
        let graph = w.graph(&cache, &[]);
        let readonly = w.cache(&[("RELAX_CACHE", "readonly")]);
        let lookup = || readonly.resolve(&w.sess, w.dir(), "app", "dev", &[], &("units", true, &[] as &[Unify]), None,
            || Ok(Units::default())).unwrap();
        assert_ne!(graph, Units::default());
        assert_eq!(lookup(), graph, "a private entry is a hit");
        let path = fs::read_dir(&cache.dir).unwrap().next().unwrap().unwrap().path();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        let bytes = read_private(&cache.dir, &path).unwrap();

        fs::set_permissions(&cache.dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(lookup(), Units::default(), "group-writable directory");
        assert_eq!(write_atomic(&path, b"replacement").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        fs::set_permissions(&cache.dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(read_private(&cache.dir, &path).unwrap(), bytes);

        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(lookup(), Units::default(), "group-writable entry");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let target = w.root.join("valid.bin");
        fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert_eq!(lookup(), Units::default(), "symlink to an otherwise valid entry");
    }

    #[test]
    fn unit_cache_disabled_under_relax_cache_off() {
        let w = Workspace::new("off");
        let off = w.cache(&[("RELAX_CACHE", "off")]);
        let first = w.graph(&off, &[]);
        assert!(!off.dir.exists(), "an off resolve creates no cache");
        let on = w.cache(&[]);
        assert_eq!(w.graph(&on, &[]), first);
        let file = fs::read_dir(&on.dir).unwrap().next().unwrap().unwrap().path();
        let bytes = fs::read(&file).unwrap();
        let result = off.resolve(&w.sess, w.dir(), "app", "dev", &[], &("units", true, &[] as &[Unify]), None, || Ok(Units::default())).unwrap();
        assert_eq!(result, Units::default(), "off bypasses a valid warm entry");
        assert_eq!(fs::read(file).unwrap(), bytes, "off leaves the existing entry untouched");
    }
}
