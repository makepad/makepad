//! Authored source identities. IDs belong to one load, never to parser byte offsets.
use crate::conc::{AppendVec, MemoMap};
use std::sync::{Arc, OnceLock};
use relax_session::sync::Mutex;

/// The compact, file-aware part of a proc-macro span. File zero means the current file.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceSpan {
    pub file: u32,
    pub lo: u32,
    pub hi: u32,
}

impl From<crate::pm_tokens::Span> for SourceSpan {
    fn from(s: crate::pm_tokens::Span) -> Self { Self { file: s.file, lo: s.lo, hi: s.hi } }
}

impl SourceSpan {
    pub fn join(self, other: Self) -> Self {
        if self.file == other.file {
            Self { file: self.file, lo: self.lo.min(other.lo), hi: self.hi.max(other.hi) }
        } else { self }
    }
}

/// One output token's entire authored span, including synthesized tokens of a different size.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenOrigin {
    pub lo: u32,
    pub hi: u32,
    pub source: SourceSpan,
}

// SAFETY: repr(C), five u32s, no padding, pointers or invalid bit patterns.
unsafe impl crate::image::Pod for TokenOrigin {}

impl TokenOrigin {
    pub fn shifted(self, base: u32) -> Self { Self { lo: self.lo + base, hi: self.hi + base, ..self } }
}

#[cfg(test)]
pub fn origin_at(origins: &[TokenOrigin], pos: u32) -> Option<SourceSpan> {
    let i = origins.partition_point(|o| o.lo <= pos).checked_sub(1)?;
    let o = origins[i];
    // AST ends (for example Block.hi) are exclusive. If no next token starts here,
    // that boundary still belongs to the preceding token's authored construct.
    (pos <= o.hi).then_some(o.source)
}

pub fn line_starts(src: &[u8]) -> Vec<u32> {
    let mut starts = vec![0];
    // eight bytes at a time: a check builds these for every file whose positions it asks about
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let words = src.chunks_exact(8);
    let tail = words.remainder();
    let mut at = 0u32;
    for w in words {
        let x = u64::from_le_bytes(w.try_into().unwrap()) ^ 0x0a0a_0a0a_0a0a_0a0a;
        // the high bit of each byte of `x` that is zero, and of no other (no borrow or carry
        // crosses a byte: the sum of two 7-bit values stays below 256)
        let mut found = !(((x & LOW) + LOW) | x | LOW);
        while found != 0 {
            starts.push(at + found.trailing_zeros() / 8 + 1);
            found &= found - 1;
        }
        at += 8;
    }
    starts.extend(tail.iter().enumerate().filter_map(|(i, c)| (*c == b'\n').then_some(at + i as u32 + 1)));
    starts
}

/// Diagnostics and the editor protocol use 1-based UTF-8 byte columns.
pub fn line_col(src: &[u8], starts: &[u32], pos: u32) -> (usize, usize) {
    let pos = pos.min(src.len() as u32);
    let line = starts.partition_point(|s| *s <= pos) - 1;
    (line + 1, (pos - starts[line]) as usize + 1)
}

/// Authored source bytes: shared heap bytes, a prefix of a shared buffer (e.g. `ParsedFile::src`),
/// or a view of a mapped image that outlives the load.
#[derive(Clone)]
pub enum SourceBytes {
    Shared(Arc<[u8]>),
    SharedPrefix(Arc<Vec<u8>>, usize),
    Mapped(&'static [u8]),
}

impl std::ops::Deref for SourceBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Shared(src) => src,
            Self::SharedPrefix(src, len) => &src[..(*len).min(src.len())],
            Self::Mapped(src) => src,
        }
    }
}

impl From<Arc<[u8]>> for SourceBytes {
    fn from(src: Arc<[u8]>) -> Self { Self::Shared(src) }
}

