//! A content-addressed cache of compiled scripts.
//!
//! A page load runs the same multi-megabyte bundles again and again. The
//! first compile of a script captures its function tree as a `CachedScript`,
//! a VM-independent copy: atoms, strings, BigInts and regular expressions
//! sit in tables of their own, and every id the bytecode holds is an index
//! into them. A later compile of the same text, in any VM of the process,
//! hydrates that copy into the VM's own atom table and heap instead of
//! lexing, parsing and compiling again. Stubs keep their deferred bodies, so
//! lazy functions still compile from the source on their first call.
//!
//! The key is a keyed 128-bit SipHash of the source plus its length and the
//! lazy-function setting. The hash key is random per process, so a page
//! cannot craft a script that collides with another one. When a cache
//! directory is set (`set_code_cache_dir`, or `RELAX_JS_CODE_CACHE`), the key
//! is kept in that directory and a bounded set of compiled scripts is also
//! written there. Browser profiles instead import verified entries on fetch
//! workers and persist only eligible scripts on the profile writer. Any read,
//! decode or hydration failure falls back to compiling.

#![forbid(unsafe_code)]

mod script;
mod wire;
#[cfg(test)]
mod tests;

pub use script::CachedScript;

use crate::token::ParseError;
use crate::value::{FuncId, StrId};
use crate::vm::Vm;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Which cache `Vm::compile_script` consults.
#[derive(Clone, Default)]
pub enum CodeCacheChoice {
    /// The cache shared by every VM of the process (`process_code_cache`).
    #[default]
    Process,
    /// Always parse and compile.
    Off,
    Custom(Arc<CodeCache>),
}

/// What identifies a compiled script: its text and the lazy-function setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScriptKey {
    /// Keyed SipHash-1-3 (128-bit) of the source bytes.
    pub digest: u128,
    pub len: u64,
    pub lazy: bool,
}

impl ScriptKey {
    fn file_name(&self) -> String {
        format!("{:032x}-{:x}-{}.jsc", self.digest, self.len, u8::from(self.lazy))
    }
}

/// Counters of one cache, read with `CodeCache::stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeCacheStats {
    /// Compiles served from the cache (memory or disk).
    pub hits: u64,
    /// Of the hits, those first served from disk, including worker imports.
    pub disk_hits: u64,
    /// Compiles of cacheable scripts that parsed and compiled.
    pub misses: u64,
    /// Entries a disk read, decode or hydration rejected (then compiled).
    pub rejected: u64,
    pub disk_writes: u64,
    pub evictions: u64,
    /// Time hydrating hits, in nanoseconds.
    pub hydrate_ns: u64,
    /// Bytes the cached scripts take in memory now, and their count.
    pub bytes_cached: u64,
    pub entries: u64,
}

#[derive(Default)]
struct Counters {
    hits: AtomicU64,
    disk_hits: AtomicU64,
    misses: AtomicU64,
    rejected: AtomicU64,
    disk_writes: AtomicU64,
    evictions: AtomicU64,
    hydrate_ns: AtomicU64,
}

struct Entry {
    script: Arc<CachedScript>,
    bytes: usize,
    used: u64,
    preloaded: bool,
}

struct State {
    hash_key: [u64; 2],
    /// Bumped whenever `hash_key` or the running code changes; a result
    /// computed before is not stored.
    generation: u64,
    /// The live patches the entries were compiled under (`code_epoch`).
    epoch: u64,
    dir: Option<PathBuf>,
    entries: HashMap<ScriptKey, Entry>,
    bytes: usize,
    tick: u64,
}

impl State {
    /// Return displaced bundles so they can be released without the lock.
    fn invalidate(&mut self) -> HashMap<ScriptKey, Entry> {
        self.generation += 1;
        self.bytes = 0;
        std::mem::take(&mut self.entries)
    }

    fn touch(&mut self, key: &ScriptKey) -> Option<&mut Entry> {
        let entry = self.entries.get_mut(key)?;
        self.tick += 1;
        entry.used = self.tick;
        Some(entry)
    }
}

/// A bounded LRU cache of compiled scripts, shared between threads. Its
/// lock is held only to look up or insert an `Arc`, never while compiling,
/// hydrating or doing IO.
pub struct CodeCache {
    state: Mutex<State>,
    /// What the entries hold together, but for a single one that is larger.
    budget_bytes: AtomicUsize,
    max_entry_bytes: usize,
    min_source_len: usize,
    counters: Counters,
}

