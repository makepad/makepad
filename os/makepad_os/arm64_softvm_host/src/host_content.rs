//! Base file bodies on demand: symlink-safe host reads behind a byte-capped
//! LRU chunk cache.
//!
//! Every host read re-checks the path it opens. Each directory on the way
//! from the scan root is opened with `O_DIRECTORY | O_NOFOLLOW` inside the
//! one before it (on Linux through `/proc/self/fd/<parent>`, see
//! [`anchored`]) and held open while the walk goes on, and each must be the
//! very directory the scan recorded (its `(dev, ino)`); the file itself is
//! opened with `O_NOFOLLOW` inside the last of them (and `O_NONBLOCK`, so a
//! FIFO swapped in cannot block the open); and the
//! opened descriptor's `fstat` must name the very regular file the scan
//! recorded: the same `(dev, ino)`, length, mtime and ctime, before and after
//! the read. A host file that was replaced, redirected or edited since the
//! scan reads as `EIO` (an edit that restores the mtime still moves the
//! ctime): the base is immutable, and a host symlink can never take a read
//! outside the workspace.
//!
//! Bodies are cached in [`CACHE_CHUNK_BYTES`] chunks keyed by `(base_id,
//! chunk)`. The cache never holds more than its byte cap, counting each
//! chunk's bytes plus [`CACHE_CHUNK_OVERHEAD`] for its map entries: before a
//! chunk goes in, the least recently used chunks are evicted until it fits,
//! and a chunk larger than the cap is not cached at all. `sha256` streams the
//! file in bounded pieces past the cache, so hashing never evicts what reads
//! use.
use crate::host_base_fs::join_rel;
use makepad_os_arm64_softvm::dev::cow_fs::{errno::EIO, valid_name};
use makepad_os_arm64_softvm::BaseContentProvider;
use makepad_os_core::ota::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The unit the cache holds and a miss reads.
pub const CACHE_CHUNK_BYTES: usize = 64 * 1024;
/// What one cached chunk costs beyond its bytes: its entries in the chunk
/// map and the use order, counted against the cache cap.
pub const CACHE_CHUNK_OVERHEAD: usize = 128;

/// A host directory's identity, `(dev, ino)`.
pub(crate) type DirId = (u64, u64);
/// The directories a scan recorded, per root: path relative to the root
/// (`""` for the root itself) -> identity.
pub(crate) type DirIds = Vec<HashMap<Box<str>, DirId>>;

pub(crate) fn dir_id(meta: &Metadata) -> DirId {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

/// What a base file was at scan time; a host read must find exactly this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileId {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: (i64, u32),
    /// Status change time: an in-place edit that restores the mtime (and
    /// the length) still moves it.
    pub ctime: (i64, u32),
}

impl FileId {
    pub(crate) fn of(meta: &Metadata) -> FileId {
        let (dev, ino) = dir_id(meta);
        #[cfg(unix)]
        let ctime = {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec().clamp(0, 999_999_999) as u32)
        };
        #[cfg(not(unix))]
        let ctime = (0, 0);
        FileId { dev, ino, len: meta.len(), mtime: crate::host_base_fs::mtime_of(meta), ctime }
    }
}

/// A base file on the host: a path relative to one of the scan's roots.
pub(crate) struct HostFile {
    pub root: usize,
    pub rel: Box<str>,
    pub id: FileId,
}

/// Where a base id's body comes from.
pub(crate) enum BodySource {
    Host(HostFile),
    /// Synthesized at scan time (the sanitized `.git/config`).
    Virtual(Arc<[u8]>),
}

/// Read and cache counters, shared so they stay visible after the provider
/// moved into a `CowOverlayFs`.
#[derive(Debug, Default)]
pub struct HostCacheStats {
    read_range_calls: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    host_reads: AtomicU64,
    host_bytes: AtomicU64,
    hashes: AtomicU64,
    evictions: AtomicU64,
    cached_bytes: AtomicU64,
    refused: AtomicU64,
}

fn bump(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::Relaxed);
}

