//! Single-writer paged byte store. All I/O belongs on storage workers.
#![forbid(unsafe_code)]

mod blob_store;
mod btree;
mod cache;
mod checkpoint;
#[cfg(not(target_arch = "wasm32"))]
mod encryption;
pub mod fault_fs;
pub mod format;
pub mod fs;
mod profile;
mod tx;
mod verify;
mod wal;

pub use blob_store::{BlobId, BlobInfo, BlobLease, BlobPin};
pub use btree::{Cursor, Direction, PagedBTree, Row, prefix_successor};
pub use cache::ProfilePageBudget;
#[cfg(not(target_arch = "wasm32"))]
pub use encryption::{enable_encryption, ProfileEncryption};
pub use fault_fs::{Fault, FaultInjectingFs, Op};
pub use format::PAGE_SIZE;
pub use fs::{FsCaps, NamespaceDurability, PageFile, PosixFs, StdFs, StorageFs, MAX_REL_PATH_BYTES};
pub use profile::{Profile, ProfileConfig, StagedDb};
pub use tx::WriteTx;

use blob_store::BlobState;
use btree::Pages;
use cache::Cache;
use format::{check, valid, Meta, BLOCK};
use makepad_core_util::sha256::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex};
use wal::WalSegment;

pub type Page = [u8; PAGE_SIZE];
pub type PageId = u64;
pub type Uuid = [u8; 16];
pub type Result<T> = std::result::Result<T, StoreError>;
pub type ValidateHeader<'a> = dyn Fn(&AppMetaHeader, &ReadSnapshot) -> Result<()> + 'a;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Corrupt(&'static str),
    Invalid(&'static str),
    Overflow,
    Busy,
    Deleted,
    Fenced,
    /// The backend cannot provide the requested [Durability::Strict] barrier.
    StrictUnavailable,
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self { Self::Io(e) }
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Corrupt(why) => write!(f, "corrupt store: {why}"),
            Self::Invalid(why) => write!(f, "invalid request: {why}"),
            _ => write!(f, "{self:?}"),
        }
    }
}
impl std::error::Error for StoreError {}

/// Each commit requires an explicit crash-loss policy. Use [Self::Relaxed]
/// for reconstructible data. A revocation that must survive a crash requires
/// a successful [Self::Strict] commit before acknowledgement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Durability {
    /// Publish now. A crash may lose this and earlier unsynced writes.
    Relaxed,
    /// Publish only after the WAL and its namespace are durable, including
    /// earlier relaxed commits in this database. Returns [StoreError::StrictUnavailable]
    /// when `strict_dir_ordering_verified` in [FsCaps] is false.
    Strict,
}

/// Per-database ceilings, subject to the profile's shared admission limits.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub cache_bytes: usize,
    pub tx_dirty_budget: usize,
}

static DEFAULT_CACHE_BYTES: AtomicUsize = AtomicUsize::new(32 << 20);
static DEFAULT_DIRTY_BYTES: AtomicUsize = AtomicUsize::new(16 << 20);

impl Config {
    /// Makes this the default of the profiles and databases opened from now on, for a machine
    /// with little memory. Smaller ceilings cost reads and spills, never a failed transaction.
    pub fn set_default(self) {
        DEFAULT_CACHE_BYTES.store(self.cache_bytes, Ordering::Relaxed);
        DEFAULT_DIRTY_BYTES.store(self.tx_dirty_budget, Ordering::Relaxed);
    }
}