impl CodeCache {
    /// The in-memory budget of the process cache.
    pub const DEFAULT_BUDGET_BYTES: usize = 48 << 20;
    /// Two memory working sets on disk. A separate count bounds the index
    /// even for large source files that compile to a handful of bytes.
    pub const DISK_BUDGET_BYTES: usize = 2 * Self::DEFAULT_BUDGET_BYTES;
    pub const DISK_MAX_ENTRIES: usize = 512;
    /// Shorter scripts (inline snippets, `eval` text) are compiled without
    /// hashing: their parse costs less than a lookup.
    pub const DEFAULT_MIN_SOURCE_LEN: usize = 16 << 10;

    pub fn new(budget_bytes: usize, min_source_len: usize) -> Self {
        CodeCache {
            state: Mutex::new(State {
                hash_key: random_key(),
                generation: 0,
                epoch: code_epoch(),
                dir: None,
                entries: HashMap::new(),
                bytes: 0,
                tick: 0,
            }),
            budget_bytes: AtomicUsize::new(budget_bytes),
            max_entry_bytes: budget_bytes,
            min_source_len,
            counters: Counters::default(),
        }
    }

    /// Keeps the entries within `bytes`, evicting now. A script that fit the budget the cache was
    /// made with is still kept, alone when it must be: compiling it again costs more.
    pub fn set_budget_bytes(&self, bytes: usize) {
        self.budget_bytes.store(bytes, Relaxed);
        let retired = self.evict(&mut self.lock());
        drop(retired);
    }

    fn evict(&self, state: &mut State) -> Vec<Entry> {
        let mut retired = Vec::new();
        while state.bytes > self.budget_bytes.load(Relaxed) && state.entries.len() > 1 {
            let Some(oldest) = state.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| *k) else { break };
            let gone = state.entries.remove(&oldest).expect("oldest entry");
            state.bytes -= gone.bytes;
            retired.push(gone);
            self.counters.evictions.fetch_add(1, Relaxed);
        }
        retired
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Persists compiled scripts in `dir` (created when missing), or stops
    /// persisting with `None`. The hash key moves to the directory, so the
    /// memory entries keyed by the old one are dropped.
    pub fn set_dir(&self, dir: Option<PathBuf>) {
        let key = dir.as_deref().and_then(dir_key);
        self.configure(key.unwrap_or_else(random_key), dir.filter(|_| key.is_some()));
    }

    /// An embedder owning encrypted storage keeps a random seed in its
    /// profile. The VM never opens the profile or writes scripts on its own.
    pub fn set_profile_key(&self, key: [u8; 16]) {
        self.configure(hash_key(key), None);
    }

    fn configure(&self, key: [u64; 2], dir: Option<PathBuf>) {
        let mut state = self.lock();
        state.dir = dir;
        state.hash_key = key;
        let old = state.invalidate();
        drop(state);
        drop(old);
    }

    pub fn dir(&self) -> Option<PathBuf> {
        self.lock().dir.clone()
    }

    /// Drops every memory entry; files stay.
    pub fn clear(&self) {
        let old = self.lock().invalidate();
        drop(old);
    }

    pub fn stats(&self) -> CodeCacheStats {
        let (bytes, entries) = {
            let state = self.lock();
            (state.bytes as u64, state.entries.len() as u64)
        };
        let c = &self.counters;
        CodeCacheStats {
            hits: c.hits.load(Relaxed),
            disk_hits: c.disk_hits.load(Relaxed),
            misses: c.misses.load(Relaxed),
            rejected: c.rejected.load(Relaxed),
            disk_writes: c.disk_writes.load(Relaxed),
            evictions: c.evictions.load(Relaxed),
            hydrate_ns: c.hydrate_ns.load(Relaxed),
            bytes_cached: bytes,
            entries,
        }
    }

    /// The key of `source` under this cache's hash key, with the key's
    /// generation and the cache directory. Drops the entries an older code
    /// compiled.
    fn key_of(&self, source: &str, lazy: bool) -> (ScriptKey, u64, Option<PathBuf>) {
        let epoch = code_epoch();
        let (hash_key, generation, dir, old) = {
            let mut state = self.lock();
            let old = (epoch > state.epoch).then(|| {
                state.epoch = epoch;
                state.invalidate()
            });
            (state.hash_key, state.generation, state.dir.clone(), old)
        };
        drop(old);
        let key = ScriptKey { digest: sip13_128(hash_key, source.as_bytes()), len: source.len() as u64, lazy };
        (key, generation, dir)
    }