impl HostCacheStats {
    /// Host file body reads: chunk loads and `sha256` streams.
    pub fn read_calls(&self) -> u64 {
        self.host_reads.load(Ordering::Relaxed)
    }
    /// Bytes read from host file bodies.
    pub fn bytes_read(&self) -> u64 {
        self.host_bytes.load(Ordering::Relaxed)
    }
    pub fn read_range_calls(&self) -> u64 {
        self.read_range_calls.load(Ordering::Relaxed)
    }
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn hashes(&self) -> u64 {
        self.hashes.load(Ordering::Relaxed)
    }
    pub fn evictions(&self) -> u64 {
        self.evictions.load(Ordering::Relaxed)
    }
    pub fn cached_bytes(&self) -> usize {
        self.cached_bytes.load(Ordering::Relaxed) as usize
    }
    /// Host reads refused: the file changed, vanished or sits behind a
    /// symlink since the scan.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

type ChunkKey = (u32, u64);

/// Least recently used chunks under a byte cap.
struct ChunkCache {
    cap: usize,
    used: usize,
    tick: u64,
    /// A `BTreeMap`, whose nodes go as its chunks go: no table outlives
    /// evictions beyond what the cap counts.
    chunks: BTreeMap<ChunkKey, (u64, Box<[u8]>)>,
    /// Last use -> chunk; the first entry is the least recently used.
    order: BTreeMap<u64, ChunkKey>,
}

impl ChunkCache {
    fn new(cap: usize) -> Self {
        Self { cap, used: 0, tick: 0, chunks: BTreeMap::new(), order: BTreeMap::new() }
    }

    /// Copies from the cached chunk at `within` into `dst` and marks it used.
    fn copy_out(&mut self, key: ChunkKey, within: usize, dst: &mut [u8]) -> Option<usize> {
        let (last_use, data) = self.chunks.get_mut(&key)?;
        self.order.remove(last_use);
        self.tick += 1;
        *last_use = self.tick;
        self.order.insert(self.tick, key);
        Some(copy_from(data, within, dst))
    }

    /// Caches `data` after evicting least recently used chunks until it fits.
    fn insert(&mut self, key: ChunkKey, data: Box<[u8]>, stats: &HostCacheStats) {
        let cost = data.len() + CACHE_CHUNK_OVERHEAD;
        if cost > self.cap || self.chunks.contains_key(&key) {
            return;
        }
        while self.used + cost > self.cap {
            let Some((_, victim)) = self.order.pop_first() else { break };
            if let Some((_, old)) = self.chunks.remove(&victim) {
                self.used -= old.len() + CACHE_CHUNK_OVERHEAD;
                bump(&stats.evictions, 1);
            }
        }
        self.used += cost;
        self.tick += 1;
        self.order.insert(self.tick, key);
        self.chunks.insert(key, (self.tick, data));
        stats.cached_bytes.store(self.used as u64, Ordering::Relaxed);
    }
}

fn copy_from(data: &[u8], within: usize, dst: &mut [u8]) -> usize {
    let src = data.get(within..).unwrap_or(&[]);
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    n
}

/// `O_NOFOLLOW | O_NONBLOCK`, plus `O_DIRECTORY` for `dir`, for this host.
/// Where a number is not known here, the identity checks alone keep reads
/// on the scanned file.
#[cfg(unix)]
fn open_flags(dir: bool) -> i32 {
    let pick = |nofollow_nonblock: i32, directory: i32| nofollow_nonblock | if dir { directory } else { 0 };
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    return pick(0x0100 | 0x0004, 0x0010_0000);
    #[cfg(any(target_os = "freebsd", target_os = "openbsd"))]
    return pick(0x0100 | 0x0004, 0x0002_0000);
    #[cfg(target_os = "netbsd")]
    return pick(0x0100 | 0x0004, 0x0020_0000);
    #[cfg(target_os = "dragonfly")]
    return pick(0x0100 | 0x0004, 0x0800_0000);
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "aarch64", target_arch = "arm", target_arch = "powerpc", target_arch = "powerpc64")
    ))]
    return pick(0o100000 | 0o4000, 0o40000);
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ))]
    return pick(0o400000 | 0o4000, 0o200000);
    #[allow(unreachable_code)]
    pick(0, 0)
}

fn open_with(path: &Path, dir: bool) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(open_flags(dir));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT, and FILE_FLAG_BACKUP_SEMANTICS so a
        // directory opens at all.
        options.custom_flags(0x0020_0000 | if dir { 0x0200_0000 } else { 0 });
    }
    options.open(path)
}