/// Registry entries whose owned bytes differed from their image's source (kept owned).
pub static MAPPED_SOURCE_MISMATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Registry entries switched from owned bytes to their image's source.
pub static MAPPED_SOURCES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `map_authored` calls whose path has no registry entry.
pub static MAPPED_SOURCE_NOT_FOUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// `map_authored` calls whose registry entry holds no snapshot (never read, or an error).
pub static MAPPED_SOURCE_NO_SNAPSHOT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct SourceFile {
    pub path: String,
    pub src: SourceBytes,
    pub lines: OnceLock<Vec<u32>>,
    pub from_disk: bool,
    hash: OnceLock<u128>,
}

impl SourceFile {
    pub fn new(path: String, src: SourceBytes) -> Self {
        Self::with_from_disk(path, src, false)
    }

    fn with_from_disk(path: String, src: SourceBytes, from_disk: bool) -> Self {
        Self { path, src, lines: OnceLock::new(), from_disk, hash: OnceLock::new() }
    }

    /// A source snapshot is immutable, including its path identity. Shared
    /// schema readers hash it once, outside their dependency-recording lock.
    pub fn hash(&self) -> u128 {
        *self.hash.get_or_init(|| crate::crate_image::file_hash(&self.path, &self.src))
    }

    /// Two module paths can share a registry entry. Outside the anchors
    /// the exact spelling remains part of each image's input hash.
    pub(crate) fn hash_for(&self, path: &str) -> u128 {
        if self.path == path { self.hash() } else { crate::crate_image::file_hash(path, &self.src) }
    }

    pub fn line_col(&self, pos: u32) -> (usize, usize) {
        line_col(&self.src, self.lines.get_or_init(|| line_starts(&self.src)), pos)
    }

    /// Proc-macro columns count characters and are 1-based in relax-lex.
    pub fn token_span(&self, span: SourceSpan) -> crate::pm_tokens::Span {
        let lc = |pos: u32| {
            let (line, _) = self.line_col(pos);
            let lo = self.lines.get().unwrap()[line - 1] as usize;
            let hi = (pos as usize).min(self.src.len());
            let column = self.src[lo..hi].iter().filter(|b| **b & 0xc0 != 0x80).count() + 1;
            crate::pm_tokens::LineColumn { line, column }
        };
        crate::pm_tokens::Span { file: span.file, lo: span.lo, hi: span.hi, start: lc(span.lo), end: lc(span.hi) }
    }
}

struct Entry {
    path: String,
    state: Mutex<EntryState>,
}

#[derive(Default)]
struct EntryState {
    source: Option<Arc<SourceFile>>,
    snapshot: Option<SourceBytes>,
    from_disk: bool,
}

impl Entry {
    fn new(path: &str, snapshot: Option<SourceBytes>) -> Arc<Self> {
        Arc::new(Self { path: path.into(), state: Mutex::new(EntryState { snapshot, ..Default::default() }) })
    }
    fn state(&self) -> relax_session::sync::MutexGuard<'_, EntryState> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }
}

struct Registry {
    /// by `key`: one identity per file however its path is spelled
    paths: MemoMap<String, u32>,
    /// Keep the common case's chunk directory small. The second directory covers the
    /// rest of the u32 ID space and is allocated only when the first one fills.
    entries: AppendVec<Arc<Entry>>,
    more_entries: OnceLock<AppendVec<Arc<Entry>>>,
    /// Image-local source IDs can be sparse; preserve them without allocating their gaps.
    imported: OnceLock<MemoMap<u32, Arc<Entry>>>,
    first: u32,
    /// Texts of files as the running program has them, asked before the disk.
    pinned: OnceLock<Pinned>,
    /// Serializes ID assignment and publication across both indexes.
    insert: Mutex<()>,
}

type Pinned = Box<dyn Fn(&str) -> Result<Option<Arc<[u8]>>, String> + Send + Sync>;

const FIRST_ENTRIES: usize = 1 << 16;

impl Default for Registry {
    fn default() -> Self {
        Self {
            paths: MemoMap::with_bits(12),
            entries: AppendVec::with_capacity(FIRST_ENTRIES),
            more_entries: OnceLock::new(),
            imported: OnceLock::new(),
            pinned: OnceLock::new(),
            first: 1,
            insert: Mutex::new(()),
        }
    }
}

