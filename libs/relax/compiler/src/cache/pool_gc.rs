//! Collection of Relax's global function pool (relax_pool_wire; pool_pack.rs writes it): a
//! reachability mark over every generation anything can still read, a sweep of only the files
//! nothing reaches, locality compaction of packs that turned mostly dead, and the disk accounting
//! that says where the bytes are.
//!
//! The mark: the current generation and the advertised previous one, each with its full closure
//! (every pack its root lists: all retained apps' hot and cold records, whatever their size); both
//! tuples of every live reader lease (packs it never opened included); and every file a live stage
//! claims. There is no size cap: an app is retained until `retire_app` drops it or a merge
//! supersedes its rows. A root the mark cannot read or decode stops the collection: it never
//! sweeps on a partial mark.
//!
//! The sweep removes the unmarked files the scan listed, roots before packs, while the collector
//! holds the store's collection session (on the desktop the selector lock, exclusive, across scan
//! and sweep). A file staged after the listing is not in it. A file listed was claimed before
//! it was linked, so the claims read after the listing hold it unless its stage ended. A new
//! claim on a listed file waits for the sweep on desktop and invalidates the mark on the PAL.
//!
//! Compaction copies only the live records of packs at or past a dead-ratio into fresh packs
//! (shared startup objects first, then each app's startup cohort), rewrites every locator in a new
//! generation with every logical identity kept, and publishes it by compare. The packs it
//! replaced stay while the previous generation names them or a lease pins them; once the previous
//! generation is retired ([`retire_previous`]) and no lease holds them, a collection sweeps them.

use super::pool_desktop::DesktopPool;
use super::pool_io::{self, pool_error, read_selector, PoolLayout};
use super::pool_index::{is_paged, CatalogModel, OpenPage};
use super::pool_pack::{locality_order, publish_merge, publish_rebased, read_whole, AppChange, Incumbent, IndexModel, MergeBatch, MergePlan,
    MergeReport, MutationGate, PackGoals, PackRecord, PackStream, PagedPlan, PageEdit, Plan, PoolOpError, Published, Root, Writer, WireSha};
use relax_pool_wire::frame::{PackLayout, PackTables};
use relax_pool_wire::index::{FunctionEntry, Index, PackEntry, Section};
use relax_pool_wire::page::{Catalog, PageEntry, PageKind};
use relax_pool_wire::recipe::{AppKey, AppSeal};
use relax_pool_wire::record::{Record, StampedFnRecord};
use relax_pool_wire::{to_usize, Cancel, Digest32, FileId16, GenTuple, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolPublisher, PoolReader, PoolStager,
    SelectorV2, WireError, SELECTOR_LEN};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn invalid(field: &'static str) -> WireError {
    WireError::Invalid { field }
}

/// What a store shows its collector: the selector, then every pool file with its length, then
/// the selectors live leases pinned, then the files live stages claim, read in that order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolScan {
    pub selector: Option<SelectorV2>,
    pub files: Vec<(PoolFile, u64)>,
    pub leases: Vec<SelectorV2>,
    pub claims: Vec<PoolFile>,
    /// What dead processes left: it pins nothing, and the cleanup removes it.
    pub debris: Debris,
}

/// Leases and stages whose owners died, and a selector write a dead publisher left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Debris {
    pub dead_leases: u64,
    pub dead_stages: u64,
    pub stale_selector_tmp: bool,
}

/// A store's collection: exclude new pins, claims and publications across the scan and sweep,
/// or refuse removal once one invalidates the scan.
pub trait CollectSession {
    fn scan(&mut self) -> Result<PoolScan, PoolError>;
    fn read_at(&mut self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError>;
    /// Removes a file the scan listed and the mark left unreached.
    fn remove(&mut self, file: PoolFile) -> Result<(), PoolError>;
    /// Removes the debris the scan found.
    fn clean_debris(&mut self) -> Result<Debris, PoolError>;
}

/// A store that can be collected. A store that writes nothing (read-only, verify, or one whose
/// publish ended Unknown) refuses to begin.
pub trait CollectBackend {
    type Session<'a>: CollectSession
    where
        Self: 'a;

    fn begin_collect(&self) -> Result<Self::Session<'_>, PoolError>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcPolicy {
    /// Remove the unreached files and the debris; otherwise only account.
    pub sweep: bool,
    /// Read the current generation's pack tables to measure its dead bytes.
    pub measure_dead: bool,
}

/// Where the pool's bytes are. Each file counts once, in the first category that holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Files of the current generation's closure.
    pub named_live_bytes: u64,
    /// Files only the advertised previous generation names.
    pub superseded_previous_bytes: u64,
    /// Files only live leases' generations name.
    pub leased_pinned_bytes: u64,
    /// Files no generation names: claimed by live stages, or orphans the sweep removes.
    pub staged_orphan_bytes: u64,
    /// Decoded record bytes in the current generation's packs that no current row locates
    /// (measured with `GcPolicy::measure_dead`): what compaction would reclaim.
    pub dead_in_pack_bytes: u64,
    /// The apps the current generation retains, all of them, whatever their size.
    pub retained_apps: u64,
    /// Files a generation names that the store does not hold (damage, reported, never swept).
    pub missing_files: u64,
    pub removed: Vec<PoolFile>,
    pub reclaimed_bytes: u64,
    pub debris: Debris,
}

/// Why a file is kept, strongest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    Current,
    Previous,
    Leased,
    Staged,
}

/// Every file a root's readers can open: its packs, those its rows locate into, and its pages.
fn root_files(bytes: &[u8], tuple: GenTuple, cancel: &dyn Cancel) -> Result<(u64, Vec<PoolFile>), PoolOpError> {
    if is_paged(bytes) {
        pool_io::check_cancel(cancel)?;
        let catalog = CatalogModel::decode(&Catalog::decode(bytes, tuple, &WireSha)?)?;
        pool_io::check_cancel(cancel)?;
        return Ok((catalog.apps.len() as u64, catalog.files().collect()));
    }
    let index = Index::decode_with(bytes, tuple, &WireSha, cancel).map_err(|e| {
        if matches!(e, WireError::Invalid { field: "cancelled" }) {
            PoolOpError::Pool(PoolError::Cancelled)
        } else {
            e.into()
        }
    })?;
    let mut packs = HashSet::new();
    for i in 0..index.count(Section::Packs) {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        packs.insert(index.pack(i)?.pack_id);
    }
    for i in 0..index.count(Section::Functions) {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        let f = index.function(i)?;
        packs.insert(f.locator.pack_id);
        packs.extend(f.cert_locator.map(|c| c.pack_id));
    }
    for i in 0..index.count(Section::Data) {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        packs.insert(index.data(i)?.locator.pack_id);
    }
    Ok((index.count(Section::Apps), packs.into_iter().map(|id| PoolFile { kind: PoolFileKind::Pack, id }).collect()))
}

/// The tables a generation's readers take records by: those of each page, or its one index.
/// `read` gives a page's bytes.
fn root_tables(bytes: &[u8], tuple: GenTuple, cancel: &dyn Cancel, read: &mut dyn FnMut(&PageEntry) -> Result<Vec<u8>, PoolOpError>)
    -> Result<Vec<IndexModel>, PoolOpError> {
    if !is_paged(bytes) { return Ok(vec![IndexModel::decode(&Index::decode_with(bytes, tuple, &WireSha, cancel)?)?]); }
    let catalog = Catalog::decode(bytes, tuple, &WireSha)?;
    catalog.pages().map(|page| {
        let page = page?;
        Ok(IndexModel::decode(&OpenPage::open(read(&page)?, &page, cancel)?.index()?)?)
    }).collect()
}

/// The packs `models` locate into, and the records each holds that one of them reads.
fn live_packs(models: &[IndexModel]) -> BTreeMap<FileId16, (PackEntry, HashSet<Digest32>)> {
    let mut packs = BTreeMap::new();
    let mut opaque = HashSet::new();
    for model in models {
        let mut live = model.live_by_pack();
        // A precompile store keeps code locators inside immutable metadata chunks. Until it
        // becomes an image, neither measuring dead records nor rewriting locators is sound.
        if !model.live.is_empty() && model.packs.keys().any(|id| !live.contains_key(id)) {
            opaque.extend(model.packs.keys().copied());
            continue;
        }
        for (id, entry) in &model.packs {
            packs.entry(*id).or_insert_with(|| (*entry, HashSet::new())).1.extend(live.remove(id).unwrap_or_default());
        }
    }
    packs.retain(|id, _| !opaque.contains(id));
    packs
}

/// A pack's decoded length and the part of it `live` records hold, from its head and tables;
/// nothing for a pack this build cannot read.
pub fn pack_fill(entry: &PackEntry, live: Option<&HashSet<Digest32>>, read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), PoolError>)
    -> Result<(u64, u64), PoolOpError> {
    if entry.file_len < PackLayout::HEAD_LEN as u64 {
        return Err(invalid("pack length").into());
    }
    let mut head = vec![0u8; PackLayout::HEAD_LEN];
    read(0, &mut head)?;
    let layout = match PackLayout::parse(&head, entry.file_len) {
        // A pack of another layout stays as it is until no app names it.
        Err(WireError::BadVersion { .. }) => return Ok((0, 0)),
        layout => layout?,
    };
    let (start, end) = layout.tables_range();
    let mut tables = vec![0u8; to_usize(end - start, "pack tables")?];
    read(start, &mut tables)?;
    let tables = PackTables::parse(&layout, &tables, &WireSha)?;
    let live_raw = tables.records().filter(|r| live.is_some_and(|l| l.contains(&r.id))).map(|r| r.len).sum();
    Ok((tables.raw_len(), live_raw))
}

/// Marks what every readable generation reaches, accounts every file, and (with `policy.sweep`)
/// removes the files nothing reaches and the debris of dead processes. Refused once this
/// process's gate is frozen by an Unknown publish, and by a store that writes nothing.
pub fn collect<B: CollectBackend>(backend: &B, gate: &MutationGate, policy: &GcPolicy, cancel: &dyn Cancel) -> Result<GcReport, PoolOpError> {
    gate.check()?;
    let mut session = backend.begin_collect()?;
    let scan = session.scan()?;
    pool_io::check_cancel(cancel)?;
    let mut report = GcReport { debris: scan.debris, ..GcReport::default() };
    let mut sizes = HashMap::with_capacity(scan.files.len());
    for (i, &(file, len)) in scan.files.iter().enumerate() {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        sizes.insert(file, len);
    }
    // Visit the strongest holds first. A shared generation costs one walk of its
    // closure regardless of how many readers still have it open.
    let roots = scan.selector.iter().flat_map(|s| {
        std::iter::once((s.current, Hold::Current)).chain(s.previous.map(|p| (p, Hold::Previous)))
    }).chain(scan.leases.iter().flat_map(|s| {
        std::iter::once(s.current).chain(s.previous).map(|p| (p, Hold::Leased))
    }));
    let mut marks = HashMap::new();
    let mut visited = HashSet::new();
    let mut current = None;
    for (tuple, hold) in roots {
        if !visited.insert(tuple) { continue; }
        pool_io::check_cancel(cancel)?;
        let root = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
        if sizes.get(&root) != Some(&tuple.root_len) {
            // a generation something can read is not whole: never sweep on a partial mark
            return Err(PoolError::NotFound.into());
        }
        let bytes = read_whole(tuple.root_len, cancel, &mut |off, out| session.read_at(root, off, out))?;
        let (apps, files) = root_files(&bytes, tuple, cancel)?;
        if hold == Hold::Current {
            report.retained_apps = apps;
            current = Some((bytes, tuple));
        }
        marks.entry(root).or_insert(hold);
        for (i, file) in files.into_iter().enumerate() {
            if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
            marks.entry(file).or_insert(hold);
        }
    }
    for (i, claim) in scan.claims.iter().enumerate() {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        marks.entry(*claim).or_insert(Hold::Staged);
    }
    pool_io::check_cancel(cancel)?;
    let mut missing_files = 0u64;
    for (i, (f, h)) in marks.iter().enumerate() {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        if *h != Hold::Staged && !sizes.contains_key(f) {
            missing_files += 1;
        }
    }
    report.missing_files = missing_files;
    let mut orphans = Vec::new();
    for (i, (file, len)) in scan.files.iter().enumerate() {
        if i & 4095 == 0 { pool_io::check_cancel(cancel)?; }
        match marks.get(file) {
            Some(Hold::Current) => report.named_live_bytes += len,
            Some(Hold::Previous) => report.superseded_previous_bytes += len,
            Some(Hold::Leased) => report.leased_pinned_bytes += len,
            Some(Hold::Staged) => report.staged_orphan_bytes += len,
            None => {
                report.staged_orphan_bytes += len;
                orphans.push((*file, *len));
            }
        }
    }
    if policy.measure_dead {
        if let Some((root, tuple)) = &current {
            let models = root_tables(root, *tuple, cancel, &mut |page| {
                let file = PoolFile { kind: PoolFileKind::Index, id: page.file };
                read_whole(page.file_len, cancel, &mut |off, out| session.read_at(file, off, out))
            })?;
            for (entry, live) in live_packs(&models).values() {
                let file = PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id };
                let (raw, live_raw) = pack_fill(entry, Some(live), &mut |off, out| session.read_at(file, off, out))?;
                report.dead_in_pack_bytes += raw - live_raw;
            }
        }
    }
    if policy.sweep {
        gate.check()?;
        pool_io::check_cancel(cancel)?;
        // roots first: no root outlives a pack it names, orphans included
        orphans.sort_by_key(|(f, _)| (f.kind != PoolFileKind::Index, f.id));
        pool_io::check_cancel(cancel)?;
        for (file, len) in orphans {
            if cancel.cancelled() {
                return Err(PoolError::Cancelled.into());
            }
            session.remove(file)?;
            report.removed.push(file);
            report.reclaimed_bytes += len;
        }
        report.debris = session.clean_debris()?;
    }
    Ok(report)
}

/// When a pack is compacted: at least `dead_ratio` (numerator, denominator) of its decoded bytes
/// dead. Its live records go into fresh packs cut by `goals`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactPolicy {
    pub dead_ratio: (u64, u64),
    pub goals: PackGoals,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        CompactPolicy { dead_ratio: (1, 2), goals: PackGoals::default() }
    }
}

/// Repack a record authenticated by `PackStream::whole` without changing its schema or identity.
pub(super) fn decode_record(bytes: &[u8]) -> Result<PackRecord<'_>, WireError> {
    match Record::decode(bytes) {
        Err(WireError::BadVersion { found }) if found == u32::from(StampedFnRecord::SCHEMA) =>
            StampedFnRecord::decode(bytes).map(PackRecord::Stamped),
        plain => plain.map(PackRecord::Plain),
    }
}