/// Opens `path` for reading without following a final symlink.
pub(crate) fn open_nofollow(path: &Path) -> io::Result<File> {
    open_with(path, false)
}

/// Opens the directory `path` without following a final symlink: a handle
/// that keeps naming the directory however its path changes.
pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    let handle = open_with(path, true)?;
    if !handle.metadata()?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a directory"));
    }
    Ok(handle)
}

/// The path to look up `dir`'s entries through. On Linux it is
/// `/proc/self/fd/<dir>`, so each lookup happens in exactly the directory the
/// handle holds, whatever its path names by then; where that is not
/// available it is `path`, and the callers' identity checks before and after
/// stand guard.
pub(crate) fn anchored(dir: &File, path: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        static PROC_FD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *PROC_FD.get_or_init(|| Path::new("/proc/self/fd").is_dir()) {
            return PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        }
    }
    let _ = dir;
    path.to_path_buf()
}

fn changed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("base file {what} since the scan"))
}

/// Checks an opened base file is still the regular file the scan recorded.
fn verify(handle: &File, file: &HostFile) -> io::Result<()> {
    let meta = handle.metadata()?;
    if !meta.is_file() || FileId::of(&meta) != file.id {
        return Err(changed("changed"));
    }
    Ok(())
}

/// Opens `file` under `roots`, never through a symlink: the root and every
/// directory on the way are opened as directories, each inside the one
/// before it ([`anchored`]), held, and must be the directories the scan
/// recorded; the file, opened inside the last, must be the one it recorded;
/// and once it is open, every one of those directories must still be at its
/// path.
fn open_verified(roots: &[PathBuf], dirs: &DirIds, file: &HostFile) -> io::Result<File> {
    let mut path = roots.get(file.root).ok_or_else(|| changed("has no root"))?.clone();
    let known = dirs.get(file.root).ok_or_else(|| changed("has no root"))?;
    let (name, ancestors) = file.rel.rsplit_once('/').map_or((&*file.rel, ""), |(dir, name)| (name, dir));
    let recorded = |rel: &str| known.get(rel).copied().ok_or_else(|| changed("moved"));
    let mut held = vec![(open_dir_nofollow(&path)?, path.clone(), recorded("")?)];
    let mut rel = String::new();
    for part in ancestors.split('/').filter(|p| !p.is_empty()) {
        if !valid_name(part) {
            return Err(changed("has an invalid path"));
        }
        let (parent, parent_path, _) = &held[held.len() - 1];
        let dir = open_dir_nofollow(&anchored(parent, parent_path).join(part))?;
        path.push(part);
        rel = join_rel(&rel, part);
        held.push((dir, path.clone(), recorded(&rel)?));
    }
    if !held.iter().all(|(dir, _, id)| dir.metadata().is_ok_and(|meta| dir_id(&meta) == *id)) {
        return Err(changed("moved"));
    }
    if !valid_name(name) {
        return Err(changed("has an invalid path"));
    }
    let handle = open_nofollow(&anchored(&held[held.len() - 1].0, &path).join(name))?;
    verify(&handle, file)?;
    if !held.iter().all(|(_, path, id)| fs::symlink_metadata(path).is_ok_and(|meta| dir_id(&meta) == *id)) {
        return Err(changed("moved"));
    }
    Ok(handle)
}

/// Reads exactly `buf.len()` bytes at `offset`.
fn read_exact_at(handle: &mut File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        handle.read_exact_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek, SeekFrom};
        handle.seek(SeekFrom::Start(offset))?;
        handle.read_exact(buf)
    }
}

/// Lazy, range-based bodies of a scanned workspace (see the module docs).
pub struct HostBaseContentProvider {
    roots: Vec<PathBuf>,
    dirs: DirIds,
    files: Vec<BodySource>,
    identity: [u8; 32],
    cache: ChunkCache,
    stats: Arc<HostCacheStats>,
}

impl HostBaseContentProvider {
    pub(crate) fn new(roots: Vec<PathBuf>, dirs: DirIds, files: Vec<BodySource>, identity: [u8; 32], cap: usize) -> Self {
        Self { roots, dirs, files, identity, cache: ChunkCache::new(cap), stats: Arc::default() }
    }