    /// The key a compile of this source would look up. Fetch workers can
    /// warm the same cache without constructing a VM.
    pub fn key_for(&self, source: &str, lazy: bool) -> ScriptKey {
        self.key_of(source, lazy).0
    }

    /// Decode an entry on a worker. Bind it to the fetched source, compile
    /// options and running build before sharing it with any VM.
    pub fn preload(&self, key: ScriptKey, bytes: &[u8]) -> bool {
        let generation = self.lock().generation;
        let Some(script) = CachedScript::decode(bytes).filter(|s| s.key() == key) else {
            self.counters.rejected.fetch_add(1, Relaxed);
            return false;
        };
        self.insert_at(generation, Arc::new(script), true)
    }

    /// Encode off-thread without pinning queued entries in memory, or
    /// stamping old bytecode with a live patch's new fingerprint.
    pub fn encode_resident(&self, key: &ScriptKey) -> Option<Vec<u8>> {
        let epoch = code_epoch();
        let script = {
            let state = self.lock();
            if state.epoch != epoch { return None; }
            state.entries.get(key)?.script.clone()
        };
        let bytes = script.encode();
        (epoch == code_epoch()).then_some(bytes)
    }

    /// The memory entry of `key`, marked used.
    pub fn get(&self, key: &ScriptKey) -> Option<Arc<CachedScript>> {
        self.lock().touch(key).map(|entry| entry.script.clone())
    }

    /// Adds `script` to memory, evicting the least recently used entries
    /// over the budget. A script larger than the whole budget is not kept.
    pub fn insert(&self, script: Arc<CachedScript>) {
        let generation = self.lock().generation;
        self.insert_at(generation, script, false);
    }

    fn insert_at(&self, generation: u64, script: Arc<CachedScript>, preloaded: bool) -> bool {
        let bytes = script.heap_bytes();
        if bytes > self.max_entry_bytes {
            return false;
        }
        // A bundle can own thousands of functions. Reclaim them after
        // releasing the lock shared by every compiling site.
        let mut retired = Vec::new();
        let mut state = self.lock();
        if state.generation != generation {
            return false;
        }
        state.tick += 1;
        let used = state.tick;
        if let Some(old) = state.entries.insert(script.key(), Entry { script, bytes, used, preloaded }) {
            state.bytes -= old.bytes;
            retired.push(old);
        }
        state.bytes += bytes;
        retired.extend(self.evict(&mut state));
        true
    }

    fn remove(&self, key: &ScriptKey) {
        let mut state = self.lock();
        if let Some(gone) = state.entries.remove(key) {
            state.bytes -= gone.bytes;
            drop(state);
        }
    }

    /// Compiles `source` through the cache: hydrates a hit, else compiles
    /// and stores the result.
    pub(crate) fn compile(&self, vm: &mut Vm, source: &str, filename: StrId) -> Result<FuncId, ParseError> {
        if source.len() < self.min_source_len {
            return vm.compile_script_fresh(source, filename);
        }
        let (key, generation, dir) = self.key_of(source, vm.heap.lazy_functions);
        let found = self.lock().touch(&key).map(|entry| (entry.script.clone(), std::mem::take(&mut entry.preloaded)));
        let found = found.or_else(|| {
            let script = Arc::new(load(dir.as_deref()?, &key, &self.counters)?);
            self.insert_at(generation, script.clone(), false);
            Some((script, true))
        });
        if let Some((script, from_disk)) = found {
            let start = crate::StatsTimer::start();
            if let Some(func) = script.hydrate(vm, source, filename) {
                let ns = start.elapsed().as_nanos() as u64;
                vm.heap.parse_stats.cache_hits += 1;
                vm.heap.parse_stats.cache_hydrate_ns += ns;
                self.counters.hits.fetch_add(1, Relaxed);
                self.counters.disk_hits.fetch_add(u64::from(from_disk), Relaxed);
                self.counters.hydrate_ns.fetch_add(ns, Relaxed);
                return Ok(func);
            }
            self.counters.rejected.fetch_add(1, Relaxed);
            self.remove(&key);
        }
        self.counters.misses.fetch_add(1, Relaxed);
        let func = vm.compile_script_fresh(source, filename)?;
        if let Some(script) = CachedScript::capture(vm, func, source, filename, key) {
            let script = Arc::new(script);
            if let Some(dir) = &dir {
                if store(dir, &script).is_ok() {
                    self.counters.disk_writes.fetch_add(1, Relaxed);
                }
            }
            self.insert_at(generation, script, false);
        }
        Ok(func)
    }
}

