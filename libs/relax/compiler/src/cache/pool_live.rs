//! An app's store in its checkout's pool: every build its runs made, whatever source each was made
//! from, found by the same keys and checked by the same certificates as an entry of the v1 stores.
//! A key names a function's own text and what its types and names reach; the certificate in the
//! entry names every other function and file its code was made from, with the key or hash each must
//! have now. So a start after an edit links all the edit does not reach, and one after the edit is
//! undone links all of it: a key keeps the builds of each state until they go unused.
//!
//! The store is one page of the pool's catalog (relax_pool_wire::index::LiveRow). A row is a
//! function's entry (code), an object one names (data), or a ledger: the files and variables that
//! macros read for the code that needs it. The builds of a run join the page at its publications
//! ([`merge_live`]); a run reads the page it started with ([`StorePage`]).

use super::pool_index::{is_paged, OpenPage};
use super::pool_pack::{build_packs, read_root, FileIds, IndexModel, LiveModel, MergeReport, NewPack, PackGoals, PackStream, PoolOpError, WireSha};
use super::pool_publish::PoolPublisher;
use super::pool_runtime::{LiveBackend, LivePoolSession, SourceClocks};
use super::*;
use relax_pool_wire::frame::{lz4_decode, FrameDirEntry, PackLayout, PackTables, Sha256};
use relax_pool_wire::index::{DataEntry, DataKind as RowKind, Index, LiveKind, LiveRow, PackEntry, Section};
use relax_pool_wire::page::{Catalog, PageEntry, PageKind};
use relax_pool_wire::recipe::AppKey;
use relax_pool_wire::record::{DataKind as StorageKind, DataRecord, DiagTail, Record, Table};
use relax_pool_wire::{Digest32, FileId16, FrameLocator, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolLease, PoolReader, SectionEncoding, SelectorV2, SourceFence, WireError};
use crate::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

// ------------------------------------------------------------ what a run adds

/// A function's entry on its way to the pool.
#[derive(Clone, Debug)]
struct LiveCode {
    key: u128,
    id: Digest32,
    tier: u8,
    /// the crate whose dependencies' macro inputs it was made under (Cache::code_ledger)
    krate: u32,
    /// `code_record`
    bytes: Arc<Vec<u8>>,
    needs: Vec<u128>,
}

/// An object or a ledger by its key, and the objects it names.
#[derive(Clone, Debug)]
struct LiveObject {
    key: u128,
    id: Digest32,
    kind: LiveKind,
    bytes: Arc<Vec<u8>>,
    needs: Vec<u128>,
}

/// A row of another app's store this run linked: its own store names the same record.
#[derive(Clone, Debug)]
struct Adopted {
    key: u128,
    row: LiveModel,
    data: DataEntry,
    pack: PackEntry,
}

/// What a run has for its app's store.
#[derive(Clone, Debug, Default)]
pub struct LiveBatch {
    code: Vec<LiveCode>,
    objects: Vec<LiveObject>,
    adopted: Vec<Adopted>,
    /// the keys it ran stored code of, and the build (build_sum): None is the best of the key's
    used: FxHashMap<u128, Option<u64>>,
    /// the keys of bodies the borrow checker refused
    rejected: HashSet<u128>,
    /// packs of its store it could not read: their builds are made again
    damaged: HashSet<FileId16>,
}

impl LiveBatch {
    /// Whether the store gains anything by it: what a run only used is no reason to write.
    pub fn is_empty(&self) -> bool { self.code.is_empty() && self.adopted.is_empty() && self.rejected.is_empty() }

    pub fn functions(&self) -> usize { self.code.len() }

    pub(super) fn o3_functions(&self) -> usize { self.code.iter().filter(|row| row.tier == TIER_O3).count() }

    /// `later` after this one.
    pub fn extend(&mut self, later: LiveBatch) {
        self.code.extend(later.code);
        self.objects.extend(later.objects);
        self.adopted.extend(later.adopted);
        self.used.extend(later.used);
        self.rejected.extend(later.rejected);
        self.damaged.extend(later.damaged);
    }
}

/// An entry's record: the length of its payload, the payload, then its position table.
fn code_record(payload: &[u8], pc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len() + pc.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(pc);
    out
}

fn code_parts(record: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = record.split_first_chunk()?;
    rest.split_at_checked(u32::from_le_bytes(*len) as usize)
}

/// Which of its key's builds a record is, short: the startup image names its code's by this.
fn build_sum(id: &Digest32) -> u64 { id.0.first_chunk().map_or(0, |b| u64::from_le_bytes(*b)) }

/// The best of a key's builds comes first.
fn build_order(tier: u8, age: u8) -> impl Ord { (std::cmp::Reverse(tier_rank(tier)), age) }

/// What every key in an app's store takes for granted: the code generator and its options, the
/// checkout, and what its code may assume of the machine. None of it is the program's text.
pub fn store_env(view: CacheView<'_>, abi_flags: u32) -> Digest32 {
    super::pool_cert::key_of(b"relax-live-env-v1", &[&view.config().to_le_bytes(), &view.anchors_key().to_le_bytes(),
        &crate::codegen_id::id().to_le_bytes(), &crate::codegen_id::pool_abi().0.0, &abi_flags.to_le_bytes()])
}

/// A publication's change to the store of the app `key`.
pub struct LiveChange<'b> {
    pub key: AppKey,
    /// what every key of the store takes for granted ([`store_env`])
    pub env: Digest32,
    /// the run's first: a row it did not use is a start older
    pub starts: bool,
    batch: &'b LiveBatch,
}

