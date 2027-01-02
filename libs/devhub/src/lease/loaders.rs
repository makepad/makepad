//! The JIT binaries one node built, by content, so a lease whose tree holds the same inputs again
//! never waits on `cargo build`, however the tree's mtimes moved (one tree, moved per lease: a move
//! touches files, and cargo builds again what it built before). Every box builds its own: a binary
//! never leaves the box it was built on.
//!
//! Dev JIT inputs are the path-package closure's Rust files, Cargo.toml and literal
//! include!/include_str!/include_bytes! and #[path = "..."] targets (include! and #[path] .rs
//! targets followed transitively).
//! Rust walks exclude hidden entries, target, nested packages and top-level tests/benches/examples.
//! Unreferenced scripts, documentation, licenses and other non-Rust files do not count.
//! package.metadata.commercial.include still adds named files and whole named directories.
//! Cargo.lock, .cargo/config.toml and rust-toolchain{,.toml} count when tracked. Root Cargo.toml
//! counts canonically without workspace members/exclude/default-members or uninherited workspace
//! dependencies, so workspace membership alone cannot rebuild the JIT. Keys hash these paths and
//! blob ids (the normalized manifest's SHA-256 in place of its blob id), plus the compiler. A
//! tree's file counts as its blob only while it holds the blob's bytes ([`on_disk`]).
//!
//! Dev overlays use pinned RELAXGIT blobs and [`super::jitstore`]. A miss builds only the
//! committed pin in `<work>/dev/tree`, with `<work>/dev/target`.
//! A dep-info file outside the declared inputs is noted in the hub log, never an error.
//! A lane whose edits change those inputs (the HAL, the platform, relax-*: crates linked into the
//! JIT) gets a JIT of its own, built from the pin with those edits in its own tree and target
//! ([`lane_jit_dir`]); it never runs the box's older binary, and the shared tree never holds its
//! edits.
//!
//! `<tree>/target/host/makepad.jit-<key>` and its `.inputs` keep binaries published by a gate's
//! `loader_build.sh` or a lease's plain `cargo run` of the JIT. They leave [`MARK`]; [`publish`]
//! records Cargo's dep-info and workspace-wide inputs only if the tree still holds that build's
//! sources. [`find`] selects a held binary for those same blobs, without rebuilding for mtimes.
//! A native tree with edits has no blobs to key: its run reads [`tree_id`] before its cargo starts
//! and the binary goes to the dev JIT store under it ([`TreeBuild`]), where its next run finds it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// What a build leaves in the tree's target to have its binary published.
pub const MARK: &str = "host/makepad.publish";
/// Binaries a box keeps, newest first, beside those a lease holds.
const KEEP: usize = 4;
const PREFIX: &str = "makepad.jit-";
/// `<target>/host/makepad.jit-holds/<lease>/<key>`: the binaries leases run, which a prune leaves.
/// A run picks its binary once, and every run after it of a long lease starts that path again: a
/// tests shard ran one 33 min while the box's sync published four newer ones, and its last 15
/// packages found it gone (exit 127, 11-07).
const HOLDS: &str = "makepad.jit-holds";