/// The cache every VM uses unless told otherwise (`CodeCacheChoice`). Made
/// on first use, persisting in `RELAX_JS_CODE_CACHE` when that is set.
pub fn process_code_cache() -> &'static Arc<CodeCache> {
    static CACHE: OnceLock<Arc<CodeCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let cache = CodeCache::new(CodeCache::DEFAULT_BUDGET_BYTES, CodeCache::DEFAULT_MIN_SOURCE_LEN);
        if let Some(dir) = std::env::var_os("RELAX_JS_CODE_CACHE").filter(|d| !d.is_empty()) {
            cache.set_dir(Some(PathBuf::from(dir)));
        }
        Arc::new(cache)
    })
}

/// Persists the process cache in `dir` (`CodeCache::set_dir`).
pub fn set_code_cache_dir(dir: PathBuf) {
    process_code_cache().set_dir(Some(dir));
}

pub fn code_cache_stats() -> CodeCacheStats {
    process_code_cache().stats()
}

impl Vm {
    /// Compiles script code without creating a closure or entering a realm,
    /// through the cache the heap names (`CodeCacheChoice`).
    pub fn compile_script(&mut self, source: &str, filename: StrId) -> Result<FuncId, ParseError> {
        match self.heap.code_cache.clone() {
            CodeCacheChoice::Process => process_code_cache().compile(self, source, filename),
            CodeCacheChoice::Custom(cache) => cache.compile(self, source, filename),
            CodeCacheChoice::Off => self.compile_script_fresh(source, filename),
        }
    }
}

// ---- disk ----

/// How many live patches the running code has taken in. Under `makepad run`
/// (Relax) a patch can change the compiler, so nothing an older code compiled
/// is served after one. Always 0 in a rustc build.
fn code_epoch() -> u64 {
    #[cfg(relax)]
    let epoch = {
        static SEEN: AtomicU64 = AtomicU64::new(0);
        let mut seen = SEEN.load(Relaxed);
        std::relax::patched(&mut seen);
        SEEN.fetch_max(seen, Relaxed);
        seen
    };
    #[cfg(not(relax))]
    let epoch = 0;
    epoch
}

/// What makes an encoded script readable only by the code that wrote it: the
/// format, the bytecode's encoding, the predefined atoms and the build, and the
/// run's live patches.
pub(crate) fn build_fingerprint() -> u64 {
    static FINGERPRINT: OnceLock<u64> = OnceLock::new();
    let build = *FINGERPRINT.get_or_init(|| build_identity(wire::FORMAT_VERSION));
    build ^ code_epoch().wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// `build_fingerprint` before live patches: the same in every run of one build. A build nothing
/// names gets a random one, so no other run reads its scripts, nor it theirs.
fn build_identity(format_version: u32) -> u64 {
    let sources = cfg!(relax).then(|| Path::new(env!("CARGO_MANIFEST_DIR")));
    let build_id = std::env::var("MAKEPAD_BUILD_ID").ok();
    identity_with(format_version, sources, std::env::current_exe().ok().as_deref(), build_id.as_deref())
        .unwrap_or_else(|| random_key()[0])
}

/// The text of the files that define what an encoded script's numbers mean: every operand
/// constant (`special::TRUE`), flag and table, whatever is added to them.
const ENCODING: [u64; 3] = [
    text_hash(include_str!("reg_bytecode.rs")),
    text_hash(include_str!("bytecode.rs")),
    text_hash(include_str!("code_cache/wire.rs")),
];

/// FNV-1a, at compile time: the texts themselves stay out of the binary.
const fn text_hash(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let (mut hash, mut i) = (0xcbf2_9ce4_8422_2325u64, 0);
    while i < bytes.len() {
        hash = (hash ^ bytes[i] as u64).wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    hash
}

/// The identity of the build that `sources` (this crate's folder), `exe` and `build_id` name;
/// `None` when none of them does. Under Relax the executable is the JIT host, so the sources come
/// first; where they did not come along, the executable and the host's `build_id` count.
fn identity_with(format_version: u32, sources: Option<&Path>, exe: Option<&Path>, build_id: Option<&str>) -> Option<u64> {
    use std::fmt::Write;
    let mut text = format!("{format_version}|{}|{}|{ENCODING:x?}|", env!("CARGO_PKG_VERSION"), std::mem::size_of::<crate::bytecode::FunctionBytecode>());
    for op in crate::reg_bytecode::Opcode::all() {
        let _ = write!(text, "{op:?}={:?};", op.shape());
    }
    for name in crate::atom::AtomTable::predefined_names() {
        text.push_str(name);
        text.push('\0');
    }
    let mut named = exe.is_some_and(|exe| file_stamp(&mut text, exe, exe.display()));
    let stamped = text.len();
    if !sources.is_some_and(|dir| source_stamp(&mut text, dir)) {
        text.truncate(stamped); // (a tree read in part)
        if let Some(id) = build_id.filter(|id| !id.is_empty()) {
            let _ = write!(text, "|build:{id}");
            named = true;
        }
        if !named { return None; }
    }
    Some(sip13_128([0, 0], text.as_bytes()) as u64)
}

/// A file's name, length and modification time, or false.
fn file_stamp(text: &mut String, path: &Path, name: impl std::fmt::Display) -> bool {
    use std::fmt::Write;
    let Ok(meta) = std::fs::metadata(path) else { return false };
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let _ = write!(text, "|{name}|{}|{:?}", meta.len(), modified);
    true
}

/// Stamps every file under `crate_dir/src` and the manifest by content, in path order.
/// An edit between runs changes the stamp; an unchanged tree keeps it. Modification times would
/// not do: MakepadOS shows one time for all files of its source image, and the boot's for edited ones.
fn source_stamp(text: &mut String, crate_dir: &Path) -> bool {
    let mut files = vec![crate_dir.join("Cargo.toml")];
    let mut dirs = vec![crate_dir.join("src")];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return false };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
                Ok(_) => files.push(entry.path()),
                Err(_) => return false,
            }
        }
    }
    files.sort();
    let mut bytes = Vec::new();
    files.iter().all(|file| {
        use std::fmt::Write;
        bytes.clear();
        let Ok(len) = std::fs::File::open(file).and_then(|mut f| f.read_to_end(&mut bytes)) else { return false };
        let name = file.strip_prefix(crate_dir).unwrap_or(file).display();
        let _ = write!(text, "|{name}|{len}|{:032x}", sip13_128([0, 0], &bytes));
        true
    })
}