/// A path's key in the registry: the VFS's one spelling (separators, the drive letter's case,
/// `..`), as an include! names its file (builtins::include_path). A watcher's or a module's own
/// spelling of the same file on Windows (`C:\..\app/src\lib.rs`) is the same source, so an edit's
/// overlay is the snapshot an include of it reads, not a second one beside the load's.
fn key(path: &str) -> String {
    crate::vfs::normalize_path(path)
}

/// Shared by Program and parsing workers. Snapshots are immutable for the entire load, with one
/// exception: once a file's image is mapped (`map_authored`), the file's bytes are the image's and
/// its read-snapshot entry is released, so an include!/include_str! of that same module file from
/// a later lazy expansion reads the disk again.
#[derive(Default)]
pub struct SourceRegistry {
    identities: Arc<Registry>,
    overrides: crate::fxhash::HashMap<u32, Arc<Entry>>,
    /// The threads loading the pinned generation through this handle. An overlay has its own.
    replaying: Mutex<Vec<std::thread::ThreadId>>,
}

/// While it lives, the includes its thread expands through `SourceRegistry::replay`'s handle
/// read the pinned texts. A parse of an edit has another handle, or runs after it: it reads
/// the files as they are.
#[must_use]
pub struct Replaying<'a> {
    sources: &'a SourceRegistry,
    _thread: std::marker::PhantomData<*mut ()>,
}

impl Drop for Replaying<'_> {
    fn drop(&mut self) {
        let mut threads = self.sources.replaying.lock().unwrap_or_else(|e| e.into_inner());
        let me = std::thread::current().id();
        if let Some(i) = threads.iter().position(|t| *t == me) { threads.swap_remove(i); }
    }
}

impl SourceRegistry {
    pub fn overridden_paths(&self) -> Vec<String> {
        self.overrides.values().map(|entry| entry.path.clone()).collect()
    }

    /// Owned authored snapshots, including discovery-only inputs; counted once per registry.
    pub fn heap_bytes(&self) -> u64 {
        let r = &self.identities;
        let bytes = |id, e: &Arc<Entry>| {
            let e = self.overrides.get(&id).unwrap_or(e);
            let st = e.state();
            let owned = |b: &SourceBytes| if let SourceBytes::Shared(src) = b { src.len() } else { 0 };
            let source = st.source.as_ref();
            let bytes = match &st.snapshot {
                Some(snapshot) => owned(snapshot),
                None => source.map_or(0, |s| owned(&s.src)),
            };
            (bytes + source.map_or(0, |s| s.lines.get().map_or(0, |lines| lines.capacity() * 4)) + e.path.capacity()) as u64
        };
        // A second directory can only exist once the first is full.
        let more = r.more_entries.get();
        let dense = r.entries.iter().chain(more.into_iter().flat_map(|entries| entries.iter()));
        dense.enumerate().map(|(i, e)| bytes(r.first + i as u32, e)).sum::<u64>()
            + r.imported.get().map_or(0, |imports| imports.snapshot().iter().map(|(&id, e)| bytes(id, e)).sum())
    }

    /// A candidate version keeps stable IDs for existing paths while owning its
    /// replacement snapshots. Publishing or rejecting it cannot alter an old parse.
    pub fn overlay(&self, path: &str, src: Arc<[u8]>) -> Self {
        let id = self.source_id(path);
        let mut overrides = self.overrides.clone();
        let entry = Entry::new(path, Some(src.into()));
        overrides.insert(id, entry);
        Self { identities: self.identities.clone(), overrides, replaying: Default::default() }
    }
    /// Reserve a stable, 1-based ID, including for sources whose module is not loaded yet.
    /// Reading the snapshot is deferred until `get`, or supplied explicitly by `register`.
    pub fn source_id(&self, path: &str) -> u32 {
        let k = key(path);
        let r = &self.identities;
        if let Some(id) = r.paths.get(&k) { return id; }
        let _insert = r.insert.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = r.paths.get(&k) { return id; }
        let len = r.entries.len() + r.more_entries.get().map_or(0, AppendVec::len);
        let id = u32::try_from(len).ok().and_then(|n| r.first.checked_add(n)).expect("source ID overflow");
        let entries = if len < FIRST_ENTRIES {
            &r.entries
        } else {
            r.more_entries.get_or_init(|| AppendVec::with_capacity(u32::MAX as usize - FIRST_ENTRIES))
        };
        entries.push(Entry::new(path, None));
        r.paths.insert(k, id);
        id
    }