#[track_caller]
fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let o = crate::git_exec::command().args(args).current_dir(root).stdin(std::process::Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        return Err(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The compiler's commit as this box last read it ([`super::caps::read_rustc`]; read now when
/// none did yet): a rustup update on this box means new binaries. A hub that kept the commit it
/// started with labelled another rustc's builds with it (stale code under the old key).
static COMPILER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn compiler() -> String {
    if let Some(c) = COMPILER.lock().unwrap().clone() {
        return c;
    }
    super::caps::read_rustc().commit
}

/// Each read of the toolchain ([`super::caps::read_rustc`]) keys the JIT binaries by the commit it
/// found; empty when rustc did not answer, which keys nothing (no binary under a guessed compiler).
pub(crate) fn rekey(now: &str) {
    let was = COMPILER.lock().unwrap().replace(now.to_string());
    if let Some(was) = was.filter(|w| !w.is_empty() && w != now) {
        eprintln!("devhub: rustc changed ({was} -> {now}): Relax binaries are keyed by the new compiler");
    }
}

/// The key of `inputs` with `blob` (path to its git blob); None when one is not tracked.
fn key(compiler: &str, inputs: &[String], blob: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    Some(hash_key(&key_text(compiler, inputs, blob)?))
}

fn key_text(prefix: &str, inputs: &[String], blob: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut text = String::with_capacity(prefix.len() + inputs.len() * 80);
    text.push_str(prefix);
    for p in inputs {
        text.push('\n');
        text.push_str(p);
        text.push(' ');
        text.push_str(&blob(p)?);
    }
    Some(text)
}

fn hash_key(text: &str) -> String {
    let h = makepad_network::digest::sha256_hash(text.as_bytes());
    h[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// `git ls-files` with each blob's size, what [`on_disk`] checks a file against.
const LISTING: [&str; 3] = ["ls-files", "-z", "--format=%(objectname) %(objectsize) %(path)"];

/// [`LISTING`] output: path -> (blob, its size).
fn listed(listing: &str) -> HashMap<String, (String, u64)> {
    listing
        .split('\0')
        .filter_map(|e| {
            let mut w = e.splitn(3, ' ');
            let (blob, size, path) = (w.next()?, w.next()?.parse().ok()?, w.next()?);
            (blob.len() >= 40 && blob.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (path.to_string(), (blob.to_string(), size)))
        })
        .collect()
}

/// What git stores for the file at `path`: a symlink's target, else its bytes.
fn disk_bytes(path: &Path) -> Option<Vec<u8>> {
    if std::fs::symlink_metadata(path).ok()?.file_type().is_symlink() {
        return Some(std::fs::read_link(path).ok()?.to_string_lossy().as_bytes().to_vec());
    }
    std::fs::read(path).ok()
}

/// The blob of what `p` holds on disk in `root` now, `(blob, size)` its index entry, and whether
/// that is another blob than the entry's. A file git calls clean holds its blob's bytes unless a
/// checkout converted them, and then a JIT built from the blob is not the build of that file: the
/// key reads its bytes on disk, as cargo and the JIT's own proc-macro check do. (A CI tree checked
/// out under autocrlf before the repo's `eol=lf` kept CRLF in 11 487 files that no move rewrote;
/// the box's dev JIT of the same blobs then ran there and refused the tree's proc macros, "source
/// bytes differ", on every Windows leg, 11-10.) A clean file's conversions (CRLF, `$Id$`) only
/// lengthen it, so a file of its blob's size is its blob.
fn on_disk(root: &Path, p: &str, (blob, size): &(String, u64)) -> Option<(String, bool)> {
    let path = root.join(p);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_symlink() && meta.len() == *size {
        return Some((blob.clone(), false));
    }
    let id = makepad_git::oid::hash_object("blob", &disk_bytes(&path)?).to_hex();
    let other = id != *blob;
    Some((id, other))
}

/// `<target>/host/makepad.jit-<key>`.
fn path(target: &Path, key: &str) -> PathBuf {
    target.join("host").join(format!("{PREFIX}{key}"))
}

/// The binary Cargo builds for the JIT in `target` (`makepad.exe` on Windows: a warm on a node
/// built it and then failed on the bare name with a bare "cannot find the file", 11-03).
pub(super) fn built_binary(target: &Path) -> PathBuf {
    target.join("host").join(format!("makepad{}", std::env::consts::EXE_SUFFIX))
}

/// The binary [`publish`] kept in `target` as `key`, when it is there.
#[cfg(feature = "checkout")]
pub(super) fn kept(target: &Path, key: &str) -> Option<PathBuf> {
    Some(path(target, key)).filter(|p| valid_key(key) && p.is_file())
}

fn valid_key(k: &str) -> bool {
    k.len() == 24 && k.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The keys this box holds, newest first.
fn keys(target: &Path) -> Vec<String> {
    let mut v: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(target.join("host"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let k = name.strip_prefix(PREFIX)?.strip_suffix(".inputs")?.to_string();
            Some((e.metadata().ok()?.modified().ok()?, k))
        })
        .filter(|(_, k)| valid_key(k))
        .collect();
    v.sort();
    v.into_iter().rev().map(|(_, k)| k).collect()
}

fn read_inputs(target: &Path, key: &str) -> Option<Vec<String>> {
    let p = path(target, key).with_file_name(format!("{PREFIX}{key}.inputs"));
    Some(std::fs::read_to_string(p).ok()?.lines().map(str::to_string).collect())
}

/// The binary built from exactly what the tree holds now, if this box has it.
pub fn find(root: &Path, target: &Path) -> Option<(String, PathBuf)> {
    let held = keys(target);
    if held.is_empty() {
        return None;
    }
    let index = listed(&git(root, &LISTING).ok()?);
    let dirty: HashSet<String> = git(root, &["diff", "--name-only"]).ok()?.lines().map(str::to_string).collect();
    // each file is looked at once, whichever binaries name it
    let seen = std::cell::RefCell::new(HashMap::<String, Option<String>>::new());
    let blob = |f: &str| -> Option<String> {
        if let Some(b) = seen.borrow().get(f) { return b.clone(); }
        let b = on_disk(root, f, index.get(f)?).map(|(b, _)| b);
        seen.borrow_mut().insert(f.to_string(), b.clone());
        b
    };
    held.into_iter().find_map(|k| {
        let inputs = read_inputs(target, &k)?;
        let p = path(target, &k);
        (!inputs.iter().any(|i| dirty.contains(i)) && p.is_file() && key(&compiler(), &inputs, &blob).as_deref() == Some(k.as_str())).then_some((k, p))
    })
    .map(|(k, p)| {
        used(target, &k);
        (k, p)
    })
}

/// A loader in use is the newest: pruning goes by `.inputs` mtime.
fn used(target: &Path, key: &str) {
    let p = path(target, key).with_file_name(format!("{PREFIX}{key}.inputs"));
    let _ = std::fs::File::options().append(true).open(p).and_then(|f| f.set_modified(std::time::SystemTime::now()));
}

/// Pinned manifests define the JIT's path-package closure, including added and deleted files.
/// Reading blobs makes the key independent of the dev tree's current commit and mtimes.
#[cfg(feature = "checkout")]
pub(crate) struct Inputs {
    pub(crate) files: Vec<String>,
    crate_dirs: std::collections::BTreeSet<String>,
    extra_dirs: std::collections::BTreeSet<String>,
    root_manifest: String,
}

#[cfg(feature = "checkout")]
impl Inputs {
    // Every dev JIT entry point substitutes the same normalized root manifest here.
    fn key(&self, compiler: &str, blob: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        Some(hash_key(&self.text(compiler, blob)?))
    }

    fn text(&self, prefix: &str, blob: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        key_text(prefix, &self.files, &|p| if p == "Cargo.toml" { Some(self.root_manifest.clone()) } else { blob(p) })
    }
}

#[cfg(feature = "checkout")]
fn normal(path: &str) -> Result<String, String> {
    let mut parts = Vec::new();
    for p in path.split('/') {
        match p { "" | "." => {}, ".." => { if parts.pop().is_none() { return Err(format!("Relax input outside the repo: {path}")); } }, p => parts.push(p) }
    }
    Ok(parts.join("/"))
}

/// The same package boundary and exclusions for committed files and new overlay inputs.
#[cfg(feature = "checkout")]
fn crate_input(path: &str, dirs: &std::collections::BTreeSet<String>, contains: &dyn Fn(&str) -> bool) -> bool {
    if !path.ends_with(".rs") && path.rsplit('/').next() != Some("Cargo.toml") { return false; }
    let mut dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    loop {
        let manifest = if dir.is_empty() { "Cargo.toml".into() } else { format!("{dir}/Cargo.toml") };
        if contains(&manifest) {
            if !dirs.contains(dir) { return false; }
            let rel = if dir.is_empty() { path } else { &path[dir.len() + 1..] };
            return (rel == "Cargo.toml" || rel.ends_with(".rs"))
                && !rel.split('/').any(|p| p.starts_with('.') || p == "target")
                && !["tests/", "benches/", "examples/"].iter().any(|d| rel.starts_with(d));
        }
        if dir.is_empty() { return false; }
        dir = dir.rsplit_once('/').map_or("", |(dir, _)| dir);
    }
}

// Blobs are immutable. Hold the lock only for lookup/insertion, never while reading or lexing.
// Edited tree files have an empty oid and must not read or populate this process-wide cache.
#[cfg(feature = "checkout")]
fn blob_includes(path: &str, oid: &str, bytes: &dyn Fn(&str) -> Result<Vec<u8>, String>) -> Result<Vec<(String, bool)>, String> {
    static INCLUDES: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Vec<(String, bool)>>>> = std::sync::OnceLock::new();
    let cache = INCLUDES.get_or_init(Default::default);
    if !oid.is_empty() {
        if let Some(list) = cache.lock().unwrap().get(oid) { return Ok(list.clone()); }
    }
    let bytes = bytes(path)?;
    let list = relax_base::srchash::includes(&String::from_utf8_lossy(&bytes));
    if !oid.is_empty() { cache.lock().unwrap().insert(oid.into(), list.clone()); }
    Ok(list)
}

#[cfg(feature = "checkout")]
fn include_targets(mut pending: Vec<String>, files: &mut std::collections::BTreeSet<String>, blob: &dyn Fn(&str) -> Option<String>, bytes: &dyn Fn(&str) -> Result<Vec<u8>, String>) -> Result<(), String> {
    let mut scanned = HashSet::new();
    while let Some(path) = pending.pop() {
        if !scanned.insert(path.clone()) { continue; }
        let Some(oid) = blob(&path) else { continue };
        for (name, recurse) in blob_includes(&path, &oid, bytes)? {
            if Path::new(&name).is_absolute() { continue; }
            let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            let Ok(target) = normal(&format!("{dir}/{name}")) else { continue };
            if blob(&target).is_none() { continue; }
            if recurse && target.ends_with(".rs") { pending.push(target.clone()); }
            files.insert(target);
        }
    }
    Ok(())
}

/// A canonical value rendering for hashing: sorted table keys and scalars without source spans.
#[cfg(feature = "checkout")]
fn canonical_toml(value: &makepad_toml_parser::Toml, out: &mut String) {
    use makepad_toml_parser::{Toml, TomlTable};
    use std::fmt::Write;
    fn table(t: &TomlTable, out: &mut String) {
        out.push('{');
        for (key, value) in t {
            write!(out, "{key:?}=").unwrap();
            canonical_toml(value, out);
            out.push(',');
        }
        out.push('}');
    }
    match value {
        Toml::Str(v, _) => write!(out, "{v:?}").unwrap(),
        Toml::Bool(v, _) => write!(out, "{v}").unwrap(),
        Toml::Num(v, _) => write!(out, "{v}").unwrap(),
        Toml::Date(v, _) => out.push_str(v),
        Toml::Table(t) => table(t, out),
        Toml::Array(v) => { out.push('['); for value in v { canonical_toml(value, out); out.push(','); } out.push(']'); }
        Toml::ArrayOfTables(v) => { out.push('['); for value in v { table(value, out); out.push(','); } out.push(']'); }
    }
}

#[cfg(feature = "checkout")]
fn pinned_inputs(work: &Path, pin: &super::Pin, index: &std::collections::BTreeMap<String, String>) -> Result<Inputs, String> {
    let blobs = super::relaxgit::Blobs::open(work, pin)?;
    inputs(index, &|path| {
        let oid = index.get(path).ok_or_else(|| format!("Relax manifest missing from pin: {path}"))?;
        blobs.read(path, oid)
    })
}

#[cfg(feature = "checkout")]
pub(crate) fn inputs(index: &std::collections::BTreeMap<String, String>, bytes: &dyn Fn(&str) -> Result<Vec<u8>, String>) -> Result<Inputs, String> {
    use makepad_toml_parser::{parse_toml, Toml};
    use std::collections::BTreeSet;
    let read = |path: &str| -> Result<_, String> {
        let bytes = bytes(path)?;
        parse_toml(std::str::from_utf8(&bytes).map_err(|e| e.to_string())?).map_err(|e| format!("{path}: {e}"))
    };
    let mut root = read("Cargo.toml")?;
    let empty = Default::default();
    let workspace = root.get_path(&["workspace", "dependencies"]).and_then(Toml::as_table).unwrap_or(&empty);
    let patches = root.get_path(&["patch", "crates-io"]).and_then(Toml::as_table).unwrap_or(&empty);
    let mut dirs = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut extra_dirs = BTreeSet::new();
    let mut inherited_names = BTreeSet::new();
    let mut todo = vec!["tools/run".to_string()];
    while let Some(dir) = todo.pop() {
        if !dirs.insert(dir.clone()) { continue; }
        let manifest = format!("{dir}/Cargo.toml");
        let doc = read(&manifest)?;
        let mut tables = vec![&doc.root];
        if let Some(targets) = doc.root.get("target").and_then(Toml::as_table) { tables.extend(targets.values().filter_map(Toml::as_table)); }
        for table in tables {
            for kind in ["dependencies", "build-dependencies", "dev-dependencies"] {
                let Some(deps) = table.get(kind).and_then(Toml::as_table) else { continue };
                for (name, dep) in deps {
                    let inherited = dep.as_table().and_then(|t| t.get("workspace")).and_then(Toml::as_bool) == Some(true);
                    if inherited { inherited_names.insert(name.clone()); }
                    if kind == "dev-dependencies" { continue; }
                    let dep = if inherited { workspace.get(name).ok_or_else(|| format!("{manifest}: missing workspace dependency {name}"))? } else { dep };
                    let path = dep.as_table().and_then(|t| t.get("path")).and_then(Toml::as_str);
                    if let Some(p) = path {
                        todo.push(normal(&if inherited { p.to_string() } else { format!("{dir}/{p}") })?);
                    } else {
                        let package = dep.as_table().and_then(|t| t.get("package")).and_then(Toml::as_str).unwrap_or(name);
                        if let Some(p) = patches.get(package).and_then(Toml::as_table).and_then(|t| t.get("path")).and_then(Toml::as_str) { todo.push(normal(p)?); }
                    }
                }
            }
        }
        if let Some(extra) = doc.get_path(&["package", "metadata", "commercial", "include"]).and_then(Toml::as_array) {
            for p in extra.iter().filter_map(Toml::as_str) {
                let p = normal(&format!("{dir}/{p}"))?;
                if index.contains_key(&p) { files.insert(p); }
                else {
                    let prefix = format!("{p}/");
                    let mut found = false;
                    for (path, _) in index.range(prefix.clone()..).take_while(|(path, _)| path.starts_with(&prefix)) { files.insert(path.clone()); found = true; }
                    if !found { return Err(format!("Relax input missing from pin: {p}")); }
                    extra_dirs.insert(p);
                }
            }
        }
    }
    let mut pending = Vec::new();
    for p in index.keys() {
        if crate_input(p, &dirs, &|p| index.contains_key(p)) {
            files.insert(p.clone());
            if p.ends_with(".rs") { pending.push(p.clone()); }
        }
    }
    include_targets(pending, &mut files, &|p| index.get(p).cloned(), bytes)?;
    for p in ["Cargo.toml", "Cargo.lock", ".cargo/config.toml", "rust-toolchain", "rust-toolchain.toml"] {
        if index.contains_key(p) { files.insert(p.into()); }
    }
    if let Some(Toml::Table(workspace)) = root.root.get_mut("workspace") {
        for key in ["members", "exclude", "default-members"] { workspace.remove(key); }
        if let Some(Toml::Table(deps)) = workspace.get_mut("dependencies") { deps.retain(|name, _| inherited_names.contains(name)); }
    }
    let mut rendered = String::new();
    canonical_toml(&Toml::Table(root.root), &mut rendered);
    let root_manifest = makepad_network::digest::sha256_hash(rendered.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    Ok(Inputs { files: files.into_iter().collect(), crate_dirs: dirs, extra_dirs, root_manifest })
}

#[cfg(feature = "checkout")]
mod commit_cache {
    use super::{hash_key, inputs};
    use crate::gitread;
    use std::collections::{HashMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, LazyLock, Mutex};

    const COMMIT_CACHE_CAP: usize = 256;

    #[derive(Clone, PartialEq, Eq, Hash)]
    struct CommitKey {
        common_dir: PathBuf,
        sha: String,
    }

    pub(super) struct CommitMemo {
        suffix: Arc<String>,
        keys: Mutex<HashMap<String, String>>,
    }

    impl CommitMemo {
        pub(super) fn ids(&self, compilers: &[String]) -> Vec<String> {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            compilers.iter().filter(|c| !c.is_empty()).map(|c| {
                if let Some(key) = keys.get(c) { return key.clone(); }
                let key = hash_key(&format!("{}{}", c, self.suffix));
                keys.insert(c.clone(), key.clone());
                key
            }).collect()
        }
    }

    type CommitSlotState = Option<Result<Arc<CommitMemo>, String>>;

    #[derive(Default)]
    struct CommitSlot {
        state: Mutex<CommitSlotState>,
        ready: Condvar,
    }

    #[derive(Default)]
    struct CommitCache {
        slots: HashMap<CommitKey, Arc<CommitSlot>>,
        // Completed entries in publication order. An in-flight slot always stays discoverable.
        fifo: VecDeque<CommitKey>,
    }

    static COMMIT_CACHE: LazyLock<Mutex<CommitCache>> = LazyLock::new(Default::default);
    static ROOM: Condvar = Condvar::new();

    struct Loader {
        key: CommitKey,
        slot: Arc<CommitSlot>,
        finished: bool,
    }

    impl Loader {
        fn finish(&mut self, result: Result<Arc<CommitMemo>, String>) {
            let mut cache = COMMIT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if result.is_ok() {
                cache.fifo.push_back(self.key.clone());
            } else if cache.slots.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &self.slot)) {
                cache.slots.remove(&self.key);
            }
            *self.slot.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            self.finished = true;
            drop(cache);
            self.slot.ready.notify_all();
            ROOM.notify_all();
        }
    }

    impl Drop for Loader {
        fn drop(&mut self) {
            if !self.finished { self.finish(Err("commit input lookup interrupted".into())); }
        }
    }

    #[cfg(test)]
    pub(super) static COUNT_FOR: Mutex<Option<(PathBuf, Arc<std::sync::atomic::AtomicUsize>)>> = Mutex::new(None);

    fn commit_suffix(repo: &Path, sha: &str) -> Result<Arc<CommitMemo>, String> {
        #[cfg(test)]
        {
            let common = gitread::paths(repo).map(|p| p.common_dir);
            if let Some((dir, count)) = &*COUNT_FOR.lock().unwrap() {
                if common.as_ref() == Some(dir) { count.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
            }
        }
        let index = gitread::files_at(repo, sha)?;
        let read = gitread::blob_reader(repo).ok_or("cannot open pinned repository")?;
        let inputs = inputs(&index, &|path| read(index.get(path).ok_or_else(|| format!("Relax manifest missing from pin: {path}"))?))?;
        let suffix = inputs.text("", &|p| index.get(p).cloned()).ok_or("Relax input missing from pin")?;
        Ok(Arc::new(CommitMemo { suffix: Arc::new(suffix), keys: Mutex::default() }))
    }

    pub(super) fn lookup(repo: &Path, sha: &str) -> Result<Arc<CommitMemo>, String> {
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { return commit_suffix(repo, sha); }
        let common_dir = gitread::paths(repo).ok_or_else(|| format!("{}: no repository", repo.display()))?.common_dir;
        let key = CommitKey { common_dir, sha: sha.to_ascii_lowercase() };
        let mut cache = COMMIT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(slot) = cache.slots.get(&key).cloned() {
                drop(cache);
                let state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                let state = slot.ready.wait_while(state, |s| s.is_none()).unwrap_or_else(|e| e.into_inner());
                return state.as_ref().unwrap().clone();
            }
            if cache.slots.len() < COMMIT_CACHE_CAP { break; }
            if let Some(old) = cache.fifo.pop_front() {
                cache.slots.remove(&old);
                break;
            }
            cache = ROOM.wait(cache).unwrap_or_else(|e| e.into_inner());
        }
        let slot = Arc::new(CommitSlot::default());
        cache.slots.insert(key.clone(), slot.clone());
        let mut loader = Loader { key, slot, finished: false };
        drop(cache);
        let result = commit_suffix(repo, &loader.key.sha);
        loader.finish(result.clone());
        result
    }
}

/// The dev JIT ids a pinned makepad commit selects, in compiler order.
#[cfg(feature = "checkout")]
pub(crate) fn commit_ids(repo: &Path, sha: &str, compilers: &[String]) -> Result<Vec<String>, String> {
    if compilers.iter().all(|c| c.is_empty()) { return Ok(Vec::new()); }
    Ok(commit_cache::lookup(repo, sha)?.ids(compilers))
}

/// A tree's key in the dev JIT store ([`tree_id`]).
#[cfg(feature = "checkout")]
pub struct TreeKey {
    pub key: String,
    /// its inputs that hold other bytes on disk than their blobs ([`on_disk`]): how many, and one
    pub converted: Option<(usize, String)>,
}

/// The native tree's current content key in the dev JIT store. Use the same manifest closure
/// as overlays, with staged, unstaged and new inputs accounted for before accepting a hit.
#[cfg(feature = "checkout")]
pub fn tree_id(root: &Path) -> Option<TreeKey> {
    let mut index = std::collections::BTreeMap::new();
    let mut entries = HashMap::new();
    let mut changed = HashSet::new();
    let nested = crate::nested::names(root);
    let sides = std::iter::once((root.to_path_buf(), String::new())).chain(nested.iter().map(|n| (root.join(crate::nested::dir(n)), crate::nested::prefix(n))));
    for (dir, prefix) in sides {
        let listing = listed(&git(&dir, &LISTING).ok()?);
        let mut files: HashMap<String, String> = listing.iter().map(|(p, (b, _))| (p.clone(), b.clone())).collect();
        let dirty = git(&dir, &["diff", "--name-only", "-z"]).ok()?;
        let added = git(&dir, &["ls-files", "--others", "--exclude-standard", "-z"]).ok()?;
        for p in dirty.split('\0').chain(added.split('\0')).filter(|p| !p.is_empty()) {
            let path = dir.join(p);
            if !path.exists() && std::fs::symlink_metadata(&path).is_err() { files.remove(p); continue; }
            files.insert(p.into(), String::new());
            changed.insert(format!("{prefix}{p}"));
        }
        let ours = |p: &String| !prefix.is_empty() || crate::nested::split(p, nested.iter().map(String::as_str)).is_none();
        entries.extend(listing.into_iter().filter(|(p, _)| ours(p)).map(|(p, entry)| (format!("{prefix}{p}"), entry)));
        index.extend(files.into_iter().filter(|(p, _)| ours(p)).map(|(p, oid)| (format!("{prefix}{p}"), oid)));
    }
    let inputs = inputs(&index, &|p| std::fs::read(root.join(p)).map_err(|e| e.to_string())).ok()?;
    if compiler().is_empty() { return None; }
    let converted = std::cell::RefCell::new(None::<(usize, String)>);
    let key = inputs.key(&compiler(), &|p| {
        if changed.contains(p) { return Some(makepad_git::oid::hash_object("blob", &disk_bytes(&root.join(p))?).to_hex()); }
        let (blob, other) = on_disk(root, p, entries.get(p)?)?;
        if other {
            let mut c = converted.borrow_mut();
            c.get_or_insert_with(|| (0, p.to_string())).0 += 1;
        }
        Some(blob)
    })?;
    Some(TreeKey { key, converted: converted.into_inner() })
}

/// The lane pin's base JIT key and its inputs, from RELAXGIT only.
#[cfg(feature = "checkout")]
pub fn overlay_id(work: &Path, pin: &super::Pin) -> Result<(String, Vec<String>), String> {
    let index = super::relaxgit::bases(work, pin, &|_| true)?;
    let inputs = pinned_inputs(work, pin, &index)?;
    if compiler().is_empty() { return Err("dev Relax build: rustc did not report its compiler commit".into()); }
    let id = inputs.key(&compiler(), &|p| index.get(p).cloned()).ok_or("overlay: missing Relax input blob")?;
    Ok((id, inputs.files))
}

#[cfg(feature = "checkout")]
pub struct Overlay {
    pub id: String,
    pub binary: PathBuf,
    pub changed: Vec<String>,
}

/// The store owns Cargo's process and log. Its active check counts every waiting lease;
/// the requester's check only cancels its own resolution and wait for the per-id lock.
#[cfg(feature = "checkout")]
pub struct OverlayBuild<'a> {
    /// Cargo parallelism: the box's cores, independent of the asking lease's reservation.
    pub jobs: u32,
    /// The store build runs at nice 19 (a Unix prebuild).
    pub niced: bool,
    pub run: &'a dyn Fn(&str, &std::process::Command, &dyn Fn() -> Result<(), String>) -> Result<(std::process::ExitStatus, PathBuf), String>,
    pub cancelled: &'a std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub say: &'a dyn Fn(&str),
    pub pending: &'a dyn Fn(&str),
    /// a warning for the master's inbox (a store build that died or failed)
    pub warn: &'a dyn Fn(&str),
    pub active: &'a dyn Fn() -> Result<(), String>,
    /// An offline run's (the test spool's sandbox): its edits never reach a JIT build, which runs
    /// outside the namespace with build scripts and the network (11-15).
    pub sandboxed: bool,
}

/// Use the explicit --jit loader id: build it from the pin when it matches, otherwise require
/// a held binary. Without one, the JIT of the lane's tree: the pin's dev JIT, or, when the lane's
/// edits change the JIT's inputs (a crate linked into it: the HAL, the platform, relax-*), one
/// built from the pin with those edits in the lane's own build tree. A lane never runs a JIT
/// older than its tree (its app stopped at startup: "The JIT itself changed").
#[cfg(feature = "checkout")]
pub fn find_overlay(work: &Path, lane: &str, edits: &Path, lease: &str, pin: &super::Pin, requested: Option<&str>, build: &OverlayBuild<'_>) -> Result<Overlay, String> {
    (build.active)()?;
    let store = super::jitstore::Store::new(work);
    let index = super::relaxgit::bases(work, pin, &|_| true)?;
    let inputs = pinned_inputs(work, pin, &index)?;
    if compiler().is_empty() { return Err("dev Relax build: rustc did not report its compiler commit".into()); }
    let pinned = inputs.key(&compiler(), &|p| index.get(p).cloned()).ok_or("overlay: missing Relax input blob")?;
    let edits = lane_edits(edits, &index)?;
    let mut own = None;
    if reaches_inputs(&inputs, &edits.tree, &edits.edited, &edits.deleted) {
        let blobs = super::relaxgit::Blobs::open(work, pin)?;
        let tree = self::inputs(&edits.tree, &|p| match edits.tree.get(p) {
            Some(_) if edits.edited.contains(p) => edit_bytes(&edits.dir, p),
            Some(oid) => blobs.read(p, oid),
            None => Err(format!("overlay: Relax input {p} is not in the lane's tree")),
        })?;
        let id = tree.key(&compiler(), &|p| edits.tree.get(p).cloned()).ok_or("overlay: missing Relax input blob")?;
        if id != pinned {
            let changed: Vec<String> = edits.edited.iter().filter(|p| tree.files.binary_search(p).is_ok()).chain(edits.deleted.iter().filter(|p| inputs.files.binary_search(p).is_ok())).cloned().collect();
            // all of the lane's edits, so the workspace cargo resolves is the lane's too
            own = Some((id, tree.files, changed, Edits { dir: edits.dir.clone(), write: edits.edited.into_iter().collect(), remove: edits.deleted.into_iter().collect() }));
        }
    }
    // asked for the pin's own JIT by id (`--jit`), the lease runs that one even when its edits
    // change the JIT's inputs, and builds it here when the box lacks it: placement counted on that
    // (sched's gets_jit)
    let own = own.filter(|_| requested != Some(pinned.as_str()));
    if let Some((_, _, changed, _)) = own.as_ref().filter(|_| build.sandboxed) {
        return Err(format!("an offline run builds no Relax Compiler of its own: its edits change Relax's inputs ({}{}), and that build runs outside the sandbox; take them into the lane first", changed.iter().take(3).cloned().collect::<Vec<_>>().join(", "), if changed.len() > 3 { ", ..." } else { "" }));
    }
    let (id, files, mut changed, apply) = match own { Some((id, files, changed, e)) => (id, files, changed, Some(e)), None => (pinned, inputs.files, Vec::new(), None) };
    changed.sort();
    if !changed.is_empty() {
        (build.say)(&format!("devhub: the lane's edits change Relax's inputs ({}{}): its own Relax build {id}", changed.iter().take(3).cloned().collect::<Vec<_>>().join(", "), if changed.len() > 3 { ", ..." } else { "" }));
    }
    let base = if apply.is_some() { lane_jit_dir(work, lane) } else { work.join("dev") };
    // the lane's own tree is its lane's: a reclaim deletes it only under the lane's lock, so a
    // build waits behind that, then finds the tree gone and builds it cold ([`super::disk::item_lock`])
    let _lane_tree = match &apply {
        Some(_) => Some(super::disk::lane_jit_hold(&work.join("dev"), lane, build.active, &|| (build.pending)("waiting for the lane's Relax tree: a disk reclaim removes it"))?),
        None => None,
    };
    let selected = requested.unwrap_or(&id);
    (build.active)()?;
    let binary = if selected == id {
        store.ensure(&id, lease, build.say, build.pending, build.warn, build.active, build.cancelled, |dst, active, step| build_dev(&store, &base, pin, &files, &id, dst, apply.as_ref().map(|e| (e, &index)), build, active, step))?
    } else {
        store.hold(selected, lease)?;
        store.lookup(selected).ok_or_else(|| format!("overlay: dev Relax build {selected} is not on this box; held keys: {}", store.snapshot().ids.join(", ")))?
    };
    (build.active)()?;
    Ok(Overlay { id: selected.into(), binary, changed })
}

/// Whether one of a lane's `edited` or `deleted` paths is one the pin's JIT `inputs` could see:
/// one of them, a new file in one of its crates or named directories (`tree`: the lane's). Only
/// such an edit can change the JIT; the lane's tree's own inputs say whether it does.
#[cfg(feature = "checkout")]
fn reaches_inputs(inputs: &Inputs, tree: &std::collections::BTreeMap<String, String>, edited: &HashSet<String>, deleted: &HashSet<String>) -> bool {
    let input = |p: &String| inputs.files.binary_search(p).is_ok() || crate_input(p, &inputs.crate_dirs, &|m| tree.contains_key(m))
        || inputs.extra_dirs.iter().any(|dir| p.starts_with(&format!("{dir}/")));
    edited.iter().chain(deleted).any(input)
}

/// The dev JIT ids, in compiler order, of the pin's makepad commit `sha` ([`commit_ids`]), and of
/// the tree a run ships on it when its edits change the JIT's inputs: the lane's own JIT, which
/// [`find_overlay`] builds for it on its box (else empty). `edits`: each path it ships and the
/// file that holds its bytes as they ship (a symlink: its target), None: deleted. Placement goes by
/// the second ([`super::sched::Req::jit_ids`]).
#[cfg(feature = "checkout")]
pub(crate) fn shipped_ids(repo: &Path, sha: &str, compilers: &[String], edits: &[(String, Option<PathBuf>)]) -> Result<(Vec<String>, Vec<String>), String> {
    use std::collections::BTreeMap;
    if compilers.iter().all(|c| c.is_empty()) { return Ok((Vec::new(), Vec::new())); }
    let index = crate::gitread::files_at(repo, sha)?;
    let read = crate::gitread::blob_reader(repo).ok_or("cannot open pinned repository")?;
    let pinned = |path: &str| -> Result<Vec<u8>, String> {
        read(index.get(path).ok_or_else(|| format!("Relax input missing from pin: {path}"))?)
    };
    let keys = |inputs: &Inputs, tree: &BTreeMap<String, String>| -> Result<Vec<String>, String> {
        compilers.iter().filter(|c| !c.is_empty()).map(|c| inputs.key(c, &|p| tree.get(p).cloned()).ok_or_else(|| "Relax input missing from pin".to_string())).collect()
    };
    let inputs = inputs(&index, &pinned)?;
    let pin_ids = keys(&inputs, &index)?;
    // (the tree as the box's [`lane_edits`] puts it together; by name first, its bytes read only
    // when one of those names can change the JIT)
    let files: BTreeMap<&str, &PathBuf> = edits.iter().filter_map(|(p, f)| Some((p.as_str(), f.as_ref()?))).collect();
    let deleted: HashSet<String> = edits.iter().filter(|(p, f)| f.is_none() && index.contains_key(p)).map(|(p, _)| p.clone()).collect();
    let mut tree = index.clone();
    for p in &deleted { tree.remove(p); }
    let shipped: HashSet<String> = files.keys().map(|p| p.to_string()).collect();
    for p in &shipped { tree.entry(p.clone()).or_default(); }
    if !reaches_inputs(&inputs, &tree, &shipped, &deleted) { return Ok((pin_ids, Vec::new())); }
    let mut edited = HashSet::new();
    for (p, file) in &files {
        let bytes = read_edit(file).map_err(|e| format!("{p}: {e}"))?;
        let mut object = format!("blob {}\0", bytes.len()).into_bytes();
        object.extend_from_slice(&bytes);
        let blob = relax_base::gitstore::hex(&relax_base::gitstore::sha1(&object));
        if index.get(*p) != Some(&blob) { edited.insert(p.to_string()); }
        tree.insert(p.to_string(), blob);
    }
    if !reaches_inputs(&inputs, &tree, &edited, &deleted) { return Ok((pin_ids, Vec::new())); }
    let own = self::inputs(&tree, &|p| match files.get(p) {
        Some(file) if edited.contains(p) => read_edit(file).map_err(|e| format!("{p}: {e}")),
        _ => pinned(p),
    })?;
    let own_ids = keys(&own, &tree)?;
    Ok(if own_ids == pin_ids { (pin_ids, Vec::new()) } else { (pin_ids, own_ids) })
}

/// The lane's shipped tree as the JIT's inputs see it: the pin's index with its edits' blob ids.
#[cfg(feature = "checkout")]
struct LaneEdits {
    dir: PathBuf,
    tree: std::collections::BTreeMap<String, String>,
    /// paths whose bytes differ from the pin's
    edited: HashSet<String>,
    deleted: HashSet<String>,
}

#[cfg(feature = "checkout")]
fn lane_edits(dir: &Path, index: &std::collections::BTreeMap<String, String>) -> Result<LaneEdits, String> {
    let dir = dir.to_path_buf();
    let deleted: HashSet<String> = std::fs::read_to_string(dir.join(".makepad-run-deleted")).unwrap_or_default().lines().map(str::to_string).collect();
    let records = std::fs::read_to_string(dir.join(".makepad-run-edits")).map_err(|e| format!("overlay: edit records: {e}"))?;
    let mut tree = index.clone();
    for p in &deleted { tree.remove(p); }
    let mut edited = HashSet::new();
    for p in records.lines().filter_map(|l| l.split_once('\t').map(|(p, _)| p)).filter(|p| !deleted.contains(*p)) {
        let bytes = match read_edit(&dir.join(p)) {
            Ok(bytes) => bytes,
            // no file, no edit (the VFS's own rule, `reconcile_edits`): the app wrote a temp file
            // into its virtual folder, which recorded it, and renamed it away (a Fab project's
            // thumbnail refused its live session for good, 11-04)
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("overlay: {p}: {e}")),
        };
        let mut object = format!("blob {}\0", bytes.len()).into_bytes();
        object.extend_from_slice(&bytes);
        let blob = relax_base::gitstore::hex(&relax_base::gitstore::sha1(&object));
        if index.get(p) != Some(&blob) { edited.insert(p.to_string()); }
        tree.insert(p.to_string(), blob);
    }
    Ok(LaneEdits { dir, tree, edited, deleted: deleted.into_iter().filter(|p| index.contains_key(p)).collect() })
}

/// An edit's bytes as git hashes them (a symlink: its target).
#[cfg(feature = "checkout")]
fn edit_bytes(dir: &Path, p: &str) -> Result<Vec<u8>, String> {
    read_edit(&dir.join(p)).map_err(|e| format!("overlay: {p}: {e}"))
}

#[cfg(feature = "checkout")]
fn read_edit(file: &Path) -> std::io::Result<Vec<u8>> {
    if std::fs::symlink_metadata(file)?.file_type().is_symlink() { std::fs::read_link(file).map(|t| t.to_string_lossy().as_bytes().to_vec()) } else { std::fs::read(file) }
}

/// The lane's edits, put on the pin in the lane's own build tree.
#[cfg(feature = "checkout")]
struct Edits {
    dir: PathBuf,
    write: Vec<String>,
    remove: Vec<String>,
}

/// Where a lane's own JIT is built: a tree and a target of its own (`tree`, `target`,
/// `tree.lock`, as `<work>/dev` has for the pins' JITs). The shared dev tree never takes a lane's
/// edits: no other lease, and no pin build, sees them.
#[cfg(feature = "checkout")]
pub(crate) fn lane_jit_dir(work: &Path, lane: &str) -> PathBuf {
    work.join("dev/lane-jit").join(lane)
}

/// What a lane's edits put on the pin in its tree (`t`racked or `u`ntracked at the pin, per
/// path). They stay for its next build, which rewrites only the files that changed (cargo builds
/// again only their crates), and go back when the pin moves.
#[cfg(feature = "checkout")]
const TREE_EDITS: &str = "tree.edits";

#[cfg(feature = "checkout")]
fn applied_edits(base: &Path) -> Vec<(bool, String)> {
    std::fs::read_to_string(base.join(TREE_EDITS)).unwrap_or_default().lines().filter_map(|l| l.split_once('\t')).map(|(kind, p)| (kind == "t", p.to_string())).collect()
}

/// The pin's own files again at `paths` (tracked: its blobs; untracked: gone).
#[cfg(feature = "checkout")]
fn restore(root: &Path, paths: &[&(bool, String)]) -> Result<(), String> {
    let nested = crate::nested::names(root);
    let mut by_repo: std::collections::BTreeMap<Option<&str>, Vec<&str>> = Default::default();
    for (tracked, p) in paths {
        if !tracked { let _ = std::fs::remove_file(root.join(p)); continue; }
        match crate::nested::split(p, nested.iter().map(String::as_str)) {
            Some((name, rest)) => by_repo.entry(Some(name)).or_default().push(rest),
            None => by_repo.entry(None).or_default().push(p.as_str()),
        }
    }
    for (repo, paths) in by_repo {
        let dir = repo.map_or_else(|| root.to_path_buf(), |n| root.join(crate::nested::dir(n)));
        for chunk in paths.chunks(200) {
            git(&dir, &["--literal-pathspecs", "checkout", "-f", "HEAD", "--"].into_iter().chain(chunk.iter().copied()).collect::<Vec<_>>())?;
        }
    }
    Ok(())
}

/// The lane's edits on the pin: only files whose bytes (or kind) differ are written.
#[cfg(feature = "checkout")]
fn apply_edits(base: &Path, root: &Path, e: &Edits, index: &std::collections::BTreeMap<String, String>) -> Result<(), String> {
    let marker: String = e.write.iter().map(|p| format!("{}\t{p}\n", if index.contains_key(p) { "t" } else { "u" })).chain(e.remove.iter().map(|p| format!("t\t{p}\n"))).collect();
    std::fs::write(base.join(TREE_EDITS), marker).map_err(|err| format!("{}: {err}", base.join(TREE_EDITS).display()))?;
    let link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    for p in &e.write {
        let (src, dst) = (e.dir.join(p), root.join(p));
        if link(&src) == link(&dst) && edit_bytes(&e.dir, p).ok() == edit_bytes(root, p).ok() { continue; }
        if let Some(d) = dst.parent() { std::fs::create_dir_all(d).map_err(|err| format!("{}: {err}", d.display()))?; }
        let _ = std::fs::remove_file(&dst);
        #[cfg(unix)]
        if let Ok(target) = std::fs::read_link(&src) {
            std::os::unix::fs::symlink(&target, &dst).map_err(|err| format!("{}: {err}", dst.display()))?;
            continue;
        }
        std::fs::copy(&src, &dst).map_err(|err| format!("{}: {err}", dst.display()))?;
    }
    for p in &e.remove { let _ = std::fs::remove_file(root.join(p)); }
    Ok(())
}

/// The pin's files back at each applied edit outside `covered`, which leaves the list before the
/// tree moves: a build that dies on the way must not leave a path to restore that the new pin lacks.
#[cfg(feature = "checkout")]
fn restore_uncovered(base: &Path, root: &Path, applied: &[(bool, String)], covered: &HashSet<&str>) -> Result<(), String> {
    restore(root, &applied.iter().filter(|(_, p)| !covered.contains(p.as_str())).collect::<Vec<_>>())?;
    let rest: String = applied.iter().filter(|(_, p)| covered.contains(p.as_str())).map(|(t, p)| format!("{}\t{p}\n", if *t { "t" } else { "u" })).collect();
    std::fs::write(base.join(TREE_EDITS), rest).map_err(|e| format!("{}: {e}", base.join(TREE_EDITS).display()))
}

/// A git killed in this tree leaves its lock, and every later git refuses. Builds hold the tree
/// lock, so the only other git here is one a dead hub left finishing, for seconds (the build that
/// meets its lock fails, the next one goes on): a lock this old has no owner.
#[cfg(feature = "checkout")]
fn clear_dead_locks(dir: &Path) -> Result<(), String> {
    const OWNERLESS: std::time::Duration = std::time::Duration::from_secs(60);
    for lock in crate::sync::git::run(Some(dir), None, &[], &["rev-parse", "--git-path", "index.lock", "--git-path", "HEAD.lock"])?.lines() {
        let lock = dir.join(lock.trim());
        if std::fs::metadata(&lock).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= OWNERLESS)) {
            std::fs::remove_file(&lock).map_err(|e| format!("{}: {e}", lock.display()))?;
        }
    }
    Ok(())
}