fn hash_key(bytes: [u8; 16]) -> [u64; 2] {
    let (a, b) = bytes.split_at(8);
    [u64::from_le_bytes(a.try_into().unwrap()), u64::from_le_bytes(b.try_into().unwrap())]
}

/// The hash key kept in `dir`, made on first use.
fn dir_key(dir: &Path) -> Option<[u64; 2]> {
    let path = dir.join("key");
    let read = |path: &Path| {
        let file = std::fs::File::open(path).ok()?;
        let mut bytes = [0; 16];
        if file.metadata().ok()?.len() != 16 { return None; }
        file.take(16).read_exact(&mut bytes).ok()?;
        Some(hash_key(bytes))
    };
    if let Some(key) = read(&path) {
        return Some(key);
    }
    std::fs::create_dir_all(dir).ok()?;
    let key = random_key();
    let mut bytes = key[0].to_le_bytes().to_vec();
    bytes.extend_from_slice(&key[1].to_le_bytes());
    write_atomic(&path, &bytes).ok()?;
    // Another process may have renamed its key over ours.
    read(&path)
}

fn load(dir: &Path, key: &ScriptKey, counters: &Counters) -> Option<CachedScript> {
    let file = std::fs::File::open(dir.join(key.file_name())).ok()?;
    let len = file.metadata().ok()?.len();
    if len > CodeCache::DISK_BUDGET_BYTES as u64 {
        counters.rejected.fetch_add(1, Relaxed);
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len + 1).read_to_end(&mut bytes).ok()?;
    let script = CachedScript::decode(&bytes).filter(|s| s.key() == *key);
    if script.is_none() {
        counters.rejected.fetch_add(1, Relaxed);
    }
    script
}