/// The next generation with the live records of every pack at or past the dead ratio copied into
/// fresh packs in locality order, every locator into them rewritten; None when no pack qualifies.
/// Every record is checked against its row's identity as it is copied.
pub fn plan_compaction<B: PoolReader>(inc: &Incumbent<'_, B>, policy: &CompactPolicy, ids: &super::pool_pack::FileIds, cancel: &dyn Cancel)
    -> Result<Option<Plan>, PoolOpError> {
    let (num, den) = policy.dead_ratio;
    if den == 0 || num > den {
        return Err(invalid("dead ratio").into());
    }
    let mut catalog = None;
    let mut edits = Vec::new();
    match &inc.root {
        Root::Whole(index) => edits.push(PageEdit { model: IndexModel::decode(index)?, store: None, replaces: None, written: None }),
        Root::Pages(_) => {
            let pages = inc.catalog()?;
            for (key, page) in pages.apps.iter().flat_map(|(key, all)| all.iter().map(move |p| (key, p))) {
                let store = (page.kind == PageKind::Store).then_some((*key, page.seal));
                edits.push(PageEdit { model: inc.page(*key, page, cancel)?, store, replaces: Some(page.file), written: Some(page.written) });
            }
            catalog = Some(pages);
        }
        Root::Old => return Ok(None),
    }
    // a certificate stream's frames are not rows' records: such packs stay as they are
    let certs: HashSet<FileId16> = edits.iter().flat_map(|e| e.model.functions.values()).filter_map(|f| f.cert_locator.map(|c| c.pack_id)).collect();
    let mut chosen = Vec::new();
    let models: Vec<IndexModel> = edits.iter().map(|e| IndexModel { apps: BTreeMap::new(), ..e.model.clone() }).collect();
    for (entry, live) in live_packs(&models).into_values().filter(|(e, _)| !certs.contains(&e.pack_id)) {
        let file = PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id };
        let (raw, live_raw) = pack_fill(&entry, Some(&live), &mut |off, out| inc.backend.read_at(inc.lease, file, off, out))?;
        let dead = raw - live_raw;
        if dead > 0 && u128::from(dead) * u128::from(den) >= u128::from(num) * u128::from(raw) {
            chosen.push(entry);
        }
    }
    if chosen.is_empty() {
        return Ok(None);
    }
    let retired: HashSet<FileId16> = chosen.iter().map(|e| e.pack_id).collect();
    edits.retain(|e| e.model.packs.keys().any(|id| retired.contains(id)));
    // A data id names a storage place. Two pages can initialize it differently.
    // Each batch may pack that id once. Share equal records across pages and
    // remember the source locators that need another version.
    let mut batches = vec![HashMap::<Digest32, Vec<u8>>::new()];
    let mut versions = HashMap::new();
    for entry in &chosen {
        let file = PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id };
        let bytes = read_whole(entry.file_len, cancel, &mut |off, out| inc.backend.read_at(inc.lease, file, off, out))?;
        let stream = PackStream::open(&bytes, entry)?;
        let rows = edits.iter().flat_map(|e| e.model.functions.values().map(|f| (f.object_id, f.locator, Some(f)))
            .chain(e.model.data.values().map(|d| (d.data_id, d.locator, None))));
        for (id, loc, function) in rows {
            if loc.pack_id != entry.pack_id { continue; }
            let bytes = match function { Some(f) => stream.whole_function(f)?, None => stream.whole(&loc, id)? };
            let i = batches.iter().position(|batch| batch.get(&id).is_none_or(|old| *old == bytes))
                .unwrap_or(batches.len());
            if i == batches.len() { batches.push(HashMap::new()); }
            batches[i].entry(id).or_insert(bytes);
            if i != 0 { versions.insert(loc, i); }
        }
    }
    // (an app's pages start much the same: its newest says the order)
    let mut apps = BTreeMap::new();
    for (key, app) in edits.iter().flat_map(|e| &e.model.apps) { apps.entry(*key).or_insert_with(|| app.clone()); }
    let mut packs = Vec::new();
    let mut placed = Vec::with_capacity(batches.len());
    for owned in batches {
        let order = locality_order(&apps, &owned.keys().copied().collect::<HashSet<_>>());
        let records = order.iter().map(|id| decode_record(&owned[id])).collect::<Result<Vec<_>, _>>()?;
        let (new, locations) = super::pool_pack::build_packs(&records, &policy.goals, ids)?;
        packs.extend(new);
        placed.push(locations);
    }
    let moved = |id: &Digest32, loc: &mut relax_pool_wire::FrameLocator| {
        if retired.contains(&loc.pack_id) {
            let i = versions.get(loc).copied().unwrap_or(0);
            *loc = *placed[i].get(id).ok_or(invalid("compacted record"))?;
        }
        Ok::<(), WireError>(())
    };
    for PageEdit { model, .. } in &mut edits {
        for f in model.functions.values_mut() {
            moved(&f.object_id, &mut f.locator)?;
        }
        for d in model.data.values_mut() {
            moved(&d.data_id, &mut d.locator)?;
        }
        model.packs.extend(packs.iter().map(|p| (p.entry.pack_id, p.entry)));
        model.prune();
    }
    let mut report = MergeReport { packs_retired: chosen.len() as u64, packs_written: packs.len() as u64, ..MergeReport::default() };
    for p in &packs {
        report.records_written += p.records;
        report.bytes_written += p.raw_len;
    }
    Ok(Some(match catalog {
        Some(catalog) => PagedPlan { base: Some(inc.selector), catalog, pages: edits, packs, advertise_previous: true, report }.into(),
        None => MergePlan { base: Some(inc.selector), model: edits.remove(0).model, packs, advertise_previous: true, report }.into(),
    }))
}

/// Compacts the current generation's mostly dead packs and publishes the result by compare
/// (rebasing on a lost compare). Ok(None): no pack qualified.
pub fn compact_packs<B>(backend: &B, w: &Writer<'_>, policy: &CompactPolicy) -> Result<Option<Published<B>>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
{
    publish_rebased(backend, w, |inc| match inc {
        Some(inc) => plan_compaction(inc, policy, w.ids, w.cancel),
        None => Ok(None),
    })
}

/// Publishes the current generation again as a fresh root that advertises no previous one: the
/// superseded closure is then held only by leases, and a collection sweeps it once they end.
/// Ok(None): there is no previous generation.
pub fn retire_previous<B>(backend: &B, w: &Writer<'_>) -> Result<Option<Published<B>>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
{
    publish_rebased(backend, w, |inc| {
        let Some(inc) = inc.filter(|i| i.selector.previous.is_some()) else { return Ok(None) };
        let (base, packs, report) = (Some(inc.selector), Vec::new(), MergeReport::default());
        Ok(Some(match &inc.root {
            Root::Whole(index) => Plan::Whole(MergePlan { base, model: IndexModel::decode(index)?, packs, advertise_previous: false, report }),
            _ => Plan::Pages(PagedPlan { base, catalog: inc.catalog()?, pages: Vec::new(), packs, advertise_previous: false, report }),
        }))
    })
}

/// Drops an app: its bindings stop holding their rows, and rows no other app selects turn dead.
pub fn retire_app<B>(backend: &B, w: &Writer<'_>, key: AppKey) -> Result<Published<B>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
{
    let batch = MergeBatch { apps: vec![AppChange::Retire { key }], ..MergeBatch::default() };
    // no app is elected, so no proof is asked
    let mut prove = |_: &AppSeal, _: &FunctionEntry| Ok::<bool, WireError>(false);
    publish_merge(backend, w, &batch, &mut prove, &PackGoals::default())
}

// ------------------------------------------------------------ the desktop collector

/// A desktop collection: the selector lock held exclusively across scan and sweep (A1.5's
/// protocol), so no lease, stage or publish registers meanwhile; a lease or stage whose lock file
/// it can lock exclusively is a dead process's.
pub struct DesktopCollect<'p> {
    layout: &'p PoolLayout,
    /// (`selector.lock`, held as a [`pool_io::SelectorLock`] is)
    _lock: File,
    index: Option<(FileId16, super::pool_desktop::OpenFile)>,
    dead_leases: Vec<PathBuf>,
    dead_stages: Vec<PathBuf>,
    stale_tmp: bool,
    /// The pool files, if they were listed before the lock was taken.
    listed: Option<Vec<(PoolFile, u64)>>,
    cancel: &'p dyn Cancel,
}

impl CollectBackend for DesktopPool {
    type Session<'a> = DesktopCollect<'a>;

    fn begin_collect(&self) -> Result<DesktopCollect<'_>, PoolError> {
        self.check_writes()?;
        let lock = pool_io::open_lock(&self.layout().selector_lock())?;
        lock.lock().map_err(pool_error)?;
        // A publisher may have frozen the mount while we waited.
        self.check_writes_locked()?;
        Ok(DesktopCollect::new(self.layout(), lock, None, &NeverCancel))
    }
}

impl<'p> DesktopCollect<'p> {
    /// `lock` is the selector lock, held exclusively.
    fn new(layout: &'p PoolLayout, lock: File, listed: Option<Vec<(PoolFile, u64)>>, cancel: &'p dyn Cancel) -> Self {
        Self { layout, _lock: lock, index: None, dead_leases: Vec::new(), dead_stages: Vec::new(), stale_tmp: false, listed, cancel }
    }
}

// ------------------------------------------------------------ the desktop's own collections

/// What a pool may hold beyond what its last collection had to keep, before a publication starts the
/// next one: pool files, and their bytes.
const SPARE: (u64, u64) = (24, 1 << 30);
/// How long one hold of the selector lock lasts. A launch or a publication may wait for it, so what is
/// left waits for a later hold. One that removed nothing in its time gives the next twice as much.
const HOLD: Duration = Duration::from_millis(5);
/// Ceiling for a single lock hold even after retries that made progress.
const HOLD_MAX: Duration = Duration::from_millis(80);
/// Between two holds, and before the first: whoever wants the lock gets it.
const PAUSE: Duration = Duration::from_millis(100);
/// Holds in a row that get nothing done before the collection is left to a later publication.
const TRIES: u32 = 5;

/// The collections a desktop pool starts by itself, one at a time: each on a thread of its own after a
/// publication, which waits for none of it.
#[derive(Default)]
pub(super) struct AutoCollect {
    running: AtomicBool,
    /// Files and bytes the last collection left.
    kept: Mutex<(u64, u64)>,
}

/// One hold of the selector lock by an [`AutoCollect`]. It is taken only if it is free, in a pool that
/// was checked in this epoch and selects something: collecting never settles or waits.
struct LockHold<'p> {
    layout: &'p PoolLayout,
    uncertain: &'p AtomicBool,
    /// The lock was another's.
    taken: Cell<bool>,
    /// The pool files, listed before the lock: that takes as long as the store is large. A file that
    /// came since is not in the list, and stays.
    files: Cell<Vec<(PoolFile, u64)>>,
    time: Duration,
    /// When it got the lock.
    since: Cell<Option<Instant>>,
    /// It removed something.
    removed: Cell<bool>,
}

impl<'p> LockHold<'p> {
    fn new(layout: &'p PoolLayout, uncertain: &'p AtomicBool, files: Vec<(PoolFile, u64)>, time: Duration) -> Self {
        Self { layout, uncertain, taken: Cell::new(false), files: Cell::new(files), time, since: Cell::new(None), removed: Cell::new(false) }
    }

    fn late(&self) -> bool { self.since.get().is_some_and(|at| at.elapsed() >= self.time) }
}

/// The run or the process ends: a collection stops where it is.
struct Ending;

impl Cancel for Ending {
    fn cancelled(&self) -> bool { crate::run_threads::ending() || crate::run_threads::run_ending() }
}

impl Cancel for LockHold<'_> {
    fn cancelled(&self) -> bool {
        Ending.cancelled() || self.uncertain.load(Ordering::Acquire) || self.late()
    }
}

struct HoldSession<'a> { inner: DesktopCollect<'a>, removed: &'a Cell<bool> }

impl CollectBackend for LockHold<'_> {
    type Session<'a> = HoldSession<'a> where Self: 'a;

    fn begin_collect(&self) -> Result<HoldSession<'_>, PoolError> {
        let lock = pool_io::open_lock(&self.layout.selector_lock())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => { self.taken.set(true); return Err(PoolError::Cancelled); }
            Err(TryLockError::Error(e)) => return Err(pool_error(e)),
        }
        self.since.set(Some(Instant::now()));
        if self.uncertain.load(Ordering::Acquire) || pool_io::settled_epoch(self.layout.root()).is_none() || read_selector(self.layout)?.is_none() {
            return Err(PoolError::ReadOnly);
        }
        Ok(HoldSession { inner: DesktopCollect::new(self.layout, lock, Some(self.files.take()), self), removed: &self.removed })
    }
}

impl CollectSession for HoldSession<'_> {
    fn scan(&mut self) -> Result<PoolScan, PoolError> { self.inner.scan() }
    fn read_at(&mut self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> { self.inner.read_at(file, offset, out) }
    fn remove(&mut self, file: PoolFile) -> Result<(), PoolError> {
        self.inner.remove(file)?;
        self.removed.set(true);
        Ok(())
    }
    fn clean_debris(&mut self) -> Result<Debris, PoolError> {
        let dead = |c: &DesktopCollect<'_>| c.dead_leases.len() + c.dead_stages.len();
        let before = dead(&self.inner);
        let done = self.inner.clean_debris();
        if dead(&self.inner) < before { self.removed.set(true); }
        done
    }
}

/// The pool files there are now, with their lengths.
fn list_files(layout: &PoolLayout, cancel: &dyn Cancel) -> Result<Vec<(PoolFile, u64)>, PoolError> {
    let mut files = Vec::new();
    for kind in [PoolFileKind::Pack, PoolFileKind::Index] {
        for entry in entries(&layout.kind_dir(kind), cancel)? {
            pool_io::check_cancel(cancel)?;
            let Some(file) = entry.file_name().to_str().and_then(parse_file_name).filter(|f| f.kind == kind) else { continue };
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                // Without the lock another collection may have removed it meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(pool_error(e)),
            };
            if meta.is_file() { files.push((file, meta.len())); }
        }
    }
    Ok(files)
}

/// How many files, and their bytes.
fn sum(files: &[(PoolFile, u64)]) -> (u64, u64) { (files.len() as u64, files.iter().map(|f| f.1).sum()) }

impl AutoCollect {
    /// Starts a collection if the pool holds [`SPARE`] more than the last one left. The caller just
    /// published, and may hold the pool's lock still.
    pub(super) fn after_publish(self: &Arc<Self>, layout: &PoolLayout, uncertain: &Arc<AtomicBool>) { self.start(layout, uncertain, SPARE); }

    fn start(self: &Arc<Self>, layout: &PoolLayout, uncertain: &Arc<AtomicBool>, spare: (u64, u64)) -> Option<std::thread::JoinHandle<()>> {
        if self.running.swap(true, Ordering::AcqRel) { return None; }
        let (auto, layout, uncertain) = (Running(self.clone()), layout.clone(), uncertain.clone());
        crate::run_threads::spawn("relax-pool-gc", move || {
            // A collection is upkeep: what stops it, stops it until a later publication.
            if let Err(e) = auto.0.run(&layout, &uncertain, spare) {
                if crate::run::VERBOSE.load(Ordering::Relaxed) { eprintln!("relax pool: superseded files stay for now: {e}"); }
            }
        }).ok()
    }

    fn run(&self, layout: &PoolLayout, uncertain: &AtomicBool, spare: (u64, u64)) -> Result<(), PoolOpError> {
        let kept = *self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let now = sum(&list_files(layout, &Ending)?);
        if now.0 < kept.0.saturating_add(spare.0) && now.1 < kept.1.saturating_add(spare.1) { return Ok(()); }
        let gate = MutationGate::new();
        let (mut tries, mut time) = (0, HOLD);
        loop {
            if !crate::run_threads::sleep(PAUSE) { return Ok(()); }
            let hold = LockHold::new(layout, uncertain, list_files(layout, &Ending)?, time);
            let Err(e) = collect(&hold, &gate, &GcPolicy { sweep: true, measure_dead: false }, &hold) else { break };
            if Ending.cancelled() { return Ok(()); }
            // Out of time, with files left to remove.
            let cancelled = matches!(
                e,
                PoolOpError::Pool(PoolError::Cancelled) | PoolOpError::Wire(WireError::Invalid { field: "cancelled" })
            );
            if cancelled && hold.late() && hold.removed.get() { tries = 0; continue; }
            tries += 1;
            // (a root that is not there: one was published after the listing)
            let again = hold.taken.get() || (cancelled && hold.late()) || matches!(e, PoolOpError::Pool(PoolError::NotFound));
            if !again || tries == TRIES { return if hold.taken.get() { Ok(()) } else { Err(e) }; }
            if cancelled && hold.late() { time = (time * 2).min(HOLD_MAX); }
        }
        let left = sum(&list_files(layout, &Ending)?);
        *self.kept.lock().unwrap_or_else(|e| e.into_inner()) = left;
        if crate::run::VERBOSE.load(Ordering::Relaxed) {
            eprintln!("relax pool: {} superseded files removed, {} MB", now.0.saturating_sub(left.0), now.1.saturating_sub(left.1) >> 20);
        }
        Ok(())
    }
}

/// The one collection of its pool, until it ends in any way.
struct Running(Arc<AutoCollect>);

impl Drop for Running {
    fn drop(&mut self) { self.0.running.store(false, Ordering::Release); }
}

/// The pool file `name` names exactly (`<32 hex>.pack` or `.idx`, as [`pool_io::file_name`]
/// writes it); None for any other name, which a collector never touches.
pub fn parse_file_name(name: &str) -> Option<PoolFile> {
    let (stem, ext) = name.split_once('.')?;
    let kind = match ext {
        "pack" => PoolFileKind::Pack,
        "idx" => PoolFileKind::Index,
        _ => return None,
    };
    if stem.len() != 32 {
        return None;
    }
    let mut id = [0u8; 16];
    for (k, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(stem.get(2 * k..2 * k + 2)?, 16).ok()?;
    }
    let file = PoolFile { kind, id: FileId16(id) };
    (pool_io::file_name(file) == name).then_some(file)
}

/// The names in `dir`, none when it is not there.
fn entries(dir: &std::path::Path, cancel: &dyn Cancel) -> Result<Vec<std::fs::DirEntry>, PoolError> {
    match std::fs::read_dir(dir) {
        Ok(rd) => rd.map(|entry| { pool_io::check_cancel(cancel)?; entry.map_err(pool_error) }).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(pool_error(e)),
    }
}

/// Whether the lock file at `path` is held by a live owner: Some(file) when it is (the file
/// open, unlocked by us), None when this process could take it (its owner died) or it is gone.
fn held(path: &std::path::Path) -> Result<Option<File>, PoolError> {
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(pool_error(e)),
    };
    match f.try_lock() {
        Ok(()) => Ok(None),
        Err(TryLockError::WouldBlock) => Ok(Some(f)),
        Err(TryLockError::Error(e)) => Err(pool_error(e)),
    }
}