/// `dir` at `sha`, from wherever it stands. Only this tree's builds touch it, one at a time, so
/// what differs from its HEAD is a move that died half way (`read-tree` moved the index, its hub
/// ended before `update-ref` moved HEAD) and nobody's work. Files already as `sha` has them are
/// not written, so cargo's fingerprints hold.
#[cfg(feature = "checkout")]
fn move_tree(dir: &Path, sha: &str, dirty: &dyn Fn(&Path) -> Result<Option<String>, String>, say: &dyn Fn(&str)) -> Result<(), String> {
    use crate::sync::git::run;
    let from = run(Some(dir), None, &[], &["rev-parse", "HEAD"])?;
    let stray = dirty(dir)?;
    if let Some(p) = &stray { say(&format!("devhub: {} was left by a dead move ({p}); moving it to {sha}", dir.display())); }
    if from.trim() != sha || stray.is_some() {
        run(Some(dir), None, &[], &["read-tree", "--reset", "-u", sha])?;
        run(Some(dir), None, &[], &["update-ref", "--no-deref", "HEAD", sha])?;
    }
    Ok(())
}

/// Only committed states enter a build tree, and in a lane's own tree its edits. The tree lock
/// covers moving, building and publishing. `base` is `<work>/dev` (the pins' JITs) or
/// [`lane_jit_dir`] (a lane's own, with `edits`).
#[cfg(feature = "checkout")]
#[allow(clippy::too_many_arguments)]
fn build_dev(jits: &super::jitstore::Store, base: &Path, pin: &super::Pin, inputs: &[String], id: &str, dst: &Path, edits: Option<(&Edits, &std::collections::BTreeMap<String, String>)>, build: &OverlayBuild<'_>, active: &dyn Fn() -> Result<(), String>, step: &dyn Fn(&str)) -> Result<(), String> {
    use crate::sync::git::{run, Store};
    std::fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
    let _tree = super::jitstore::lock_tree(jits, &base.join("tree.lock"), id, active, step)?;
    active()?;
    step(&format!("checking out {}", pin.short()));
    let root = base.join("tree");
    let target = base.join("target");
    let side = |repo: &str| if repo == "makepad" { root.clone() } else { root.join(crate::nested::dir(repo)) };
    let present = crate::nested::names(&root);
    for dir in std::iter::once(root.clone()).chain(present.iter().map(|n| side(n.as_str()))) { if dir.join(".git").exists() { clear_dead_locks(&dir)?; } }
    // the edits the tree holds stay where the next ones cover them on the same pin
    let head = |dir: &Path| dir.join(".git").exists().then(|| git(dir, &["rev-parse", "HEAD"]).ok()).flatten().map(|h| h.trim().to_string());
    let at_pin = head(&root).as_deref() == Some(pin.makepad.as_str()) && pin.nested.keys().chain(&present).all(|n| head(&side(n.as_str())).as_ref() == pin.nested.get(n));
    let covered: HashSet<&str> = edits.filter(|_| at_pin).map(|(e, _)| e.write.iter().chain(&e.remove).map(String::as_str).collect()).unwrap_or_default();
    let applied = applied_edits(base);
    restore_uncovered(base, &root, &applied, &covered)?;
    let kept: HashSet<&str> = applied.iter().filter(|(t, p)| *t && covered.contains(p.as_str())).map(|(_, p)| p.as_str()).collect();
    // a nested repository the pin does not name leaves the tree
    for name in present.iter().filter(|n| !pin.nested.contains_key(*n)) {
        let (store, dir) = (Store::open(name)?, side(name.as_str()));
        if store.admin_of(&dir).is_none() { return Err(format!("dev Relax build: {name} tree is not owned by the bare store")); }
        let _admin = store.admin();
        run(None, Some(&store.git_dir), &[], &["worktree", "remove", &dir.to_string_lossy()])?;
    }
    for (repo, sha, prefix) in pin.repos() {
        let (store, dir) = (Store::open(repo)?, side(repo));
        let dirty = |dir: &Path| -> Result<Option<String>, String> {
            Ok(run(Some(dir), None, &[], &["diff", "--name-only", "HEAD"])?.lines().map(str::trim).find(|p| !p.is_empty() && !kept.contains(format!("{prefix}{p}").as_str())).map(str::to_string))
        };
        if dir.join(".git").exists() {
            if store.admin_of(&dir).is_none() { return Err(format!("dev Relax build: {} is not owned by the bare store", dir.display())); }
            let lockfile = dir.join("Cargo.lock");
            if lockfile.exists() && run(Some(&dir), None, &[], &["ls-files", "--", "Cargo.lock"])?.trim().is_empty() { std::fs::remove_file(&lockfile).map_err(|e| format!("{}: {e}", lockfile.display()))?; }
            move_tree(&dir, sha, &dirty, build.say)?;
        } else {
            std::fs::create_dir_all(dir.parent().ok_or("dev tree parent")?).map_err(|e| format!("{}: {e}", dir.display()))?;
            // a tree removed with its directory (lane cleanup, disk reclaim) is still registered
            let admin = store.admin();
            run(None, Some(&store.git_dir), &[], &["worktree", "prune"])?;
            run(None, Some(&store.git_dir), &[], &["worktree", "add", "--detach", &dir.to_string_lossy(), sha])?;
            drop(admin);
        }
        if let Some(p) = dirty(&dir)? { return Err(format!("dev Relax build: {} still differs from {sha} after moving to it ({p})", dir.display())); }
    }
    // The lockfile is generated locally when it is not tracked; never carry another pin's resolution.
    if !inputs.iter().any(|p| p == "Cargo.lock") && root.join("Cargo.lock").exists() { std::fs::remove_file(root.join("Cargo.lock")).map_err(|e| format!("{}: {e}", root.join("Cargo.lock").display()))?; }
    if let Some((e, index)) = edits { apply_edits(base, &root, e, index)?; }
    step("cargo");
    build_tree(&root, &target, pin, inputs, id, dst, build, active)
}