impl<'b> LiveChange<'b> {
    pub fn new(key: AppKey, env: Digest32, starts: bool, batch: &'b LiveBatch) -> Self { LiveChange { key, env, starts, batch } }
}

/// A record's identity: its bytes', and their role's.
fn record_id(kind: LiveKind, bytes: &[u8]) -> Digest32 {
    let mut b = Vec::with_capacity(bytes.len() + 16);
    b.extend_from_slice(b"relax-live-row\0");
    b.push(kind as u8);
    b.extend_from_slice(bytes);
    WireSha.sha256(&b)
}

/// Starts a build stays for without being used.
const KEPT_STARTS: u8 = 64;

/// The packs a store has before a publication takes the smallest into its own, down to half as
/// many: each start that compiled something adds one or two.
const PACKS: usize = 24;

/// The bytes of packs one publication takes in: what is left goes into the next ones.
const TAKEN: u64 = 4 << 20;

/// A pack under this is let be until there are too many.
const SMALL: u64 = 64 << 10;

/// Reads a whole pack. None: it can't be read, and stays as it is.
pub(super) type ReadPack<'a> = dyn FnMut(&PackEntry) -> Option<Vec<u8>> + 'a;

/// What the records `held` are in the packs this publication takes in: those with little left
/// that is used, and the smallest of more than [`PACKS`]. Of the packs no other page names: one
/// of the others (`shared`) would stay, and its records be there twice.
fn take_packs(model: &IndexModel, held: &FxHashSet<Digest32>, shared: &FxHashSet<FileId16>, read: &mut ReadPack<'_>) -> (Vec<(Digest32, Vec<u8>)>, u64) {
    let mut used: HashMap<FileId16, (u64, Vec<DataEntry>)> = HashMap::new();
    for d in model.data.values().filter(|d| held.contains(&d.data_id) && !shared.contains(&d.locator.pack_id)) {
        let (raw, rows) = used.entry(d.locator.pack_id).or_default();
        *raw += d.locator.raw_len;
        rows.push(*d);
    }
    let mut used: Vec<_> = used.into_iter().filter_map(|(id, (raw, rows))| Some((raw, *model.packs.get(&id)?, rows))).collect();
    used.sort_by_key(|(raw, pack, _)| (*raw, pack.pack_id));
    let smallest = if used.len() > PACKS { used.len() - PACKS / 2 } else { 0 };
    let (mut taken, mut packs, mut left) = (Vec::new(), 0, TAKEN);
    for (i, (raw, pack, mut rows)) in used.into_iter().enumerate() {
        // (compressed, a pack in full use is smaller than what it holds)
        if i >= smallest && (raw > pack.file_len / 2 || pack.file_len < SMALL) { continue; }
        if packs != 0 && pack.file_len > left { continue; }
        left = left.saturating_sub(pack.file_len);
        rows.sort_by_key(|d| (d.locator.frame_id, d.locator.raw_offset));
        let Some(file) = read(&pack) else { continue };
        let records = PackStream::open(&file, &pack).and_then(|stream| rows.iter().map(|d| match Record::decode(stream.record(&d.locator, d.data_id)?)? {
            Record::Data(record) => Ok((d.data_id, record.init.to_vec())),
            _ => Err(invalid("store record")),
        }).collect::<Result<Vec<_>, WireError>>());
        let Ok(records) = records else { continue };
        taken.extend(records);
        packs += 1;
    }
    (taken, packs)
}

/// The app's store page `model` with `change` applied: the packs of what it adds and what that
/// did. `packs`: those the generation has (a row adopted from a store that is gone is left out);
/// `shared`: those that pages other than this one name.
pub(super) fn merge_live(mut model: IndexModel, change: &LiveChange<'_>, packs: &BTreeMap<FileId16, PackEntry>, shared: &FxHashSet<FileId16>, goals: &PackGoals, ids: &FileIds,
    read: &mut ReadPack<'_>) -> Result<(IndexModel, Vec<NewPack>, MergeReport), PoolOpError> {
    let mut report = MergeReport::default();
    let LiveBatch { code, objects, adopted, used, rejected, damaged } = change.batch;
    let before = model.live.len();
    if !damaged.is_empty() {
        model.data.retain(|_, d| !damaged.contains(&d.locator.pack_id));
        model.live.retain(|(_, id), _| model.data.contains_key(id));
    }
    let mut best: FxHashMap<u128, (&LiveModel, u64)> = FxHashMap::default();
    for ((key, id), row) in model.live.iter().filter(|((key, _), r)| r.kind == LiveKind::Code && used.get(key) == Some(&None)) {
        let first = best.entry(*key).or_insert((row, build_sum(id)));
        if build_order(row.tier, row.age) < build_order(first.0.tier, first.0.age) { *first = (row, build_sum(id)); }
    }
    let best: FxHashMap<u128, u64> = best.into_iter().map(|(key, (_, sum))| (key, sum)).collect();
    model.live.retain(|(key, id), row| {
        if row.kind != LiveKind::Code { return true; }
        let ran = used.get(key).is_some_and(|sum| sum.as_ref().or_else(|| best.get(key)) == Some(&build_sum(id)));
        row.age = if ran { 0 } else { row.age.saturating_add(change.starts as u8) };
        row.age <= KEPT_STARTS && !rejected.contains(key)
    });
    let mut fresh: FxHashMap<Digest32, &[u8]> = FxHashMap::default();
    let rows = objects.iter().map(|o| (o.key, o.id, LiveModel { kind: o.kind, tier: 0, age: 0, needs: o.needs.clone() }, &o.bytes))
        .chain(code.iter().filter(|c| !rejected.contains(&c.key))
            .map(|c| (c.key, c.id, LiveModel { kind: LiveKind::Code, tier: c.tier, age: 0, needs: c.needs.clone() }, &c.bytes)));
    for (key, id, row, bytes) in rows {
        if model.data.contains_key(&id) { report.records_reused += 1; } else { fresh.insert(id, bytes); }
        model.live.insert((key, id), row);
    }
    for a in adopted {
        let id = a.data.data_id;
        if rejected.contains(&a.key) || damaged.contains(&a.pack.pack_id) || !packs.contains_key(&a.pack.pack_id) || model.live.contains_key(&(a.key, id)) { continue; }
        model.live.insert((a.key, id), a.row.clone());
        if !fresh.contains_key(&id) && !model.data.contains_key(&id) {
            model.data.insert(id, a.data);
            model.packs.insert(a.pack.pack_id, a.pack);
        }
    }
    // what the code needs, all the way; code that needs what no row has is no use
    let stored: FxHashMap<u128, (Digest32, &LiveModel)> = model.live.iter().filter(|(_, r)| r.kind != LiveKind::Code).map(|((key, id), r)| (*key, (*id, r))).collect();
    let mut keep: FxHashSet<(u128, Digest32)> = FxHashSet::default();
    let mut todo = Vec::new();
    for (&at, row) in model.live.iter().filter(|(_, r)| r.kind == LiveKind::Code) {
        let mut reached = FxHashSet::default();
        todo.extend_from_slice(&row.needs);
        let mut whole = true;
        while let Some(need) = todo.pop() {
            let Some((id, row)) = stored.get(&need) else { whole = false; todo.clear(); break };
            if keep.contains(&(need, *id)) || !reached.insert((need, *id)) { continue; }
            todo.extend_from_slice(&row.needs);
        }
        if whole { keep.insert(at); keep.extend(reached); }
    }
    drop(stored);
    model.live.retain(|at, _| keep.contains(at));
    report.rows_dropped = before.saturating_sub(model.live.len()) as u64;
    // in the order they were made, which is the order a start wants them in: objects beside the
    // code made with them
    let held: FxHashSet<Digest32> = keep.into_iter().map(|(_, id)| id).collect();
    let (taken, packs_taken) = take_packs(&model, &held, shared, read);
    for (id, bytes) in &taken {
        model.data.remove(id);
        fresh.insert(*id, bytes);
    }
    let mut placed = FxHashSet::default();
    let by_key: FxHashMap<u128, Digest32> = objects.iter().map(|o| (o.key, o.id)).collect();
    let mut order = Vec::new();
    for c in code {
        for id in std::iter::once(c.id).chain(c.needs.iter().filter_map(|n| by_key.get(n).copied())) {
            if placed.insert(id) { order.push(id); }
        }
    }
    order.extend(objects.iter().map(|o| o.id).chain(taken.iter().map(|t| t.0)).filter(|id| placed.insert(*id)));
    let records = order.iter().filter(|id| held.contains(*id)).filter_map(|id| Some(Record::Data(live_record(*id, fresh.get(id)?)))).collect::<Vec<_>>();
    let (new, at) = build_packs(&records, goals, ids)?;
    for (id, locator) in at {
        let size = fresh.get(&id).ok_or(invalid("placed record"))?.len() as u64;
        model.data.insert(id, DataEntry { data_id: id, locator, size, align: 1, kind: RowKind::Immutable });
    }
    for p in &new {
        model.packs.insert(p.entry.pack_id, p.entry);
        report.records_written += p.records;
        report.bytes_written += p.raw_len;
    }
    report.packs_written = new.len() as u64;
    report.packs_retired = packs_taken;
    model.prune();
    Ok((model, new, report))
}

fn live_record(id: Digest32, bytes: &[u8]) -> DataRecord<'_> {
    DataRecord { data_id: id, kind: StorageKind::Rodata, align: 1, size: bytes.len() as u64, init: bytes, syms: Table::new(&[]), relocs: Table::new(&[]), diag: DiagTail::EMPTY }
}

// ------------------------------------------------------------ what a run reads

/// Pin once before linking. Pass this reader to the linker, demand loader and frontend
/// attach. Each one's `pin_generation` shares the original backend hold, even after the
/// selector has advanced past both generations it named. The last owner releases it.
pub struct PoolGenerationLease<R: PoolReader>(Arc<PinnedGeneration<R>>);

struct PinnedGeneration<R: PoolReader> {
    lease: R::Lease,
    reader: Arc<R>,
}

impl<R: PoolReader> PoolGenerationLease<R> {
    pub fn pin(reader: Arc<R>) -> Result<Option<Self>, PoolError> {
        let Some(lease) = reader.pin_generation()? else { return Ok(None) };
        lease.selector().validate()?;
        Ok(Some(Self(Arc::new(PinnedGeneration { lease, reader }))))
    }

    /// The matching reader and typed guard for detaching a set of pack handles.
    pub fn backend(&self) -> (&Arc<R>, &R::Lease) { (&self.0.reader, &self.0.lease) }

    /// Discover image seals before the complete AppKey is known. The catalog
    /// authenticates these hints without opening any of the pages they name.
    pub(crate) fn desktop_pages(&self, app: Digest32) -> Result<Vec<PageEntry>, PoolOpError> {
        Ok(with_catalog(self, |_, catalog| {
            let mut images = Vec::new();
            for page in catalog.pages() {
                let page = page?;
                if page.kind == PageKind::Image && page.key.app_id_digest == app { images.push(page); }
            }
            // Catalog order is newest first only within a single target and profile.
            images.sort_by_key(|page| std::cmp::Reverse(page.written));
            Ok(images)
        })?.unwrap_or_default())
    }

    /// Read the complete seals for callers that require the image recipes.
    pub(crate) fn desktop_image<T>(&self, app: Digest32,
        mut accept: impl FnMut(relax_pool_wire::recipe::AppSeal) -> Option<T>) -> Result<Option<T>, PoolOpError> {
        for page in self.desktop_pages(app)? {
            let opened = OpenPage::read(self, self, &page, &NeverCancel)?;
            let index = opened.index()?;
            let seal = index.recipe(&index.app(page.key)?)?.seal;
            if seal.key != page.key || super::pool_index::seal_id(&seal)? != page.seal {
                return Err(invalid("desktop seal").into());
            }
            if let Some(hit) = accept(seal) { return Ok(Some(hit)); }
        }
        Ok(None)
    }

    fn check(&self, pin: &Self) -> Result<&R::Lease, PoolError> {
        if !Arc::ptr_eq(&self.0, &pin.0) { return Err(invalid("foreign generation lease").into()); }
        Ok(&self.0.lease)
    }
}

impl<R: PoolReader> Clone for PoolGenerationLease<R> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<R: PoolReader> PoolLease for PoolGenerationLease<R> {
    fn selector(&self) -> &SelectorV2 { self.0.lease.selector() }
}

impl<R: PoolReader> PoolReader for PoolGenerationLease<R> {
    type Lease = Self;

    fn pin_generation(&self) -> Result<Option<Self>, PoolError> { Ok(Some(self.clone())) }