    pub fn stats(&self) -> Arc<HostCacheStats> {
        self.stats.clone()
    }
    pub fn cache_cap(&self) -> usize {
        self.cache.cap
    }
    pub fn cached_bytes(&self) -> usize {
        self.cache.used
    }
    pub fn evictions(&self) -> u64 {
        self.stats.evictions()
    }
    pub fn read_calls(&self) -> u64 {
        self.stats.read_calls()
    }
    /// Base files served (host and synthesized).
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    fn refuse(&self, _err: io::Error) -> i32 {
        bump(&self.stats.refused, 1);
        EIO
    }

    /// Loads chunk `index` of `file`: exactly the bytes the scan's length
    /// puts there, from a file that did not change during the read.
    fn load_chunk(&self, file: &HostFile, index: u64) -> io::Result<Box<[u8]>> {
        let start = index * CACHE_CHUNK_BYTES as u64;
        let len = (file.id.len - start).min(CACHE_CHUNK_BYTES as u64) as usize;
        let mut handle = open_verified(&self.roots, &self.dirs, file)?;
        let mut data = vec![0u8; len];
        read_exact_at(&mut handle, start, &mut data)?;
        verify(&handle, file)?;
        let stats = &self.stats;
        bump(&stats.host_reads, 1);
        bump(&stats.host_bytes, len as u64);
        Ok(data.into_boxed_slice())
    }
}

impl BaseContentProvider for HostBaseContentProvider {
    fn identity_hash(&self) -> [u8; 32] {
        self.identity
    }

    /// On Unix the identity hashes the scanned metadata (paths, sizes,
    /// mtimes and ctimes, host `(dev, ino)`, synthesized bytes): it names
    /// this tree beyond this process, and reads refuse any host file that no
    /// longer matches it, before or after the read. Elsewhere the host gives
    /// no inode or ctime to check, so the identity is not durable.
    fn has_durable_identity(&self) -> bool {
        cfg!(unix)
    }

    fn read_range(&mut self, base_id: u32, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        bump(&self.stats.read_range_calls, 1);
        let file = match self.files.get(base_id as usize).ok_or(EIO)? {
            BodySource::Virtual(bytes) => {
                let within = usize::try_from(offset).unwrap_or(usize::MAX);
                return Ok(copy_from(bytes, within, buf));
            }
            BodySource::Host(file) => file,
        };
        let mut done = 0;
        while done < buf.len() {
            let pos = offset.saturating_add(done as u64);
            if pos >= file.id.len {
                break;
            }
            let index = pos / CACHE_CHUNK_BYTES as u64;
            let within = (pos % CACHE_CHUNK_BYTES as u64) as usize;
            let key = (base_id, index);
            if let Some(n) = self.cache.copy_out(key, within, &mut buf[done..]) {
                bump(&self.stats.hits, 1);
                done += n;
                continue;
            }
            bump(&self.stats.misses, 1);
            let data = match self.load_chunk(file, index) {
                Ok(data) => data,
                // What was read stands; the next call reports the error.
                Err(_) if done > 0 => break,
                Err(err) => return Err(self.refuse(err)),
            };
            done += copy_from(&data, within, &mut buf[done..]);
            self.cache.insert(key, data, &self.stats);
        }
        Ok(done)
    }

    fn sha256(&mut self, base_id: u32) -> Result<[u8; 32], i32> {
        bump(&self.stats.hashes, 1);
        let file = match self.files.get(base_id as usize).ok_or(EIO)? {
            BodySource::Virtual(bytes) => return Ok(Sha256::digest(bytes)),
            BodySource::Host(file) => file,
        };
        let mut handle = open_verified(&self.roots, &self.dirs, file).map_err(|err| self.refuse(err))?;
        let mut hasher = Sha256::new();
        let mut piece = vec![0u8; CACHE_CHUNK_BYTES];
        let mut total = 0u64;
        loop {
            let n = match handle.read(&mut piece) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(EIO),
            };
            total += n as u64;
            if total > file.id.len {
                return Err(self.refuse(changed("grew")));
            }
            hasher.update(&piece[..n]);
        }
        bump(&self.stats.host_reads, 1);
        bump(&self.stats.host_bytes, total);
        if total != file.id.len || verify(&handle, file).is_err() {
            return Err(self.refuse(changed("changed while hashing")));
        }
        Ok(hasher.finalize())
    }
}