/// The end of a cargo error's `Caused by:` chain, what a shortened error line must not lose: its
/// first line only names the workspace member that led there (a commercial checkout whose crates
/// need a makepad crate the pinned commit predates read as commercial's manifest missing, 11-05).
#[cfg(feature = "checkout")]
fn cargo_cause(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let causes: Vec<&str> = lines.windows(2).filter(|w| w[0].trim() == "Caused by:").map(|w| w[1].trim()).collect();
    (!causes.is_empty()).then(|| causes[causes.len().saturating_sub(2)..].join(": "))
}

#[cfg(feature = "checkout")]
fn statics_refusal(id: &str, status: &str, text: &str) -> String {
    let check = "`makepad check --boundary statics relax-provided-all`";
    let rows: Vec<&str> = text.lines().filter(|l| l.contains("\tFAIL\t") || l.starts_with("  reached\t")).take(40).collect();
    let said = if rows.is_empty() { text.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n") } else { rows.join("\n") };
    let mut lines = text.lines().peekable();
    let first = lines.find_map(|line| {
        let (kind, rest) = line.split_once("\tFAIL\t")?;
        let (path, msg) = rest.split_once('\t')?;
        Some((kind, path, msg))
    });
    let Some((kind, path, msg)) = first else {
        return format!("dev Relax build {id}: its provided-statics check failed ({status}; {check}):\n{said}");
    };
    let mut cause = format!("{kind} {path}: {msg}");
    if let Some(way) = lines.peek().and_then(|line| line.strip_prefix("  reached\t")) {
        cause.push_str(", reached through ");
        cause.push_str(way);
    }
    let more = lines.filter(|line| line.contains("\tFAIL\t")).count();
    if more > 0 {
        cause.push_str(&format!(" (and {more} more failing rows)"));
    }
    format!("dev Relax build {id}: its provided-statics check failed ({status}): {cause}; {check} lists every row\n{said}")
}

/// Cargo's build of the dev tree as it stands, published to `dst`. An input newer than the binary
/// cargo left is one cargo never saw: the loader's build script (tools/run/build.rs, build_stamp.rs)
/// hashes every Rust file of its packages into RELAX_PROVENANCE but watches only the files it hashed
/// before, so a file added outside a watched folder reruns nothing. The loader's package is built
/// again from clean, its script hashing the file, and only an input that changed under that build
/// too is refused: a fixture #6007 added beside the agree cases left every dev JIT of its tip
/// refused on every box, each build a no-op (11-17).
#[cfg(feature = "checkout")]
fn build_tree(root: &Path, target: &Path, pin: &super::Pin, inputs: &[String], id: &str, dst: &Path, build: &OverlayBuild<'_>, active: &dyn Fn() -> Result<(), String>) -> Result<(), String> {
    let cargo = |args: &[&str]| {
        let mut cmd = if build.niced {
            let mut cmd = super::caps::rust_command("nice");
            cmd.args(["-n", "19", "cargo"]);
            cmd
        } else { super::caps::rust_command("cargo") };
        cmd.args(args).current_dir(root).env("CARGO_TARGET_DIR", target).env("CARGO_INCREMENTAL", "0").env("CARGO_NET_OFFLINE", "true");
        for k in ["VFS", "EDITS", "WORKSPACE"].iter().map(|v| crate::run_names::var(v)) { cmd.env_remove(k); }
        cmd
    };
    let jobs = build.jobs.max(1).to_string();
    let run = |what: &str, args: &[&str]| -> Result<(), String> {
        let (status, log) = (build.run)(id, &cargo(args), active)?;
        if status.success() { return Ok(()); }
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let tail = text.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        Err(format!("dev Relax build {what} failed ({status}){}:\n{tail}", cargo_cause(&text).map_or(String::new(), |c| format!(": {c}"))))
    };
    let compile = || run("cargo", &["build", "--profile", "host", "-p", "makepad-run", "--bin", "makepad", "-j", &jobs]);
    (build.say)(&format!("devhub: building the dev Relax build {id} at {}", pin.short()));
    compile()?;
    let dep_info = target.join("host/makepad.d");
    let dep = std::fs::read_to_string(&dep_info).map_err(|e| format!("{}: {e}", dep_info.display()))?;
    let index = listed(&git(root, &LISTING)?);
    let outside: Vec<_> = inputs_of(&dep, root, &|p| index.contains_key(p)).into_iter().filter(|p| !inputs.contains(p)).collect();
    if !outside.is_empty() {
        eprintln!("devhub: dev Relax build {id} at {}: dep-info names {} file(s) outside its inputs (not an error): {}{}", pin.short(), outside.len(), outside[..outside.len().min(5)].join(", "), if outside.len() > 5 { " ..." } else { "" });
    }
    let binary = built_binary(target);
    let newer = || -> Result<Option<&String>, String> {
        let built = std::fs::metadata(&binary).and_then(|m| m.modified()).map_err(|e| format!("{}: {e}", binary.display()))?;
        Ok(inputs.iter().find(|p| std::fs::metadata(root.join(p)).and_then(|m| m.modified()).map_or(true, |t| t > built)))
    };
    if let Some(p) = newer()? {
        (build.say)(&format!("devhub: dev Relax build {id}: {p} is newer than the binary cargo left (a file its watches never saw): the loader's package builds again from clean"));
        run("cargo clean", &["clean", "--profile", "host", "-p", "makepad-run"])?;
        compile()?;
        if let Some(p) = newer()? { return Err(format!("dev Relax build: {p} changed after the build")); }
    }
    provided_statics(root, target, &binary, id, build, active)?;
    publish_binary(&binary, dst, &|staged, dst| {
        active()?;
        std::fs::rename(staged, dst).map_err(|e| format!("{}: {e}", dst.display()))
    })
}

/// The loader build's provided-statics check (tools/run/fixture/loader_build.sh runs the same):
/// every static of a provided crate that JIT-compiled code can reach is marked shared or per_side.
/// A lane whose edit leaves one unmarked gets the runtime's refusal here, from its own JIT's build,
/// not at every app's start on the tip once it lands. A tree from before the check has no program
/// for it, and its binary no such check.
#[cfg(feature = "checkout")]
fn provided_statics(root: &Path, target: &Path, binary: &Path, id: &str, build: &OverlayBuild<'_>, active: &dyn Fn() -> Result<(), String>) -> Result<(), String> {
    const PROGRAM: &str = "tools/run/fixture/provided_all/Cargo.toml";
    const ALLOWED: &str = "tools/run/fixture/refused_statics.tsv";
    if !root.join(PROGRAM).is_file() { return Ok(()); }
    let mut cmd = super::caps::rust_command(&binary.to_string_lossy());
    cmd.args(["check", "--boundary", "statics", "--known-refused", ALLOWED, "relax-provided-all"])
        .current_dir(root).env("CARGO_TARGET_DIR", target).env("CARGO_NET_OFFLINE", "true");
    for k in ["VFS", "EDITS", "WORKSPACE"].iter().map(|v| crate::run_names::var(v)) { cmd.env_remove(k); }
    let (status, log) = (build.run)(id, &cmd, active)?;
    if status.success() { return Ok(()); }
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    Err(statics_refusal(id, &status.to_string(), &text))
}

/// Publish by rename; Cargo can replace its output without changing a held binary.
pub(super) fn publish_binary(binary: &Path, dst: &Path, publish: &dyn Fn(&Path, &Path) -> Result<(), String>) -> Result<(), String> {
    let tmp = dst.with_file_name(format!("{}.part", dst.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_file(&tmp);
    let result = std::fs::hard_link(binary, &tmp).or_else(|_| std::fs::copy(binary, &tmp).map(|_| ()))
        .map_err(|e| format!("{}: {e}", dst.display())).and_then(|_| publish(&tmp, dst));
    if result.is_err() { let _ = std::fs::remove_file(&tmp); }
    result
}

/// The command an argv runs: an `env [-u K] K=V ..` prefix only sets its environment (empty when
/// nothing follows the prefix).
pub fn command_of(argv: &[String]) -> &[String] {
    if argv.first().is_none_or(|a| a != "env") { return argv; }
    let mut at = 1;
    while at < argv.len() && (argv[at] == "-u" || argv[at].contains('=')) { at += if argv[at] == "-u" { 2 } else { 1 }; }
    &argv[at.min(argv.len())..]
}

/// The JIT's invocation, after any `env` prefix: `cargo run --profile host .. -p makepad-run --bin
/// makepad -- <args>`, or the bare `makepad <args>` (the tree's dev JIT, never a binary on PATH;
/// see [`cargo_form`]): its `<args>`. Every JIT-or-native decision reads this one parse.
pub fn cargo_run_args(argv: &[String]) -> Option<&[String]> {
    let argv = command_of(argv);
    if argv.first().is_some_and(|a| a == "makepad") { return Some(&argv[1..]); }
    let sep = argv.iter().position(|a| a == "--")?;
    let flags = &argv[..sep];
    if flags.first().map(String::as_str) != Some("cargo") || flags.get(1).map(String::as_str) != Some("run") {
        return None;
    }
    let mut want = ["--profile", "host", "-p", "makepad-run", "--bin", "makepad"].iter();
    let mut i = 2;
    let mut next = want.next();
    while i < flags.len() {
        match (flags[i].as_str(), next) {
            (f, Some(w)) if f == *w => next = want.next(),
            ("-q" | "--quiet", _) => {}
            _ => return None,
        }
        i += 1;
    }
    next.is_none().then(|| &argv[sep + 1..])
}

/// A JIT `run` (bare `makepad run ..` or its cargo form, past any `env` prefix) as a run nobody
/// attends: `--unattended` among its flags ([`super::nobody_attends`]); any other command, or a
/// run that says it already, as it was.
pub fn unattended_run(mut argv: Vec<String>) -> Vec<String> {
    let Some(args) = cargo_run_args(&argv) else { return argv };
    let flags = args.iter().position(|a| a == "--").unwrap_or(args.len());
    if args.first().map(String::as_str) != Some("run") || args[..flags].iter().any(|a| a == "--unattended") {
        return argv;
    }
    // (both parses take a suffix of the argv: the JIT's words start where that suffix does)
    let at = argv.len() - args.len();
    argv.insert(at + 1, "--unattended".into());
    argv
}

/// The JIT's build alone, as a JIT run's cargo builds it ([`cargo_run_args`] takes the run's argv):
/// `cargo build` with that run's flags.
#[cfg(feature = "checkout")]
pub fn cargo_build_argv(argv: &[String]) -> Option<Vec<String>> {
    cargo_run_args(argv)?;
    let argv = cargo_form(command_of(argv).to_vec());
    let sep = argv.iter().position(|a| a == "--")?;
    Some(["cargo", "build"].into_iter().map(String::from).chain(argv[2..sep].iter().cloned()).collect())
}

/// A command (its `env` prefix already taken off) as it runs: a bare `makepad <args>` becomes the
/// JIT's cargo invocation.
pub fn cargo_form(cmd: Vec<String>) -> Vec<String> {
    if cmd.first().is_none_or(|a| a != "makepad") { return cmd; }
    ["cargo", "run", "--profile", "host", "-q", "-p", "makepad-run", "--bin", "makepad", "--"].into_iter().map(String::from).chain(cmd.into_iter().skip(1)).collect()
}

/// What cargo's dep-info names under the tree: tracked files only (it also lists folders, and what
/// is outside the tree comes with the compiler or Cargo.lock), plus the workspace-wide files.
fn inputs_of(depinfo: &str, root: &Path, tracked: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = dep_files(depinfo, root)
        .into_iter()
        .chain(["Cargo.toml", "Cargo.lock", ".cargo/config.toml"].iter().map(|s| s.to_string()))
        .filter(|p| tracked(p))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The files under `root` a dep-info file names, from the root, as git names them (a Windows
/// build's come with backslashes: none matched the index, so that box kept no binary and each new
/// tree built its JIT again in whichever run came first, 11-05).
fn dep_files(depinfo: &str, root: &Path) -> Vec<String> {
    let list = depinfo.split_once(": ").map_or("", |(_, l)| l).replace("\\ ", "\0");
    let root = root.display().to_string().replace('\\', "/");
    let root = format!("{}/", root.strip_prefix("//?/").unwrap_or(&root).trim_end_matches('/'));
    list.split_whitespace()
        .map(|p| p.replace('\0', " ").replace('\\', "/"))
        .filter_map(|p| match p.get(..root.len()).filter(|head| head.eq_ignore_ascii_case(&root)) {
            Some(_) => Some(p[root.len()..].to_string()),
            None => (!p.starts_with('/') && p.get(1..3) != Some(":/")).then_some(p),
        })
        .collect()
}

/// A run's cargo build of a native tree, by what the tree held before it started.
pub struct TreeBuild {
    pub store: super::jitstore::Store,
    /// [`tree_id`] of the tree
    pub key: String,
    /// taken before the key was read, on the file times' clock ([`file_clock_now`]): a file written
    /// later is not what the key says
    pub asked: std::time::SystemTime,
}

/// Now as a file's modified time says it: the time a file made now gets. File times come from a
/// coarser clock than `SystemTime::now()` (Linux stamps them from its tick), so a file written just
/// after a `now()` can carry an earlier time than it; no file written after this one carries an
/// earlier time than this.
pub fn file_clock_now(dir: &Path) -> Result<std::time::SystemTime, String> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = dir.join(format!(".now-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let made = std::fs::create_dir_all(dir).and_then(|_| std::fs::File::create(&p)).and_then(|f| f.metadata()).and_then(|m| m.modified());
    let _ = std::fs::remove_file(&p);
    made.map_err(|e| format!("{}: {e}", p.display()))
}

/// Publishes the binary a run built, when it left [`MARK`]. Ok(Some(key)): published; Ok(None): no
/// mark; Err: why it is not shared (the tree no longer holds what it was built from). A tree with
/// edited inputs goes to the dev JIT store by `own`, its key from before the build: with shipped
/// edits, each lease's undo and ship move the mtimes, and its cargo builds the same sources again.
pub fn publish(root: &Path, target: &Path, own: Option<&TreeBuild>) -> Result<Option<String>, String> {
    let mark = target.join(MARK);
    if !mark.exists() {
        return Ok(None);
    }
    let _ = std::fs::remove_file(&mark);
    let bin = built_binary(target);
    let built = std::fs::metadata(&bin).and_then(|m| m.modified()).map_err(|e| format!("{}: {e}", bin.display()))?;
    let dep_info = target.join("host/makepad.d");
    let dep = std::fs::read_to_string(&dep_info).map_err(|e| format!("{}: {e}", dep_info.display()))?;
    let index = listed(&git(root, &LISTING)?);
    let dirty: HashSet<String> = git(root, &["diff", "--name-only"])?.lines().map(str::to_string).collect();
    let inputs = inputs_of(&dep, root, &|p| index.contains_key(p));
    if inputs.len() < 100 {
        return Err(format!("makepad.d names only {} tracked files", inputs.len()));
    }
    if let Some(p) = inputs.iter().find(|p| dirty.contains(*p)) {
        let Some(own) = own else { return Err(format!("{p} is edited")) };
        let generated = |f: &String| Path::new(f).starts_with(target) || root.join(f).starts_with(target);
        // not older than the binary: cargo failed, the binary is an earlier tree's; not older than the
        // key: not what it says (a file time equal to either cannot say which came first)
        if let Some(p) = dep_files(&dep, root).iter().find(|f| !generated(f) && std::fs::metadata(root.join(f)).and_then(|m| m.modified()).map_or(true, |t| t >= built || t >= own.asked)) {
            return Err(format!("{p} changed after the build started"));
        }
        own.store.keep(&own.key, &bin)?;
        return Ok(Some(own.key.clone()));
    }
    // cargo's own rule: an input newer than the binary means it was not built from this (and one
    // as old, written in the same tick of the file clock, may not have been)
    if let Some(p) = inputs.iter().find(|p| std::fs::metadata(root.join(p)).and_then(|m| m.modified()).map_or(true, |t| t >= built)) {
        return Err(format!("{p} changed after the build"));
    }
    let k = key(&compiler(), &inputs, &|f| on_disk(root, f, index.get(f)?).map(|(b, _)| b)).ok_or("an input is not tracked")?;
    let dst = path(target, &k);
    // one key is one build: a published binary is never unlinked or replaced, since a loader that
    // runs from it would lose its own path (current_exe)
    if !dst.is_file() {
        let part = dst.with_file_name(format!("{PREFIX}{k}.new"));
        let _ = std::fs::remove_file(&part);
        // a link: cargo replaces target/host/makepad by a new file, never writes into it
        std::fs::hard_link(&bin, &part)
            .or_else(|_| std::fs::copy(&bin, &part).map(|_| ()))
            .and_then(|_| std::fs::rename(&part, &dst))
            .map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    write_inputs(target, &k, &(inputs.join("\n") + "\n"))?;
    prune(target);
    Ok(Some(k))
}

fn write_inputs(target: &Path, key: &str, text: &str) -> Result<(), String> {
    let p = path(target, key).with_file_name(format!("{PREFIX}{key}.inputs"));
    let tmp = p.with_extension("part");
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &p)).map_err(|e| format!("{}: {e}", p.display()))
}

/// `lease` runs the binary `key` of `target` until [`release`].
pub fn hold(target: &Path, key: &str, lease: &str) -> Result<(), String> {
    if !valid_key(key) || !super::exec::valid_name(lease) {
        return Err(format!("invalid Relax key or lease: {key} {lease}"));
    }
    let dir = target.join("host").join(HOLDS).join(lease);
    std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(key), "")).map_err(|e| format!("{}: {e}", dir.join(key).display()))
}

/// `lease` ended with its processes: its binaries of `target` may go.
pub fn release(target: &Path, lease: &str) -> Result<(), String> {
    let dir = target.join("host").join(HOLDS).join(lease);
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", dir.display())),
        _ => Ok(()),
    }
}

/// The keys of `target` some lease holds.
fn held(target: &Path) -> HashSet<String> {
    std::fs::read_dir(target.join("host").join(HOLDS)).into_iter().flatten().flatten()
        .flat_map(|lease| std::fs::read_dir(lease.path()).into_iter().flatten().flatten())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn prune(target: &Path) {
    let held = held(target);
    for k in keys(target).into_iter().skip(KEEP).filter(|k| !held.contains(k)) {
        let p = path(target, &k);
        let _ = std::fs::remove_file(p.with_file_name(format!("{PREFIX}{k}.inputs")));
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(all(test, feature = "checkout"))]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn cargo_run_of_the_jit_is_recognized_and_nothing_else() {
        let plain = words("cargo run --profile host -p makepad-run --bin makepad -- check x");
        assert_eq!(cargo_run_args(&plain).unwrap(), &words("check x")[..]);
        let quiet = words("cargo run --profile host -q -p makepad-run --bin makepad -- test y");
        assert_eq!(cargo_run_args(&quiet).unwrap(), &words("test y")[..]);
        for no in ["cargo run --release -p makepad-run --bin makepad -- x", "cargo run --profile host -p makepad-app -- x", "cargo run --profile host -p makepad-run --bin makepad --features a -- x", "bash x -- y", "cargo run --profile host -p makepad-run --bin makepad"] {
            assert!(cargo_run_args(&words(no)).is_none(), "{no}");
        }
        // an env prefix only sets the environment: still the JIT (it went to a native build)
        for env in ["env K=V L=W", "env", "env -u K K=V"] {
            let argv = words(&format!("{env} cargo run --profile host -q -p makepad-run --bin makepad -- live a"));
            assert_eq!(cargo_run_args(&argv).unwrap(), &words("live a")[..], "{env}");
            assert_eq!(command_of(&argv)[0], "cargo", "{env}");
        }
        assert_eq!(cargo_run_args(&words("env K=V makepad test z")).unwrap(), &words("test z")[..]);
        assert_eq!(cargo_form(words("makepad test z")), words("cargo run --profile host -q -p makepad-run --bin makepad -- test z"));
        assert_eq!(cargo_form(words("cargo test z")), words("cargo test z"));
        assert!(command_of(&words("env K=V")).is_empty());
        assert!(cargo_run_args(&words("env K=V cargo test z")).is_none());
        // its build alone: the run's flags, without its arguments or environment
        assert_eq!(cargo_build_argv(&quiet).unwrap(), words("cargo build --profile host -q -p makepad-run --bin makepad"));
        assert_eq!(cargo_build_argv(&words("env K=V makepad test z")).unwrap(), words("cargo build --profile host -q -p makepad-run --bin makepad"));
        assert!(cargo_build_argv(&words("cargo test z")).is_none());
    }

    #[test]
    fn commit_ids_memo_hits_across_compiler_changes_worktrees_and_singleflight() {
        use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Barrier};

        let dir = std::env::temp_dir().join(format!("devhub-commit-memo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let linked = dir.join("linked");
        std::fs::create_dir_all(repo.join("tools/run")).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(repo.join("tools/run/Cargo.toml"), "[package]\nname = 'runner'\n").unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo, &["add", "-f", "Cargo.toml", "tools/run/Cargo.toml"]).unwrap();
        git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "pin"]).unwrap();
        let pin = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        git(&repo, &["worktree", "add", "-q", "--detach", linked.to_str().unwrap(), &pin]).unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        *commit_cache::COUNT_FOR.lock().unwrap() = Some((crate::gitread::paths(&repo).unwrap().common_dir, counter.clone()));

        let both = words("c1 c2");
        let expected = shipped_ids(&repo, &pin, &both, &[]).unwrap().0;
        let start = Barrier::new(8);
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for index in 0..8 {
                let tree = if index % 2 == 0 { &repo } else { &linked };
                let (start, pin, c1) = (&start, &pin, &both[..1]);
                workers.push(scope.spawn(move || { start.wait(); commit_ids(tree, pin, c1).unwrap() }));
            }
            for worker in workers {
                assert_eq!(worker.join().unwrap(), expected[..1]);
            }
        });
        assert_eq!(counter.load(Ordering::Relaxed), 1, "one cold traversal across both worktrees");
        assert_eq!(commit_ids(&repo, &pin, &both).unwrap(), expected);
        let requested = vec![both[1].clone(), String::new(), both[0].clone(), both[1].clone()];
        assert_eq!(commit_ids(&linked, &pin.to_uppercase(), &requested).unwrap(), [expected[1].clone(), expected[0].clone(), expected[1].clone()]);
        assert_eq!(counter.load(Ordering::Relaxed), 1, "compiler changes reuse the suffix");
        let missing = "1".repeat(40);
        for tries in 1..=2 {
            assert!(commit_ids(&repo, &missing, &both).is_err());
            assert_eq!(counter.load(Ordering::Relaxed), 1 + tries, "failed traversal retried");
        }
        assert_eq!(commit_ids(&repo, "HEAD", &both).unwrap(), expected);
        assert_eq!(commit_ids(&repo, "HEAD", &both).unwrap(), expected);
        assert_eq!(counter.load(Ordering::Relaxed), 5, "symbolic refs always resolve again");
        *commit_cache::COUNT_FOR.lock().unwrap() = None;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// What a run ships on its pin selects the JIT that pin with those edits committed would: the
    /// lane's own when an edit reaches the JIT's inputs (a file of its crates, a new one there, a
    /// deleted one), the pin's when none does (another package, an input shipped as the pin has it).
    #[test]
    fn shipped_edits_select_the_jit_their_commit_would() {
        let d = std::env::temp_dir().join(format!("devhub-shipped-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("r");
        let write = |dir: &Path, path: &str, text: &str| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), text).unwrap();
        };
        for (path, text) in [
            ("Cargo.toml", "[workspace]\nmembers = [\"tools/run\", \"libs/a\", \"app\"]\n"),
            ("tools/run/Cargo.toml", "[package]\nname = \"makepad-run\"\n[dependencies]\na = { path = \"../../libs/a\" }\n"),
            ("tools/run/src/main.rs", "fn main() {}\n"),
            ("libs/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("libs/a/src/lib.rs", "pub fn a() {}\n"),
            ("app/Cargo.toml", "[package]\nname = \"app\"\n"),
            ("app/src/main.rs", "fn main() {}\n"),
        ] { write(&root, path, text); }
        let g = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&root).output().unwrap().status.success(), "{a:?}");
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "pin"]);
        let head = || git(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        let pin = head();
        let compilers = vec!["c1".to_string(), "c2".to_string()];
        let ids = |edits: &[(String, Option<PathBuf>)]| shipped_ids(&root, &pin, &compilers, edits).unwrap();
        let ship = |path: &str, text: &str| -> (String, Option<PathBuf>) {
            write(&d.join("e"), path, text);
            (path.to_string(), Some(d.join("e").join(path)))
        };
        let (pin_ids, none) = ids(&[]);
        assert_eq!((pin_ids.clone(), none), (commit_ids(&root, &pin, &compilers).unwrap(), Vec::new()), "nothing shipped: the pin's");
        assert!(pin_ids.len() == 2 && pin_ids[0] != pin_ids[1], "one per compiler: {pin_ids:?}");
        assert_eq!(ids(&[ship("app/src/main.rs", "fn main() { other() }\n")]), (pin_ids.clone(), Vec::new()), "another package's edit");
        assert_eq!(ids(&[ship("libs/a/src/lib.rs", "pub fn a() {}\n")]), (pin_ids.clone(), Vec::new()), "an input shipped as the pin has it");
        for (what, path, text) in [("an edited input", "libs/a/src/lib.rs", Some("pub fn a() { b() }\n")), ("a new file in its crate", "libs/a/src/b.rs", Some("pub fn b() {}\n")), ("a deleted input", "libs/a/src/lib.rs", None)] {
            let shipped = match text { Some(text) => ship(path, text), None => (path.to_string(), None) };
            let (pin_again, own) = ids(&[shipped]);
            // the same edit committed on the pin
            g(&["checkout", "-q", "-B", "edit", &pin]);
            match text {
                Some(text) => write(&root, path, text),
                None => g(&["rm", "-q", path]),
            }
            g(&["add", "-A"]);
            g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", what]);
            assert_eq!(pin_again, pin_ids, "{what}");
            assert_eq!(own, commit_ids(&root, &head(), &compilers).unwrap(), "{what}: the lane's own JIT is its commit's");
            assert_ne!(own, pin_ids, "{what}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A `#[path = "..."]` file outside its crate is an input, in a file with no include macro at all.
    #[test]
    fn inputs_follow_path_attributes_without_include_keyword() {
        let d = std::env::temp_dir().join(format!("devhub-path-inputs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("r");
        let write = |dir: &Path, path: &str, text: &str| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), text).unwrap();
        };
        let lib = "#[macro_use]\n#[path = \"../../shared_print.rs\"]\nmod _print;\n";
        assert!(!lib.contains("include"));
        let tree = [
            ("Cargo.toml", "[workspace]\nmembers = [\"tools/run\", \"libs/a\"]\n"),
            ("tools/run/Cargo.toml", "[package]\nname = \"makepad-run\"\n[dependencies]\na = { path = \"../../libs/a\" }\n"),
            ("tools/run/src/main.rs", "fn main() {}\n"),
            ("libs/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("libs/a/src/lib.rs", lib),
            ("libs/shared_print.rs", "macro_rules! say { () => {} }\n"),
            ("libs/unused.rs", "pub fn unused() {}\n"),
        ];
        for (path, text) in tree { write(&root, path, text); }
        // an empty oid is an edited tree file: read from disk, outside the blob cache
        let index: std::collections::BTreeMap<String, String> = tree.iter().map(|(p, _)| (p.to_string(), String::new())).collect();
        let files = inputs(&index, &|p| std::fs::read(root.join(p)).map_err(|e| e.to_string())).unwrap().files;
        assert!(files.iter().any(|f| f == "libs/shared_print.rs"), "the #[path] target is an input: {files:?}");
        assert!(!files.iter().any(|f| f == "libs/unused.rs"), "an unreferenced file is none: {files:?}");
        let g = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&root).output().unwrap().status.success(), "{a:?}");
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "pin"]);
        let head = || git(&root, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
        let pin = head();
        let compilers = vec!["c1".to_string()];
        let pin_ids = commit_ids(&root, &pin, &compilers).unwrap();
        let edit = "macro_rules! say { () => { () } }\n";
        write(&d.join("e"), "libs/shared_print.rs", edit);
        let shipped = [("libs/shared_print.rs".to_string(), Some(d.join("e/libs/shared_print.rs")))];
        let (pin_again, own) = shipped_ids(&root, &pin, &compilers, &shipped).unwrap();
        write(&root, "libs/shared_print.rs", edit);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "edit"]);
        assert_eq!(pin_again, pin_ids, "the pin's ids stay");
        assert_ne!(own, pin_ids, "a shipped edit of the #[path] target changes the key");
        assert_eq!(own, commit_ids(&root, &head(), &compilers).unwrap(), "and it is the key of the commit holding that edit");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_key_follows_every_input_blob_and_the_compiler() {
        let inputs = words("a b");
        let map: HashMap<String, String> = [("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())].into();
        let k = key("c", &inputs, &|p| map.get(p).cloned()).unwrap();
        assert!(valid_key(&k));
        assert_eq!(key("c", &inputs, &|p| map.get(p).cloned()).unwrap(), k);
        assert_ne!(key("d", &inputs, &|p| map.get(p).cloned()).unwrap(), k);
        let other: HashMap<String, String> = [("a".to_string(), "1".to_string()), ("b".to_string(), "3".to_string())].into();
        assert_ne!(key("c", &inputs, &|p| other.get(p).cloned()).unwrap(), k);
        assert!(key("c", &words("a z"), &|p| map.get(p).cloned()).is_none());
    }

    #[test]
    fn listings_and_depinfo_parse() {
        let idx = listed(&format!("{} 12 a/b c\0", "f".repeat(40)));
        assert_eq!(idx.get("a/b c").unwrap(), &("f".repeat(40), 12));
        let index: HashMap<String, String> = ["a/b c", "Cargo.lock", "tools/x.rs"].iter().map(|p| (p.to_string(), "1".to_string())).collect();
        let dep = "/r/target/host/makepad: /r/a/b\\ c /r/libs/dir tools/x.rs /other/z.rs\n";
        assert_eq!(inputs_of(dep, Path::new("/r"), &|p| index.contains_key(p)), vec!["Cargo.lock", "a/b c", "tools/x.rs"]);
        // a Windows build's, under its root whichever way that is spelled; another drive is outside
        let windows = "C:\\w\\target\\host\\makepad.exe: C:\\w\\a\\b\\ c C:\\w\\tools\\x.rs c:\\w\\tools\\y.rs D:\\o\\z.rs tools\\r.rs\n";
        for root in ["C:\\w", "\\\\?\\C:\\w", "C:/w/"] {
            assert_eq!(dep_files(windows, Path::new(root)), ["a/b c", "tools/x.rs", "tools/y.rs", "tools/r.rs"], "{root}");
        }
    }

    /// An app writes a temp file into its virtual folder and renames it: the record stays, the
    /// file does not, and the lane's session goes on.
    #[test]
    fn a_recorded_edit_whose_file_is_gone_is_no_edit() {
        let work = std::env::temp_dir().join(format!("devhub-edit-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let dir = crate::lease::relaxgit::overlay(&work, "lane", "L1");
        std::fs::create_dir_all(dir.join("vase")).unwrap();
        std::fs::write(dir.join("vase/a.thumb.png"), "png").unwrap();
        std::fs::write(dir.join(".makepad-run-edits"), "vase/a.thumb.png\tnew\nvase/a.thumb.png.tmp\tnew\n").unwrap();
        let e = lane_edits(&dir, &Default::default()).unwrap();
        assert_eq!(e.edited.iter().map(String::as_str).collect::<Vec<_>>(), ["vase/a.thumb.png"]);
        assert_eq!(e.tree.keys().map(String::as_str).collect::<Vec<_>>(), ["vase/a.thumb.png"]);
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn a_cargo_error_says_what_its_chain_ends_in() {
        let text = "error: failed to load manifest for workspace member `/t/apps/c/src/..`\nreferenced via `apps/*/src/..` by workspace at `/t/Cargo.toml`\n\nCaused by:\n  failed to load manifest for dependency `r`\n\nCaused by:\n  failed to read `/t/libs/gone/Cargo.toml`\n\nCaused by:\n  No such file or directory (os error 2)\n";
        assert_eq!(super::cargo_cause(text).as_deref(), Some("failed to read `/t/libs/gone/Cargo.toml`: No such file or directory (os error 2)"));
        assert_eq!(super::cargo_cause("error: could not compile `x`\n"), None);
    }

    #[test]
    fn a_statics_refusal_names_the_failing_static_on_its_first_line() {
        let refusal = |text: &str| statics_refusal("fixture", "exit status: 1", text);
        let prefix = "dev Relax build fixture: its provided-statics check failed (exit status: 1";
        let command = "`makepad check --boundary statics relax-provided-all`";
        let message = "reach it through an op of the crate";
        let allow = "allow\tFAIL\topaque_front::SHOWN\tlisted in allow.tsv: drop the row";
        let rows = format!("static\tFAIL\topaque_front::MACHINE\t{message}\n  reached\topaque_front::machine_cores\n{allow}");
        let report = refusal(&format!("checking provided statics\n{rows}\n"));
        let (first, body) = report.split_once('\n').expect("the rows follow the first line");
        assert_eq!(first, format!("{prefix}): static opaque_front::MACHINE: {message}, reached through opaque_front::machine_cores (and 1 more failing rows); {command} lists every row"), "the first line names the static, its refusal, its way in and the remaining failure count");
        assert_eq!(body, rows, "the original failure and reached rows follow in order");

        let report = refusal(allow);
        assert_eq!(report.lines().next().unwrap(), format!("{prefix}): allow opaque_front::SHOWN: listed in allow.tsv: drop the row; {command} lists every row"), "a lone allow failure names its path and message without a way in or other failures");

        let tail = "checking provided statics\n".repeat(19) + "check stopped";
        let report = refusal(&format!("starting check\n{tail}\n"));
        assert_eq!(report, format!("{prefix}; {command}):\n{tail}"), "a log without FAIL rows keeps the original first line and its last twenty lines");
    }

    /// A lane's own build tree writes only the edits that changed (cargo rebuilds only their crates)
    /// and gives the pin's files back where the lane dropped its edit.
    #[test]
    fn a_lanes_build_tree_takes_only_changed_edits_and_gives_dropped_ones_back() {
        let d = std::env::temp_dir().join(format!("devhub-lanetree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (base, dir) = (d.join("base"), d.join("edits"));
        let root = base.join("tree");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let g = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&root).output().unwrap().status.success(), "{a:?}");
        g(&["init", "-q"]);
        std::fs::write(root.join("src/a.rs"), "pin a").unwrap();
        std::fs::write(root.join("src/b.rs"), "pin b").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]);
        let index: std::collections::BTreeMap<String, String> = [("src/a.rs", "1"), ("src/b.rs", "2")].map(|(p, o)| (p.to_string(), o.to_string())).into();
        std::fs::write(dir.join("src/a.rs"), "lane a").unwrap();
        std::fs::write(dir.join("src/new.rs"), "lane new").unwrap();
        let s = |v: &[&str]| v.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let e = Edits { dir: dir.clone(), write: s(&["src/a.rs", "src/new.rs"]), remove: s(&["src/b.rs"]) };
        apply_edits(&base, &root, &e, &index).unwrap();
        let read = |p: &str| std::fs::read_to_string(root.join(p)).ok();
        assert_eq!((read("src/a.rs").as_deref(), read("src/new.rs").as_deref(), read("src/b.rs")), (Some("lane a"), Some("lane new"), None));
        let written = std::fs::metadata(root.join("src/a.rs")).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        apply_edits(&base, &root, &e, &index).unwrap();
        assert_eq!(std::fs::metadata(root.join("src/a.rs")).unwrap().modified().unwrap(), written, "an edit the tree holds is not written again");
        // the lane drops its a.rs and b.rs edits: the next build gives the pin's files back
        let next = Edits { dir, write: s(&["src/new.rs"]), remove: Vec::new() };
        let covered: HashSet<&str> = next.write.iter().chain(&next.remove).map(String::as_str).collect();
        restore_uncovered(&base, &root, &applied_edits(&base), &covered).unwrap();
        assert_eq!(applied_edits(&base), vec![(false, "src/new.rs".to_string())], "what went back is off the list before the tree moves");
        apply_edits(&base, &root, &next, &index).unwrap();
        assert_eq!((read("src/a.rs").as_deref(), read("src/b.rs").as_deref(), read("src/new.rs").as_deref()), (Some("pin a"), Some("pin b"), Some("lane new")));
        assert_eq!(applied_edits(&base), vec![(false, "src/new.rs".to_string())]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A move that died half way is nobody's work: the index ahead of HEAD, or a lock a dead git
    /// left, and the next build takes the tree where its pin says, back or on.
    #[test]
    fn a_move_that_died_half_way_does_not_stop_the_next_build() {
        let d = std::env::temp_dir().join(format!("devhub-deadmove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("tree");
        std::fs::create_dir_all(&root).unwrap();
        let g = |a: &[&str]| -> String {
            let o = std::process::Command::new("git").args(a).current_dir(&root).output().unwrap();
            assert!(o.status.success(), "{a:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let commit = || { g(&["add", "-A"]); g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]); g(&["rev-parse", "HEAD"]) };
        g(&["init", "-q"]);
        std::fs::write(root.join("a.rs"), "a1").unwrap();
        std::fs::write(root.join("gone.rs"), "gone").unwrap();
        let a = commit();
        std::fs::write(root.join("a.rs"), "a2").unwrap();
        std::fs::write(root.join("new.rs"), "new").unwrap();
        std::fs::remove_file(root.join("gone.rs")).unwrap();
        let b = commit();
        let die = || { g(&["checkout", "-qf", "--detach", &a]); g(&["read-tree", "-m", "-u", &a, &b]); };
        let dirty = |dir: &Path| -> Result<Option<String>, String> { Ok(crate::sync::git::run(Some(dir), None, &[], &["diff", "--name-only", "HEAD"])?.lines().next().map(str::to_string)) };
        let read = |p: &str| std::fs::read_to_string(root.join(p)).ok();
        let said = std::cell::RefCell::new(Vec::new());
        let say = |line: &str| said.borrow_mut().push(line.to_string());

        die();
        assert!(dirty(&root).unwrap().is_some(), "HEAD still at the old pin, the index at the new one");
        move_tree(&root, &a, &dirty, &say).unwrap();
        assert_eq!((g(&["rev-parse", "HEAD"]), dirty(&root).unwrap(), read("a.rs").as_deref(), read("gone.rs").as_deref(), read("new.rs")), (a.clone(), None, Some("a1"), Some("gone"), None), "back to where HEAD stood");
        assert_eq!(said.borrow().len(), 1, "the build's log says so: {:?}", said.borrow());

        die();
        move_tree(&root, &b, &dirty, &say).unwrap();
        assert_eq!((g(&["rev-parse", "HEAD"]), dirty(&root).unwrap(), read("a.rs").as_deref(), read("gone.rs"), read("new.rs").as_deref()), (b.clone(), None, Some("a2"), None, Some("new")), "on to the pin it was moving to");

        // a tree on its pin is not written, so cargo builds nothing again
        let written = std::fs::metadata(root.join("a.rs")).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        said.borrow_mut().clear();
        move_tree(&root, &b, &dirty, &say).unwrap();
        assert_eq!(std::fs::metadata(root.join("a.rs")).unwrap().modified().unwrap(), written);
        assert!(said.borrow().is_empty(), "{:?}", said.borrow());

        // a git killed holding its lock: an old lock goes, a young one can be a git still finishing
        for name in ["index.lock", "HEAD.lock"] {
            let lock = root.join(".git").join(name);
            let file = std::fs::File::create(&lock).unwrap();
            clear_dead_locks(&root).unwrap();
            assert!(lock.exists(), "{name}: young");
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120)).unwrap();
            clear_dead_locks(&root).unwrap();
            assert!(!lock.exists(), "{name}: old");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file added where the loader's build script hashes but watches nothing (#6007's new agree
    /// case beside the others): cargo builds nothing, and the binary is older than the file. The
    /// loader's package builds again from clean and publishes; a file written under that build too
    /// is still refused, after one clean.
    #[test]
    fn an_input_cargo_never_saw_builds_the_loader_again_from_clean() {
        use std::cell::RefCell;
        let d = std::env::temp_dir().join(format!("devhub-unseen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (root, target) = (d.join("tree"), d.join("target"));
        std::fs::create_dir_all(root.join("tools/run/src")).unwrap();
        std::fs::create_dir_all(target.join("host")).unwrap();
        let g = |a: &[&str]| {
            let o = std::process::Command::new("git").args(a).current_dir(&root).output().unwrap();
            assert!(o.status.success(), "{a:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        g(&["init", "-q"]);
        std::fs::write(root.join("tools/run/src/main.rs"), "fn main() {}").unwrap();
        g(&["add", "-A"]);
        // cargo as its fingerprints have it: a build makes the binary only when there is none (no
        // file it watches changed), `clean -p makepad-run` takes it away; `under` is a file
        // something writes while each build runs
        let (bin, log) = (built_binary(&target), d.join("cargo.log"));
        let calls = RefCell::new(Vec::<String>::new());
        let under = RefCell::new(None::<PathBuf>);
        let later = || std::thread::sleep(std::time::Duration::from_millis(20));
        let run = |_: &str, cmd: &std::process::Command, _: &dyn Fn() -> Result<(), String>| -> Result<(std::process::ExitStatus, PathBuf), String> {
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            calls.borrow_mut().push(args[0].clone());
            match args[0].as_str() {
                "build" => {
                    if !bin.exists() {
                        std::fs::write(&bin, calls.borrow().len().to_string()).unwrap();
                        std::fs::write(target.join("host/makepad.d"), format!("{}: {}\n", bin.display(), root.join("tools/run/src/main.rs").display())).unwrap();
                    }
                    if let Some(p) = &*under.borrow() { later(); std::fs::write(p, "written under the build").unwrap(); }
                }
                "clean" => {
                    assert!(args.iter().any(|a| a == "makepad-run"), "{args:?}");
                    std::fs::remove_file(&bin).unwrap();
                }
                other => panic!("cargo {other}"),
            }
            Ok((std::process::ExitStatus::default(), log.clone()))
        };
        let said = RefCell::new(Vec::<String>::new());
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let build = OverlayBuild { jobs: 4, niced: false, run: &run, cancelled: &cancelled, say: &|l: &str| said.borrow_mut().push(l.to_string()), pending: &|_: &str| {}, warn: &|_: &str| {}, active: &|| Ok(()), sandboxed: false };
        let pin = super::super::Pin::at(&"a".repeat(40));
        let tree = |inputs: &[&str], id: &str| {
            calls.borrow_mut().clear();
            let inputs: Vec<String> = inputs.iter().map(|p| p.to_string()).collect();
            build_tree(&root, &target, &pin, &inputs, id, &d.join(id), &build, &|| Ok(()))
        };
        let read = |id: &str| std::fs::read_to_string(d.join(id)).ok();

        tree(&["tools/run/src/main.rs"], "k1").unwrap();
        assert_eq!((calls.borrow().clone(), read("k1").as_deref()), (vec!["build".to_string()], Some("1")));

        // the new fixture: an input of the key that no watch of cargo's covers
        later();
        let added = "tools/run/fixture/agree/accept/higher_ranked_closure.rs";
        std::fs::create_dir_all(root.join(added).parent().unwrap()).unwrap();
        std::fs::write(root.join(added), "fn main() {}").unwrap();
        g(&["add", "-A"]);
        let inputs = ["tools/run/src/main.rs", added];
        tree(&inputs, "k2").unwrap();
        assert_eq!(calls.borrow().clone(), ["build", "clean", "build"], "cargo built nothing, so the loader built again from clean");
        assert_eq!((read("k2").as_deref(), read("k1").as_deref()), (Some("3"), Some("1")), "the new binary published; the earlier publish kept");
        assert!(said.borrow().iter().any(|l| l.contains(added) && l.contains("again from clean")), "{:?}", said.borrow());

        // a file that changes under every build is no binary of it
        *under.borrow_mut() = Some(root.join(added));
        let refused = tree(&inputs, "k3").unwrap_err();
        assert!(refused.contains(added) && refused.contains("changed after the build"), "{refused}");
        assert_eq!((calls.borrow().clone(), read("k3")), (vec!["build".to_string(), "clean".into(), "build".into()], None), "one clean, then refused");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A binary is found for the tree it was built from and for no edit of it; publishing refuses a
    /// tree that moved on after the build.
    #[test]
    fn a_held_binary_outlives_newer_publishes_until_its_lease_releases_it() {
        let d = std::env::temp_dir().join(format!("devhub-loaders-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let target = d.join("target");
        std::fs::create_dir_all(target.join("host")).unwrap();
        let key = |i: usize| format!("{i:024x}");
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
        let publish = |i: usize| {
            std::fs::write(path(&target, &key(i)), "bin").unwrap();
            write_inputs(&target, &key(i), "f.rs\n").unwrap();
            let inputs = path(&target, &key(i)).with_file_name(format!("{PREFIX}{}.inputs", key(i)));
            std::fs::File::options().append(true).open(inputs).unwrap().set_modified(at + std::time::Duration::from_secs(i as u64)).unwrap();
            prune(&target);
        };
        publish(0);
        hold(&target, &key(0), "L7").unwrap();
        for i in 1..=KEEP + 2 {
            publish(i);
        }
        assert!(path(&target, &key(0)).is_file(), "the run's binary stays while L7 holds it");
        assert!(!path(&target, &key(1)).is_file() && !path(&target, &key(2)).is_file(), "older ones nobody holds go");
        assert_eq!(keys(&target).len(), KEEP + 1);
        release(&target, "L7").unwrap();
        release(&target, "L7").unwrap();
        prune(&target);
        assert!(!path(&target, &key(0)).is_file(), "released, it goes at the next prune");
        assert_eq!(keys(&target), (3..=KEEP + 2).rev().map(key).collect::<Vec<_>>());
        assert!(hold(&target, "../x", "L7").is_err() && hold(&target, &key(3), "../L7").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn publish_then_find_follows_the_tree() {
        let d = std::env::temp_dir().join(format!("devhub-loaders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (root, target) = (d.join("r"), d.join("r/target"));
        std::fs::create_dir_all(target.join("host")).unwrap();
        let g = |a: &[&str]| assert!(std::process::Command::new("git").args(a).current_dir(&root).output().unwrap().status.success(), "{a:?}");
        g(&["init", "-q"]);
        let mut dep = format!("{}/host/makepad:", target.display());
        for i in 0..120 {
            std::fs::write(root.join(format!("f{i}.rs")), if i == 0 { "a\nb\n".to_string() } else { format!("{i}") }).unwrap();
            dep.push_str(&format!(" {}/f{i}.rs", root.display()));
        }
        std::fs::write(root.join(".gitignore"), "target\n").unwrap();
        std::fs::write(root.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(built_binary(&target), "bin").unwrap();
        std::fs::write(target.join("host/makepad.d"), &dep).unwrap();
        assert_eq!(publish(&root, &target, None).unwrap(), None, "no mark");
        std::fs::write(target.join(MARK), "").unwrap();
        let k = publish(&root, &target, None).unwrap().unwrap();
        assert!(!target.join(MARK).exists());
        assert_eq!(find(&root, &target).unwrap().0, k);
        // the same build again as a new file: the published loader stays, a running one keeps its path
        std::fs::remove_file(built_binary(&target)).unwrap();
        std::fs::write(built_binary(&target), "bin again").unwrap();
        std::fs::write(target.join(MARK), "").unwrap();
        assert_eq!(publish(&root, &target, None).unwrap().as_deref(), Some(k.as_str()));
        assert_eq!(std::fs::read_to_string(path(&target, &k)).unwrap(), "bin");
        // a checkout's conversion: the same blobs with CRLF on disk, which git calls clean, are not
        // what that binary was built from, and a build of those bytes is its own (a CI tree checked
        // out under autocrlf before the repo's eol=lf, 11-10)
        std::fs::write(root.join("f0.rs"), "a\r\nb\r\n").unwrap();
        assert!(git(&root, &["diff", "--name-only"]).unwrap().trim().is_empty(), "git calls the converted file clean");
        assert!(find(&root, &target).is_none(), "the build of the blobs is not this tree's");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::remove_file(built_binary(&target)).unwrap();
        std::fs::write(built_binary(&target), "bin of crlf").unwrap();
        std::fs::write(target.join(MARK), "").unwrap();
        let crlf = publish(&root, &target, None).unwrap().unwrap();
        assert_ne!(crlf, k);
        assert_eq!(find(&root, &target).unwrap().0, crlf);
        std::fs::write(root.join("f0.rs"), "a\nb\n").unwrap();
        assert_eq!(find(&root, &target).unwrap().0, k, "the blobs' bytes again: their build");
        // (cargo's build of the tree again, newer than that file)
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::remove_file(built_binary(&target)).unwrap();
        std::fs::write(built_binary(&target), "bin").unwrap();
        // an edited input: no binary for this tree
        std::fs::write(root.join("f3.rs"), "edit").unwrap();
        assert!(find(&root, &target).is_none());
        // and this build is not published
        std::fs::write(target.join(MARK), "").unwrap();
        assert!(publish(&root, &target, None).unwrap_err().contains("f3.rs"));
        // with the key its run read before the build: cargo failed, the binary is the earlier tree's
        std::thread::sleep(std::time::Duration::from_millis(20));
        let key = "0123456789abcdef01234567";
        let own = TreeBuild { store: super::super::jitstore::Store::new(&d), key: key.to_string(), asked: file_clock_now(&d).unwrap() };
        std::fs::write(target.join(MARK), "").unwrap();
        assert!(publish(&root, &target, Some(&own)).unwrap_err().contains("f3.rs"));
        assert!(own.store.lookup(key).is_none());
        // cargo built it: the store keeps it, and the key finds it
        std::fs::remove_file(built_binary(&target)).unwrap();
        std::fs::write(built_binary(&target), "bin built").unwrap();
        std::fs::write(target.join(MARK), "").unwrap();
        assert_eq!(publish(&root, &target, Some(&own)).unwrap().as_deref(), Some(key));
        let kept = own.store.lookup(key).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "bin built");
        assert!(own.store.snapshot().ids.iter().any(|i| i == key), "pruning sees it");
        // a file written after the key was read: the build is not what the key says (the read
        // just before that write: a read at a moment counted back from now came after it when the
        // tests bucket's load slowed the steps between, 11-07)
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(root.join("f4.rs"), "edit during the build").unwrap();
        let written = std::fs::metadata(root.join("f4.rs")).unwrap().modified().unwrap();
        std::fs::remove_file(built_binary(&target)).unwrap();
        std::fs::write(built_binary(&target), "bin of either").unwrap();
        let late = TreeBuild { store: own.store, key: "89abcdef0123456789abcdef".to_string(), asked: written - std::time::Duration::from_millis(10) };
        std::fs::write(target.join(MARK), "").unwrap();
        assert!(publish(&root, &target, Some(&late)).unwrap_err().contains("f4.rs"));
        assert!(late.store.lookup(&late.key).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