    fn file_len(&self, lease: &Self, file: PoolFile) -> Result<u64, PoolError> {
        self.0.reader.file_len(self.check(lease)?, file)
    }

    fn map_file(&self, lease: &Self, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        self.0.reader.map_file(self.check(lease)?, file)
    }

    fn read_at(&self, lease: &Self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        self.0.reader.read_at(self.check(lease)?, file, offset, out)
    }
}

/// How a page's reader gets at a file it named.
pub type ReadFile = Box<dyn Fn(PoolFile, u64, &mut [u8]) -> Result<(), PoolError> + Send + Sync>;

/// Whether a ledger's inputs are what they were (Cache::pool_ledger_check). None: it has inputs of
/// a crate the program does not have yet.
pub type LedgerCheck = Arc<dyn Fn(&[u8]) -> Option<bool> + Send + Sync>;

#[derive(Clone)]
pub(super) struct LedgerRules {
    pub check: LedgerCheck,
    /// Private leases require a complete build and an explicit ledger, even when empty.
    pub required: bool,
}

/// An app's store as one generation has it, open for a run.
pub struct StorePage {
    page: OpenPage,
    packs: HashMap<FileId16, StorePack>,
    read: ReadFile,
    /// the frames read so far
    frames: Mutex<HashMap<(FileId16, u64), Arc<Vec<u8>>>>,
    ledger: LedgerRules,
    /// per row, for the ledgers checked so far: [`HOLDS`] or [`MOVED`]. The workers of a start ask
    /// for every slot of its image, so this has no lock
    current: Box<[AtomicU8]>,
    /// the packs that did not hold what their tables say
    damaged: Mutex<HashSet<FileId16>>,
}

const HOLDS: u8 = 1;
const MOVED: u8 = 2;

struct StorePack {
    entry: PackEntry,
    /// None: the pack is damaged
    frames: OnceLock<Option<Vec<FrameDirEntry>>>,
}

/// A record's bytes in the frame that holds it.
pub(super) struct Bytes {
    frame: Arc<Vec<u8>>,
    at: std::ops::Range<usize>,
}

impl Bytes {
    fn of(all: &Arc<Vec<u8>>) -> Self { Bytes { frame: all.clone(), at: 0..all.len() } }
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] { &self.frame[self.at.clone()] }
}

impl StorePage {
    fn open<R: PoolReader>(pool: &R, lease: &R::Lease, catalog: &Catalog<'_>, entry: &PageEntry, ledger: LedgerRules,
        files: &dyn Fn(&R, &R::Lease, &[PoolFile]) -> Result<ReadFile, PoolError>) -> Result<StorePage, PoolOpError> {
        let packs = catalog.page_packs(entry).map(|p| p.map(|entry| (entry.pack_id, StorePack { entry, frames: OnceLock::new() })))
            .collect::<Result<HashMap<_, _>, WireError>>()?;
        let named: Vec<PoolFile> = packs.keys().map(|id| PoolFile { kind: PoolFileKind::Pack, id: *id }).collect();
        let page = OpenPage::read(pool, lease, entry, &NeverCancel)?;
        let current = (0..page.index()?.count(Section::Live)).map(|_| AtomicU8::new(0)).collect();
        Ok(StorePage { page, packs, read: files(pool, lease, &named)?, frames: Mutex::default(), ledger, current, damaged: Mutex::default() })
    }

    fn index(&self) -> Option<Index<'_>> { self.page.index().ok() }

    /// The builds and objects in the store.
    pub fn rows_held(&self) -> u64 { self.index().map_or(0, |index| index.count(Section::Live)) }

    /// The rows of `key` of one kind.
    fn rows<'a>(index: &'a Index<'_>, key: u128, kind: LiveKind) -> impl Iterator<Item = (u64, LiveRow)> + 'a {
        (index.live_at(key).unwrap_or(u64::MAX)..index.count(Section::Live)).map_while(move |i| index.live(i).ok().filter(|r| r.key == key).map(|r| (i, r)))
            .filter(move |(_, r)| r.kind == kind)
    }

    /// `key`'s builds for this run: those whose macros would read what they read then.
    fn current<'a>(&'a self, index: &'a Index<'_>, key: u128) -> impl Iterator<Item = (u64, LiveRow)> + 'a {
        Self::rows(index, key, LiveKind::Code).filter(move |(_, r)| self.ledger_holds(index, r))
    }

    /// The tiers of `key`'s builds.
    fn tiers(&self, key: u128) -> Vec<u8> {
        self.index().map_or_else(Vec::new, |index| self.current(&index, key).map(|(_, r)| r.tier).collect())
    }

    /// `key`'s builds, the best first; and whether it has others, which are not for this run.
    fn builds(&self, key: u128) -> (Vec<(u64, LiveRow)>, bool) {
        let Some(index) = self.index() else { return Default::default() };
        let mut rows: Vec<_> = self.current(&index, key).collect();
        rows.sort_by_key(|(_, r)| build_order(r.tier, r.age));
        let others = rows.len() < Self::rows(&index, key, LiveKind::Code).count();
        (rows, others)
    }

    fn sum(index: &Index<'_>, row: &LiveRow) -> Option<u64> { Some(build_sum(&index.data(row.record.into()).ok()?.data_id)) }

    /// `key`'s build `sum`, or its best: the row, and which it is.
    fn build(&self, key: u128, sum: Option<u64>) -> Option<(LiveRow, u64)> {
        let index = self.index()?;
        let mut rows = self.current(&index, key);
        let (_, row) = match sum {
            Some(_) => rows.find(|(_, r)| Self::sum(&index, r) == sum)?,
            None => rows.min_by_key(|(_, r)| build_order(r.tier, r.age))?,
        };
        Some((row, Self::sum(&index, &row)?))
    }

    /// Whether `row`'s pack is whole, as far as this run read it.
    fn readable(&self, row: &LiveRow) -> bool {
        self.index().and_then(|index| index.data(row.record.into()).ok()).is_some_and(|d| !lock(&self.damaged).contains(&d.locator.pack_id))
    }

    fn has(&self, key: u128) -> bool { self.index().is_some_and(|index| self.current(&index, key).next().is_some()) }

    /// Whether what macros read for `row`'s code is what it was.
    fn ledger_holds(&self, index: &Index<'_>, row: &LiveRow) -> bool {
        if self.ledger.required && !matches!(pool_tier_of(row.tier), Some((_, false))) { return false; }
        let holds = || -> Option<bool> {
            // (its last need, if it has one: Cache::take_live)
            let Some(n) = index.live_refs(row).ok()?.last() else { return Some(!self.ledger.required) };
            let checked = self.current.get(usize::try_from(n).ok()?)?;
            match checked.load(Ordering::Relaxed) { 0 => {} c => return Some(c == HOLDS) }
            let need = index.live(n).ok()?;
            let holds = if need.kind == LiveKind::Ledger { (self.ledger.check)(&self.bytes(&need)?)? } else { !self.ledger.required };
            checked.store(if holds { HOLDS } else { MOVED }, Ordering::Relaxed);
            Some(holds)
        };
        holds().unwrap_or(false)
    }

    fn object(&self, key: u128) -> Option<Bytes> {
        let index = self.index()?;
        let (_, row) = Self::rows(&index, key, LiveKind::Data).next()?;
        self.bytes(&row)
    }

    /// A row's record. None: the store is damaged there, and what it held is made again.
    fn bytes(&self, row: &LiveRow) -> Option<Bytes> {
        let data = self.index()?.data(row.record.into()).ok()?;
        let FrameLocator { pack_id, frame_id, raw_offset, raw_len } = data.locator;
        let frame = self.frame(pack_id, frame_id)?;
        let at = usize::try_from(raw_offset).ok()?;
        let (frame, at) = if raw_len <= (frame.len() as u64).checked_sub(raw_offset)? { (frame, at) } else {
            let mut joined = frame.get(at..)?.to_vec();
            let mut next = frame_id;
            while (joined.len() as u64) < raw_len {
                next += 1;
                joined.extend_from_slice(&self.frame(pack_id, next)?);
            }
            (Arc::new(joined), 0)
        };
        let record = frame.get(at..at.checked_add(usize::try_from(raw_len).ok()?)?)?;
        let Ok(Record::Data(found)) = Record::decode(record) else { return None };
        if found.data_id != data.data_id { return None; }
        let start = found.init.as_ptr() as usize - frame.as_ptr() as usize;
        let at = start..start + found.init.len();
        Some(Bytes { frame, at })
    }

    /// Frame `n` of `pack`, checked against the pack's tables as it is first read.
    fn frame(&self, pack: FileId16, n: u64) -> Option<Arc<Vec<u8>>> {
        if let Some(f) = lock(&self.frames).get(&(pack, n)) { return Some(f.clone()); }
        let Some(raw) = self.read_frame(pack, n) else {
            lock(&self.damaged).insert(pack);
            return None;
        };
        Some(lock(&self.frames).entry((pack, n)).or_insert(Arc::new(raw)).clone())
    }

    fn read_frame(&self, pack: FileId16, n: u64) -> Option<Vec<u8>> {
        let StorePack { entry, frames } = self.packs.get(&pack)?;
        let file = PoolFile { kind: PoolFileKind::Pack, id: pack };
        let read = |at: u64, len: u64| -> Option<Vec<u8>> {
            let mut out = vec![0; usize::try_from(len).ok()?];
            (self.read)(file, at, &mut out).ok()?;
            Some(out)
        };
        let row = *frames.get_or_init(|| {
            let layout = PackLayout::parse(&read(0, PackLayout::HEAD_LEN as u64)?, entry.file_len).ok()?;
            let (start, end) = layout.tables_range();
            Some(PackTables::parse(&layout, &read(start, end - start)?, &WireSha).ok()?.frames().collect())
        }).as_ref()?.get(usize::try_from(n).ok()?)?;
        let stored = read(row.stored_off, row.stored_len)?;
        if WireSha.sha256(&stored) != row.sha256 || row.dict_id.is_some() { return None; }
        let raw = match row.encoding {
            SectionEncoding::Raw => stored,
            SectionEncoding::Lz4Block => {
                let mut raw = vec![0; usize::try_from(row.raw_len).ok()?];
                lz4_decode(&stored, &[], &mut raw).ok()?;
                raw
            }
        };
        Some(raw)
    }

    /// Row `n` and all it needs, for another store.
    fn export(&self, n: u64, seen: &mut HashSet<(usize, u64)>, out: &mut Vec<Adopted>) -> Option<()> {
        let index = self.index()?;
        let mut todo = vec![n];
        while let Some(n) = todo.pop() {
            if !seen.insert((self as *const Self as usize, n)) { continue; }
            let row = index.live(n).ok()?;
            let refs: Vec<u64> = index.live_refs(&row).ok()?.collect();
            let needs = refs.iter().map(|&n| index.live(n).ok().map(|r| r.key)).collect::<Option<Vec<_>>>()?;
            let data = index.data(row.record.into()).ok()?;
            let pack = self.packs.get(&data.locator.pack_id)?.entry;
            out.push(Adopted { key: row.key, row: LiveModel { kind: row.kind, tier: row.tier, age: 0, needs }, data, pack });
            todo.extend(refs);
        }
        Some(())
    }
}