fn store(dir: &Path, script: &CachedScript) -> std::io::Result<()> {
    let bytes = script.encode();
    if bytes.len() > CodeCache::DISK_BUDGET_BYTES {
        return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    write_atomic(&dir.join(script.key().file_name()), &bytes)?;
    trim(dir, CodeCache::DISK_BUDGET_BYTES as u64, CodeCache::DISK_MAX_ENTRIES)
}

/// The standalone cache directory may also contain unrelated files.
/// Only recognize names that `ScriptKey::file_name` can produce.
fn trim(dir: &Path, budget: u64, count: usize) -> std::io::Result<()> {
    let mut rows = Vec::new();
    let mut total = 0u64;
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name();
        let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".jsc")) else { continue };
        let Some((digest, rest)) = stem.split_once('-') else { continue };
        let Some((len, lazy)) = rest.split_once('-') else { continue };
        let (Ok(digest), Ok(len), "0" | "1") = (u128::from_str_radix(digest, 16), u64::from_str_radix(len, 16), lazy) else { continue };
        let key = ScriptKey { digest, len, lazy: lazy == "1" };
        if name.to_str() != Some(&key.file_name()) { continue; }
        let Ok(meta) = file.metadata() else { continue };
        if !meta.is_file() { continue; }
        total = total.saturating_add(meta.len());
        rows.push((meta.modified()?, meta.len(), file.path()));
    }
    if rows.len() <= count && total <= budget { return Ok(()); }
    rows.sort_unstable_by_key(|r| r.0);
    let mut remaining = rows.len();
    for (_, len, path) in rows {
        if remaining <= count && total <= budget { break; }
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound { return Err(e); }
        }
        total -= len;
        remaining -= 1;
    }
    Ok(())
}

/// Writes `bytes` to a temporary file next to `path` and renames it over
/// `path`, so a reader sees the old file or the whole new one.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{}.tmp", std::process::id(), SEQ.fetch_add(1, Relaxed)));
    let tmp = PathBuf::from(tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    let written = file.write_all(bytes);
    drop(file);
    let written = written.and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

// ---- hashing ----

fn random_key() -> [u64; 2] {
    use std::hash::BuildHasher;
    let state = std::collections::hash_map::RandomState::new();
    let marker = 0u8;
    let place = std::ptr::addr_of!(marker) as usize as u64;
    [state.hash_one(place), state.hash_one(place ^ 0x9e37_79b9_7f4a_7c15)]
}

#[inline(always)]
fn sip_round(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(13) ^ v[0];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(16) ^ v[2];
    v[0] = v[0].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(21) ^ v[0];
    v[2] = v[2].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(17) ^ v[2];
    v[2] = v[2].rotate_left(32);
}

/// SipHash-1-3 with a 128-bit output.
pub(crate) fn sip13_128(key: [u64; 2], data: &[u8]) -> u128 {
    let mut v = [
        key[0] ^ 0x736f_6d65_7073_6575,
        key[1] ^ 0x646f_7261_6e64_6f6d ^ 0xee,
        key[0] ^ 0x6c79_6765_6e65_7261,
        key[1] ^ 0x7465_6462_7974_6573,
    ];
    let mut words = data.chunks_exact(8);
    for word in &mut words {
        let m = u64::from_le_bytes(word.try_into().expect("8 bytes"));
        v[3] ^= m;
        sip_round(&mut v);
        v[0] ^= m;
    }
    let mut last = (data.len() as u64) << 56;
    for (i, &b) in words.remainder().iter().enumerate() {
        last |= u64::from(b) << (8 * i);
    }
    v[3] ^= last;
    sip_round(&mut v);
    v[0] ^= last;
    v[2] ^= 0xee;
    for _ in 0..3 {
        sip_round(&mut v);
    }
    let low = v[0] ^ v[1] ^ v[2] ^ v[3];
    v[1] ^= 0xdd;
    for _ in 0..3 {
        sip_round(&mut v);
    }
    let high = v[0] ^ v[1] ^ v[2] ^ v[3];
    u128::from(low) | u128::from(high) << 64
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::JsRuntime;

    #[test]
    fn a_smaller_budget_evicts_now_and_keeps_one_script_that_is_larger() {
        let cache = Arc::new(CodeCache::new(CodeCache::DEFAULT_BUDGET_BYTES, 0));
        let mut rt = JsRuntime::new();
        rt.set_code_cache(CodeCacheChoice::Custom(cache.clone()));
        let source = |i: usize| format!("var v{i} = [{}].length; v{i}", "1,".repeat(300));
        for i in 0..4 { rt.eval(&source(i), "budget.js").unwrap(); }
        let full = cache.stats();
        assert_eq!(full.entries, 4);
        cache.set_budget_bytes(full.bytes_cached as usize * 5 / 8);
        assert_eq!((cache.stats().entries, cache.stats().evictions), (2, 2));
        cache.set_budget_bytes(1);
        assert_eq!(cache.stats().entries, 1, "the newest stays");
        rt.eval(&source(4), "budget.js").unwrap();
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(rt.eval(&source(4), "budget.js").map(|_| cache.stats().hits).unwrap(), full.hits + 1);
    }
}