impl CollectSession for DesktopCollect<'_> {
    fn scan(&mut self) -> Result<PoolScan, PoolError> {
        let selector = read_selector(self.layout)?;
        // What a listing before the lock names and nothing reaches now is an orphan all the same: a stage
        // that takes a file claims it before that, and claims and selector are read under the lock.
        let files = match self.listed.take() {
            Some(files) => files,
            None => list_files(self.layout, self.cancel)?,
        };
        let mut leases = Vec::new();
        for entry in entries(&self.layout.leases(), self.cancel)? {
            pool_io::check_cancel(self.cancel)?;
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "lease") {
                continue;
            }
            let Some(f) = held(&path)? else {
                self.dead_leases.push(path);
                continue;
            };
            let mut bytes = Vec::with_capacity(SELECTOR_LEN + 1);
            f.take(SELECTOR_LEN as u64 + 1).read_to_end(&mut bytes).map_err(pool_error)?;
            // a live lease is registered whole under the selector lock: one that does not decode
            // pins something unknown, so the collection stops
            leases.push(SelectorV2::decode(&bytes)?);
        }
        let mut claims = Vec::new();
        for entry in entries(&self.layout.staging(), self.cancel)? {
            pool_io::check_cancel(self.cancel)?;
            let dir = entry.path();
            if !entry.file_type().map_err(pool_error)?.is_dir() {
                continue;
            }
            if held(&dir.join(pool_io::STAGE_OWNER))?.is_none() {
                self.dead_stages.push(dir);
                continue;
            }
            for claim in entries(&dir, self.cancel)? {
                claims.extend(claim.file_name().to_str().and_then(parse_file_name));
            }
        }
        self.stale_tmp = std::fs::symlink_metadata(self.layout.selector_tmp()).is_ok();
        let debris = Debris { dead_leases: self.dead_leases.len() as u64, dead_stages: self.dead_stages.len() as u64, stale_selector_tmp: self.stale_tmp };
        Ok(PoolScan { selector, files, leases, claims, debris })
    }

    fn read_at(&mut self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        if file.kind == PoolFileKind::Index {
            if self.index.as_ref().is_none_or(|(id, _)| *id != file.id) {
                self.index = Some((file.id, super::pool_desktop::OpenFile::open(self.layout, file)?));
            }
            return self.index.as_ref().unwrap().1.read_at(offset, out);
        }
        let f = File::open(self.layout.file(file)).map_err(pool_error)?;
        pool_io::read_exact_at(&f, offset, out).map_err(pool_error)
    }

    /// A removal needs no flush: an orphan a crash brings back is collected again.
    fn remove(&mut self, file: PoolFile) -> Result<(), PoolError> {
        match std::fs::remove_file(self.layout.file(file)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(pool_error(e)),
            _ => Ok(()),
        }
    }

    fn clean_debris(&mut self) -> Result<Debris, PoolError> {
        let gone = |r: io::Result<()>| match r {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(pool_error(e)),
            _ => Ok(()),
        };
        let mut d = Debris::default();
        while let Some(path) = self.dead_leases.last() {
            pool_io::check_cancel(self.cancel)?;
            gone(std::fs::remove_file(path))?;
            self.dead_leases.pop();
            d.dead_leases += 1;
        }
        while let Some(dir) = self.dead_stages.last() {
            // (its owner file may go first: a stage without one is dead too)
            for claim in entries(dir, self.cancel)? {
                pool_io::check_cancel(self.cancel)?;
                gone(std::fs::remove_file(claim.path()))?;
            }
            pool_io::check_cancel(self.cancel)?;
            gone(std::fs::remove_dir_all(dir))?;
            self.dead_stages.pop();
            d.dead_stages += 1;
        }
        if std::mem::take(&mut self.stale_tmp) {
            gone(std::fs::remove_file(self.layout.selector_tmp()))?;
            d.stale_selector_tmp = true;
        }
        Ok(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::pool_pack::tests::*;
    use crate::cache::pool_pack::{build_packs, digest, read_root, AppModel, BindingModel, DataCandidate, FileIds, FnCandidate, RecipeSpec, UnknownHold};
    use crate::cache::Mode;
    use relax_pool_wire::index::{DataEntry, DataKind};
    use relax_pool_wire::{lines::FunctionLines, v3::{LineRow, Lines}};
    use relax_pool_wire::record::{DataKind as StorageKind, DiagTail, TargetArch};
    use relax_pool_wire::{FrameLocator, LoweringMode, PoolLease, SourceFence, TierRank};
    use std::collections::BTreeMap;
    use std::sync::MutexGuard;

    pub(crate) struct MemCollect<'a> {
        st: MutexGuard<'a, MemState>,
    }

    impl CollectBackend for MemPool {
        type Session<'a> = MemCollect<'a>;

        fn begin_collect(&self) -> Result<MemCollect<'_>, PoolError> {
            let st = self.lock();
            if st.uncertain {
                return Err(PoolError::ReadOnly);
            }
            Ok(MemCollect { st })
        }
    }

    impl CollectSession for MemCollect<'_> {
        fn scan(&mut self) -> Result<PoolScan, PoolError> {
            let st = &self.st;
            Ok(PoolScan {
                selector: st.selector,
                files: st.files.iter().map(|(f, m)| (*f, m.len())).collect(),
                leases: st.leases.values().copied().collect(),
                claims: st.stages.values().flatten().copied().collect(),
                debris: Debris::default(),
            })
        }

        fn read_at(&mut self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            match self.st.files.get(&file) {
                Some(MemFile::Bytes(b)) => {
                    let end = relax_pool_wire::checked_range(offset, out.len() as u64, b.len() as u64, "pool read")?;
                    out.copy_from_slice(&b[offset as usize..end as usize]);
                    Ok(())
                }
                Some(MemFile::Sparse(_)) => Err(PoolError::Io),
                None => Err(PoolError::NotFound),
            }
        }

        fn remove(&mut self, file: PoolFile) -> Result<(), PoolError> {
            let after = self.st.step(Step::Sweep)?;
            self.st.files.remove(&file);
            if after {
                return Err(PoolError::Io);
            }
            Ok(())
        }

        fn clean_debris(&mut self) -> Result<Debris, PoolError> {
            Ok(Debris::default())
        }
    }

    /// A fresh pool root under the temp folder, removed when dropped.
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(name: &str) -> TempRoot {
            TempRoot(std::env::temp_dir().join(format!("relax-pool-gc-{name}-{}-{}", std::process::id(), crate::pack::nonce())))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SWEEP: GcPolicy = GcPolicy { sweep: true, measure_dead: true };

    fn listed<B: CollectBackend>(pool: &B) -> HashSet<PoolFile> {
        pool.begin_collect().unwrap().scan().unwrap().files.into_iter().map(|(f, _)| f).collect()
    }

    fn root_file(t: GenTuple) -> PoolFile {
        PoolFile { kind: PoolFileKind::Index, id: t.index_id }
    }

    fn pack_file(id: FileId16) -> PoolFile {
        PoolFile { kind: PoolFileKind::Pack, id }
    }

    /// The files of the selected generation's closure (checked whole).
    fn closure<B: PoolReader>(pool: &B) -> HashSet<PoolFile> {
        let (s, _) = check_closure(pool);
        named(pool, s.current)
    }

    fn named<B: PoolReader>(pool: &B, tuple: GenTuple) -> HashSet<PoolFile> {
        let lease = pool.pin_generation().unwrap().unwrap();
        let root = read_root(pool, &lease, tuple, &NeverCancel).unwrap();
        root_files(&root, tuple, &NeverCancel).unwrap().1.into_iter().chain([root_file(tuple)]).collect()
    }

    /// The files of the selected generation and of the previous one it advertises.
    fn reachable<B: PoolReader>(pool: &B) -> HashSet<PoolFile> {
        let mut files = closure(pool);
        let lease = pool.pin_generation().unwrap().unwrap();
        if let Some(p) = lease.selector().previous {
            files.extend(named(pool, p));
        }
        files
    }

    fn unknown_hold<B: PoolReader + PoolStager>(p: Result<Published<B>, PoolOpError>) -> UnknownHold<B> {
        match p {
            Ok(Published::Unknown(hold)) => hold,
            Ok(Published::Committed { .. }) => panic!("the armed publish committed"),
            Err(e) => panic!("the armed publish failed: {e}"),
        }
    }

    fn bodies(fs: std::ops::Range<u32>, tier: u32, rank: TierRank, len: usize) -> Bodies {
        let mut b = Bodies::default();
        for f in fs {
            b.add(f, shared_cert(f, tier), rank, len);
        }
        b
    }

    fn upgrade<'r>(key: AppKey, candidates: Vec<FnCandidate<'r>>) -> MergeBatch<'r> {
        MergeBatch { functions: candidates, data: vec![], apps: vec![AppChange::Upgrade { key }] }
    }

    /// A reader lease taken before an upgrade, a compaction, the previous generation's retire and
    /// a collection keeps the old generation's packs (one it never opened included) until it
    /// drops, then a collection reclaims them; a live staging claim keeps its file; a publish that
    /// ends Unknown freezes mutation and collection, and after a remount both closures stay while
    /// the holds live.
    fn leases_stages_and_unknown<B>(pool: &B, arm: &dyn Fn(bool), remount: &dyn Fn() -> B)
    where
        B: PoolReader + PoolStager + PoolPublisher + CollectBackend,
    {
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(20));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = PackGoals { frame_raw: 1024, pack_raw: 4096, dict: None };
        let o1 = bodies(0..8, 1, TierRank::O1, 900);
        committed(publish_merge(pool, &w, &MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(1, &(0..8).collect::<Vec<_>>(), 2, &[])] },
            &mut prove_fixture, &goals).unwrap());
        let (g1, m1) = check_closure(pool);
        let reader = pool.pin_generation().unwrap().unwrap();
        let cold = m1.functions[&(family(7), shared_cert(7, 1))];
        let cold_pack = pack_file(cold.locator.pack_id);
        assert!(m1.packs.len() > 2, "the fixture's cold record shares the startup pack");

        // the cold slots go to O3: the startup pack keeps its two startup records and one dead one
        let o3 = bodies(2..8, 3, TierRank::O3Baseline, 800);
        committed(publish_merge(pool, &w, &upgrade(key(1), o3.candidates()), &mut prove_fixture, &goals).unwrap());
        assert!(compact_packs(pool, &w, &CompactPolicy { dead_ratio: (1, 2), goals: goals.clone() }).unwrap().is_none(), "a pack under the ratio was compacted");
        let (_, compacted) = committed(compact_packs(pool, &w, &CompactPolicy { dead_ratio: (1, 4), goals: goals.clone() }).unwrap().unwrap());
        assert_eq!((compacted.packs_retired, compacted.packs_written, compacted.records_written), (1, 1, 2));
        let (g3, _) = committed(retire_previous(pool, &w).unwrap().unwrap());
        assert_eq!(g3.previous, None);
        assert!(retire_previous(pool, &w).unwrap().is_none());
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        let files = listed(pool);
        assert!(files.contains(&cold_pack) && files.contains(&root_file(g1.current)), "a lease's unopened pack was swept");
        assert!(r.leased_pinned_bytes >= m1.packs.values().map(|p| p.file_len).sum::<u64>());
        assert_eq!((r.superseded_previous_bytes, r.retained_apps, r.missing_files, r.dead_in_pack_bytes), (0, 1, 0, 0));
        // the reader opens the cold pack only now, and reads its record exactly
        let entry = m1.packs[&cold.locator.pack_id];
        let bytes = read_whole(entry.file_len, &NeverCancel, &mut |off, out| pool.read_at(&reader, cold_pack, off, out)).unwrap();
        let pack = PackStream::open(&bytes, &entry).unwrap();
        assert!(matches!(Record::decode(pack.record(&cold.locator, cold.object_id).unwrap()).unwrap(), Record::Fn(f) if f.object_id == cold.object_id));
        drop(reader);
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.contains(&cold_pack) && r.removed.contains(&root_file(g1.current)), "{:?}", r.removed);
        assert!(r.removed.windows(2).all(|p| p[0].kind == PoolFileKind::Index || p[1].kind == PoolFileKind::Pack), "a root outlived its packs");
        assert_eq!(listed(pool), closure(pool), "a collection left an unreachable file or took a reachable one");

        // a live stage's claim keeps its file until the stage ends
        let extra = bodies(30..31, 1, TierRank::O1, 700);
        let records: Vec<Record<'_>> = extra.candidates().iter().map(|c| Record::Fn(c.record)).collect();
        let (packs, _) = build_packs(&records, &goals, &ids).unwrap();
        let staged = pack_file(packs[0].entry.pack_id);
        let mut stage = pool.begin_stage().unwrap();
        assert_eq!(pool.stage_immutable(&mut stage, staged, &packs[0].bytes, &NeverCancel), Ok(relax_pool_wire::StageOutcome::Written));
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.is_empty() && r.staged_orphan_bytes == packs[0].entry.file_len, "{r:?}");
        drop(stage);
        assert_eq!(collect(pool, &gate, &SWEEP, &NeverCancel).unwrap().removed, vec![staged]);

        // Unknown: nothing mutates or collects through this mount; both closures outlive a remount
        let pgo = bodies(0..8, 4, TierRank::O3Pgo, 750);
        let old = closure(pool);
        arm(true);
        let hold = unknown_hold(publish_merge(pool, &w, &upgrade(key(1), pgo.candidates()), &mut prove_fixture, &goals));
        arm(false);
        assert!(gate.is_frozen());
        assert_eq!(collect(pool, &gate, &SWEEP, &NeverCancel).err(), Some(PoolOpError::Frozen));
        assert_eq!(compact_packs(pool, &w, &CompactPolicy::default()).err(), Some(PoolOpError::Frozen));
        assert_eq!(collect(pool, &MutationGate::new(), &SWEEP, &NeverCancel).err(), Some(PoolOpError::Pool(PoolError::ReadOnly)));
        let pool = remount();
        let gate = MutationGate::new();
        let w = writer(&gate, &ids, &fence);
        assert_eq!(check_closure(&pool).0, hold.candidate);
        committed(retire_previous(&pool, &w).unwrap().unwrap());
        let before = listed(&pool);
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.is_empty(), "a hold's closure was swept: {:?}", r.removed);
        assert!(old.is_subset(&before) && closure(&pool).is_subset(&before));
        assert_eq!(hold.expected, Some(g3));
        drop(hold);
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.contains(&root_file(g3.current)), "{:?}", r.removed);
        assert_eq!(listed(&pool), closure(&pool));
    }

    #[test]
    fn pool_gc_leases_stages_and_unknown_fake() {
        let pool = MemPool::default();
        let p = pool.clone();
        leases_stages_and_unknown(&pool, &|on| p.lock().unknown = on.then_some(true), &|| {
            p.remount();
            p.clone()
        });
    }

    #[test]
    fn pool_gc_leases_stages_and_unknown_desktop() {
        let root = TempRoot::new("lease");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        leases_stages_and_unknown(&pool, &|on| pool_io::cut_after(on.then_some(pool_io::Step::SelectorRename)), &|| DesktopPool::open(&root.0, Mode::On).unwrap());
    }

    /// Publications start collections on their own. One waits for nobody, and takes nothing that is
    /// current, previous, leased or staged.
    #[test]
    fn a_publication_starts_a_collection_that_waits_for_nobody() {
        let root = TempRoot::new("auto");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        pool_io::set_epoch(&root.0, Some(1));
        let pool = { drop(pool); DesktopPool::open(&root.0, Mode::On).unwrap() };
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(27));
        let w = writer(&gate, &ids, &SourceFence::default);
        let publish = |app: u32| {
            let b = bodies(app..app + 1, 1, TierRank::O1, 500);
            committed(publish_merge(&pool, &w, &MergeBatch { functions: b.candidates(), data: vec![], apps: vec![install(1, &[app], 1, &[])] },
                &mut prove_fixture, &small_goals()).unwrap()).0
        };
        let first = publish(0);
        let lease = pool.pin_generation().unwrap().unwrap();
        let leased = named(&pool, first.current);
        let second = publish(1);
        let superseded = named(&pool, second.current);
        for app in 2..5 { publish(app); }
        let mut stage = pool.begin_stage().unwrap();
        let staged = pack_file(ids.next());
        pool.stage_immutable(&mut stage, staged, b"claimed", &NeverCancel).unwrap();
        let (keep, before) = (reachable(&pool), listed(&pool));
        assert!(before.contains(&root_file(second.current)) && !keep.contains(&root_file(second.current)));

        let auto = Arc::new(AutoCollect::default());
        let (layout, free) = (pool.layout(), Arc::new(AtomicBool::new(false)));
        let collect_now = |spare| auto.start(layout, &free, spare).unwrap().join().unwrap();
        // Too little to collect.
        collect_now(SPARE);
        assert_eq!(listed(&pool), before);
        // Someone holds the lock, as a launch or another publisher does: it gives up, still held.
        let other = pool_io::SelectorLock::shared(layout).unwrap();
        collect_now((1, u64::MAX));
        assert_eq!(list_files(layout, &NeverCancel).unwrap().len(), before.len());
        drop(other);
        // A publication of this pool ended Unknown, or the pool was not checked in this epoch.
        auto.start(layout, &Arc::new(AtomicBool::new(true)), (1, u64::MAX)).unwrap().join().unwrap();
        pool_io::set_epoch(&root.0, None);
        collect_now((1, u64::MAX));
        pool_io::set_epoch(&root.0, Some(1));
        assert_eq!(listed(&pool), before);

        collect_now((1, u64::MAX));
        let after = listed(&pool);
        assert!(keep.is_subset(&after) && leased.is_subset(&after) && after.contains(&staged));
        assert!(superseded.iter().all(|f| keep.contains(f) || leased.contains(f) || !after.contains(f)));
        assert_eq!(after, keep.iter().chain(&leased).copied().chain([staged]).chain(lease.selector().previous.into_iter().flat_map(|p| named(&pool, p))).collect());
        read_root(&pool, &lease, first.current, &NeverCancel).unwrap();
        // What it had to keep starts no other.
        collect_now((1, u64::MAX));
        drop((lease, stage));
        collect_now((1, u64::MAX));
        assert_eq!(listed(&pool), after);
        *auto.kept.lock().unwrap() = (0, 0);
        collect_now((1, u64::MAX));
        assert_eq!(listed(&pool), reachable(&pool));
    }

    /// The time of a hold runs from the lock on: with none left it removes nothing, and what one has no
    /// time for, files or debris, is the next one's.
    #[test]
    fn a_hold_out_of_time_leaves_the_rest_to_the_next() {
        let root = TempRoot::new("hold");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        pool_io::set_epoch(&root.0, Some(1));
        let pool = { drop(pool); DesktopPool::open(&root.0, Mode::On).unwrap() };
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(28));
        let w = writer(&gate, &ids, &SourceFence::default);
        let b = bodies(0..1, 1, TierRank::O1, 500);
        committed(publish_merge(&pool, &w, &MergeBatch { functions: b.candidates(), data: vec![], apps: vec![install(1, &[0], 1, &[])] },
            &mut prove_fixture, &small_goals()).unwrap());
        let orphans: Vec<_> = (0..4).map(|_| pack_file(ids.next())).collect();
        for &f in &orphans { std::fs::write(pool.layout().file(f), b"orphan").unwrap(); }
        let uncertain = AtomicBool::new(false);
        for i in 0..2 { std::fs::write(pool.layout().leases().join(format!("dead{i}.lease")), b"").unwrap(); }
        let stage = pool.layout().staging().join("dead");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join(pool_io::file_name(orphans[0])), b"").unwrap();
        // Out of time once it removed something.
        struct Late<'a>(&'a LockHold<'a>);
        impl Cancel for Late<'_> {
            fn cancelled(&self) -> bool { self.0.removed.get() || self.0.cancelled() }
        }
        let sweep = GcPolicy { sweep: true, measure_dead: false };
        let hold = |time| LockHold::new(pool.layout(), &uncertain, list_files(pool.layout(), &NeverCancel).unwrap(), time);
        let there = || (orphans.iter().filter(|&&f| pool.layout().file(f).exists()).count(), std::fs::read_dir(pool.layout().leases()).unwrap().count(), stage.exists());
        let hour = Duration::from_secs(3600);
        let none = hold(Duration::ZERO);
        assert!(collect(&none, &gate, &sweep, &none).is_err() && none.late() && !none.removed.get());
        assert_eq!(there(), (4, 2, true));
        for left in (0..orphans.len()).rev() {
            let hold = hold(hour);
            assert_eq!(collect(&hold, &gate, &sweep, &Late(&hold)).is_ok(), left == 0);
            assert_eq!(there().0, left);
        }
        // Debris stops by the session's own time.
        std::fs::write(pool.layout().leases().join("dead.lease"), b"").unwrap();
        let out = hold(Duration::ZERO);
        let lock = pool_io::open_lock(&pool.layout().selector_lock()).unwrap();
        out.since.set(Some(Instant::now()));
        let mut session = DesktopCollect::new(pool.layout(), lock, None, &out);
        session.dead_leases.push(pool.layout().leases().join("dead.lease"));
        assert_eq!(session.clean_debris(), Err(PoolError::Cancelled));
        assert_eq!((session.dead_leases.len(), there().1), (1, 1));
        drop(session);

        // A publication after the listing: the hold sees that its list lacks a root, and takes nothing.
        let stale = hold(hour);
        let b = bodies(1..2, 1, TierRank::O1, 500);
        committed(publish_merge(&pool, &w, &MergeBatch { functions: b.candidates(), data: vec![], apps: vec![install(1, &[1], 1, &[])] },
            &mut prove_fixture, &small_goals()).unwrap());
        let before = listed(&pool);
        assert!(matches!(collect(&stale, &gate, &sweep, &stale), Err(PoolOpError::Pool(PoolError::NotFound))));
        assert_eq!(listed(&pool), before);
        let last = hold(hour);
        collect(&last, &gate, &sweep, &last).unwrap();
        assert_eq!(there(), (0, 0, false));
        assert_eq!(listed(&pool), reachable(&pool));
    }

    /// The launch outlives even the advertised fallback. A simultaneous sweep sees
    /// one lease throughout the handoff and every file of the next, unselected app.
    #[test]
    fn generation_handoff_and_pending_publication_survive_sweep() {
        use crate::cache::pool_pack::{plan_merge, stage_plan, Share};
        use crate::cache::pool_runtime::PoolGenerationLease;
        use std::sync::Arc;

        let root = TempRoot::new("handoff");
        let pool = Arc::new(DesktopPool::open(&root.0, Mode::On).unwrap());
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(26));
        let w = writer(&gate, &ids, &SourceFence::default);
        let o1 = bodies(0..3, 1, TierRank::O1, 500);
        let initial = MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(1, &[0, 1, 2], 1, &[])] };
        let (first, _) = committed(publish_merge(&*pool, &w, &initial, &mut prove_fixture, &small_goals()).unwrap());
        let old = named(&*pool, first.current);
        let link = PoolGenerationLease::pin(pool.clone()).unwrap().unwrap();
        committed(retire_app(&*pool, &w, key(1)).unwrap());
        let (latest, _) = committed(retire_previous(&*pool, &w).unwrap().unwrap());
        assert_eq!(latest.previous, None);

        let mut stage = pool.begin_stage().unwrap();
        let staged = {
            let lease = pool.pin_generation().unwrap().unwrap();
            let bytes = read_root(&*pool, &lease, latest.current, &NeverCancel).unwrap();
            let root = Root::Pages(Catalog::decode(&bytes, latest.current, &WireSha).unwrap());
            let inc = Incumbent { backend: &*pool, lease: &lease, selector: latest, root };
            let next = MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(2, &[0, 1, 2], 1, &[])] };
            let plan = plan_merge(&*pool, Some(&inc), &next, &mut prove_fixture, &small_goals(), &ids, Share::None, &NeverCancel).unwrap();
            stage_plan(&*pool, &mut stage, plan, &ids, &NeverCancel).unwrap()
        };
        let scan = pool.begin_collect().unwrap().scan().unwrap();
        assert_eq!(scan.leases, [first]);
        assert!(staged.files.len() >= 3 && staged.files.iter().all(|f| scan.claims.contains(f)));
        let attach = std::thread::scope(|scope| {
            let sweep = scope.spawn(|| collect(&*pool, &gate, &SWEEP, &NeverCancel).unwrap());
            let demand = link.pin_generation().unwrap().unwrap();
            drop(link);
            assert_eq!(check_closure(&demand).0, first);
            let attach = demand.pin_generation().unwrap().unwrap();
            drop(demand);
            let report = sweep.join().unwrap();
            assert!(report.leased_pinned_bytes > 0 && report.staged_orphan_bytes > 0);
            assert!(report.removed.iter().all(|f| !old.contains(f) && !staged.files.contains(f)));
            attach
        });
        assert_eq!(pool.begin_collect().unwrap().scan().unwrap().leases, [first]);
        assert_eq!(pool.compare_publish(Some(&latest), &SourceFence::default(), &staged.candidate).unwrap(),
            relax_pool_wire::PublishOutcome::Committed { generation: staged.candidate.current.generation });
        assert_eq!(check_closure(&*pool).0, staged.candidate);
        // The last owners can leave while collection holds the selector lock.
        // No path can be reused before the collector reconciles the drops.
        let exclusive = pool.begin_collect().unwrap();
        drop(stage);
        assert_eq!(check_closure(&attach).0, first);
        drop(attach);
        drop(exclusive);
        let swept = collect(&*pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert_eq!((swept.debris.dead_leases, swept.debris.dead_stages), (1, 1));
        assert!(old.iter().all(|f| swept.removed.contains(f)));
        assert_eq!(listed(&*pool), reachable(&*pool));
    }

    /// An Unknown publish whose old selector stayed durable: the candidate's files are named by no
    /// root, and only the hold's stage keeps them; once the hold drops they are orphans.
    #[test]
    fn pool_gc_unknown_keeps_the_unselected_candidate() {
        let pool = MemPool::default();
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(21));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = small_goals();
        let o1 = bodies(0..4, 1, TierRank::O1, 600);
        committed(publish_merge(&pool, &w, &MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(1, &[0, 1, 2, 3], 2, &[])] },
            &mut prove_fixture, &goals).unwrap());
        let (g1, _) = check_closure(&pool);
        pool.lock().unknown = Some(false);
        let o3 = bodies(0..4, 3, TierRank::O3Baseline, 600);
        let hold = unknown_hold(publish_merge(&pool, &w, &upgrade(key(1), o3.candidates()), &mut prove_fixture, &goals));
        assert_eq!(check_closure(&pool).0, g1, "the unswapped publish moved the selector");
        let candidate = root_file(hold.candidate.current);
        assert!(pool.has(candidate));
        pool.remount();
        let gate = MutationGate::new();
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.is_empty() && r.staged_orphan_bytes > 0, "{r:?}");
        drop(hold);
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.contains(&candidate) && r.removed.len() > 1, "{:?}", r.removed);
        assert_eq!(listed(&pool), closure(&pool));
    }

    /// Eight apps of 160 MiB each (sparse files: a logical fixture) and an orphan: a collection
    /// keeps every app root whole, past any 1 GiB, removes only the orphan, and keeps doing so;
    /// an app goes only when retired, and its pack only after the previous generation retires.
    /// Data rows are kept (their reachability needs the record edge walk), so the shared data
    /// pack stays.
    #[test]
    fn pool_gc_retains_every_active_app_past_one_gib() {
        const PACK: u64 = 160 << 20;
        const DATA: u64 = 1 << 20;
        let pool = MemPool::default();
        let ids = FileIds::seeded(22);
        let mut model = IndexModel::default();
        let data_pack = ids.next();
        model.packs.insert(data_pack, PackEntry { pack_id: data_pack, file_len: DATA, sha256: d(69_999), pack_flags: 0 });
        let mut app_packs = Vec::new();
        for app in 0..8u32 {
            let pack_id = ids.next();
            app_packs.push(pack_id);
            model.packs.insert(pack_id, PackEntry { pack_id, file_len: PACK, sha256: d(70_000 + app), pack_flags: 0 });
            let mut bindings = Vec::new();
            for f in 0..4u32 {
                let fam = app * 10 + f;
                let row = FunctionEntry { fn_code_key: family(fam), cert_digest: shared_cert(fam, 1), object_id: d(80_000 + fam), verdict: verdict(TierRank::O1),
                    locator: FrameLocator { pack_id, frame_id: u64::from(f), raw_offset: 0, raw_len: 30 << 20 }, cert_locator: None,
                    dep_summary_digest: d(40_000 + fam) };
                model.functions.insert((row.fn_code_key, row.cert_digest), row);
                bindings.push(BindingModel::new(identity(fam), family(fam), LoweringMode::Normal, Some(row.selection())).unwrap());
            }
            let data_id = d(90_000 + app);
            model.data.insert(data_id, DataEntry { data_id, locator: FrameLocator { pack_id: data_pack, frame_id: 0, raw_offset: u64::from(app) * 64, raw_len: 64 },
                size: 64, align: 8, kind: DataKind::Immutable });
            let recipe = RecipeSpec { seal: seal(app), entry: 0, main: 0, lang_item: None, startup: vec![1], cold: vec![2, 3], ctors: vec![], order: vec![0, 1, 2, 3],
                data: vec![data_id], statics: vec![], vtables: vec![] };
            model.apps.insert(key(app), AppModel { recipe, bindings });
        }
        let root = model.encode(1).unwrap();
        let tuple = GenTuple { generation: 1, index_id: ids.next(), root_len: root.len() as u64, root_sha256: digest(&root) };
        let orphan = pack_file(ids.next());
        {
            let mut st = pool.lock();
            st.files.insert(root_file(tuple), MemFile::Bytes(std::sync::Arc::new(root)));
            for e in model.packs.values() {
                st.files.insert(pack_file(e.pack_id), MemFile::Sparse(e.file_len));
            }
            st.files.insert(orphan, MemFile::Sparse(200 << 20));
            st.selector = Some(SelectorV2::new(tuple, None).unwrap());
        }
        let gate = MutationGate::new();
        let policy = GcPolicy { sweep: true, measure_dead: false };
        let r = collect(&pool, &gate, &policy, &NeverCancel).unwrap();
        assert_eq!((r.retained_apps, r.removed.as_slice(), r.reclaimed_bytes, r.staged_orphan_bytes), (8, &[orphan][..], 200 << 20, 200 << 20));
        assert_eq!(r.named_live_bytes, 8 * PACK + DATA + tuple.root_len);
        assert!(r.named_live_bytes > 1 << 30);
        let all: HashSet<PoolFile> = model.packs.keys().map(|id| pack_file(*id)).chain([root_file(tuple)]).collect();
        assert_eq!(listed(&pool), all);
        assert!(collect(&pool, &gate, &policy, &NeverCancel).unwrap().removed.is_empty());

        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let (s, report) = committed(retire_app(&pool, &w, key(3)).unwrap());
        assert_eq!((report.apps_retired, report.rows_dropped, report.records_written), (1, 4, 0));
        let r = collect(&pool, &gate, &policy, &NeverCancel).unwrap();
        assert!(r.removed.is_empty() && r.retained_apps == 7, "{r:?}");
        assert_eq!(r.superseded_previous_bytes, PACK + tuple.root_len);
        committed(retire_previous(&pool, &w).unwrap().unwrap());
        let r = collect(&pool, &gate, &policy, &NeverCancel).unwrap();
        let gone: HashSet<PoolFile> = [pack_file(app_packs[3]), root_file(tuple), root_file(s.current)].into();
        assert_eq!(r.removed.iter().copied().collect::<HashSet<_>>(), gone);
        assert!(r.named_live_bytes > 1 << 30 && r.retained_apps == 7);
        assert_eq!(listed(&pool).len(), 9);
    }

    /// Where in its pack's decoded stream the record `loc` names starts.
    fn stream_off(tables: &PackTables<'_>, loc: &FrameLocator) -> u64 {
        tables.frames().take(loc.frame_id as usize).map(|f| f.raw_len).sum::<u64>() + loc.raw_offset
    }

    #[test]
    fn repack_preserves_stamped_object_identity_and_bytes() {
        let body = fn_record(&[1; 16], family(1), shared_cert(1, 1), verdict(TierRank::O1));
        let stamp = crate::cache::pool_pack::body_feature_stamp(body.target_arch, 0).unwrap();
        let mut stamped = StampedFnRecord { body, stamp };
        let id = stamped.digest(&WireSha).unwrap();
        stamped.body.object_id = id;
        let mut bytes = Vec::new();
        stamped.encode(&mut bytes).unwrap();
        let (packs, placed) = build_packs(&[decode_record(&bytes).unwrap()], &small_goals(), &FileIds::seeded(88)).unwrap();
        let stream = PackStream::open(&packs[0].bytes, &packs[0].entry).unwrap();
        assert_eq!(stream.record(&placed[&id], id).unwrap(), bytes);
    }

    /// After O1 -> O3 upgrades leave the install packs mostly dead, compaction copies their live
    /// startup records into one fresh pack (shared objects first, then each app's cohort,
    /// contiguous), keeps every logical identity and byte, rewrites every locator into it, and the
    /// old packs go once the previous generation retires.
    fn locality_compaction<B>(pool: &B)
    where
        B: PoolReader + PoolStager + PoolPublisher + CollectBackend,
    {
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(23));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = PackGoals { frame_raw: 1024, pack_raw: 64 << 10, dict: None };
        let a: Vec<u32> = [0, 1, 10, 11].into_iter().chain(2..8).chain([12, 13]).collect();
        let b: Vec<u32> = [0, 1, 20, 21].into_iter().chain(2..8).chain([22, 23]).collect();
        let cold: Vec<u32> = (2..8).chain([12, 13, 22, 23]).collect();
        let mut o1 = Bodies::default();
        for f in [0, 1, 10, 11, 20, 21] {
            o1.add(f, shared_cert(f, 1), TierRank::O1, 300);
        }
        for &f in &cold {
            o1.add(f, shared_cert(f, 1), TierRank::O1, 2000);
        }
        let images = [vec![3u8; 40], vec![4u8; 40], vec![5u8; 40]];
        let (d0, da, db) = (d(61_000), d(61_001), d(61_002));
        let data = |id, i: usize| DataCandidate { record: data_record(id, StorageKind::Rodata, &images[i]), static_item: false };
        // Each body with a line of its own.
        let tables: Vec<Vec<u8>> = o1.0.iter().map(|(f, _, _, code)| FunctionLines { strings: vec!["src/lib.rs".into()],
            lines: Lines { sites: vec![], rows: vec![LineRow { pc: 0, site: 0, file: 0, line: f + 1, column: 0 }] } }
            .encode(TargetArch::X86_64, code.len() as u64).unwrap()).collect();
        let mut o1c = o1.candidates();
        for (c, table) in o1c.iter_mut().zip(&tables) { c.record.diag = DiagTail::EMPTY.with_lines(table); }
        let lines_of: HashMap<Digest32, &Vec<u8>> = o1c.iter().map(|c| c.record.object_id).zip(&tables).collect();
        let pick = |fs: &[u32]| o1c.iter().filter(|c| fs.iter().any(|f| family(*f) == c.record.fn_code_key)).copied().collect::<Vec<_>>();
        committed(publish_merge(pool, &w, &MergeBatch { functions: pick(&a), data: vec![data(d0, 0), data(da, 1)], apps: vec![install(1, &a, 4, &[d0, da])] },
            &mut prove_fixture, &goals).unwrap());
        committed(publish_merge(pool, &w, &MergeBatch { functions: pick(&b), data: vec![data(d0, 0), data(db, 2)], apps: vec![install(2, &b, 4, &[d0, db])] },
            &mut prove_fixture, &goals).unwrap());
        let (_, installed) = check_closure(pool);
        let old_packs: HashSet<FileId16> = installed.packs.keys().copied().collect();
        assert_eq!(old_packs.len(), 2, "one pack per install");
        let o3 = {
            let mut o3 = Bodies::default();
            for &f in &cold {
                o3.add(f, shared_cert(f, 3), TierRank::O3Baseline, 1900);
            }
            o3
        };
        let o3c = o3.candidates();
        committed(publish_merge(pool, &w, &upgrade(key(1), o3c.clone()), &mut prove_fixture, &goals).unwrap());
        committed(publish_merge(pool, &w, &upgrade(key(2), o3c), &mut prove_fixture, &goals).unwrap());
        let (_, before) = check_closure(pool);
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        let old_bytes: u64 = old_packs.iter().map(|id| before.packs[id].file_len).sum();
        assert!(r.dead_in_pack_bytes * 2 > old_bytes, "the upgrades left {} dead of {old_bytes}", r.dead_in_pack_bytes);

        // old bytes of every moved record, read through the old locators
        let lease = pool.pin_generation().unwrap().unwrap();
        let read_pack = |entry: &PackEntry| read_whole(entry.file_len, &NeverCancel, &mut |off, out| pool.read_at(&lease, pack_file(entry.pack_id), off, out)).unwrap();
        let rows: Vec<(Digest32, FrameLocator)> =
            before.functions.values().map(|f| (f.object_id, f.locator)).chain(before.data.values().map(|d| (d.data_id, d.locator))).collect();
        let mut old_bytes_of = HashMap::new();
        for id in &old_packs {
            let file = read_pack(&before.packs[id]);
            let stream = PackStream::open(&file, &before.packs[id]).unwrap();
            for (rid, loc) in rows.iter().filter(|(_, l)| l.pack_id == *id) {
                old_bytes_of.insert(*rid, stream.record(loc, *rid).unwrap().to_vec());
            }
        }
        drop(lease);
        let (gen, report) = committed(compact_packs(pool, &w, &CompactPolicy { dead_ratio: (1, 2), goals: goals.clone() }).unwrap().unwrap());
        assert_eq!((report.packs_retired, report.packs_written, report.records_written), (2, 1, 9));
        let (_, after) = check_closure(pool);
        assert_eq!(after.apps, before.apps, "compaction moved a binding");
        let ids_of = |m: &IndexModel| -> (BTreeMap<(Digest32, Digest32), Digest32>, Vec<Digest32>) {
            (m.functions.iter().map(|(k, f)| (*k, f.object_id)).collect(), m.data.keys().copied().collect())
        };
        assert_eq!(ids_of(&after), ids_of(&before), "compaction changed a logical identity");
        let fresh: Vec<FileId16> = after.packs.keys().filter(|id| !before.packs.contains_key(id)).copied().collect();
        assert_eq!(fresh.len(), 1);
        assert!(after.packs.keys().all(|id| !old_packs.contains(id)));
        let lease = pool.pin_generation().unwrap().unwrap();
        let file = read_whole(after.packs[&fresh[0]].file_len, &NeverCancel, &mut |off, out| pool.read_at(&lease, pack_file(fresh[0]), off, out)).unwrap();
        let stream = PackStream::open(&file, &after.packs[&fresh[0]]).unwrap();
        let after_rows: HashMap<Digest32, FrameLocator> =
            after.functions.values().map(|f| (f.object_id, f.locator)).chain(after.data.values().map(|d| (d.data_id, d.locator))).collect();
        let obj = |f: u32| after.functions[&(family(f), shared_cert(f, 1))].object_id;
        let want = [obj(0), obj(1), d0, obj(10), obj(11), da, obj(20), obj(21), db];
        let mut at = 0;
        for id in want {
            let loc = after_rows[&id];
            assert_eq!(loc.pack_id, fresh[0]);
            assert_eq!(stream_off(&stream.tables, &loc), at, "startup cohorts are not contiguous in order");
            at += loc.raw_len;
            assert_eq!(stream.record(&loc, id).unwrap(), &old_bytes_of[&id][..], "a compacted record changed");
            if let Some(&table) = lines_of.get(&id) { assert_eq!(&stream.lines(&loc, &id).unwrap(), table, "compaction lost a body's lines"); }
        }
        assert_eq!(old_bytes_of.len(), want.len());
        drop(lease);
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert_eq!(r.dead_in_pack_bytes, 0);
        assert!(old_packs.iter().all(|id| listed(pool).contains(&pack_file(*id))), "packs the previous generation names were swept");
        assert_eq!(gen.previous.map(|p| p.generation), Some(gen.current.generation - 1));
        committed(retire_previous(pool, &w).unwrap().unwrap());
        let r = collect(pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(old_packs.iter().all(|id| r.removed.contains(&pack_file(*id))), "{:?}", r.removed);
        assert_eq!(listed(pool), closure(pool));
        assert!(compact_packs(pool, &w, &CompactPolicy::default()).unwrap().is_none());
    }

    #[test]
    fn pool_gc_locality_compaction_fake() {
        locality_compaction(&MemPool::default());
    }

    #[test]
    fn pool_gc_locality_compaction_desktop() {
        let root = TempRoot::new("compact");
        locality_compaction(&DesktopPool::open(&root.0, Mode::On).unwrap());
    }

    #[test]
    fn pool_gc_compaction_keeps_distinct_initializers_for_shared_storage_id() {
        let pool = MemPool::default();
        pool.lock().paged = true;
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(71));
        let w = writer(&gate, &ids, &SourceFence::default);
        let id = d(61_000);
        let versions: [&[u8]; 4] = [b"old", b"new", b"longer", b"old"];
        for (i, init) in versions.iter().enumerate() {
            let app = i as u32 + 1;
            let old = bodies(app..app + 1, 1, TierRank::O1, 2048);
            let data = DataCandidate { record: data_record(id, StorageKind::Rodata, init), static_item: false };
            let batch = MergeBatch { functions: old.candidates(), data: vec![data], apps: vec![install(app, &[app], 1, &[id])] };
            committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &small_goals()).unwrap());
            // Upgrading the sole body leaves only the initializer in each install pack.
            let new = bodies(app..app + 1, 3, TierRank::O3Baseline, 1024);
            committed(publish_merge(&pool, &w, &upgrade(key(app), new.candidates()), &mut prove_fixture, &small_goals()).unwrap());
        }
        let (_, report) = committed(compact_packs(&pool, &w, &CompactPolicy::default()).unwrap().unwrap());
        assert_eq!((report.packs_retired, report.records_written), (4, 3));
        committed(retire_previous(&pool, &w).unwrap().unwrap());
        assert_eq!(collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap().dead_in_pack_bytes, 0);
        let pin = pool.pin_generation().unwrap().unwrap();
        let tuple = pin.selector().current;
        let root = read_root(&pool, &pin, tuple, &NeverCancel).unwrap();
        let catalog = Catalog::decode(&root, tuple, &WireSha).unwrap();
        let mut locations = Vec::new();
        for (i, init) in versions.into_iter().enumerate() {
            let entry = catalog.pages_of(key(i as u32 + 1), PageKind::Image).unwrap().next().unwrap().unwrap();
            let page = OpenPage::read(&pool, &pin, &entry, &NeverCancel).unwrap();
            let model = IndexModel::decode(&page.index().unwrap()).unwrap();
            let loc = model.data[&id].locator;
            let pack = &model.packs[&loc.pack_id];
            let bytes = read_whole(pack.file_len, &NeverCancel, &mut |off, out| pool.read_at(&pin, pack_file(loc.pack_id), off, out)).unwrap();
            let stream = PackStream::open(&bytes, pack).unwrap();
            let Record::Data(r) = Record::decode(stream.record(&loc, id).unwrap()).unwrap() else { panic!("missing initializer") };
            assert_eq!(r.init, init);
            locations.push(loc);
        }
        assert_eq!(locations[0], locations[3]);
    }

    /// A cut at every step of a compaction (each stage and the publish) and of a sweep (each
    /// removal, before or after it): every outcome leaves the selected closure whole, and a clean
    /// collection afterwards converges on exactly the uncut result.
    #[test]
    fn pool_gc_fake_cut_at_every_compaction_and_sweep_step() {
        let pool = MemPool::default();
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(24));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = PackGoals { frame_raw: 1024, pack_raw: 4096, dict: None };
        let mut o1 = bodies(0..2, 1, TierRank::O1, 300);
        for f in 2..8 {
            o1.add(f, shared_cert(f, 1), TierRank::O1, 1500);
        }
        committed(publish_merge(&pool, &w, &MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(1, &(0..8).collect::<Vec<_>>(), 2, &[])] },
            &mut prove_fixture, &goals).unwrap());
        let o3 = bodies(2..8, 3, TierRank::O3Baseline, 1400);
        committed(publish_merge(&pool, &w, &upgrade(key(1), o3.candidates()), &mut prove_fixture, &goals).unwrap());
        let base = pool.lock().clone();
        let restore = |pool: &MemPool| {
            let mut st = pool.lock();
            *st = base.clone();
        };
        let policy = CompactPolicy { dead_ratio: (1, 2), goals: goals.clone() };
        let mut done = false;
        for at in 1..12 {
            for after in [false, true] {
                restore(&pool);
                let gate = MutationGate::new();
                let w = writer(&gate, &ids, &fence);
                pool.cut(Some((at, after)));
                let r = compact_packs(&pool, &w, &policy);
                let (steps, last) = {
                    let st = pool.lock();
                    (st.steps, st.last)
                };
                pool.cut(None);
                match r {
                    Ok(Some(Published::Committed { .. })) => {
                        assert!(at > steps, "cut {at}/{after} committed");
                        done = true;
                    }
                    Ok(Some(Published::Unknown(hold))) => {
                        assert!(after && last == Step::Publish, "cut {at}/{after}");
                        drop(hold);
                        pool.remount();
                    }
                    Err(PoolOpError::Pool(PoolError::Io)) => assert!(!(after && last == Step::Publish), "cut {at}/{after}"),
                    other => panic!("cut {at}/{after}: {:?}", other.err()),
                }
                check_closure(&pool);
                let gate = MutationGate::new();
                collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
                assert_eq!(listed(&pool), reachable(&pool), "cut {at}/{after}");
            }
        }
        assert!(done);

        // the sweep: the uncut result first, then a cut at every removal
        let prepare = |pool: &MemPool| {
            restore(pool);
            let (gate, ids) = (MutationGate::new(), FileIds::seeded(99));
            let w = writer(&gate, &ids, &fence);
            committed(compact_packs(pool, &w, &policy).unwrap().unwrap());
            committed(retire_previous(pool, &w).unwrap().unwrap());
        };
        prepare(&pool);
        let clean = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        let want = listed(&pool);
        assert!(clean.removed.len() > 2, "{:?}", clean.removed);
        for at in 1..=clean.removed.len() as u32 {
            for after in [false, true] {
                prepare(&pool);
                pool.cut(Some((at, after)));
                let cut = collect(&pool, &gate, &SWEEP, &NeverCancel);
                pool.cut(None);
                assert_eq!(cut.err(), Some(PoolOpError::Pool(PoolError::Io)), "cut {at}/{after}");
                check_closure(&pool);
                let again = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
                assert_eq!(listed(&pool), want, "cut {at}/{after}");
                assert_eq!(again.removed.len() + at as usize - usize::from(!after), clean.removed.len(), "cut {at}/{after}");
            }
        }
    }

    /// The desktop collector removes what dead processes left (a lease and a stage no one holds,
    /// a selector write), ignores a dead stage's claims and every name that is not a pool file's,
    /// and keeps live leases; the categories account every file once.
    #[test]
    fn pool_gc_desktop_debris_and_accounting() {
        let root = TempRoot::new("debris");
        let pool = DesktopPool::open(&root.0, Mode::On).unwrap();
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(25));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = small_goals();
        let o1 = bodies(0..3, 1, TierRank::O1, 500);
        let (g1, _) = committed(publish_merge(&pool, &w, &MergeBatch { functions: o1.candidates(), data: vec![], apps: vec![install(1, &[0, 1, 2], 1, &[])] },
            &mut prove_fixture, &goals).unwrap());
        let live = pool.pin_generation().unwrap().unwrap();
        let o3 = bodies(0..3, 3, TierRank::O3Baseline, 500);
        let (g2, _) = committed(publish_merge(&pool, &w, &upgrade(key(1), o3.candidates()), &mut prove_fixture, &goals).unwrap());
        let layout = pool.layout();
        let orphan = pack_file(ids.next());
        std::fs::write(layout.file(orphan), b"orphan bytes").unwrap();
        let foreign = layout.kind_dir(PoolFileKind::Pack).join("notes.txt");
        std::fs::write(&foreign, b"not a pool file").unwrap();
        let upper = layout.kind_dir(PoolFileKind::Pack).join(pool_io::file_name(pack_file(FileId16([0xab; 16]))).to_uppercase());
        std::fs::write(&upper, b"not a pool name").unwrap();
        let dead_lease = layout.leases().join("4000000000-0.lease");
        std::fs::write(&dead_lease, g1.encode().unwrap()).unwrap();
        let dead_stage = layout.staging().join("4000000000-1");
        std::fs::create_dir(&dead_stage).unwrap();
        std::fs::write(dead_stage.join(pool_io::STAGE_OWNER), b"").unwrap();
        std::fs::write(dead_stage.join(pool_io::file_name(orphan)), b"").unwrap();
        let ownerless = layout.staging().join("4000000000-2");
        std::fs::create_dir(&ownerless).unwrap();
        std::fs::write(layout.selector_tmp(), b"half a selector").unwrap();
        assert_eq!(parse_file_name(&pool_io::file_name(orphan)), Some(orphan));
        for bad in ["notes.txt", "00.pack", "zz000000000000000000000000000000.idx", "0123456789abcdef0123456789abcdef.tmp", "0123456789ABCDEF0123456789ABCDEF.pack"] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }

        let r = collect(&pool, &gate, &GcPolicy { sweep: false, measure_dead: true }, &NeverCancel).unwrap();
        assert_eq!(r.debris, Debris { dead_leases: 1, dead_stages: 2, stale_selector_tmp: true });
        assert!(r.removed.is_empty() && dead_lease.exists() && layout.file(orphan).exists());
        let total: u64 = listed(&pool).iter().map(|f| std::fs::metadata(layout.file(*f)).unwrap().len()).sum();
        assert_eq!(r.named_live_bytes + r.superseded_previous_bytes + r.leased_pinned_bytes + r.staged_orphan_bytes, total);
        assert!(r.named_live_bytes > 0 && r.superseded_previous_bytes > 0 && r.leased_pinned_bytes == 0 && r.staged_orphan_bytes == 12, "{r:?}");

        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert_eq!((r.removed.as_slice(), r.debris), (&[orphan][..], Debris { dead_leases: 1, dead_stages: 2, stale_selector_tmp: true }));
        assert!(!dead_lease.exists() && !dead_stage.exists() && !ownerless.exists() && !layout.selector_tmp().exists());
        assert!(foreign.exists() && upper.exists(), "a foreign name was touched");
        let leases: Vec<String> = std::fs::read_dir(layout.leases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(leases.len(), 1, "a live lease was removed: {leases:?}");
        committed(retire_previous(&pool, &w).unwrap().unwrap());
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed == [root_file(g2.current)] && r.leased_pinned_bytes > 0, "{r:?}");
        drop(live);
        let r = collect(&pool, &gate, &SWEEP, &NeverCancel).unwrap();
        assert!(r.removed.contains(&root_file(g1.current)), "{:?}", r.removed);
        assert_eq!(listed(&pool), closure(&pool));
    }
}