/// The stores a run can link from: its app's, and those other apps wrote since.
pub struct Stores {
    own: Option<StorePage>,
    /// the newest of the others' ([`Stores::OTHERS`]), opened when the run first misses
    others: OnceLock<Vec<StorePage>>,
    open_others: Mutex<Option<OpenStores>>,
}

type OpenStores = Box<dyn FnOnce() -> Vec<StorePage> + Send>;

/// What `read` makes of the pool's current generation; None: there is none, or it has no pages.
fn with_catalog<R: PoolReader, T>(pool: &R, read: impl FnOnce(&R::Lease, &Catalog<'_>) -> Result<T, PoolOpError>) -> Result<Option<T>, PoolOpError> {
    let Some(lease) = pool.pin_generation()? else { return Ok(None) };
    let tuple = lease.selector().current;
    let root = read_root(pool, &lease, tuple, &NeverCancel)?;
    if !is_paged(&root) { return Ok(None); }
    read(&lease, &Catalog::decode(&root, tuple, &WireSha)?).map(Some)
}

impl Stores {
    /// Another app's store helps a first start, and one after an edit to a crate both have: what
    /// one start compiled the next need not. Older stores have little that these do not.
    const OTHERS: usize = 4;

    /// The stores for the app `key` in the pool's current generation; None: there is none of `env`.
    /// `files` makes a reader of a page's packs that outlives the lease.
    pub fn open<R: PoolReader + Send + Sync + 'static>(pool: Arc<R>, key: AppKey, env: Digest32, ledger: LedgerCheck,
        files: impl Fn(&R, &R::Lease, &[PoolFile]) -> Result<ReadFile, PoolError> + Send + 'static) -> Result<Option<Stores>, PoolOpError> {
        Self::open_with(pool, key, env, LedgerRules { check: ledger, required: false }, files)
    }

    pub(super) fn open_with<R: PoolReader + Send + Sync + 'static>(pool: Arc<R>, key: AppKey, env: Digest32, ledger: LedgerRules,
        files: impl Fn(&R, &R::Lease, &[PoolFile]) -> Result<ReadFile, PoolError> + Send + 'static) -> Result<Option<Stores>, PoolOpError> {
        let found = with_catalog(&*pool, |lease, catalog| {
            let entry = catalog.pages_of(key, PageKind::Store)?.find(|p| !matches!(p, Ok(p) if p.seal != env)).transpose()?;
            let own = entry.map(|p| StorePage::open(&*pool, lease, catalog, &p, ledger.clone(), &files)).transpose()?;
            Ok((own, entry.map(|p| p.written), !Self::newer(catalog, key, env, entry.map(|p| p.written))?.is_empty()))
        })?;
        let Some((own, written, more)) = found.filter(|(own, _, more)| own.is_some() || *more) else { return Ok(None) };
        let open_others: Option<OpenStores> = more.then(|| Box::new(move || {
            let opened = with_catalog(&*pool, |lease, catalog| Ok(Self::newer(catalog, key, env, written)?.iter()
                .filter_map(|p| StorePage::open(&*pool, lease, catalog, p, ledger.clone(), &files).ok()).collect()));
            opened.ok().flatten().unwrap_or_default()
        }) as OpenStores);
        Ok(Some(Stores { own, others: OnceLock::new(), open_others: Mutex::new(open_others) }))
    }

    /// The newest stores of `env` that apps other than `key` wrote after the generation `written`.
    fn newer(catalog: &Catalog<'_>, key: AppKey, env: Digest32, written: Option<u64>) -> Result<Vec<PageEntry>, WireError> {
        let mut pages = catalog.pages().filter(|p| !matches!(p, Ok(p) if p.kind != PageKind::Store || p.seal != env || p.key == key || Some(p.written) < written))
            .collect::<Result<Vec<_>, _>>()?;
        pages.sort_by_key(|p| std::cmp::Reverse(p.written));
        pages.truncate(Self::OTHERS);
        Ok(pages)
    }

    /// The app's own store.
    pub fn own(&self) -> Option<&StorePage> { self.own.as_ref() }

    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self { own: None, others: OnceLock::new(), open_others: Mutex::new(None) }
    }

    fn others(&self) -> &[StorePage] {
        self.others.get_or_init(|| lock(&self.open_others).take().map_or_else(Vec::new, |open| open()))
    }

    /// Whether the app's own store has a build of `key`.
    pub fn has(&self, key: u128) -> bool { self.own.as_ref().is_some_and(|p| p.has(key)) }

    /// The stores read so far.
    fn opened(&self) -> impl Iterator<Item = &StorePage> { self.own.iter().chain(self.others.get().into_iter().flatten()) }

    /// The app's store, then the others'.
    fn each(&self) -> impl Iterator<Item = &StorePage> { self.own.iter().chain(std::iter::once(()).flat_map(|()| self.others())) }
}

// ------------------------------------------------------------ the cache's side

/// What this run made and the stores it has open may lack.
struct Made {
    /// None: an object
    tier: Option<u8>,
    sum: u64,
    bytes: Arc<Vec<u8>>,
    /// the batch it went out with (Live::batch)
    batch: u32,
}

/// A build as its slot's entry: the payload, then its position table.
pub(super) struct LiveEntry {
    bytes: Bytes,
    payload: usize,
}

impl LiveEntry {
    fn new(bytes: Bytes) -> Option<Self> { Some(LiveEntry { payload: code_parts(&bytes)?.0.len(), bytes }) }

    pub fn payload(&self) -> &[u8] { &self.bytes[4..4 + self.payload] }

    pub fn pc(&self) -> &[u8] { &self.bytes[4 + self.payload..] }
}

/// A write of what a flush took for the app's store: the bodies it stored.
pub(super) type StoreLive = Box<dyn FnOnce() -> Result<usize, String> + Send>;

/// Where the flushes of an embedded app's cache store its builds: such a run has no monitor that
/// writes them while it goes on, and no end.
pub(super) trait LiveSink: Send + Sync {
    /// What the store lacks, on the owner; the write is not for it. None: nothing.
    fn take(self: Arc<Self>, cache: &mut Cache) -> Option<StoreLive>;

    /// On the owner: `cache` reads from here on what the last write stored.
    fn adopt(&self, cache: &mut Cache);
}

impl<B: LiveBackend> LivePoolSession<B> {
    /// An embedded front restored after launch reads the pinned generation and sends its
    /// flushes to that pool under the original source and overlay clocks.
    pub fn attach_embedded_leased(cache: &mut Cache, generation: Arc<PoolGenerationLease<PoolPublisher<B>>>, key: AppKey, abi_flags: u32,
        clocks: SourceClocks, source: SourceFence, overlay_gen: u64) -> Option<String>
    where B::Lease: Sync {
        if cache.pool_backend() != PoolBackendMode::PoolV2 { return None; }
        let session = Self::attach_leased(cache, generation, key, abi_flags, clocks, source, overlay_gen);
        cache.live.sink = Some(session);
        Some(cache.stores_line())
    }
}