impl Default for Config {
    /// 32 MiB of pages and 16 MiB of them dirty, unless [`Config::set_default`] said otherwise.
    fn default() -> Self {
        Self { cache_bytes: DEFAULT_CACHE_BYTES.load(Ordering::Relaxed), tx_dirty_budget: DEFAULT_DIRTY_BYTES.load(Ordering::Relaxed) }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppMetaHeader {
    pub app_version: u64,
    pub app_tag: Vec<u8>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitByteDelta {
    pub kv: i128,
    pub blobs: i128,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frontiers {
    pub anchor_tx_id: u64,
    pub durable_tx_id: u64,
    pub published_tx_id: u64,
    pub ckpt_seq: u64,
    pub next_page_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalPressure {
    /// Full size of each segment referenced by a reader, counted once even
    /// if still live. A snapshot of the main file alone pins no WAL.
    pub pinned_wal_bytes: u64,
    pub active_snapshot_count: usize,
    /// Padded frame bytes above the anchor. May overlap pinned_wal_bytes.
    pub checkpoint_lag_bytes: u64,
}

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut sha = Sha256::new();
    for p in parts { sha.update(p) }
    sha.finish()
}

pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::new();
    let mut acc = 0u16;
    let mut bits = 0;
    for &byte in bytes {
        acc = (acc << 8) | byte as u16;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 { out.push(ALPHABET[((acc << (5-bits)) & 31) as usize] as char) }
    out
}

#[derive(Clone)]
struct Published {
    meta: Meta,
    wal_chain: Arc<[Arc<WalSegment>]>,
}

impl Published {
    fn page(&self, db: &PagedDb, id: u64) -> Result<Arc<Page>> {
        let m = &self.meta;
        check(valid(id, m.next_page_id), "page out of range")?;
        db.cache.read(id, || {
            let mut page = [0; PAGE_SIZE];
            for seg in self.wal_chain.iter().rev() {
                if let Some(off) = seg.lookup(id) {
                    seg.file.read_exact_at(&mut page, off)?;
                    format::validate(&page, &m.uuid, id, m.tx_id, m.next_page_id)?;
                    return Ok(page)
                }
            }
            db.main.read_exact_at(&mut page, id * BLOCK)?;
            format::validate(&page, &m.uuid, id, m.tx_id, m.next_page_id)?;
            Ok(page)
        })
    }
}

#[derive(Default)]
struct Allocator {
    reusable: BTreeSet<u64>,
    pinned: BTreeMap<u64, Vec<u64>>,
    pending: BTreeMap<u64, Vec<u64>>,
    pending_count: usize,
    popped: usize,
    durable_count: usize,
    trunk_count: usize,
    reserved: Option<Arc<[u64]>>,
}

impl Allocator {
    fn retire(&mut self, tx_id: u64, ids: Vec<u64>) {
        if !ids.is_empty() {
            self.pending_count += ids.len();
            self.pending.entry(tx_id).or_default().extend(ids);
        }
    }
    fn reclaim(&mut self, min: u64) {
        while self.pinned.first_key_value().is_some_and(|(&tx, _)| tx <= min) {
            self.reusable.extend(self.pinned.pop_first().unwrap().1);
        }
    }
}

struct DbCoord {
    published: Arc<Published>,
    active_readers: BTreeMap<u64, usize>,
    // Rotation can change the chain without changing the transaction ID.
    pinned_wal: BTreeMap<u64, (usize, Arc<WalSegment>)>,
    allocator: Allocator,
    anchor: Meta,
    anchor_slot: u8,
    anchor_tx_id: u64,
    durable_tx_id: u64,
    max_gen: u64,
    durable_gen: u64,
    fenced: bool,
    deleted: bool,
    trimming: bool,
}
impl DbCoord {
    fn min_reader(&self) -> u64 {
        self.active_readers.keys().next().copied().unwrap_or(u64::MAX)
    }
    fn available(&self) -> Result<()> {
        if self.fenced { return Err(StoreError::Fenced) }
        if self.deleted { return Err(StoreError::Deleted) }
        Ok(())
    }
}

#[doc(hidden)]
pub struct Inner {
    profile: Arc<Profile>,
    fs: Arc<dyn StorageFs>,
    config: Config,
    uuid: Uuid,
    origin: String,
    dir: String,
    destination: Option<String>,
    tag: String,
    main: Arc<dyn PageFile>,
    coord: Mutex<DbCoord>,
    writing: Mutex<bool>,
    writable: std::sync::Condvar,
    checkpointer: Mutex<()>,
    maintenance: Mutex<()>,
    unlink_enabled: Arc<Mutex<bool>>,
    cache: Cache,
    blobs: Arc<BlobState>,
}

#[derive(Clone)]
pub struct PagedDb(Arc<Inner>);
impl std::ops::Deref for PagedDb {
    type Target = Inner;
    fn deref(&self) -> &Inner { &self.0 }
}

impl PagedDb {
    fn create_segment(&self, name: &str) -> io::Result<Arc<dyn PageFile>> {
        let rel = format!("{}/{name}", self.dir);
        match &self.destination {
            Some(dir) => self.fs.create_staged(&rel, &format!("{dir}/{name}")),
            None => self.fs.open_page_file(&rel, true),
        }
    }

    pub fn open(profile: &Arc<Profile>, origin: &[u8], name: &[u8], config: Config,
        validate_app_header: Option<&ValidateHeader<'_>>) -> Result<Self> {
        profile.open_db(origin, name, config, validate_app_header)
    }
    pub fn uuid(&self) -> Uuid { self.uuid }
    pub fn cache_bytes(&self) -> usize { self.cache.bytes() }
    /// On-disk span of uncheckpointed frames, excluding segment headers.
    /// Unlike logical page counts this includes encrypted sector spacing.
    pub fn wal_footprint(&self) -> u64 {
        let c = self.coord.lock().unwrap();
        c.published.wal_chain.iter().map(|seg| {
            (seg.bytes() / BLOCK - 1) * seg.file.block_stride()
        }).sum()
    }
    /// In-memory only. Includes retired segments until their last reader drops.
    pub fn wal_pressure(&self) -> WalPressure {
        let c = self.coord.lock().unwrap();
        WalPressure {
            active_snapshot_count: c.active_readers.values().sum(),
            pinned_wal_bytes: c.pinned_wal.values().map(|(_, seg)| seg.bytes()).sum(),
            checkpoint_lag_bytes: c.published.wal_chain.iter().map(|seg| seg.bytes() - BLOCK).sum(),
        }
    }
    pub fn frontiers(&self) -> Result<Frontiers> {
        let c = self.coord.lock().unwrap();
        c.available()?;
        Ok(Frontiers {
            anchor_tx_id: c.anchor_tx_id, durable_tx_id: c.durable_tx_id,
            published_tx_id: c.published.meta.tx_id, ckpt_seq: c.anchor.ckpt_seq,
            next_page_id: c.published.meta.next_page_id,
        })
    }
    pub fn snapshot(&self) -> Result<ReadSnapshot> {
        let mut c = self.coord.lock().unwrap();
        c.available()?;
        if c.trimming { return Err(StoreError::Busy) }
        let view = c.published.clone();
        *c.active_readers.entry(view.meta.tx_id).or_default() += 1;
        for seg in view.wal_chain.iter() {
            c.pinned_wal.entry(seg.generation).or_insert_with(|| (0, seg.clone())).0 += 1;
        }
        Ok(ReadSnapshot { db: self.clone(), view })
    }
    fn fence(&self, err: &StoreError) -> StoreError {
        self.coord.lock().unwrap().fenced = true;
        eprintln!("paged store fenced after indeterminate I/O: {err}");
        StoreError::Fenced
    }
}

pub struct ReadSnapshot {
    db: PagedDb,
    view: Arc<Published>,
}
impl ReadSnapshot {
    pub fn tx_id(&self) -> u64 { self.view.meta.tx_id }
    pub fn app_header(&self) -> &AppMetaHeader { &self.view.meta.app }
    pub fn live_kv_bytes(&self) -> u64 { self.view.meta.live_kv_bytes }
    pub fn live_blob_bytes(&self) -> u64 { self.view.meta.live_blob_bytes }
}
impl Pages for ReadSnapshot {
    fn ensure_readable(&self) -> Result<()> {
        if self.db.coord.lock().unwrap().fenced { Err(StoreError::Fenced) } else { Ok(()) }
    }
    fn page(&self, id: u64) -> Result<Arc<Page>> {
        if self.db.coord.lock().unwrap().fenced { return Err(StoreError::Fenced) }
        self.view.page(&self.db, id)
    }
    fn root(&self) -> u64 { self.view.meta.data_root }
    fn hwm(&self) -> u64 { self.view.meta.next_page_id }
}
impl Drop for ReadSnapshot {
    fn drop(&mut self) {
        let mut c = self.db.coord.lock().unwrap();
        for seg in self.view.wal_chain.iter() {
            let (pins, _) = c.pinned_wal.get_mut(&seg.generation).unwrap();
            *pins -= 1;
            if *pins == 0 { c.pinned_wal.remove(&seg.generation); }
        }
        let count = c.active_readers.get_mut(&self.tx_id()).unwrap();
        *count -= 1;
        if *count == 0 {
            c.active_readers.remove(&self.tx_id());
            let min = c.min_reader();
            c.allocator.reclaim(min);
            if c.deleted && c.active_readers.is_empty() {
                drop(c);
                self.db.blobs.notify();
            }
        }
    }
}