    pub fn find(&self, path: &str) -> Option<u32> {
        self.identities.paths.get(&key(path))
    }

    fn entry(&self, id: u32) -> Result<Arc<Entry>, String> {
        if let Some(entry) = self.overrides.get(&id) { return Ok(entry.clone()); }
        let r = &self.identities;
        let entry = if let Some(index) = id.checked_sub(r.first) {
            let index = index as usize;
            if index < FIRST_ENTRIES {
                (index < r.entries.len()).then(|| r.entries[index].clone())
            } else {
                let i = index - FIRST_ENTRIES;
                r.more_entries.get().and_then(|entries| (i < entries.len()).then(|| entries[i].clone()))
            }
        } else {
            r.imported.get().and_then(|imports| imports.get(&id))
        };
        entry.ok_or_else(|| format!("unregistered source ID {id}"))
    }

    /// A certified image's snapshot under its recorded ID: true if `path` already has `id`
    /// (its bytes are not compared: the image is certified), or if `id` is free in the
    /// image-local range and is taken now.
    pub fn adopt_mapped(&self, id: u32, path: &str, src: &'static [u8]) -> bool {
        let k = key(path);
        let r = &self.identities;
        if let Some(have) = r.paths.get(&k) { return have == id; }
        let _insert = r.insert.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(have) = r.paths.get(&k) { return have == id; }
        if id == 0 || id >= r.first { return false; }
        let imports = r.imported.get_or_init(|| MemoMap::with_bits(12));
        if imports.contains_key(&id) { return false; }
        imports.insert(id, Entry::new(path, Some(SourceBytes::Mapped(src))));
        r.paths.insert(k, id);
        true
    }

    /// Restore image-local identities without visiting or rewriting every token origin.
    /// Only the supplied sparse IDs exist; new sources receive IDs above that range.
    pub fn from_mapped(snapshots: impl IntoIterator<Item = (u32, String, &'static [u8])>) -> Option<Self> {
        let mut r = Registry::default();
        for (id, path, src) in snapshots {
            let k = key(&path);
            let imports = r.imported.get_or_init(|| MemoMap::with_bits(12));
            if id == 0 || imports.contains_key(&id) || r.paths.contains_key(&k) { return None; }
            r.first = r.first.max(id.checked_add(1)?);
            r.paths.insert(k, id);
            imports.insert(id, Entry::new(&path, Some(SourceBytes::Mapped(src))));
        }
        Some(Self { identities: Arc::new(r), overrides: Default::default(), replaying: Default::default() })
    }

    /// Publish an in-memory/VFS snapshot before parsing. A load never silently changes it.
    pub fn register(&self, path: &str, src: Arc<[u8]>) -> Result<u32, String> {
        let _mem = crate::memstat::tag(crate::memstat::Tag::Source);
        let id = self.source_id(path);
        let entry = self.entry(id)?;
        let mut st = entry.state();
        let saved = st.snapshot.get_or_insert_with(|| SourceBytes::Shared(src.clone()));
        if **saved != *src { return Err(format!("source snapshot changed during load: {path}")); }
        Ok(id)
    }

    /// Sources not registered yet read as `pinned` says, whatever a save left on disk. Once per registry.
    pub fn pin(&self, pinned: impl Fn(&str) -> Result<Option<Arc<[u8]>>, String> + Send + Sync + 'static) -> bool {
        self.identities.pinned.set(Box::new(pinned)).is_ok()
    }

    /// Load the pinned generation on this thread: see [`Replaying`].
    pub fn replay(&self) -> Replaying<'_> {
        self.replaying.lock().unwrap_or_else(|e| e.into_inner()).push(std::thread::current().id());
        Replaying { sources: self, _thread: std::marker::PhantomData }
    }