/// The next write of an embedded run's store, which makes the store's page again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreWrite {
    /// the rows in the store
    pub held: u64,
    /// the rows the run has for it
    pub made: u64,
    /// the free memory it needs, bytes
    pub memory: u64,
    /// the free space it needs, bytes: the page as it was goes after the write
    pub disk: u64,
}

impl StoreWrite {
    /// The memory a write holds per row: the page's tables as read, as changed and as written, and
    /// the page opened again.
    const ROW: u64 = 1536;
    /// A row in the page as stored, with room to spare.
    const STORED_ROW: u64 = 192;

    /// Whether what the run made is worth the write while it goes on making more.
    pub fn due(&self) -> bool { self.made != 0 && self.made * 20 >= self.held }
}

/// A v2 cache's side of its app's store.
#[derive(Default)]
pub(super) struct Live {
    pub lease: Option<pool_lease::Lease>,
    /// this run's builds go to the store
    pub on: bool,
    pub stores: Option<Arc<Stores>>,
    /// the flushes write the store too
    pub sink: Option<Arc<dyn LiveSink>>,
    /// an entry for the store is being encoded: the objects it names go along
    pub encoding: bool,
    /// per data object: its key in the store
    pub objects: FxHashMap<u32, Option<u128>>,
    /// the objects the entry or object being encoded has named so far
    pub needs: Vec<u128>,
    sent: FxHashSet<u128>,
    out: LiveBatch,
    /// the batches taken so far
    batch: u32,
    made: FxHashMap<u128, Made>,
    /// which of its key's builds each entry linked on its own is
    linked: FxHashMap<u128, u64>,
    /// the rows linked from other apps' stores since the last batch: which store's, and the row
    foreign: Vec<(usize, u64)>,
    /// the builds recorded so far
    builds: Arc<AtomicUsize>,
}

impl Live {
    /// An object just encoded, with those it names (`needs`).
    pub fn object(&mut self, key: u128, bytes: Vec<u8>) {
        let needs = self.take_needs();
        if !self.sent.insert(key) { return; }
        let (id, bytes) = (record_id(LiveKind::Data, &bytes), Arc::new(bytes));
        self.made.insert(key, Made { tier: None, sum: build_sum(&id), bytes: bytes.clone(), batch: self.batch });
        self.out.objects.push(LiveObject { key, id, kind: LiveKind::Data, bytes, needs });
    }

    fn take_needs(&mut self) -> Vec<u128> {
        let mut needs = std::mem::take(&mut self.needs);
        needs.sort_unstable();
        needs.dedup();
        needs
    }

    pub fn code(&mut self, key: u128, tier: u8, krate: u32, payload: &[u8], pc: &[u8]) {
        let needs = self.take_needs();
        let bytes = code_record(payload, pc);
        let (id, bytes) = (record_id(LiveKind::Code, &bytes), Arc::new(bytes));
        self.made.insert(key, Made { tier: Some(tier), sum: build_sum(&id), bytes: bytes.clone(), batch: self.batch });
        self.out.code.push(LiveCode { key, id, tier, krate, bytes, needs });
        self.builds.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the app's store has this very build.
    pub fn holds(&self, key: u128, payload: &[u8], pc: &[u8]) -> bool {
        let Some(own) = self.stores.as_ref().and_then(|s| s.own.as_ref()).filter(|own| own.has(key)) else { return false };
        own.build(key, Some(build_sum(&record_id(LiveKind::Code, &code_record(payload, pc))))).is_some_and(|(row, _)| own.readable(&row))
    }

    pub fn reject(&mut self, key: u128) {
        self.out.code.retain(|c| c.key != key);
        self.out.rejected.insert(key);
        self.made.remove(&key);
        self.builds.fetch_add(1, Ordering::Relaxed);
    }

    /// The tiers of the stored builds under `key`.
    pub fn tiers(&self, key: u128) -> Vec<u8> {
        self.stores.as_ref().and_then(|s| s.each().map(|p| p.tiers(key)).find(|t| !t.is_empty())).unwrap_or_default()
    }

    /// Whether the app's store has, or gets, code of `key`.
    pub fn has(&self, key: u128) -> bool { self.made(key) || self.stores.as_ref().is_some_and(|s| s.has(key)) }

    /// Whether this run built `key`.
    pub fn made(&self, key: u128) -> bool { self.made.get(&key).is_some_and(|m| m.tier.is_some()) }

    /// The build this run takes for `key`'s, in a store: the one it linked, else the best.
    fn stored(&self, key: u128) -> Option<(&StorePage, LiveRow, u64)> {
        let sum = self.linked.get(&key).copied();
        self.stores.as_ref()?.opened().find_map(|p| p.build(key, sum).map(|(row, sum)| (p, row, sum)))
    }

    /// That build's tier, and which it is: what this run made comes first.
    pub fn build(&self, key: u128) -> Option<(u8, u64)> {
        if let Some(m) = self.made.get(&key) { return m.tier.map(|t| (t, m.sum)); }
        self.stored(key).map(|(_, row, sum)| (row.tier, sum))
    }

    /// Whether the app's store has `key`'s build `sum`, and it is one for this run.
    pub fn stores_build(&self, key: u128, sum: u64) -> bool {
        self.stores.as_ref().and_then(|s| s.own.as_ref()).is_some_and(|own| own.build(key, Some(sum)).is_some())
    }

    pub fn entry(&self, key: u128) -> Option<LiveEntry> {
        if let Some(m) = self.made.get(&key).filter(|m| m.tier.is_some()) { return LiveEntry::new(Bytes::of(&m.bytes)); }
        self.stored(key).and_then(|(page, row, _)| page.bytes(&row)).and_then(LiveEntry::new)
    }

    /// The object of `key`.
    pub fn object_bytes(&self, key: u128) -> Option<Bytes> {
        if let Some(m) = self.made.get(&key).filter(|m| m.tier.is_none()) { return Some(Bytes::of(&m.bytes)); }
        self.stores.as_ref()?.opened().find_map(|p| p.object(key))
    }

    /// The rows linked from other apps' stores go to this app's, which is told what of it is damaged.
    fn adopt(&mut self) {
        let foreign = std::mem::take(&mut self.foreign);
        let Some(stores) = &self.stores else { return };
        if let Some(own) = &stores.own { self.out.damaged.extend(lock(&own.damaged).iter().copied()); }
        let Some(others) = stores.others.get() else { return };
        let mut seen = HashSet::new();
        for (at, n) in foreign { others[at].export(n, &mut seen, &mut self.out.adopted); }
    }
}

impl Cache {
    /// The cache keeps what it builds for its app's store, and links from `stores`.
    pub(crate) fn attach_stores(&mut self, stores: Option<Stores>) -> Arc<AtomicUsize> {
        self.live.on = self.mode == Mode::On;
        self.live.stores = stores.map(Arc::new);
        self.note_stored_code();
        self.live.builds.clone()
    }

    /// Whether this is an embedded run's cache, whose flushes write its app's store.
    pub(crate) fn writes_store(&self) -> bool { self.live.sink.is_some() }

    /// What an embedded run's next flush writes of its app's store. None: its flushes write none.
    pub(crate) fn store_write(&self) -> Option<StoreWrite> {
        if !self.writes_store() { return None; }
        let out = &self.live.out;
        let held = self.live.stores.as_ref().and_then(|s| s.own()).map_or(0, |own| own.rows_held());
        let made = (out.code.len() + out.objects.len()) as u64;
        let bytes = out.code.iter().map(|c| c.bytes.len()).chain(out.objects.iter().map(|o| o.bytes.len())).sum::<usize>() as u64;
        let rows = held + made;
        Some(StoreWrite { held, made, memory: rows * StoreWrite::ROW + 2 * bytes, disk: rows * StoreWrite::STORED_ROW + bytes })
    }

    /// The stores attached, for the log.
    pub(crate) fn stores_line(&self) -> String {
        match self.live.stores.as_deref() {
            Some(s) => match s.own() {
                Some(own) => format!("the app's store has {} rows", own.rows_held()),
                None => "the app has no store yet, others do".into(),
            }
            None => "nothing stored yet".into(),
        }
    }