/// Reorder an immutable release image from one pinned generation. Keep
/// compact metadata and stored output, expanding only selected proofs.
pub(super) mod startup {
    use super::*;
    use super::super::{pool_index, pool_io::check_cancel, pool_pack::{self, digest, FileIds},
        pool_publish::{PoolBackend, StageWriter}};
    use super::super::{pool_cert::{self as cert, FactEnv}, pool_data::PoolSymDesc as Desc, pool_publish::staging_room};
    use relax_pool_wire::{fast::FastColdRow, image::FastDataMap, record::{startup::{Body, Target}, SELF_SYM}};
    use makepad_core_util::sha256::Sha256;
    use relax_pool_wire::{blocks::{BlockHead, BlockTable, STREAM_BLOCK}, fast::{FastRows, FastStartupFn, FastTag},
        frame::{lz4_encode, PackDirectory}, image::{self, ColdDigest, ColdMeta, FastDataReloc, ImageHead,
            ImageLaunch, ImageSection, ImageSection::*, LaunchTables, MetaBlock, META_ROWS},
        page::BlockPack, proofs, FrameLocator, MappedBytes, WireReader, WireWriter};
    use std::{mem::size_of, sync::Arc};

    /// The two permutations, the proof order and the selected rows
    /// outlive individual passes. The PAL can hold a carry buffer during
    /// either stage. Leave room for both column buffers, compression, and
    /// the hash directories before accepting a variable-sized input.
    fn rewrite_room(slots: u32, selected: usize, launch: usize, packs: usize) -> Result<usize, PoolError> {
        let permanent = u64::from(slots) * (3 * size_of::<u32>()) as u64
            + selected as u64 * (size_of::<ColdMeta>() + size_of::<FrameLocator>()) as u64;
        let tables = launch as u64 * 4 + packs as u64 * (3 * size_of::<BlockPack>() + size_of::<u32>()) as u64;
        let buffers = super::super::pool_publish::STAGE_CHUNK as u64 + 16 * u64::from(STREAM_BLOCK);
        (16u64 << 20).checked_sub(1 + permanent + tables + buffers).map(|v| v as usize).ok_or(PoolError::NoSpace)
    }