    /// Whether this thread is currently replaying the pinned generation.
    pub(crate) fn is_replaying(&self) -> bool {
        let me = std::thread::current().id();
        self.replaying.lock().unwrap_or_else(|e| e.into_inner()).contains(&me)
    }

    /// The pinned text of an included file, for a thread that replays the generation.
    pub(crate) fn replayed(&self, path: &str) -> Result<Option<Arc<[u8]>>, String> {
        let Some(pinned) = self.identities.pinned.get() else { return Ok(None) };
        if !self.is_replaying() { return Ok(None); }
        pinned(path)
    }

    /// Restore an immutable snapshot from a pinned image. Diagnostics and macro consumers
    /// materialize its shared bytes and line index only when they actually request it.
    pub fn register_mapped(&self, path: &str, src: &'static [u8]) -> Result<u32, String> {
        let id = self.source_id(path);
        let entry = self.entry(id)?;
        let mut st = entry.state();
        let saved = st.snapshot.get_or_insert(SourceBytes::Mapped(src));
        if **saved != *src {
            return Err(format!("source snapshot changed during load: {path}"));
        }
        Ok(id)
    }

    pub fn get(&self, id: u32) -> Result<Arc<SourceFile>, String> {
        let _mem = crate::memstat::tag(crate::memstat::Tag::Source);
        let entry = self.entry(id)?;
        let mut st = entry.state();
        if let Some(source) = &st.source { return Ok(source.clone()); }
        let src = match &st.snapshot {
            Some(src) => src.clone(),
            None => {
                let pinned = self.identities.pinned.get().map_or(Ok(None), |pinned| pinned(&entry.path))?;
                let (read, direct) = match pinned {
                    Some(src) => (src, false),
                    None => crate::vfs::read_shared_with_origin(&entry.path).map_err(|e| format!("{}: {e}", entry.path))?,
                };
                st.from_disk = direct;
                st.snapshot.insert(SourceBytes::Shared(read)).clone()
            }
        };
        let source = Arc::new(SourceFile::with_from_disk(entry.path.clone(), src, st.from_disk));
        st.source = Some(source.clone());
        Ok(source)
    }

    /// Checks an existing disk snapshot for this exact path without loading a reserved source.
    pub fn is_disk_snapshot(&self, path: &str, authored: &[u8]) -> bool {
        let Some(id) = self.find(path) else { return false };
        let Ok(entry) = self.entry(id) else { return false };
        if entry.path != path { return false; }
        let st = entry.state();
        st.from_disk && st.snapshot.as_ref().is_some_and(|snap| &**snap == authored)
    }

    /// Register a snapshot from any `SourceBytes` variant without forcing a copy.
    pub fn register_bytes(&self, path: &str, bytes: SourceBytes) -> Result<u32, String> {
        let id = self.source_id(path);
        let entry = self.entry(id)?;
        let mut st = entry.state();
        let saved = st.snapshot.get_or_insert_with(|| bytes.clone());
        if **saved != *bytes {
            return Err(format!("source snapshot changed during load: {path}"));
        }
        Ok(id)
    }

    /// The one switch from owned to mapped/shared authored bytes: `path`'s file image is now mapped
    /// and its authored source is `src`. The registry entry (and its cached SourceFile) drops
    /// the owned bytes after they are shown identical; otherwise it stays owned and is counted.
    /// Holders of an earlier `Arc<SourceFile>` keep that file's bytes only while they hold it.
    /// Returns true when the entry's authored bytes are now (or already were) backed by `src`:
    /// only then may the caller release the file's read snapshot.
    #[cfg(test)]
    pub fn map_authored(&self, path: &str, src: &'static [u8]) -> bool {
        self.map_authored_bytes(path, SourceBytes::Mapped(src))
    }