    /// What this run has for its app's store since the last call, on the owner; and how many
    /// batches it took so far.
    pub(crate) fn take_live(&mut self) -> (LiveBatch, u32) {
        self.live.adopt();
        let mut out = std::mem::take(&mut self.live.out);
        let batch = self.live.batch;
        self.live.batch += 1;
        if out.is_empty() { return (out, batch); }
        out.used = self.linked_key.values().map(|k| (*k, self.live.linked.get(k).copied())).collect();
        let mut ambiguous = Vec::new();
        let (late, moved) = match &self.live.lease {
            None => (crate::sip::late_inputs(), crate::sip::late_moved()),
            Some(pool_lease::Lease::Producer(inputs)) => {
                let Some(late) = inputs.snapshot() else { return (LiveBatch::default(), batch) };
                let names = pool_lease::named_crates(&self.crate_names);
                if self.crate_by_ident.len() != self.crate_ident.len() || late.iter().any(|(name, ..)| !names.contains_key(name.as_str())) {
                    return (LiveBatch::default(), batch);
                }
                for (i, name) in self.crate_names.iter().enumerate() {
                    if names[name.as_str()].is_none() { ambiguous.push(i as u32); }
                }
                (late, Vec::new())
            }
            Some(_) => return (LiveBatch::default(), batch),
        };
        let mut ledgers: HashMap<u32, Option<u128>> = HashMap::new();
        let mut made = Vec::new();
        out.code.retain_mut(|c| {
            let ledger = *ledgers.entry(c.krate).or_insert_with(|| {
                self.crate_closure.get(c.krate as usize)?;
                // Never assign a shared name's reads to one of its nodes.
                // An independent dependency can still certify its own code.
                if ambiguous.iter().any(|&id| self.domains().sees_all(c.krate, &[id])) { return None; }
                if self.reads_moved(c.krate, false, &moved) { return None; }
                let bytes = self.code_ledger(c.krate, &late);
                let id = record_id(LiveKind::Ledger, &bytes);
                let key = u128::from_le_bytes(*id.0.first_chunk()?);
                made.push(LiveObject { key, id, kind: LiveKind::Ledger, bytes: Arc::new(bytes), needs: Vec::new() });
                Some(key)
            });
            c.needs.extend(ledger);
            ledger.is_some()
        });
        out.objects.extend(made);
        (out, batch)
    }