    #[test]
    fn pool_repack_room_accounts_for_the_startup_permutation_and_pal_writer() {
        let free = rewrite_room(176_528, 16_672, 128 << 10, 32).unwrap();
        assert!(free > 2 * (2 << 20) + (16_672 * 4));
        assert_eq!(rewrite_room(176_528, 176_528, 128 << 10, 32), Err(PoolError::NoSpace));
    }

    /// One block cursor per input stream. All payload requests are sorted
    /// before the traversal, including reads crossing block boundaries.
    struct Blocks<'a> {
        bytes: &'a [u8],
        table: BlockTable<'a>,
        last: Option<u32>,
        buf: Vec<u8>,
    }

    impl<'a> Blocks<'a> {
        fn open(bytes: &'a [u8]) -> Result<Self, WireError> {
            let n = BlockHead::decode(bytes)?.table_len()?;
            let table = BlockTable::open(bytes.get(..n as usize).ok_or(invalid("block table"))?, bytes.len() as u64)?;
            Ok(Self { bytes, table, last: None, buf: Vec::new() })
        }

        fn block(&mut self, i: u32) -> Result<&[u8], WireError> {
            if self.last != Some(i) {
                if self.last.is_some_and(|last| i < last) { return Err(invalid("backwards block read")); }
                let r = self.table.stored_range(i)?;
                self.buf.resize(self.table.head.raw_of(i)? as usize, 0);
                self.table.decode_block(i, &self.bytes[r.start as usize..r.end as usize], &mut self.buf)?;
                self.last = Some(i);
            }
            Ok(&self.buf)
        }

        fn read(&mut self, off: u64, len: u32, out: &mut Vec<u8>) -> Result<(), PoolError> {
            let blocks = self.table.blocks_of(off, u64::from(len))?;
            out.clear();
            out.try_reserve_exact(len as usize).map_err(|_| PoolError::NoSpace)?;
            for i in blocks {
                let start = off.saturating_sub(u64::from(i) * u64::from(self.table.head.block_raw));
                let b = &self.block(i)?[start as usize..];
                out.extend_from_slice(&b[..b.len().min(len as usize - out.len())]);
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Columns {
        boot: Vec<u8>,
        meta: Vec<ColdMeta>,
        data_start: u64,
        data_tail: Vec<u8>,
    }

    struct Gather<'a> {
        src: image::SliceSource<'a>,
        columns: Columns,
    }

    impl image::ImageSource for Gather<'_> {
        type Error = PoolError;

        fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            Ok(self.src.read(offset, out)?)
        }

        fn packs(&mut self, _: &[PackEntry], _: &[Digest32]) -> Result<(), PoolError> { Ok(()) }
        fn function(&mut self, _: u32, _: &image::Placement, _: &Digest32) -> Result<(), PoolError> { Ok(()) }
        fn data(&mut self, _: &FastDataMap) -> Result<(), PoolError> { Ok(()) }

        fn decoded(&mut self, section: ImageSection, i: u32, bytes: &[u8]) -> Result<(), PoolError> {
            let c = &mut self.columns;
            match section {
                FastBootPlan => c.boot.put(bytes)?,
                FastColdMeta => c.meta.extend(MetaBlock::new(bytes)?.rows()),
                FastDataImage => {
                    // Only the blocks containing relocations can change.
                    if i == 0 { c.data_start = image::DataHead::decode(&bytes[..image::DataHead::LEN])?.relocs_off()?; }
                    let size = u64::from(STREAM_BLOCK);
                    let first = c.data_start / size;
                    if u64::from(i) >= first {
                        if (u64::from(i) - first) * size != c.data_tail.len() as u64 { return Err(invalid("data block order").into()); }
                        c.data_tail.put(bytes)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    struct Image<'a> {
        file: &'a [u8],
        head: ImageHead,
        launch: ImageLaunch<'a>,
        digests: FastRows<'a, ColdDigest>,
        packs: Vec<BlockPack>,
        cancel: &'a dyn Cancel,
    }

    impl<'a> Image<'a> {
        fn section(&self, section: ImageSection) -> &'a [u8] {
            let r = self.head.range(section);
            &self.file[r.start as usize..r.end as usize]
        }

        fn open(file: &'a [u8], page: &PageEntry, cancel: &'a dyn Cancel) -> Result<Self, PoolError> {
            if file.len() as u64 != page.file_len { return Err(invalid("page length").into()); }
            let head = ImageHead::open(file, page, &WireSha)?;
            let section = |s| {
                let r = head.range(s);
                &file[r.start as usize..r.end as usize]
            };
            for s in [FastLaunch, Packs, FastStartupFns] {
                if digest(section(s)) != head.row(s).sha256 { return Err(WireError::CorruptBlock.into()); }
            }
            let launch = ImageLaunch::decode(section(FastLaunch))?;
            if launch.head.seal.key != page.key
                || pool_index::seal_id(&launch.head.seal)? != page.seal { return Err(invalid("launch seal").into()); }
            launch.check(&head)?;
            let mut packs = Vec::new();
            for (i, row) in section(Packs).chunks_exact(PackEntry::LEN).enumerate() {
                let entry = PackEntry::decode(&mut WireReader::new(row))?;
                packs.push(BlockPack { entry, head_sha256: launch.pack_heads.get(i)? });
            }
            Ok(Self { file, head, launch, digests: FastRows::decode(section(FastColdDigests))?, packs, cancel })
        }

        fn verify(&self) -> Result<Columns, PoolError> {
            for (s, r) in self.head.rows() {
                let mut sha = Sha256::new();
                for chunk in self.section(s).chunks(image::DIGEST_CHUNK) {
                    check_cancel(self.cancel)?;
                    sha.update(chunk);
                }
                if Digest32(sha.finalize()) != r.sha256 { return Err(WireError::CorruptBlock.into()); }
            }
            for gap in self.head.gaps() {
                if self.file[gap.start as usize..gap.end as usize].iter().any(|&b| b != 0) { return Err(invalid("image gap").into()); }
            }
            let n = self.head.total_syms() as usize;
            staging_room(n as u64 * size_of::<ColdMeta>() as u64)?;
            let mut reader = Gather { src: image::SliceSource(self.file), columns: Columns::default() };
            reader.columns.meta.try_reserve_exact(n).map_err(|_| PoolError::NoSpace)?;
            image::verify_image(&self.head, &mut reader, &WireSha, self.cancel)?;
            if reader.columns.meta.len() != n { return Err(invalid("cold metadata count").into()); }
            Ok(reader.columns)
        }
    }

    struct Rewrite<'a> {
        input: Image<'a>,
        order: Vec<u32>,
        new: Vec<u32>,
        columns: Columns,
        locations: Vec<FrameLocator>,
        packs: Vec<BlockPack>,
        pack_index: Vec<u32>,
    }

    impl Rewrite<'_> {
        fn slot(&self, old: u32) -> Result<u32, WireError> {
            self.new.get(old as usize).copied().ok_or(invalid("source slot"))
        }

        fn remap(&self, old: u32) -> Result<ColdMeta, WireError> {
            let mut m = *self.columns.meta.get(old as usize).ok_or(invalid("source metadata"))?;
            if m.alias_target != u32::MAX { m.alias_target = self.slot(m.alias_target)?; }
            if m.placed() {
                m.pack_idx = *self.pack_index.get(m.pack_idx as usize).ok_or(invalid("image pack"))?;
                if m.pack_idx == 0 { return Err(invalid("projected source pack")); }
            }
            Ok(m)
        }

        fn boot(&self) -> Result<Vec<u8>, WireError> {
            let raw = &self.columns.boot;
            let plan = image::FastBootPlan::decode(raw, self.input.head.total_syms())?;
            let mut out = Vec::with_capacity(raw.len());
            out.put_u32(plan.aliases.len() as u32)?;
            out.put_u32(plan.import_count)?;
            out.put_u32(plan.symbol_count)?;
            let mut aliases = Vec::new();
            for a in plan.aliases.iter() {
                let a = a?;
                aliases.push(image::Alias { slot_id: self.slot(a.slot_id)?, target: self.slot(a.target)? });
            }
            aliases.sort_unstable_by_key(|a| a.slot_id);
            for a in aliases { a.encode(&mut out)?; }
            out.put(&plan.plan[..plan.plan.len() - plan.payload.len()])?;
            for &old in &self.order { out.push(plan.traits[old as usize]); }
            // The sealed prefix is exactly 0..startup_slot_count. Keep
            // only the remaining predictions in the boot plan.
            out.put_u32(0)?;
            let order = out.len();
            out.put_u32(0)?;
            for id in plan.order.iter() {
                let slot = self.slot(id?)?;
                if slot as usize >= self.locations.len() { out.put_u32(slot)?; }
            }
            let count = ((out.len() - order - 4) / 4) as u32;
            out[order..order + 4].copy_from_slice(&count.to_le_bytes());
            out.put_u32(plan.declarations().len() as u32)?;
            for item in plan.declarations() {
                let (tag, id, bytes) = item?;
                let root = pool_index::remap_root_declaration(tag, id, bytes, |old| self.slot(old), |old| {
                    let m = self.remap(old)?;
                    Ok((m.pack_idx, m.frame_id, m.raw_off, m.record_len(), m.proof_off, m.proof_len, m.name_off))
                })?;
                let (id, bytes) = root.as_ref().map_or((id, bytes), |(key, b)| (*key, b.as_slice()));
                out.put_u16(tag)?;
                out.put(&id.0)?;
                out.put_u32(bytes.len() as u32)?;
                out.put(bytes)?;
            }
            out.put_u32(plan.statics.len() as u32)?;
            for id in plan.statics.iter() { out.put(&id?.0)?; }
            out.put_u32(plan.vtables().len() as u32)?;
            for vt in plan.vtables() {
                let (id, name, makers) = vt?;
                out.put(&id.0)?;
                out.put_u32(name.len() as u32)?;
                out.put(name.as_bytes())?;
                out.put_u32(makers.len() as u32)?;
                for maker in makers.iter() { out.put_u32(self.slot(maker?)?)?; }
            }
            image::FastBootPlan::decode(&out, self.input.head.total_syms())?;
            Ok(out)
        }

        fn startup(&self, out: &mut dyn StageWriter) -> Result<u64, PoolError> {
            let mut end = 0u64;
            let mut buf = Vec::new();
            for (id, &old) in self.order.iter().take(self.locations.len()).enumerate() {
                let d = self.input.digests.get(old as usize)?;
                let m = self.remap(old)?;
                let loc = self.locations[id];
                let at = end.checked_next_multiple_of(u64::from(m.code_align()?)).ok_or(invalid("startup alignment"))?;
                let shape = relax_pool_wire::fast::FastColdRow { code_len: m.code_len, unwind_len: m.unwind_len,
                    code_align: m.code_align()?, reloc_count: m.reloc_count, ..Default::default() };
                end = at.checked_add(crate::jit::pool_demand::prelink_size(&shape)).ok_or(invalid("startup extent"))?;
                buf.clear();
                FastStartupFn { slot_id: id as u32, pack_idx: 0, frame_id: u32::try_from(loc.frame_id).map_err(|_| invalid("startup frame"))?,
                    raw_off: loc.raw_offset as u32, raw_len: loc.raw_len,
                    code_len: m.code_len, unwind_len: m.unwind_len, exec_off: at, object_id: d.object_id,
                    verdict_packed: m.verdict_packed() }.encode(&mut buf)?;
                out.write(&buf)?;
            }
            Ok(end)
        }

        fn generate(&self, section: ImageSection, out: &mut Encoder<'_>) -> Result<(), PoolError> {
            let src = self.input.section(section);
            let mut buf = Vec::new();
            match section {
                Packs => {
                    for p in &self.packs { p.entry.encode(&mut buf)?; }
                    out.write(&buf)?;
                }
                FastBootPlan => out.write(&self.boot()?)?,
                FastColdDigests => {
                    for &old in &self.order {
                        let at = old as usize * ColdDigest::LEN;
                        out.write(&src[at..at + ColdDigest::LEN])?;
                    }
                }
                FastColdMeta => {
                    let mut rows = Vec::with_capacity(META_ROWS as usize);
                    for block in self.order.chunks(META_ROWS as usize) {
                        rows.clear();
                        buf.clear();
                        for &old in block { rows.push(self.remap(old)?); }
                        ColdMeta::encode_block(&rows, &mut buf)?;
                        out.write(&buf)?;
                    }
                }
                FastDataImage => {
                    let blocks = Blocks::open(src)?;
                    let first = self.columns.data_start / u64::from(STREAM_BLOCK);
                    for i in 0..first as u32 {
                        let r = blocks.table.stored_range(i)?;
                        out.keep(&src[r.start as usize..r.end as usize], STREAM_BLOCK as usize)?;
                    }
                    let start = (self.columns.data_start % u64::from(STREAM_BLOCK)) as usize;
                    let tail = &self.columns.data_tail;
                    out.write(&tail[..start])?;
                    for bytes in tail[start..].chunks_exact(FastDataReloc::LEN) {
                        let mut r = FastDataReloc::decode(bytes)?;
                        if r.target_kind == FastDataReloc::SLOT { r.target_idx = self.slot(r.target_idx)?; }
                        buf.clear();
                        r.encode(&mut buf)?;
                        out.write(&buf)?;
                    }
                }
                FastSlotLookup => {
                    let bits = image::SlotLookup::decode(src, self.input.head.total_syms())?.bits();
                    let header = 4 + (4 << bits);
                    out.write(&src[..header])?;
                    let mut equal = Vec::new();
                    let mut previous = None;
                    for row in src[header..].chunks_exact(image::SlotLookup::ROW) {
                        let old = u32::from_le_bytes(row[4..].try_into().unwrap());
                        let k = image::slot_key(&self.input.digests.get(old as usize)?.sym, bits);
                        if let Some((_, fp)) = previous.filter(|&last| last != k) {
                            equal.sort_unstable();
                            for id in equal.drain(..) {
                                out.write(&u32::to_le_bytes(fp))?;
                                out.write(&u32::to_le_bytes(id))?;
                            }
                        }
                        previous = Some(k);
                        equal.push(self.slot(old)?);
                    }
                    if let Some((_, fp)) = previous {
                        equal.sort_unstable();
                        for id in equal { out.write(&fp.to_le_bytes())?; out.write(&id.to_le_bytes())?; }
                    }
                }
                FastDescLookup => {
                    let lookup = image::DescLookup::decode(src)?;
                    let header = src.len() - lookup.len() * image::DescLookup::ROW;
                    out.write(&src[..header])?;
                    for (i, row) in src[header..].chunks_exact(image::DescLookup::ROW).enumerate() {
                        let (_, t) = lookup.row(i)?;
                        if matches!(t.tag, FastTag::Slot | FastTag::TierRec) {
                            out.write(&row[..36])?;
                            out.write(&self.slot(t.a)?.to_le_bytes())?;
                            out.write(&row[40..])?;
                        } else { out.write(row)?; }
                    }
                }
                FastProofs | FastNames | FastDict | FastDataMap | FastDescPool | FastLaunch | FastStartupFns => return Err(invalid("unexpected rewrite").into()),
            }
            Ok(())
        }

        fn launch(&self, sections: &[Section], exec_len: u64) -> Result<Vec<u8>, PoolError> {
            let src = self.input.launch;
            let ids = |rows: FastRows<'_, u32>| rows.iter().map(|id| self.slot(id?)).collect::<Result<Vec<_>, _>>();
            let mut gens = src.profile_gens.iter().collect::<Result<Vec<_>, _>>()?;
            for g in &mut gens { g.slot_id = self.slot(g.slot_id)?; }
            gens.sort_unstable_by_key(|g| g.slot_id);
            let mut head = src.head;
            head.startup_slot_count = self.locations.len() as u32;
            head.exec_len = exec_len;
            let h = |s: ImageSection| sections[s.position()].hashes.as_slice();
            let mut bytes = Vec::new();
            ImageLaunch::encode(&head, &LaunchTables {
                roots: &ids(src.roots)?, ctors: &ids(src.ctors)?, callbacks: &ids(src.callbacks)?,
                feature_stamps: &src.feature_stamps.iter().collect::<Result<Vec<_>, _>>()?,
                pack_heads: &self.packs.iter().map(|p| p.head_sha256).collect::<Vec<_>>(), profile_gens: &gens,
                cert_scopes: &src.cert_scopes.iter().collect::<Result<Vec<_>, _>>()?,
                digest_hashes: h(FastColdDigests), dict_hashes: h(FastDict), proof_hashes: h(FastProofs), name_hashes: h(FastNames),
                meta_hashes: h(FastColdMeta), slot_lookup_hashes: h(FastSlotLookup), desc_lookup_hashes: h(FastDescLookup),
                desc_pool_hashes: h(FastDescPool), data_image_hashes: h(FastDataImage), data_map_hashes: h(FastDataMap),
            }, &mut bytes)?;
            Ok(bytes)
        }
    }

    #[derive(Default)]
    struct Section {
        table: Vec<u8>,
        blocks: Vec<Box<[u8]>>,
        hashes: Vec<Digest32>,
        len: u64,
        sha: Digest32,
    }

    /// Retain the stored blocks once, including incompressible blocks.
    /// The table and launch hashes must precede them on a sequential PAL.
    struct Encoder<'a> {
        size: usize,
        compress: bool,
        buf: Vec<u8>,
        encoded: Vec<u8>,
        section: Section,
        raw: u64,
        cancel: &'a dyn Cancel,
    }

    impl<'a> Encoder<'a> {
        fn new(s: ImageSection, cancel: &'a dyn Cancel) -> Self {
            let size = s.block_raw().unwrap_or(STREAM_BLOCK) as usize;
            Self { size, compress: s.block_raw().is_some(), buf: Vec::with_capacity(size), encoded: Vec::new(),
                section: Section::default(), raw: 0, cancel }
        }

        fn keep(&mut self, bytes: &[u8], raw: usize) -> Result<(), PoolError> {
            check_cancel(self.cancel)?;
            self.raw += raw as u64;
            self.section.len += bytes.len() as u64;
            self.section.hashes.push(digest(bytes));
            self.section.blocks.push(bytes.into());
            Ok(())
        }

        fn flush(&mut self) -> Result<(), PoolError> {
            if self.buf.is_empty() { return Ok(()); }
            self.encoded.clear();
            if self.compress { lz4_encode(&self.buf, &[], &mut self.encoded)?; }
            let n = self.buf.len();
            if !self.compress || self.encoded.len() >= n { std::mem::swap(&mut self.buf, &mut self.encoded); }
            let bytes = std::mem::take(&mut self.encoded);
            self.keep(&bytes, n)?;
            self.encoded = bytes;
            self.buf.clear();
            Ok(())
        }

        fn finish(mut self) -> Result<Section, PoolError> {
            self.flush()?;
            let mut s = self.section;
            if self.compress {
                BlockHead { block_raw: self.size as u32, raw_len: self.raw,
                    block_count: u32::try_from(s.blocks.len()).map_err(|_| invalid("block count"))? }.encode(&mut s.table)?;
                let mut end = 0;
                for block in &s.blocks { end += block.len() as u64; s.table.put_u64(end)?; }
                s.hashes.insert(0, digest(&s.table));
                s.len += s.table.len() as u64;
            }
            let mut sha = Sha256::new();
            sha.update(&s.table);
            for block in &s.blocks { check_cancel(self.cancel)?; sha.update(block); }
            s.sha = Digest32(sha.finalize());
            Ok(s)
        }
    }

    impl StageWriter for Encoder<'_> {
        fn write(&mut self, mut bytes: &[u8]) -> Result<(), PoolError> {
            while !bytes.is_empty() {
                let n = (self.size - self.buf.len()).min(bytes.len());
                self.buf.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                if self.buf.len() == self.size { self.flush()?; }
            }
            Ok(())
        }
    }

    impl Rewrite<'_> {
        fn stage<B: PoolBackend>(&self, backend: &B, stage: &mut B::Stage, generation: u64, file: FileId16, proofs: Section)
            -> Result<pool_index::PageModel, PoolError> {
            let mut sections = Vec::new();
            let mut proofs = Some(proofs);
            let mut exec_len = 0;
            for s in ImageSection::ORDER {
                if s == FastLaunch { sections.push(Section::default()); continue; }
                if s == FastProofs { sections.push(proofs.take().ok_or(invalid("proof section"))?); continue; }
                if matches!(s, FastDict | FastDataMap | FastDescPool | FastNames) {
                    let r = self.input.head.row(s);
                    let hashes = self.input.launch.hashes(s).ok_or(invalid("launch hashes"))?;
                    sections.push(Section { len: r.stored_len, sha: r.sha256,
                        hashes: hashes.iter().collect::<Result<_, _>>()?, ..Default::default() });
                    continue;
                }
                let mut encoder = Encoder::new(s, self.input.cancel);
                if s == FastStartupFns { exec_len = self.startup(&mut encoder)?; }
                else { self.generate(s, &mut encoder)?; }
                sections.push(encoder.finish()?);
            }
            let launch = self.launch(&sections, exec_len)?;
            sections[FastLaunch.position()] = Section { len: launch.len() as u64, sha: digest(&launch), ..Default::default() };
            // Reuse the validated header and row types, replacing only the
            // lengths, counts, offsets and digests of the new generation.
            let mut header = relax_pool_wire::FileHeader::decode(&mut WireReader::new(self.input.file))?;
            let mut rows = Vec::new();
            let mut end = image::HEAD_LEN as u64;
            for (s, mut row) in self.input.head.rows() {
                let section = &sections[s.position()];
                if matches!(s, FastDataMap | FastSlotLookup | FastDescLookup | FastColdDigests | FastDict) {
                    end = relax_pool_wire::align_up(end, relax_pool_wire::page::FAST_ALIGN, "image section")?;
                }
                row.offset = end;
                row.stored_len = section.len;
                row.raw_len = section.len;
                row.sha256 = section.sha;
                row.count = match s {
                    Packs => self.packs.len() as u64,
                    FastColdDigests => self.order.len() as u64,
                    FastStartupFns => self.locations.len() as u64,
                    _ => section.len,
                };
                row.encode(&mut rows)?;
                end = row.stored_end()?;
            }
            header.file_len = end;
            let mut bytes = Vec::new();
            header.encode(&mut bytes)?;
            bytes.put_u64(generation)?;
            bytes.put_u64(0)?;
            bytes.put_u64(self.input.head.optional)?;
            bytes.put(&rows)?;
            let head = ImageHead::parse(&bytes, end)?;
            ImageLaunch::decode(&launch)?.check(&head)?;
            let cancel = self.input.cancel;
            let target = PoolFile { kind: PoolFileKind::Index, id: file };
            backend.stage_page_stream(stage, target, end, &mut |writer| {
                writer.write(&bytes)?;
                let mut cursor = bytes.len() as u64;
                for (s, r) in head.rows() {
                    check_cancel(cancel)?;
                    if cursor < r.offset { writer.write(&vec![0; (r.offset - cursor) as usize])?; }
                    cursor = r.stored_end()?;
                    match s {
                        FastLaunch => writer.write(&launch)?,
                        FastDict | FastDataMap | FastDescPool | FastNames => {
                            for chunk in self.input.section(s).chunks(image::DIGEST_CHUNK) {
                                check_cancel(cancel)?;
                                writer.write(chunk)?;
                            }
                        }
                        _ => {
                            let section = &sections[s.position()];
                            if !section.table.is_empty() { writer.write(&section.table)?; }
                            for chunk in &section.blocks {
                                check_cancel(cancel)?;
                                writer.write(chunk)?;
                            }
                        }
                    }
                }
                Ok(())
            }, cancel)?;
            Ok(pool_index::PageModel { kind: PageKind::Image, file, file_len: end, written: generation,
                head_sha256: digest(&bytes), seal: pool_index::seal_id(&self.input.launch.head.seal)?,
                packs: self.packs.iter().map(|p| p.entry.pack_id).collect() })
        }
    }

    #[derive(Default)]
    pub(in crate::cache) struct Winner {
        pub(in crate::cache) name: String,
        stamp: u32,
        summary: Digest32,
        edges: [Vec<u32>; 5],
        callable: Vec<u32>,
    }

    impl Winner {
        pub(in crate::cache) fn prove(&mut self, bytes: &[u8], d: ColdDigest, facts: &super::super::pool_runtime::AppFactEnv,
            stamps: &[(relax_pool_wire::record::TargetArch, relax_pool_wire::record::BodyFeatureStamp)],
            resolve: impl Fn(&Digest32) -> Result<Option<u32>, WireError>) -> Result<(), WireError> {
            use cert::{ReadKind, Subject};
            let cert = cert::CertRecord::open(bytes, &d.cert_digest).map_err(|_| invalid("startup certificate"))?;
            if !cert.validate(&d.sym, facts).is_hit() { return Err(invalid("startup replay")); }
            self.stamp = stamps.iter().position(|&s| Some(s) == cert.features()).ok_or(invalid("startup stamp"))? as u32;
            self.summary = cert.summary_digest();
            for read in cert.reads() {
                let target = match read.subject {
                    Subject::Code(s) => resolve(&s)?.ok_or(invalid("missing dependency"))?,
                    Subject::InlineOnly(s) => match resolve(&s)? { Some(id) => id, None => continue },
                    _ => continue,
                };
                let edge = match read.kind {
                    ReadKind::InlineCopy => 0,
                    ReadKind::KeptCall => 1,
                    ReadKind::Nounwind => 2,
                    ReadKind::Nocapture => 3,
                    ReadKind::AddressTaken => {
                        if matches!(read.subject, Subject::Code(_)) && read.context.is_zero() && read.fact == cert::Fact::Bool(true) {
                            self.callable.push(target);
                        }
                        4
                    }
                    _ => continue,
                };
                self.edges[edge].push(target);
            }
            self.edges[0].sort_unstable();
            self.edges[0].dedup();
            Ok(())
        }
    }

    impl Rewrite<'_> {
        fn proofs(&self, winners: &mut [Winner], facts: &super::super::pool_runtime::AppFactEnv) -> Result<Section, PoolError> {
            let launch = self.input.launch;
            let env = proofs::ProofEnv { feature_stamps: launch.feature_stamps, sealed_inputs: launch.head.sealed_inputs,
                cert_scopes: launch.cert_scopes, common: proofs::common_contexts(&WireSha) };
            let stamps = launch.feature_stamps.iter().collect::<Result<Vec<_>, _>>()?;
            if stamps.iter().any(|&s| !super::super::pool_runtime::host_features_current(s.0, s.1)) {
                return Err(invalid("startup features").into());
            }
            let mut src = Blocks::open(self.input.section(FastProofs))?;
            let mut table = Vec::new();
            src.read(0, 4, &mut table)?;
            let count = u32::from_le_bytes(table[..4].try_into().unwrap());
            let start = count.checked_mul(4).and_then(|v| v.checked_add(4)).ok_or(invalid("shared count"))?;
            src.read(0, start, &mut table)?;
            let mut out = Encoder::new(FastProofs, self.input.cancel);
            let mut previous = 0u32;
            let mut shared = Vec::new();
            let mut by_proof: Vec<_> = (0..self.new.len() as u32).filter(|&i| self.columns.meta[i as usize].placed()).collect();
            by_proof.sort_unstable_by_key(|&i| self.columns.meta[i as usize].proof_off);
            // Every shared read passes through; only those a winner's replay needs stay.
            let mut reads: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
            {
                let mut certs = Blocks::open(self.input.section(FastProofs))?;
                let mut bytes = Vec::new();
                for &old in by_proof.iter().filter(|&&i| (self.new[i as usize] as usize) < winners.len()) {
                    check_cancel(self.input.cancel)?;
                    let m = self.columns.meta[old as usize];
                    certs.read(m.proof_off, m.proof_len, &mut bytes)?;
                    proofs::shared_refs(&bytes, &env, |i| { reads.entry(i).or_default(); })?;
                }
            }
            out.write(&table)?;
            let remap = |id| Ok((self.slot(id)?, self.input.digests.get(id as usize)?.sym));
            for i in 1..=count as usize {
                let end = u32::from_le_bytes(table[i * 4..][..4].try_into().unwrap());
                if end <= previous { return Err(invalid("shared extent").into()); }
                src.read(u64::from(start) + u64::from(previous), end - previous, &mut shared)?;
                proofs::remap_slots(&mut shared, proofs::ProofSpan::SharedRead, &env, &remap)?;
                out.write(&shared)?;
                if let Some(kept) = reads.get_mut(&(i as u32 - 1)) { kept.clone_from(&shared); }
                previous = end;
            }
            drop(table);
            let mut off = u64::from(start) + u64::from(previous);
            let lookup = image::SlotLookup::decode(self.input.section(FastSlotLookup), self.new.len() as u32)?;
            let resolve = |key: &Digest32| lookup.lookup(key, |i| Ok(self.input.digests.get(i as usize)?.sym));
            let (mut bytes, mut expanded) = (Vec::new(), Vec::new());
            let mut last = None;
            for old in by_proof {
                check_cancel(self.input.cancel)?;
                let m = self.columns.meta[old as usize];
                // encode_proofs can share a whole certificate between
                // owners. Copy its span once, replay it for each hot owner.
                let span = (m.proof_off, m.proof_len);
                if last != Some(span) {
                    if m.proof_off != off { return Err(invalid("certificate order").into()); }
                    src.read(m.proof_off, m.proof_len, &mut bytes)?;
                    proofs::remap_slots(&mut bytes, proofs::ProofSpan::Certificate { shared_count: count }, &env, &remap)?;
                    out.write(&bytes)?;
                    off = off.checked_add(bytes.len() as u64).ok_or(invalid("proof extent"))?;
                    last = Some(span);
                }
                let slot = self.slot(old)?;
                let Some(w) = winners.get_mut(slot as usize) else { continue };
                let d = self.input.digests.get(old as usize)?;
                if resolve(&d.sym)? != Some(old) { return Err(invalid("startup owner").into()); }
                expanded.clear();
                let mut shared = |i: usize| reads.get(&(i as u32)).ok_or(invalid("shared read index"));
                proofs::expand_cert_with(&bytes, &d.sym, &env, &mut shared, &mut |id| {
                    let i = *self.order.get(id as usize).ok_or(invalid("proof slot"))?;
                    Ok(self.input.digests.get(i as usize)?.sym)
                }, &WireSha, &mut expanded)?;
                w.prove(&expanded, d, facts, &stamps, |key| resolve(key)?.map(|old| self.slot(old)).transpose())?;
            }
            if off != src.table.head.raw_len { return Err(invalid("proof tail").into()); }
            out.finish()
        }

        fn names(&self, winners: &mut [Winner]) -> Result<(), PoolError> {
            let mut names = Blocks::open(self.input.section(FastNames))?;
            let mut ids: Vec<_> = (0..winners.len()).collect();
            let row = |i: usize| self.columns.meta[self.order[i] as usize];
            ids.sort_unstable_by_key(|&i| row(i).name_off);
            let mut last: Option<(u64, u32, usize)> = None;
            for i in ids {
                check_cancel(self.input.cancel)?;
                let m = row(i);
                if let Some((at, len, prev)) = last {
                    if (m.name_off, m.name_len) == (at, len) {
                        winners[i].name = winners[prev].name.clone();
                        continue;
                    }
                }
                let mut bytes = Vec::new();
                names.read(m.name_off, m.name_len, &mut bytes)?;
                winners[i].name = String::from_utf8(bytes).map_err(|_| invalid("startup name"))?;
                last = Some((m.name_off, m.name_len, i));
            }
            Ok(())
        }
    }

    /// Both the installer and the repacker project verified winners through
    /// the same ordinal, relocation and certificate checks.
    pub(in crate::cache) struct Resolver<'a> {
        pub(in crate::cache) declarations: HashMap<Digest32, (u32, bool)>,
        pub(in crate::cache) files: Vec<Digest32>,
        pub(in crate::cache) slot: &'a dyn Fn(Digest32) -> Result<Option<u32>, WireError>,
        pub(in crate::cache) import: &'a dyn Fn(Digest32) -> Option<u32>,
        pub(in crate::cache) desc: &'a dyn Fn(Digest32) -> Result<Desc, WireError>,
        pub(in crate::cache) path: &'a dyn Fn(Digest32) -> Result<String, WireError>,
        pub(in crate::cache) data_len: usize,
        pub(in crate::cache) data: &'a dyn Fn(usize) -> Result<FastDataMap, WireError>,
    }

    impl Resolver<'_> {
        pub(in crate::cache) fn declarations<'a>(rows: impl Iterator<Item = (u16, Digest32, &'a [u8])>)
            -> Result<HashMap<Digest32, (u32, bool)>, WireError> {
            let mut declarations = HashMap::new();
            for (i, (_, key, bytes)) in rows.filter(|(tag, ..)| *tag == relax_pool_wire::index::Identity::SYMBOL).enumerate() {
                let desc = Desc::decode(bytes)?;
                if super::super::pool_capture::sym_desc_id(&desc)? != key { return Err(invalid("startup declaration")); }
                let tls = match desc {
                    Desc::ThreadLocal(_) => true,
                    Desc::Rt { .. } | Desc::Provided { .. } => false,
                    _ => return Err(invalid("non-external declaration")),
                };
                if declarations.insert(key, (i as u32, tls)).is_some() { return Err(invalid("duplicate startup declaration")); }
            }
            Ok(declarations)
        }

        fn target(&self, key: Digest32) -> Result<Target, WireError> {
            if key == SELF_SYM { return Ok(Target::SelfOff); }
            if let Some(&(i, tls)) = self.declarations.get(&key) {
                if tls { return Ok(Target::Tls(i)); }
                return Ok(Target::Runtime(u16::try_from(i).map_err(|_| invalid("runtime ordinal"))?));
            }
            if let Some(i) = (self.import)(key) { return Ok(Target::Import(i)); }
            if let Some(id) = (self.slot)(key)? { return Ok(Target::Slot(id)); }
            let desc = (self.desc)(key)?;
            let slot = |sym| (self.slot)(sym)?.ok_or(invalid("missing startup slot"));
            let data = |id, slab| {
                let (mut lo, mut hi) = (0, self.data_len);
                while lo < hi {
                    let i = lo + (hi - lo) / 2;
                    let row = (self.data)(i)?;
                    match row.data_id.cmp(&id) {
                        std::cmp::Ordering::Less => lo = i + 1,
                        std::cmp::Ordering::Greater => hi = i,
                        std::cmp::Ordering::Equal if row.slab == slab => return Ok(i as u32),
                        _ => break,
                    }
                }
                Err(invalid("startup data"))
            };
            Ok(match desc {
                Desc::Thunk(s) => Target::Callable(slot(s)?),
                Desc::TierRec { slot: s, field } => Target::TierRec(slot(s)?, field as u8),
                Desc::Data(d) => Target::DataRo(data(d, FastDataReloc::RO)?),
                Desc::Static(d) | Desc::Rw(d) => Target::DataRw(data(d, FastDataReloc::RW)?),
                Desc::StaticAddr(d) => Target::StaticAddr(data(d, FastDataReloc::RW)?),
                Desc::Made(d) => Target::Made(data(d, FastDataReloc::RO)?),
                Desc::Note(note) => Target::Note(note),
                Desc::Site { file, pos, line, col, msg } => {
                    let path = (self.path)(file)?;
                    let file = self.files.binary_search(&file).map_err(|_| invalid("startup site file"))? as u32;
                    Target::Site { file, path, pos, line, col, msg }
                }
                _ => return Err(invalid("unplaced startup symbol")),
            })
        }

        pub(in crate::cache) fn encode(&self, slot: u32, w: Winner, d: ColdDigest, m: ColdMeta,
            mode: relax_pool_wire::LoweringMode, generation: u64, inputs: Digest32,
            stamps: &[(relax_pool_wire::record::TargetArch, relax_pool_wire::record::BodyFeatureStamp)],
            record: StampedFnRecord<'_>) -> Result<Vec<u8>, WireError> {
            let r = record.body;
            let verdict = m.tier(generation)?;
            cert::admit(mode, &verdict).map_err(|_| invalid("startup mode"))?;
            if stamps.get(w.stamp as usize) != Some(&(r.target_arch, record.stamp))
                || r.fn_code_key != d.family || r.cert_digest != d.cert_digest || r.object_id != d.object_id
                || r.verdict != verdict || r.entry_off != 0 || r.code.len() != m.code_len as usize
                || u32::from(r.code_align) != m.code_align()? || r.relocs.len() != m.reloc_count as usize {
                return Err(invalid("startup winner"));
            }
            let targets = r.syms.iter().map(|key| self.target(key)).collect::<Result<Vec<_>, _>>()?;
            for p in r.relocs.iter().filter(|p| p.role == relax_pool_wire::RelocRole::Sym) {
                match targets.get(p.local as usize) {
                    Some(Target::Slot(_)) => return Err(invalid("direct callable symbol")),
                    Some(Target::Callable(id)) if p.field != relax_pool_wire::RelocField::Pool64 || p.addend != 0
                        || !w.callable.contains(id) => return Err(invalid("unproven callable symbol")),
                    _ => {}
                }
            }
            let row = FastColdRow { sym: d.sym, family: d.family, object_id: d.object_id, cert_digest: d.cert_digest,
                dep_summary_digest: w.summary, flags: m.dict_ord.checked_add(1).ok_or(invalid("dictionary ordinal"))?,
                pack_idx: m.pack_idx, frame_id: m.frame_id, raw_off: m.raw_off, raw_len: m.record_len(),
                alias_target: m.alias_target, code_len: m.code_len, unwind_len: m.unwind_len, reloc_count: m.reloc_count,
                code_align: m.code_align()?, verdict_packed: m.verdict_packed(), profile_gen: generation,
                name_off: m.name_off, name_len: m.name_len, proof_off: m.proof_off, proof_len: m.proof_len, ..Default::default() };
            let code = crate::jit::pool_link::body_bytes(&r)?;
            let part = r.part.map_or(0, |p| p.offset as u32);
            Body { row, name: w.name, stamp: w.stamp, abi: r.abi_flags, frame: r.frame_size, text_len: r.text_len as u32, part,
                code, targets, relocs: r.relocs.iter().collect(), edges: w.edges }
                .encode(slot, inputs, r.target_arch)
        }
    }

    pub(in crate::cache) struct SourcePack {
        map: Arc<dyn MappedBytes>,
        dir: PackDirectory,
        last: Option<u64>,
        raw: Vec<u8>,
    }

    impl SourcePack {
        pub(in crate::cache) fn open(map: Arc<dyn MappedBytes>, p: BlockPack) -> Result<Self, PoolError> {
            let bytes = map.as_ref().as_ref();
            let head = bytes.get(..PackLayout::HEAD_LEN).ok_or(invalid("pack head"))?;
            if digest(head) != p.head_sha256 { return Err(WireError::CorruptBlock.into()); }
            let layout = PackLayout::parse(head, p.entry.file_len)?;
            let dir = PackDirectory::mapped(&layout, map.clone(), &WireSha)?;
            Ok(Self { map, dir, last: None, raw: Vec::new() })
        }

        /// The record at `loc`, `id`'s own or the one it shares: authenticate it with `decode_as`.
        /// Reads come in pack order; functions sharing a record repeat its frames.
        pub(in crate::cache) fn read(&mut self, id: Digest32, loc: FrameLocator, room: usize, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolError> {
            let n = to_usize(loc.raw_len, "startup record length")?;
            let frame_room = room.checked_sub(n).ok_or(PoolError::NoSpace)?;
            let mut out = Vec::with_capacity(n);
            let tables = self.dir.tables();
            for span in self.dir.function_spans(id, &loc)? {
                check_cancel(cancel)?;
                let f = tables.frame(span.frame_id).ok_or(invalid("record frame"))?;
                let stored = self.map.as_ref().as_ref().get(f.stored_off as usize..f.stored_end()? as usize)
                    .ok_or(invalid("stored frame"))?;
                if f.raw_len > frame_room as u64 { return Err(PoolError::NoSpace); }
                if self.last != Some(span.frame_id) {
                    self.raw.resize(f.raw_len as usize, 0);
                    tables.decode_frame(span.frame_id, stored, &WireSha, &mut self.raw)?;
                    self.last = Some(span.frame_id);
                }
                out.extend_from_slice(&self.raw[span.raw_offset as usize..span.raw_end(f.raw_len)? as usize]);
            }
            if out.len() as u64 != loc.raw_len { return Err(invalid("record length").into()); }
            Ok(out)
        }
    }

    pub(in super::super) fn repack<B: PoolBackend>(backend: &B, lease: &B::Lease, stage: &mut B::Stage,
        seal: &AppSeal, root: &std::path::Path, base: SelectorV2, mut catalog: CatalogModel,
        ids: &FileIds, cancel: &dyn Cancel) -> Result<Option<PagedPlan>, PoolOpError> {
        use crate::jit::pool_demand::cohort;
        let wanted = pool_index::seal_id(seal)?;
        let Some(page) = catalog.pages(seal.key, PageKind::Image).find(|p| p.seal == wanted).cloned() else { return Ok(None) };
        let identity = cohort::identity(&page.entry(seal.key));
        let index = PoolFile { kind: PoolFileKind::Index, id: page.file };
        let map = backend.map_file(lease, index)?.ok_or(PoolError::NotFound)?;
        let bytes = map.as_ref().as_ref();
        if !image::is_image(bytes) { return Ok(None); }
        let input = Image::open(bytes, &page.entry(seal.key), cancel)?;
        if input.launch.head.seal != *seal || input.packs.len() != page.packs.len()
            || input.packs.iter().zip(&page.packs).any(|(p, id)| catalog.packs.get(id) != Some(&p.entry)) {
            return Err(invalid("image catalog").into());
        }
        let total = input.head.total_syms();
        let room_for = |n| rewrite_room(total, n, input.section(FastLaunch).len(), input.packs.len());
        room_for(0)?;
        let recorded = cohort::load(&cohort::path(root, &seal.key), &identity, total);
        let prefix = input.launch.head.startup_slot_count;
        let startup = FastRows::<FastStartupFn>::decode(input.section(FastStartupFns))?;
        let mut scattered = false;
        for i in 0..prefix {
            let row = startup.get(i as usize)?;
            if row.slot_id != i || row.pack_idx != 0 { scattered = true; break; }
        }
        let sealed = input.packs.first().is_some_and(|p| p.entry.pack_flags == PackEntry::STARTUP);
        // A complete generic prefix can upgrade without waiting for a miss.
        if (prefix == 0 || sealed && !scattered) && recorded.is_empty() { return Ok(None); }
        // A prelinked slot no longer trips demand. Keep that evidence when
        // new observations extend the baked order on a later launch.
        let mut order = Vec::with_capacity((prefix as usize + recorded.len()).min(total as usize));
        order.extend(0..prefix);
        {
            let mut seen = vec![false; total as usize];
            for id in recorded {
                if id >= prefix && !std::mem::replace(&mut seen[id as usize], true) { order.push(id); }
            }
        }
        if sealed && !scattered && prefix as usize == order.len() { return Ok(None); }
        let columns = input.verify()?;
        let facts = super::super::pool_runtime::AppFactEnv::new(seal, crate::codegen_id::pool_abi().0)
            .map_err(|_| invalid("startup seal"))?;
        if !facts.attests_seal(seal) || facts.sealed_inputs() != Some(input.launch.head.sealed_inputs) {
            return Err(invalid("startup inputs").into());
        }
        let meta = &columns.meta;
        let mut new = vec![u32::MAX; total as usize];
        for id in &mut order {
            let m = meta[*id as usize];
            if !m.placed() { *id = m.alias_target; }
        }
        order.retain(|&id| id != u32::MAX && std::mem::replace(&mut new[id as usize], 0) == u32::MAX);
        if order.is_empty() || sealed && order.len() == prefix as usize { return Ok(None); }
        let count = order.len();
        let room = room_for(count)?;
        order.reserve_exact(total as usize - count);
        order.extend((0..total).filter(|&i| new[i as usize] == u32::MAX));
        for (i, &old) in order.iter().enumerate() { new[old as usize] = i as u32; }

        // Keep all canonical locators. A later repack reads these winners
        // again, never interpreting the old sealed projection as a record.
        let mut packs = Vec::new();
        let mut pack_index = Vec::new();
        for p in &input.packs {
            if p.entry.pack_flags == PackEntry::STARTUP {
                pack_index.push(0);
            } else {
                packs.push(*p);
                pack_index.push(packs.len() as u32);
            }
        }
        let raw = order[..count].iter().try_fold(0u64, |sum, &i| sum.checked_add(meta[i as usize].record_len()))
            .ok_or(PoolError::NoSpace)?;
        // Compressed output is kept until the PAL consumes its directory.
        // Budget the transient objects separately from the fixed cursors.
        staging_room(page.file_len.saturating_add(raw.saturating_mul(2)))?;
        let mut rewrite = Rewrite { input, order, new, columns, locations: Vec::new(), packs, pack_index };
        let mut winners: Vec<_> = (0..count).map(|_| Winner::default()).collect();
        rewrite.names(&mut winners)?;
        let proofs = rewrite.proofs(&mut winners, &facts)?;
        let id = ids.next();
        if catalog.packs.contains_key(&id) { return Err(PoolError::Exists.into()); }
        let (startup, locations) = {
            let image = pool_index::MappedImage::open_verified(&map, &page.entry(seal.key), Some(&rewrite.columns.boot))?;
            use crate::jit::pool_link;
            let data = FastRows::decode(rewrite.input.section(FastDataMap))?;
            let launch = rewrite.input.launch;
            let stamps = launch.feature_stamps.iter().collect::<Result<Vec<_>, _>>()?;
            let resolver = Resolver {
                declarations: Resolver::declarations(image.boot.declarations.iter().map(|(t, k, b)| (*t, *k, &b[..])))?,
                files: image.site_files().collect(),
                slot: &|key| image.slot(&key)?.map(|old| rewrite.slot(old)).transpose(),
                import: &|key| image.boot.imports.binary_search_by_key(&key, |(k, _)| *k).ok().map(|i| i as u32),
                desc: &|key| pool_link::image_desc(&image, key, false).map_err(|_| invalid("startup descriptor"))?
                    .ok_or(invalid("missing startup descriptor")),
                path: &|file| pool_link::image_path(&image, file, false).map_err(|_| invalid("startup path")),
                data_len: data.len(), data: &|i| data.get(i),
            };
            let mut slots: Vec<_> = (0..count).collect();
            let source = |i: usize| rewrite.columns.meta[rewrite.order[i] as usize];
            slots.sort_unstable_by_key(|&i| {
                let m = source(i);
                (m.pack_idx, m.frame_id, m.raw_off)
            });
            let mut reader = None;
            let mut bodies = vec![Vec::new(); count];
            for slot in slots {
                check_cancel(cancel)?;
                let m = source(slot);
                let d = rewrite.input.digests.get(rewrite.order[slot] as usize)?;
                let p = rewrite.input.packs[m.pack_idx as usize];
                let file = PoolFile { kind: PoolFileKind::Pack, id: p.entry.pack_id };
                if !matches!(reader, Some((idx, _)) if idx == m.pack_idx) {
                    let map = backend.map_file(lease, file)?.ok_or(PoolError::NotFound)?;
                    reader = Some((m.pack_idx, SourcePack::open(map, p)?));
                }
                let loc = FrameLocator { pack_id: file.id, frame_id: u64::from(m.frame_id),
                    raw_offset: u64::from(m.raw_off), raw_len: m.record_len() };
                let bytes = reader.as_mut().unwrap().1.read(d.object_id, loc, room, cancel)?;
                let old = rewrite.order[slot];
                let mode = relax_pool_wire::LoweringMode::from_u8(image.boot.traits[old as usize] & image::FastBootPlan::MODE)?;
                let record = StampedFnRecord::decode_as(&bytes, d.object_id, d.family, d.cert_digest, cert::sha)?;
                bodies[slot] = resolver.encode(slot as u32, std::mem::take(&mut winners[slot]), d, rewrite.remap(old)?,
                    mode, launch.profile_gen(old)?, launch.head.sealed_inputs, &stamps, record)?;
            }
            drop((reader, winners));
            pool_pack::stage_sealed_pack(backend, stage, id, count as u32, &mut |slot| {
                let d = rewrite.input.digests.get(rewrite.order[slot as usize] as usize)?;
                Ok((d.object_id, std::mem::take(&mut bodies[slot as usize])))
            }, cancel)?
        };
        rewrite.locations = locations;
        rewrite.packs.insert(0, startup);
        let generation = base.current.generation.checked_add(1).ok_or(invalid("generation"))?;
        let next = rewrite.stage(backend, stage, generation, ids.next(), proofs)?;
        catalog.add(seal.key, next, Some(page.file), &BTreeMap::from([(id, startup.entry)]));
        Ok(Some(PagedPlan { base: Some(base), catalog, pages: Vec::new(), packs: Vec::new(),
            advertise_previous: true, report: MergeReport::default() }))
    }
}

pub(super) use startup::repack as pool_repack_startup_cohort;