    pub fn map_authored_bytes(&self, path: &str, replacement: SourceBytes) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(id) = self.find(path) else { MAPPED_SOURCE_NOT_FOUND.fetch_add(1, Relaxed); return false };
        let Ok(entry) = self.entry(id) else { MAPPED_SOURCE_NOT_FOUND.fetch_add(1, Relaxed); return false };
        let mut st = entry.state();
        match &st.snapshot {
            Some(SourceBytes::Shared(owned)) if **owned == *replacement => {
                st.snapshot = Some(replacement);
                st.source = None;
                MAPPED_SOURCES.fetch_add(1, Relaxed);
                true
            }
            Some(SourceBytes::Shared(_)) => {
                MAPPED_SOURCE_MISMATCH.fetch_add(1, Relaxed);
                if std::env::var_os("RELAX_LAZY_VERIFY").is_some() { panic!("mapped source differs from the registry's bytes: {path}"); }
                false
            }
            Some(_) => true,
            None => { MAPPED_SOURCE_NO_SNAPSHOT.fetch_add(1, Relaxed); false }
        }
    }
}

pub enum SourceRef<'a> {
    Current { path: &'a str, src: &'a [u8], lines: &'a OnceLock<Vec<u32>> },
    Registered(Arc<SourceFile>),
}

impl SourceRef<'_> {
    pub fn path(&self) -> &str { match self { Self::Current { path, .. } => path, Self::Registered(s) => &s.path } }
    pub fn bytes(&self) -> &[u8] { match self { Self::Current { src, .. } => src, Self::Registered(s) => &s.src } }
    pub fn line_col(&self, pos: u32) -> (usize, usize) {
        match self {
            Self::Current { src, lines, .. } => line_col(src, lines.get_or_init(|| line_starts(src)), pos),
            Self::Registered(s) => s.line_col(pos),
        }
    }
}

pub struct SourceLocation<'a> {
    pub source: SourceRef<'a>,
    pub span: SourceSpan,
}