    /// `stores`, opened after the batches up to `batch` went in, take the place of those the run
    /// started with, and of the builds in those batches.
    pub(crate) fn reopen_stores(&mut self, stores: Stores, batch: u32) {
        let capture = self.pool_capture.is_some();
        let live = &mut self.live;
        live.adopt();
        if !capture { live.stores = Some(Arc::new(stores)); }
        live.made.retain(|_, m| m.batch > batch);
    }
}

impl Linker {
    /// The best stored build of `key` that holds for this run, linked for slot `id`. None: there is
    /// none; Some(None): what there is does not link here. `twin`: `key` is its unverified twin's,
    /// whose provisional code stays the twin's own.
    pub(super) fn link_live<'src>(&mut self, u: &mut Unit, id: u32, key: u128, twin: bool) -> Option<Option<LinkedRow<'src>>> {
        let stores = self.cache().live.stores.clone()?;
        let (mut stale, mut failed) = (false, false);
        for (at, page) in stores.each().enumerate() {
            let (builds, others) = page.builds(key);
            stale |= others;
            for (n, row) in builds {
                if twin && row.tier == TIER_O3 | TIER_PROVISIONAL { continue; }
                let Some(bytes) = page.bytes(&row) else { stale = true; continue };
                let Some((payload, pc)) = code_parts(&bytes) else { continue };
                if page.ledger.required && payload_tier(payload) != Some(row.tier) { stale = true; continue; }
                if self.check_inputs(u, payload, None) != Some(true) { stale = true; continue; }
                let Some(linked) = self.link_entry(u, id, payload, None, PcSource::Pending(pc), None) else { failed = true; continue };
                let sum = page.index().and_then(|index| StorePage::sum(&index, &row));
                let c = self.cache();
                if let Some(sum) = sum { c.live.linked.insert(key, sum); }
                match at.checked_sub(stores.own.iter().len()) { Some(other) => c.live.foreign.push((other, n)), None => {} }
                c.rec_tier.insert(key, row.tier);
                return Some(Some(linked));
            }
        }
        if stale && !twin {
            self.cache().cert_rejected.insert(key);
            self.cache().stats.cert_rejects += 1;
            warm_count::add(warm_count::INVALIDATED, 1);
            trace_lookup(u, id, "cert:stale");
        }
        failed.then_some(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::pool_gc::{collect, GcPolicy};
    use crate::cache::pool_pack::{plan_live, publish_rebased, MutationGate, tests::{committed, key, writer, MemFile, MemPool}};
    use relax_pool_wire::Cancel;

    const ENV: Digest32 = Digest32([7; 32]);
    const CRATE: u32 = 3;

    #[test]
    fn desktop_pages_reads_only_the_catalog_and_merges_profiles_by_age() {
        use crate::cache::pool_index::{CatalogModel, PageModel};
        use relax_pool_wire::GenTuple;

        #[derive(Clone)]
        struct RootOnly(SelectorV2, Arc<Vec<u8>>);
        impl PoolLease for RootOnly {
            fn selector(&self) -> &SelectorV2 { &self.0 }
        }
        impl PoolReader for RootOnly {
            type Lease = Self;
            fn pin_generation(&self) -> Result<Option<Self>, PoolError> { Ok(Some(self.clone())) }
            fn file_len(&self, _: &Self, file: PoolFile) -> Result<u64, PoolError> {
                assert_eq!(file, PoolFile { kind: PoolFileKind::Index, id: self.0.current.index_id });
                Ok(self.1.len() as u64)
            }
            fn map_file(&self, lease: &Self, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
                self.file_len(lease, file)?;
                Ok(None)
            }
            fn read_at(&self, lease: &Self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
                assert_eq!((offset, out.len() as u64), (0, self.file_len(lease, file)?));
                out.copy_from_slice(&self.1);
                Ok(())
            }
        }

        let page = |kind, n: u8| PageModel { kind, seal: Digest32([n; 32]), written: n.into(), file: FileId16([n; 16]),
            file_len: 1024, head_sha256: Digest32([n + 1; 32]), packs: Vec::new() };
        let a = AppKey { profile_digest: Digest32([1; 32]), ..key(1) };
        let b = AppKey { profile_digest: Digest32([2; 32]), ..a };
        let mut catalog = CatalogModel::default();
        catalog.apps.insert(a, vec![page(PageKind::Image, 3), page(PageKind::Image, 1), page(PageKind::Store, 5)]);
        catalog.apps.insert(b, vec![page(PageKind::Image, 4)]);
        catalog.apps.insert(key(2), vec![page(PageKind::Image, 2)]);
        let bytes = Arc::new(catalog.encode(5).unwrap());
        let tuple = GenTuple { generation: 5, index_id: FileId16([6; 16]), root_len: bytes.len() as u64, root_sha256: WireSha.sha256(&bytes) };
        let mut root = RootOnly(SelectorV2::new(tuple, None).unwrap(), bytes);
        let lease = PoolGenerationLease::pin(Arc::new(root.clone())).unwrap().unwrap();
        assert_eq!(lease.desktop_pages(a.app_id_digest).unwrap(),
            [page(PageKind::Image, 4).entry(b), page(PageKind::Image, 3).entry(a), page(PageKind::Image, 1).entry(a)]);
        assert!(lease.desktop_pages(key(3).app_id_digest).unwrap().is_empty());
        root.0.current.root_sha256.0[0] ^= 1;
        let bad = PoolGenerationLease::pin(Arc::new(root)).unwrap().unwrap();
        assert!(bad.desktop_pages(a.app_id_digest).is_err());
        assert!(lease.map_file(&bad, PoolFile { kind: PoolFileKind::Index, id: tuple.index_id }).is_err());
    }

    #[test]
    fn embedded_launch_and_front_restore_hold_the_same_upkeep_queue() {
        isolated_test!(embedded_launch_and_front_restore_hold_the_same_upkeep_queue);
        let launch = UpkeepHold::new();
        let gate = crate::jit::HydrateGate::deferred();
        gate.set_progress(1, "Restoring");
        let (tx, rx) = std::sync::mpsc::channel();
        owe_upkeep(move || tx.send(()).unwrap());
        drop(launch);
        assert!(UpkeepHold::is_held() && rx.try_recv().is_err());
        let nested = UpkeepHold::new();
        gate.mark_ready();
        assert!(UpkeepHold::is_held() && rx.try_recv().is_err());
        drop(nested);
        assert!(!UpkeepHold::is_held());
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn embedded_leased_flush_publishes_a_cold_body() {
        isolated_test!(embedded_leased_flush_publishes_a_cold_body);
        use crate::cache::pool_desktop::DesktopPool;
        use crate::cache::pool_pack::{MergeBatch, tests::{Bodies, install, prove_fixture, seal, shared_cert}};
        use crate::cache::pool_publish::{PublishOutcome, PublishRequest};
        use crate::cache::tests::{open_test_cache, slot, snapshot_dir, unit_over};
        use relax_pool_wire::TierRank;

        crate::borrowck::lazy::disable_gandalf();
        PoolBackendMode::select_for_tests(PoolBackendMode::PoolV2);
        let dir = snapshot_dir("leased-sink", "#![no_std]\npub fn cold() -> u64 { 73 }");
        let (mut u, crates) = unit_over(&dir, &[("app", &[])]);
        let id = slot(&u, crates["app"], "cold");
        let pool = Arc::new(PoolPublisher::new(DesktopPool::open(&dir.join("code"), Mode::On).unwrap()));
        let source = SourceFence { sequence: 0, seal: seal(1).source_seal };
        let request = PublishRequest { source, overlay_gen: 7, attempts: 1, cancel: &NeverCancel };
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O1, 64);
        let batch = MergeBatch { apps: vec![install(1, &[1], 1, &[])], functions: bodies.candidates(), data: vec![] };
        assert!(matches!(pool.publish_promotion(request, &batch, &mut prove_fixture, &PackGoals::default()), PublishOutcome::Committed(_)));
        let boot = Arc::new(PoolGenerationLease::pin(pool.clone()).unwrap().unwrap());
        let flags = pool_runtime::host_abi_flags(&u.session.options);
        let attach = |unit: &Unit, generation| {
            let mut cache = open_test_cache(unit, &dir.join("run"));
            LivePoolSession::attach_embedded_leased(&mut cache, generation, key(1), flags, Arc::new(|| (0, 7)), source, 7).unwrap();
            assert!(cache.writes_store());
            cache
        };
        let mut cache = attach(&u, boot.clone());
        let (code, pc, relocs, features) = crate::owner::call(crate::owner::Class::Program, || {
            // SAFETY: the isolated test owns this unit and its cold slot on the program owner.
            unsafe { crate::jit::compile_fn_with_features(&mut *u, id) }.unwrap()
        });
        cache.record(&u, id, &code, &relocs, &pc, features);
        let body = cache.slot_key(&u, id).unwrap();
        let expected = cache.live.entry(body).unwrap();
        let (_, sum) = cache.live.build(body).unwrap();
        assert!(cache.take_live_flush()().unwrap() > 0);
        cache.adopt_flush();
        assert!(cache.live.stores_build(body, sum));
        let current = Arc::new(PoolGenerationLease::pin(pool.clone()).unwrap().unwrap());
        assert_ne!(boot.selector(), current.selector());
        assert_eq!(current.desktop_image(key(1).app_id_digest, Some).unwrap(), Some(seal(1)));
        assert!(!attach(&u, boot).live.has(body));
        let reloaded = attach(&u, current).live.entry(body).unwrap();
        assert_eq!((reloaded.payload(), reloaded.pc()), (expected.payload(), expected.pc()));
        drop((cache, pool, u));
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct Store { pool: MemPool, gate: MutationGate, ids: FileIds }

    /// What a run adds, as its cache would.
    fn batch(fill: impl FnOnce(&mut Live)) -> LiveBatch {
        let mut live = Live::default();
        fill(&mut live);
        live.out
    }

    fn build(live: &mut Live, key: u128, tier: u8, text: &[u8], needs: &[u128]) {
        live.needs = needs.to_vec();
        live.code(key, tier, CRATE, text, b"pc");
    }

    fn object(live: &mut Live, key: u128, text: &[u8], needs: &[u128]) {
        live.needs = needs.to_vec();
        live.object(key, text.to_vec());
    }

    fn sum(text: &[u8]) -> u64 { build_sum(&record_id(LiveKind::Code, &code_record(text, b"pc"))) }

    impl Store {
        fn new(seed: u64) -> Store {
            let pool = MemPool::default();
            pool.lock().paged = true;
            Store { pool, gate: MutationGate::new(), ids: FileIds::seeded(seed) }
        }

        fn publish(&self, app: u32, starts: bool, batch: &LiveBatch) -> MergeReport {
            self.publish_cut(app, starts, batch, PackGoals { frame_raw: 256, pack_raw: 1024, dict: None })
        }

        fn publish_cut(&self, app: u32, starts: bool, batch: &LiveBatch, goals: PackGoals) -> MergeReport {
            let change = LiveChange::new(key(app), ENV, starts, batch);
            let source = || SourceFence::default();
            let w = writer(&self.gate, &self.ids, &source);
            committed(publish_rebased(&self.pool, &w, |inc| plan_live(inc, &change, &goals, w.ids, w.cancel as &dyn Cancel).map(Some)).unwrap().unwrap()).1
        }

        fn open(&self, app: u32, env: Digest32) -> Option<Stores> {
            let pool = self.pool.clone();
            let files = move |_: &MemPool, _: &<MemPool as PoolReader>::Lease, _: &[PoolFile]| {
                let pool = pool.clone();
                Ok(Box::new(move |file, at, out: &mut [u8]| {
                    let lease = pool.pin_generation()?.ok_or(PoolError::NotFound)?;
                    pool.read_at(&lease, file, at, out)
                }) as ReadFile)
            };
            Stores::open(Arc::new(self.pool.clone()), key(app), env, Arc::new(|ledger: &[u8]| (ledger != b"of a module").then_some(ledger != b"moved")), files).unwrap()
        }

        /// The texts of `app`'s builds under `key`, the one a start takes first.
        fn texts(&self, app: u32, key: u128) -> Vec<Vec<u8>> {
            let stores = self.open(app, ENV).unwrap();
            let own = stores.own().unwrap();
            own.builds(key).0.into_iter().map(|(_, row)| LiveEntry::new(own.bytes(&row).unwrap()).unwrap().payload().to_vec()).collect()
        }
    }

    /// A key keeps the builds of every state of its source, the best first, and the one a start
    /// ran stays young: the others go when no start used them for long.
    #[test]
    fn builds_stay_until_no_start_uses_them() {
        let s = Store::new(1);
        s.publish(1, true, &batch(|l| { build(l, 1, TIER_O1, b"first", &[]); build(l, 2, TIER_O1, b"other", &[]) }));
        s.publish(1, true, &batch(|l| { build(l, 1, TIER_O1, b"edited", &[]); build(l, 1, TIER_O2, b"hot", &[]) }));
        assert_eq!(s.texts(1, 1), [&b"hot"[..], b"edited", b"first"]);
        let again = s.publish(1, false, &batch(|l| build(l, 1, TIER_O2, b"hot", &[])));
        assert_eq!((again.records_reused, again.records_written, again.packs_written), (1, 0, 0));
        // Each start uses the first state's build of 1, and the best of 2's, whichever that is.
        for n in 0..=KEPT_STARTS {
            let mut b = batch(|l| build(l, 9, TIER_O1, &[n], &[]));
            b.used.extend([(1, Some(sum(b"first"))), (2, None)]);
            s.publish(1, true, &b);
        }
        assert_eq!((s.texts(1, 1), s.texts(1, 2)), (vec![b"first".to_vec()], vec![b"other".to_vec()]));
        // Within one run a later batch ages nothing.
        for n in 0..=KEPT_STARTS { s.publish(1, false, &batch(|l| build(l, 10, TIER_O1, &[n], &[]))); }
        assert_eq!(s.texts(1, 1), [b"first"]);
    }

    /// The objects and ledgers a build needs stay with it and go with it; a build whose objects
    /// are not stored is not stored either, and a body the borrow checker refused is in no store.
    #[test]
    fn a_build_is_stored_whole_or_not() {
        let s = Store::new(2);
        s.publish(1, true, &batch(|l| {
            object(l, 100, b"leaf", &[]);
            object(l, 101, b"node", &[100]);
            object(l, 102, b"apart", &[]);
            build(l, 1, TIER_O1, b"whole", &[101]);
            build(l, 2, TIER_O1, b"lacks", &[104]);
            build(l, 3, TIER_O1, b"refused later", &[102]);
        }));
        let held = |s: &Store| {
            let stores = s.open(1, ENV).unwrap();
            let own = stores.own().unwrap();
            ([1, 2, 3].map(|k| own.has(k)), [100, 101, 102].map(|k| own.object(k).map(|b| b.to_vec())))
        };
        let some = |b: &[u8]| Some(b.to_vec());
        assert_eq!(held(&s), ([true, false, true], [some(b"leaf"), some(b"node"), some(b"apart")]));
        s.publish(1, true, &batch(|l| l.reject(3)));
        assert_eq!(held(&s), ([true, false, false], [some(b"leaf"), some(b"node"), None]));
        // A run that made the body and then refused it stores neither.
        let b = batch(|l| { build(l, 3, TIER_O1, b"again", &[]); l.reject(3) });
        assert!(!b.is_empty() && b.code.is_empty());
    }

    /// A build whose macros would read something else by now is none for this run, nor one of a
    /// crate it does not have: not to link, not for the startup image and not as a reason to keep
    /// the code made in its place. The build beside it is.
    #[test]
    fn a_moved_ledger_keeps_its_builds_out() {
        let s = Store::new(3);
        let mut b = batch(|l| {
            object(l, 100, b"object", &[]);
            build(l, 1, TIER_O1, b"held", &[100, 200]);
            build(l, 1, TIER_O2, b"stale", &[100, 201]);
            build(l, 2, TIER_O2, b"stale too", &[201]);
            build(l, 3, TIER_O2, b"of a module", &[202]);
        });
        for (key, text) in [(200, &b"same"[..]), (201, b"moved"), (202, b"of a module")] {
            b.objects.push(LiveObject { key, id: record_id(LiveKind::Ledger, text), kind: LiveKind::Ledger, bytes: Arc::new(text.to_vec()), needs: vec![] });
        }
        s.publish(1, true, &b);
        let stores = s.open(1, ENV).unwrap();
        let own = stores.own().unwrap();
        let tiers = |key| { let (builds, others) = own.builds(key); (builds.iter().map(|(_, r)| r.tier).collect::<Vec<_>>(), others) };
        assert_eq!([1, 2, 3].map(tiers), [(vec![TIER_O1], true), (vec![], true), (vec![], true)]);
        assert_eq!([1, 2, 3].map(|key| (own.has(key), own.tiers(key).len())), [(true, 1), (false, 0), (false, 0)]);
        let best = own.build(1, None).map(|(row, sum)| (row.tier, sum));
        assert_eq!(best, Some((TIER_O1, sum(b"held"))));
        assert!(own.build(1, Some(sum(b"stale"))).is_none() && own.build(2, None).is_none());
    }

    #[test]
    fn lease_store_requires_complete_code_and_an_explicit_ledger() {
        let s = Store::new(31);
        let mut b = batch(|l| {
            object(l, 100, b"data", &[]);
            build(l, 1, TIER_O3, b"complete", &[100, 200]);
            build(l, 2, TIER_O3, b"absent", &[]);
            build(l, 3, TIER_O3, b"data only", &[100]);
            build(l, 4, TIER_O3 | TIER_PROVISIONAL, b"stand-in", &[200]);
            build(l, 5, TIER_BASE | TIER_PROVISIONAL, b"unverified", &[200]);
        });
        b.objects.push(LiveObject { key: 200, id: record_id(LiveKind::Ledger, b"same"), kind: LiveKind::Ledger,
            bytes: Arc::new(b"same".to_vec()), needs: vec![] });
        s.publish(1, true, &b);
        let mut stores = s.open(1, ENV).unwrap();
        let own = stores.own.as_mut().unwrap();
        own.ledger.required = true;
        assert_eq!([1, 2, 3, 4, 5].map(|key| own.has(key)), [true, false, false, false, false]);
    }

    /// An app finds what other apps stored since, for the same code generator and machine alone.
    /// What it links of theirs its own store names too, without a second copy of the bytes.
    #[test]
    fn an_app_takes_over_what_it_links_of_anothers() {
        let s = Store::new(4);
        s.publish(1, true, &batch(|l| {
            object(l, 100, b"shared object", &[]);
            build(l, 1, TIER_O1, b"shared", &[100]);
            build(l, 2, TIER_O1, b"not linked", &[]);
        }));
        assert!(s.open(2, Digest32([8; 32])).is_none(), "another machine's");
        let mut live = Live { stores: s.open(2, ENV).map(Arc::new), ..Default::default() };
        let stores = live.stores.clone().unwrap();
        assert!(stores.own().is_none() && !live.has(1));
        let (at, page) = stores.each().enumerate().next().unwrap();
        live.foreign.push((at, page.builds(1).0[0].0));
        live.adopt();
        assert_eq!(live.out.adopted.len(), 2, "the build and its object");
        let taken = s.publish(2, true, &live.out);
        assert_eq!((taken.records_written, taken.packs_written), (0, 0));
        assert_eq!(s.texts(2, 1), [b"shared"]);
        let stores = s.open(2, ENV).unwrap();
        assert_eq!(stores.own().unwrap().object(100).as_deref(), Some(&b"shared object"[..]));
        assert!(!stores.own().unwrap().has(2));
        // The first app's page goes: the pack stays for the second's, which still reads it.
        s.publish(1, true, &batch(|l| { l.reject(1); l.reject(2) }));
        collect(&s.pool, &s.gate, &GcPolicy { sweep: true, measure_dead: true }, &NeverCancel).unwrap();
        assert_eq!(s.texts(2, 1), [b"shared"]);
    }

    /// A store takes its smallest packs in as more come, and what is left of one whose builds
    /// went: every build it has stays as it was made.
    #[test]
    fn a_store_stays_in_few_packs() {
        let s = Store::new(6);
        let packs = |s: &Store| {
            let stores = s.open(1, ENV).unwrap();
            stores.own().unwrap().packs.values().map(|p| p.entry.file_len).collect::<Vec<_>>()
        };
        let builds = 2 * PACKS as u128;
        let mut most = 0;
        for n in 1..=builds {
            s.publish_cut(1, false, &batch(|l| build(l, n, TIER_O1, &n.to_le_bytes(), &[])), PackGoals::store());
            most = most.max(packs(&s).len());
        }
        assert_eq!(most, PACKS + 1);
        for n in 1..=builds { assert_eq!(s.texts(1, n), [n.to_le_bytes()]); }
        // Eight bodies in one pack, until seven of them go.
        let body = |n: u32| (0..500 * n).rev().take(500).flat_map(|i| WireSha.sha256(&i.to_le_bytes()).0).collect::<Vec<u8>>();
        let goals = PackGoals::store();
        s.publish_cut(1, false, &batch(|l| for n in 1..=8 { build(l, 1000 + n as u128, TIER_O1, &body(n), &[]) }), goals.clone());
        assert!(packs(&s).iter().any(|len| *len > 8 * 16_000));
        let did = s.publish_cut(1, false, &batch(|l| for n in 1..=7 { l.reject(1000 + n) }), goals);
        assert_eq!((did.packs_retired, did.records_written), (1, 1));
        assert!(packs(&s).iter().all(|len| *len < 2 * 16_000));
        assert_eq!(s.texts(1, 1008), [body(8)]);
        // Another app links one body from each of many packs: they are the first app's too.
        for n in 1..=PACKS as u128 { s.publish_cut(3, false, &batch(|l| build(l, 2000 + n, TIER_O1, &[n as u8], &[])), PackGoals::store()); }
        let mut live = Live { stores: s.open(4, ENV).map(Arc::new), ..Default::default() };
        let stores = live.stores.clone().unwrap();
        let (at, page) = stores.each().enumerate().find(|(_, p)| p.has(2001)).unwrap();
        live.foreign.extend((1..=PACKS as u128).map(|n| (at, page.builds(2000 + n).0[0].0)));
        live.adopt();
        build(&mut live, 3000, TIER_O1, b"its own", &[]);
        let did = s.publish_cut(4, true, &live.out, PackGoals::store());
        assert_eq!((did.packs_retired, did.records_written), (0, 1));
        assert_eq!(s.texts(4, 2001), [[1]]);
    }

    /// A damaged pack loses the builds in it and no other, and a damaged page starts the store
    /// again: neither is an error, and no damaged byte is ever linked.
    #[test]
    fn damage_is_code_made_again() {
        let s = Store::new(5);
        s.publish(1, true, &batch(|l| build(l, 1, TIER_O1, &[1; 300], &[])));
        s.publish(1, true, &batch(|l| build(l, 2, TIER_O1, &[2; 300], &[])));
        let pack_of = |key: u128| {
            let stores = s.open(1, ENV).unwrap();
            let own = stores.own().unwrap();
            own.index().unwrap().data(own.builds(key).0[0].1.record.into()).unwrap().locator
        };
        let flip = |file: PoolFile, at: usize| {
            let mut st = s.pool.lock();
            let MemFile::Bytes(b) = &st.files[&file] else { unreachable!() };
            let mut b = b.to_vec();
            b[at] ^= 1;
            st.files.insert(file, MemFile::Bytes(Arc::new(b)));
        };
        flip(PoolFile { kind: PoolFileKind::Pack, id: pack_of(1).pack_id }, PackLayout::HEAD_LEN + 40);
        let mut live = Live { stores: s.open(1, ENV).map(Arc::new), ..Default::default() };
        let read = |live: &Live, key: u128| live.entry(key).map(|e| e.payload().to_vec());
        assert_eq!((read(&live, 1), read(&live, 2)), (None, Some(vec![2; 300])));
        // The run makes the build again, and the store takes it in the damaged one's place.
        assert!(!live.holds(1, &[1; 300], b"pc") && live.holds(2, &[2; 300], b"pc"));
        build(&mut live, 1, TIER_O1, &[1; 300], &[]);
        live.adopt();
        assert_eq!(s.publish(1, true, &live.out).records_written, 1);
        assert_eq!((s.texts(1, 1), s.texts(1, 2)), (vec![vec![1; 300]], vec![vec![2; 300]]));
        let pages: Vec<_> = s.pool.lock().files.keys().copied().filter(|f| f.kind == PoolFileKind::Index).collect();
        for page in pages {
            if s.pool.lock().selector.unwrap().current.index_id == page.id { continue; }
            let len = s.pool.lock().files[&page].len() as usize;
            flip(page, len - 1);
        }
        assert!(Stores::open(Arc::new(s.pool.clone()), key(1), ENV, Arc::new(|_: &[u8]| Some(true)), |_: &MemPool, _: &<MemPool as PoolReader>::Lease, _: &[PoolFile]| Err(PoolError::Io)).is_err());
        s.publish(1, true, &batch(|l| build(l, 1, TIER_O1, &[1; 300], &[])));
        assert_eq!(s.texts(1, 1), [[1; 300]]);
        assert!(!s.open(1, ENV).unwrap().own().unwrap().has(2));
    }
}
