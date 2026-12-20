//! Base content providers: the empty workspace and an in-memory one with
//! access counters (tests, small embedded bases).
use super::cow_fs::{errno::EIO, BaseContentProvider};
use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::ota::Sha256;

/// A provider with no files: the empty workspace.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyBaseProvider;

impl BaseContentProvider for EmptyBaseProvider {
    fn identity_hash(&self) -> [u8; 32] {
        Sha256::digest(b"makepad.empty-base")
    }
    fn read_range(&mut self, _base_id: u32, _offset: u64, _buf: &mut [u8]) -> Result<usize, i32> {
        Err(EIO)
    }
    fn sha256(&mut self, _base_id: u32) -> Result<[u8; 32], i32> {
        Err(EIO)
    }
}

/// Per-file read and hash counters of an [`InMemoryBaseProvider`], shared so
/// they stay visible after the provider moved into a `CowOverlayFs`.
#[derive(Debug, Default)]
pub struct BaseProviderStats {
    reads: Vec<AtomicU64>,
    hashes: Vec<AtomicU64>,
    total_reads: AtomicU64,
    total_hashes: AtomicU64,
}

impl BaseProviderStats {
    fn get(list: &[AtomicU64], base_id: u32) -> u64 {
        list.get(base_id as usize).map_or(0, |c| c.load(Ordering::Relaxed))
    }
    pub fn read_count(&self, base_id: u32) -> u64 {
        Self::get(&self.reads, base_id)
    }
    pub fn hash_count(&self, base_id: u32) -> u64 {
        Self::get(&self.hashes, base_id)
    }
    pub fn total_reads(&self) -> u64 {
        self.total_reads.load(Ordering::Relaxed)
    }
    pub fn total_hashes(&self) -> u64 {
        self.total_hashes.load(Ordering::Relaxed)
    }
}

/// Base file bodies held in memory (`base_id` = index), with access counters.
pub struct InMemoryBaseProvider {
    files: Vec<Vec<u8>>,
    max_chunk: usize,
    stats: Arc<BaseProviderStats>,
    identity: [u8; 32],
    /// The caller vouched for `identity` (`with_identity`).
    durable: bool,
}

/// Hands every [`InMemoryBaseProvider::new`] its own identity.
static NEXT_IN_MEMORY_BASE: AtomicU64 = AtomicU64::new(0);

impl InMemoryBaseProvider {
    /// A provider with a fresh identity (a process-wide counter, hashed): no
    /// two `new` providers share one, and no body is hashed up front. That
    /// identity means nothing outside this process, so a workspace over it
    /// has no `snapshot_digest()` (only `process_local_digest()`).
    pub fn new(files: Vec<Vec<u8>>) -> Self {
        let mut h = Sha256::new();
        h.update(b"makepad.in-memory-base");
        h.update(&NEXT_IN_MEMORY_BASE.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        Self { durable: false, ..Self::with_identity(files, h.finalize()) }
    }
    /// A provider whose identity the caller vouches for (the content
    /// store's snapshot id of `files`, say).
    pub fn with_identity(files: Vec<Vec<u8>>, identity: [u8; 32]) -> Self {
        let counters = || files.iter().map(|_| AtomicU64::new(0)).collect();
        let stats = BaseProviderStats { reads: counters(), hashes: counters(), ..BaseProviderStats::default() };
        Self { files, max_chunk: usize::MAX, stats: Arc::new(stats), identity, durable: true }
    }
    /// Serves at most `max_chunk` bytes per `read_range`, like a chunked host cache.
    pub fn with_max_chunk(mut self, max_chunk: usize) -> Self {
        self.max_chunk = max_chunk.max(1);
        self
    }
    pub fn stats(&self) -> Arc<BaseProviderStats> {
        self.stats.clone()
    }
    pub fn read_count(&self, base_id: u32) -> u64 {
        self.stats.read_count(base_id)
    }
    pub fn hash_count(&self, base_id: u32) -> u64 {
        self.stats.hash_count(base_id)
    }
}

impl BaseContentProvider for InMemoryBaseProvider {
    fn identity_hash(&self) -> [u8; 32] {
        self.identity
    }
    fn has_durable_identity(&self) -> bool {
        self.durable
    }
    fn read_range(&mut self, base_id: u32, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let file = self.files.get(base_id as usize).ok_or(EIO)?;
        self.stats.reads.get(base_id as usize).map(|c| c.fetch_add(1, Ordering::Relaxed));
        self.stats.total_reads.fetch_add(1, Ordering::Relaxed);
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(file.len());
        let n = buf.len().min(file.len() - start).min(self.max_chunk);
        buf[..n].copy_from_slice(&file[start..start + n]);
        Ok(n)
    }
    fn sha256(&mut self, base_id: u32) -> Result<[u8; 32], i32> {
        let file = self.files.get(base_id as usize).ok_or(EIO)?;
        self.stats.hashes.get(base_id as usize).map(|c| c.fetch_add(1, Ordering::Relaxed));
        self.stats.total_hashes.fetch_add(1, Ordering::Relaxed);
        Ok(Sha256::digest(file))
    }
}