impl SourceLocation<'_> {
    pub fn diagnostic(&self, phase: &'static str, msg: String) -> crate::diag::Diagnostic {
        let (l, c) = self.source.line_col(self.span.lo);
        let (el, ec) = self.source.line_col(self.span.hi);
        // (an error rustc words without a code is marked so in its line, not in its message)
        let msg = match msg.strip_prefix(crate::diagnostics::UNCODED_PREFIX) { Some(m) => m.to_string(), None => msg };
        let mut d = crate::diag::Diagnostic::new(phase, self.source.path(), l as u32, c as u32, msg);
        d.end_line = el as u32;
        d.end_col = ec as u32;
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_registry_concurrent_lookup_and_insert() {
        let image_id = u32::MAX - 3;
        let sources = SourceRegistry::from_mapped([(image_id, "/image.rs".into(), &b"image"[..])]).unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let workers = ["/one.rs", "/two.rs"].map(|path| {
                let (sources, start) = (&sources, &start);
                scope.spawn(move || {
                    let _z = crate::zone_alloc::compiler_thread();
                    start.wait();
                    let common = sources.source_id("/common.rs");
                    assert_eq!(sources.find("/common.rs"), Some(common));
                    assert_eq!(sources.entry(common).unwrap().path, "/common.rs");
                    assert!(sources.adopt_mapped(1, "/early.rs", b"early"));
                    assert_eq!(&*sources.get(1).unwrap().src, b"early");
                    let id = sources.source_id(path);
                    assert_eq!(sources.entry(id).unwrap().path, path);
                    (common, id)
                })
            });
            let [(a, one), (b, two)] = workers.map(|worker| worker.join().unwrap());
            assert_eq!(a, b);
            let mut ids = [a, one, two];
            ids.sort_unstable();
            assert_eq!(ids, [image_id + 1, image_id + 2, u32::MAX]);
        });
        assert!(sources.entry(0).is_err());
        assert!(sources.entry(image_id - 1).is_err());
        assert!(!sources.adopt_mapped(1, "/conflict.rs", b"conflict"));
        assert_eq!(sources.find("/conflict.rs"), None);
        // Every published identity remains readable while another writer owns the insertion lock.
        let _insert = sources.identities.insert.lock().unwrap();
        assert_eq!(sources.find("/early.rs"), Some(1));
        assert_eq!(sources.source_id("/image.rs"), image_id);
        assert_eq!(sources.entry(image_id).unwrap().path, "/image.rs");
        assert!(sources.entry(u32::MAX).is_ok());
    }

    #[test]
    fn source_file_from_disk_and_is_disk_snapshot_reject_non_disk_origins() {
        let path = std::env::temp_dir().join(format!("relax-source-origin-{}.rs", std::process::id()));
        let path = crate::vfs::normalize_path(&path.to_string_lossy());
        std::fs::write(&path, b"disk").unwrap();
        let disk = SourceRegistry::default();
        let id = disk.source_id(&path);
        assert!(!disk.is_disk_snapshot(&path, b"disk"), "reservation performed a read");
        assert!(disk.get(id).unwrap().from_disk);
        assert!(disk.is_disk_snapshot(&path, b"disk"));
        assert!(!disk.is_disk_snapshot(&path, b"edit"));
        assert!(!disk.is_disk_snapshot(&format!("{path}/."), b"disk"));
        assert!(disk.map_authored(&path, b"disk"));
        assert!(disk.get(id).unwrap().from_disk && disk.is_disk_snapshot(&path, b"disk"));
        let check = |r: &SourceRegistry| {
            let file = r.get(r.find(&path).unwrap()).unwrap();
            assert_eq!(&*file.src, b"edit");
            assert!(!file.from_disk && !r.is_disk_snapshot(&path, b"edit"));
        };
        check(&disk.overlay(&path, Arc::from(&b"edit"[..])));
        let r = SourceRegistry::default();
        r.register(&path, Arc::from(&b"edit"[..])).unwrap();
        assert!(r.overridden_paths().is_empty());
        check(&r);
        let r = SourceRegistry::default();
        r.register_mapped(&path, b"edit").unwrap();
        check(&r);
        let r = SourceRegistry::default();
        r.register_bytes(&path, SourceBytes::Mapped(b"edit")).unwrap();
        check(&r);
        let r = SourceRegistry::from_mapped([(2, path.clone(), &b"edit"[..])]).unwrap();
        check(&r);
        let r = SourceRegistry::from_mapped([(2, String::from("other.rs"), &b"other"[..])]).unwrap();
        assert!(r.adopt_mapped(1, &path, b"edit"));
        check(&r);
        let r = SourceRegistry::default();
        r.source_id(&path);
        crate::vfs::hold_read(&path, Some(Arc::from(&b"edit"[..])));
        check(&r);
        crate::vfs::release_read(Some(&path));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn only_a_replaying_thread_reads_pinned_includes_and_no_overlay_does() {
        let sources = SourceRegistry::default();
        assert!(sources.pin(|path| Ok((path == "/fake/note.txt").then(|| Arc::from(&b"old"[..])))));
        let old = |sources: &SourceRegistry| sources.replayed("/fake/note.txt").unwrap().is_some();
        assert!(!old(&sources));
        let outer = sources.replay();
        drop(sources.replay());
        assert!(old(&sources), "a nested load ends alone");
        assert_eq!(sources.replayed("/fake/other.txt"), Ok(None));
        assert!(!old(&sources.overlay("/fake/lib.rs", Arc::from(&b"edit"[..]))));
        assert!(!std::thread::scope(|s| s.spawn(|| old(&sources)).join().unwrap()));
        drop(outer);
        assert!(!old(&sources));
    }

    #[test]
    fn registry_ids_are_stable_across_workers_and_snapshots_are_immutable() {
        let sources = SourceRegistry::default();
        let id = sources.source_id("/fake/source.rs");
        assert_eq!(id, 1);
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8).map(|_| scope.spawn(|| { let _z = crate::zone_alloc::compiler_thread();
                sources.register("/fake/source.rs", Arc::from("é value\n".as_bytes())).unwrap()
            })).collect();
            for job in jobs { assert_eq!(job.join().unwrap(), id); }
        });
        assert!(sources.register("/fake/source.rs", Arc::from(&b"different"[..])).is_err());
        let source = sources.get(id).unwrap();
        assert_eq!(source.line_col(3), (1, 4));
        assert_eq!(source.token_span(SourceSpan { file: id, lo: 3, hi: 8 }).start.column, 3);
        let edit = sources.overlay("/fake/source.rs", Arc::from(&b"new text"[..]));
        assert_eq!(edit.source_id("/fake/source.rs"), id);
        let imported = edit.source_id("/fake/new_import.rs");
        assert_eq!(sources.source_id("/fake/new_import.rs"), imported);
        assert_eq!(&*edit.get(id).unwrap().src, b"new text");
        assert_eq!(&*sources.get(id).unwrap().src, "é value\n".as_bytes());
        assert_eq!(source.hash(), crate::crate_image::file_hash(&source.path, &source.src));
        assert_ne!(edit.get(id).unwrap().hash(), source.hash());
        assert_eq!(std::mem::size_of::<TokenOrigin>(), 20);
        // one identity per file however a Windows path spells it (separators mixed, the drive
        // letter's case): a save's overlay under the watcher's spelling is the snapshot an
        // include! of the VFS's spelling reads, not the load's old one
        let inc = sources.source_id("C:\\fake\\app/src\\inc.rs");
        assert_eq!(sources.source_id("c:/fake/app/src/inc.rs"), inc, "the same file under the VFS's spelling");
        assert_eq!(sources.find("c:\\fake\\app\\src\\inc.rs"), Some(inc));
        sources.register("c:/fake/app/src/inc.rs", Arc::from(&b"old"[..])).unwrap();
        let saved = sources.overlay("C:\\fake\\app/src\\inc.rs", Arc::from(&b"new"[..]));
        assert_eq!(saved.register("c:/fake/app/src/inc.rs", Arc::from(&b"new"[..])), Ok(inc), "an include of the saved file reads the save");
        assert!(sources.register("c:/fake/app/src/inc.rs", Arc::from(&b"new"[..])).is_err(), "the load's own snapshot stays as it was");
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&MAPPED_SOURCE_MISMATCH, std::sync::atomic::AtomicU64::new(0));
    reset(&MAPPED_SOURCES, std::sync::atomic::AtomicU64::new(0));
    reset(&MAPPED_SOURCE_NOT_FOUND, std::sync::atomic::AtomicU64::new(0));
    reset(&MAPPED_SOURCE_NO_SNAPSHOT, std::sync::atomic::AtomicU64::new(0));
}

#[cfg(test)]
mod line_tests {
    /// The word-at-a-time scan finds the newlines a byte-at-a-time one finds, at every alignment,
    /// beside bytes one bit from a newline and bytes with the high bit set.
    #[test]
    fn line_starts_match_a_byte_scan() {
        let bytes = [b'\n', 0x0b, 0x08, 0x02, 0x1a, 0x2a, 0x8a, 0x00, 0xff, 0x80, b'a'];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for len in 0..200usize {
            for newlines in [1, 3, 11] {
                let src: Vec<u8> = (0..len).map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    // the first `newlines` of the table, newline first: sparse to dense
                    if seed % 11 < newlines { b'\n' } else { bytes[(seed >> 32) as usize % bytes.len()] }
                }).collect();
                let mut want = vec![0u32];
                want.extend(src.iter().enumerate().filter(|(_, c)| **c == b'\n').map(|(i, _)| i as u32 + 1));
                assert_eq!(super::line_starts(&src), want, "{src:?}");
            }
        }
        assert_eq!(super::line_starts(&[b'\n'; 17]), (0..=17).collect::<Vec<u32>>());
    }
}
