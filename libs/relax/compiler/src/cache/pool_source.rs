//! Read precompile candidates under the catalog pin. The destination checks
//! each borrowed certificate against its own graph and verifies the referenced
//! pack record before accepting it.

use super::{pool_capture, pool_cert::expand_proof, pool_data::PoolSymDesc, pool_index::{seal_id, MappedAppPage},
    pool_pack::{digest, PoolOpError}, pool_runtime::desktop::Lease, pool_symbols::SymArena};
use crate::fxhash::HashMap;
use crate::jit::pool_link::dictionary;
use relax_pool_wire::{Digest32 as Id, FrameLocator, TierRank, WireError, WireReader,
    fast::{FastBindings, FastColdRow, FastLaunch, FastDataItem, FastExterns, FastRows, BLOCK_SIZE, FAST_FORMAT},
    index::{DataEntry, DataKind, FunctionEntry, Identity}, page::{BlockPack, PageEntry, PageKind}, proofs::ProofColumn, recipe::{AppKey, AppSeal}};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub(super) struct Probes {
    pub absent: usize,
    pub revised: usize,
    pub inactive: usize,
}

/// Keep the newest image of each of the two most recent sibling apps.
/// A hit can materialize a whole dictionary, so bound the working set
/// before opening files. All other bodies can be compiled from source.
const FOREIGN_IMAGES: usize = 2;

pub(super) fn candidates(entries: impl Iterator<Item = Result<PageEntry, WireError>>, current: &AppSeal, force: bool)
    -> Result<(Vec<PageEntry>, Option<PageEntry>), WireError> {
    let seal = seal_id(current)?;
    let store = super::pool_index::checkpoint_key(current.key);
    let mut journal: Option<PageEntry> = None;
    let mut own = Vec::new();
    let mut foreign: Vec<PageEntry> = Vec::new();
    // Catalog rows for a key and kind are newest first. Keep only the
    // short list, independent of the number of apps and generations.
    for entry in entries {
        let entry = entry?;
        if entry.kind == PageKind::Store {
            if entry.key == store && (!force || entry.seal == seal) && journal.is_none_or(|j| j.seal != seal && entry.seal == seal) {
                journal = Some(entry);
            }
        } else if entry.key == current.key {
            if own.len() < 2 && (!force || entry.seal == seal) { own.push(entry); }
        } else if !force && entry.key.target_triple_digest == current.key.target_triple_digest
            && entry.key.app_id_digest != current.key.app_id_digest {
            let at = foreign.partition_point(|p| p.written >= entry.written);
            if at >= FOREIGN_IMAGES { continue; }
            if let Some(i) = foreign.iter().position(|p| p.key.app_id_digest == entry.key.app_id_digest) {
                if i < at { continue; }
                foreign.remove(i);
            }
            foreign.insert(at, entry);
            foreign.truncate(FOREIGN_IMAGES);
        }
    }
    let prior = if force || journal.is_some() { None } else { own.get(1).copied() };
    Ok((journal.into_iter().chain(own.into_iter().take(1)).chain(foreign).collect(), prior))
}

/// The image `candidates` puts first for app `key`: its own last one, else the latest of another app.
pub(super) fn first_image(entries: impl Iterator<Item = Result<PageEntry, WireError>>, key: &AppKey) -> Result<Option<PageEntry>, WireError> {
    let mut latest: Option<PageEntry> = None;
    for entry in entries {
        let entry = entry?;
        if entry.kind != PageKind::Image { continue; }
        if entry.key == *key { return Ok(Some(entry)); }
        if entry.key.target_triple_digest == key.target_triple_digest && entry.key.app_id_digest != key.app_id_digest
            && latest.is_none_or(|l| l.written < entry.written) { latest = Some(entry); }
    }
    Ok(latest)
}

pub(super) struct Source {
    pub seal: AppSeal,
    page: MappedAppPage,
    pub lookup: BindingIndex,
    directory: OnceLock<Result<Directory, PoolOpError>>,
}

pub(super) struct Directory {
    pub descriptors: HashMap<Id, PoolSymDesc>,
    pub defs: HashMap<Id, Arc<[u8]>>,
    arena: SymArena,
    data: HashMap<Id, u32>,
    packs: Vec<Result<BlockPack, PoolOpError>>,
}

impl Directory {
    fn pack(&self, n: u32) -> Result<BlockPack, PoolOpError> {
        self.packs.get(n as usize).copied().ok_or(invalid("source pack index"))?
    }
}

fn invalid(field: &'static str) -> PoolOpError { WireError::Invalid { field }.into() }

fn read<T>(f: impl FnOnce() -> Result<T, PoolOpError>) -> Result<T, String> {
    f().map_err(|e| e.to_string())
}

fn locator(pack: BlockPack, frame: u32, off: u32, raw_len: u64) -> FrameLocator {
    FrameLocator { pack_id: pack.entry.pack_id, frame_id: u64::from(frame), raw_offset: u64::from(off), raw_len }
}

/// A live image and a complete precompile can have the same app seal.
/// An upgrade must stay in the incumbent's namespace even for a newly
/// discovered slot with no earlier binding to compare.
pub(super) struct BindingIndex {
    index: Option<Range<usize>>,
    bindings: u32,
    pub external: usize,
    pub global: Option<Id>,
}

impl BindingIndex {
    pub fn open(page: &MappedAppPage) -> Result<Self, PoolOpError> {
        let header = page.fast_launch()?.header;
        if header.total_syms == 0 || header.frontier_slots != header.total_syms {
            return Err(invalid("source slot count"));
        }
        let mut hashes = WireReader::new(page.cold_hydration()?);
        if hashes.take(FAST_FORMAT.len())? != FAST_FORMAT { return Err(invalid("source hydration")); }
        let external = usize::try_from(hashes.u64()?).map_err(|_| invalid("source plan length"))?;
        let len = FastBindings::index_len(header.bindings)?;
        let blocks = len.div_ceil(BLOCK_SIZE) + external.div_ceil(BLOCK_SIZE);
        let hashes = FastRows::<Id>::decode(hashes.take(hashes.remaining())?)?;
        if hashes.len() != blocks { return Err(invalid("source binding blocks")); }
        // Only the buckets and the first block of the plan are needed
        // before a family matches. The full proof column is checked on use.
        let (index, first) = if let Some((map, tables)) = page.mapped_tables() {
            let row = tables.row(relax_pool_wire::index::Section::FastBindings).ok_or(invalid("source buckets"))?;
            let start = usize::try_from(row.offset).map_err(|_| invalid("bucket offset"))?;
            let end = start.checked_add(len).ok_or(invalid("bucket length"))?;
            let limit = end.checked_add(external).ok_or(invalid("source plan length"))?;
            if row.raw_len != row.stored_len || limit as u64 > row.stored_end()? { return Err(invalid("source buckets")); }
            let bytes = map.as_ref().as_ref().get(start..limit).ok_or(invalid("bucket range"))?;
            let (index, plan) = bytes.split_at(len);
            let first = &plan[..external.min(BLOCK_SIZE)];
            for (i, block) in index.chunks(BLOCK_SIZE).chain([first]).enumerate() {
                relax_pool_wire::fast::verify_block(block, hashes.get(i)?, &super::pool_pack::WireSha)?;
            }
            (Some(start..end), first)
        } else {
            (None, page.fast_bindings()?.externs.0.get(..external).ok_or(invalid("source plan"))?)
        };
        let mut r = WireReader::new(first);
        let len = dictionary_len(&mut r)?;
        let prefix = r.take(len.min(r.remaining()))?;
        let global = SymArena::desktop_global(prefix).map_err(|_| invalid("source dictionary"))?;
        Ok(Self { index, bindings: header.bindings, external, global })
    }
}

/// Whether bodies compiled under `seal` can be candidates in `current`: the same ABI, std,
/// features, code generator, host table and lowering routes. Each candidate still has to verify.
pub(super) fn compatible(seal: &AppSeal, current: &AppSeal) -> bool {
    seal.abi == current.abi && seal.std_digest == current.std_digest && seal.feature_flags == current.feature_flags
        && seal.codegen_id == current.codegen_id && seal.host_provided_abi == current.host_provided_abi
        && (seal.profile_flags ^ current.profile_flags) & super::pool_runtime::desktop::LOWERING_FLAGS == 0
}

fn dictionary_len(r: &mut WireReader<'_>) -> Result<usize, PoolOpError> {
    if r.take(FAST_FORMAT.len())? != FAST_FORMAT { return Err(invalid("source dictionary format")); }
    usize::try_from(r.u64()?).map_err(|_| invalid("source dictionary length"))
}

pub(super) fn decode_arena(externs: &[u8], external: usize) -> Result<SymArena, PoolOpError> {
    let mut input = WireReader::new(externs.get(..external).ok_or(invalid("source plan"))?);
    let len = dictionary_len(&mut input)?;
    SymArena::decode_dict(input.take(len)?).map_err(|_| invalid("source dictionary"))
}

/// Dictionary bytes and the cursor at the first descriptor count.
pub(super) fn plan_descriptors(plan: &[u8], slots: u32) -> Result<(&[u8], WireReader<'_>), PoolOpError> {
    let mut input = WireReader::new(plan);
    let len = dictionary_len(&mut input)?;
    let dictionary = input.take(len)?;
    for _ in 0..2 {
        let count = input.u32()?;
        if count > slots { return Err(invalid("source order length")); }
        input.take((count as usize).checked_mul(4).ok_or(invalid("source order"))?)?;
    }
    Ok((dictionary, input))
}

pub(super) fn descriptor<'a>(input: &mut WireReader<'a>) -> Result<Identity<'a>, PoolOpError> {
    let tag = input.u16()?;
    let namespace = Id(input.array()?);
    let len = input.u32()?;
    let payload = input.take(len as usize)?;
    if namespace.is_zero() || payload.is_empty() { return Err(invalid("source descriptor")); }
    Ok(Identity { tag, namespace, payload })
}

impl Source {
    pub fn open(pin: &Lease, entry: &PageEntry, current: &AppSeal) -> Result<Option<Self>, String> {
        Self::open_if(pin, entry, |seal| compatible(seal, current))
    }

    pub fn open_if(pin: &Lease, entry: &PageEntry, accept: impl FnOnce(&AppSeal) -> bool) -> Result<Option<Self>, String> {
        read(|| {
            if entry.kind != PageKind::Image { return Err(invalid("source page kind")); }
            let page = MappedAppPage::scan(pin, entry)?;
            if !page.fast_link() { return Err(invalid("source page format")); }
            let seal = page.image_seal()?;
            if entry.key != seal.key || seal_id(&seal)? != entry.seal { return Err(invalid("source page seal")); }
            if !accept(&seal) { return Ok(None); }
            let lookup = BindingIndex::open(&page)?;
            Ok(Some(Self { seal, page, lookup, directory: OnceLock::new() }))
        })
    }

    pub fn opened(&self) -> bool { self.directory.get().is_some() }

    fn detail(&self) -> Result<&Directory, PoolOpError> {
        self.directory.get_or_init(|| {
            let page = &self.page;
            let header = page.fast_launch()?.header;
            let external = self.lookup.external;
            // Authenticate the entire section, including the proof column,
            // before accepting a single descriptor or certificate.
            let bindings = page.fast_bindings()?;
            let plan = FastExterns(bindings.externs.0.get(..external).ok_or(invalid("source plan"))?);
            let (dictionary, mut input) = plan_descriptors(plan.0, header.total_syms)?;
            let facts = super::pool_runtime::AppFactEnv::new(&self.seal, self.seal.abi)
                .map_err(|_| invalid("source environment"))?;
            let rows = (0..input.u32()?).map(|_| descriptor(&mut input)).collect::<Result<Vec<_>, _>>()?;
            let decode = |rows: &[Identity<'_>]| {
                let (mut symbols, mut paths) = (Vec::with_capacity(rows.len()), Vec::new());
                for &Identity { tag, namespace: key, payload: bytes } in rows {
                    match tag {
                        dictionary::SYMBOL => {
                            let mut desc = PoolSymDesc::decode(bytes)?;
                            if let PoolSymDesc::Foreign(i) | PoolSymDesc::Missing(i) = &mut desc {
                                i.rebind(facts.environment, facts.abi).map_err(invalid)?;
                            }
                            if pool_capture::sym_desc_id(&desc)? != key { return Err(invalid("source symbol identity")); }
                            symbols.push((key, desc));
                        }
                        dictionary::DEF => paths.push((key, Arc::<[u8]>::from(bytes), digest(bytes) == key)),
                        // Sites are rebound to paths in the receiving program.
                        dictionary::FILE => {}
                        _ => return Err(invalid("source descriptor tag")),
                    }
                }
                Ok::<_, PoolOpError>((symbols, paths))
            };
            let items = page.fast_data_plan()?;
            let workers = super::image_workers();
            let (arena, parts, data) = crate::pool::scope(|scope| {
                let arena = scope.spawn(|| SymArena::decode_with_workers(dictionary, workers));
                let decode = &decode;
                let jobs: Vec<_> = rows.chunks(rows.len().div_ceil(workers).max(256)).map(|part| scope.spawn(move || decode(part))).collect();
                let mut data = HashMap::with_capacity_and_hasher(items.len(), Default::default());
                for (i, item) in items.iter().enumerate() {
                    let item = item?;
                    if item.static_def_off < input.position() as u64 { return Err(invalid("source data offset")); }
                    let bytes = plan.bytes(item.static_def_off, item.static_def_len)?;
                    let id = Id(WireReader::new(bytes).array()?);
                    if id.is_zero() || data.insert(id, i as u32).is_some() { return Err(invalid("source data identity")); }
                }
                let parts = jobs.into_iter().map(|job| job.join().map_err(|_| invalid("source descriptor worker"))?).collect::<Result<Vec<_>, _>>()?;
                let arena = arena.join().map_err(|_| invalid("source dictionary worker"))?.map_err(|_| invalid("source dictionary"))?;
                Ok::<_, PoolOpError>((arena, parts, data))
            })?;
            let mut descriptors = HashMap::with_capacity_and_hasher(rows.len(), Default::default());
            let mut defs = HashMap::default();
            for (symbols, paths) in parts {
                for (key, desc) in symbols {
                    if descriptors.insert(key, desc).is_some() { return Err(invalid("source symbol identity")); }
                }
                for (id, path, named) in paths {
                    // A static's definition is also indexed by its scoped storage id.
                    if !named && !data.get(&id).is_some_and(|&i|
                        items.get(i as usize).is_ok_and(|d| d.flags == FastDataItem::STATIC)) {
                        return Err(invalid("source definition identity"));
                    }
                    if defs.insert(id, path).is_some() { return Err(invalid("duplicate source definition")); }
                }
            }
            // The pack table is small and immutable. Cache a bad row as
            // an error for its users only, alongside the valid entries.
            let count = u32::try_from(page.fast_launch()?.pack_heads.len()).map_err(|_| invalid("source pack count"))?;
            let packs = (0..count).map(|i| page.fast_pack(i)).collect();
            Ok(Directory { descriptors, defs, data, arena, packs })
        }).as_ref().map_err(|e| *e)
    }

    pub fn directory(&self) -> Result<&Directory, String> { read(|| self.detail()) }

    pub fn arena(&self) -> Result<&SymArena, String> { Ok(&self.directory()?.arena) }

    /// Authenticate each cold block once. Only the small placement keys
    /// move during the pack-order sort. Proof edges use the same checked rows.
    pub fn stored(&self) -> Result<Stored<'_>, String> {
        read(|| {
            let launch = self.page.fast_launch()?;
            let slots = launch.header.total_syms;
            let index = self.page.fast_bindings()?;
            let proofs = ProofColumn::decode(index.externs.0.get(self.lookup.external..).ok_or(invalid("source proof column"))?)?;
            let list = |part: Range<u32>| {
                let mut blocks = Vec::new();
                let mut rows = Vec::with_capacity(part.len());
                for at in part.step_by(PER_BLOCK) {
                    let block = self.page.fast_cold_block(at as usize / PER_BLOCK)?;
                    if block.len() != PER_BLOCK.min((slots - at) as usize) { return Err(invalid("source cold length")); }
                    for (i, row) in block.iter().enumerate() {
                        let row = row?;
                        self.page.check_cold_name(&row)?;
                        let slot = at + i as u32;
                        if row.raw_len != 0 && !row.family.is_zero() && index.direct_slot(&row.sym) == Ok(Some(slot)) {
                            rows.push((row.pack_idx, row.frame_id, row.raw_off, slot));
                        }
                    }
                    blocks.push(block);
                }
                Ok::<_, PoolOpError>((blocks, rows))
            };
            let workers = super::image_workers();
            let per = slots.div_ceil(workers as u32).max(1024);
            let per = per.checked_next_multiple_of(PER_BLOCK as u32).unwrap_or(u32::MAX);
            let (blocks, mut order) = crate::pool::scope(|scope| {
                let list = &list;
                let jobs: Vec<_> = (0..slots).step_by(per as usize).map(|at| scope.spawn(move || list(at..slots.min(at.saturating_add(per))))).collect();
                let (mut blocks, mut order) = (Vec::new(), Vec::with_capacity(slots as usize));
                for job in jobs {
                    let (part, rows) = job.join().map_err(|_| invalid("source row worker"))??;
                    blocks.extend(part);
                    order.extend(rows);
                }
                Ok::<_, PoolOpError>((blocks, order))
            })?;
            super::pool_pack::sort_rows(&mut order, workers, |a, b| a.cmp(b));
            Ok(Stored { source: self, launch, blocks, proofs, order })
        })
    }

    pub fn function(&self, sym: Id, family: Id, probes: Option<&mut Probes>) -> Result<Option<(FunctionEntry, BlockPack, Vec<u8>)>, String> {
        read(|| {
            let index = match (&self.lookup.index, self.page.mapped_tables()) {
                (Some(range), Some((map, _))) => FastBindings::decode(&map.as_ref().as_ref()[range.clone()], self.lookup.bindings)?,
                _ => self.page.fast_bindings()?,
            };
            let Some(slot) = index.direct_slot(&sym)? else {
                if let Some(p) = probes { p.absent += 1; }
                return Ok(None);
            };
            let row = self.page.fast_cold_row(slot)?;
            if row.sym != sym { return Err(invalid("source slot identity")); }
            if row.family != family {
                if let Some(p) = probes { p.revised += 1; }
                return Ok(None);
            }
            let Some((entry, pack)) = self.entry(&row, probes)? else { return Ok(None) };
            let column = ProofColumn::decode(&self.page.fast_bindings()?.externs.0[self.lookup.external..])?;
            let stamps = self.page.fast_launch()?.feature_stamps;
            let proof = expand_proof(&column, &row, stamps, &mut |slot|
                self.page.fast_cold_row(slot).map(|row| row.sym).map_err(|_| WireError::Invalid { field: "source proof slot" }))?.bytes;
            Ok(Some((entry, pack, proof)))
        })
    }

    fn entry(&self, row: &FastColdRow, probes: Option<&mut Probes>) -> Result<Option<(FunctionEntry, BlockPack)>, PoolOpError> {
        let sym = row.sym;
        if row.alias_target != u32::MAX || row.raw_len == 0 {
            if let Some(p) = probes { p.inactive += 1; }
            return Ok(None);
        }
        let verdict = row.verdict()?;
        if !super::pool_stream::baseline_tier(verdict) || !verdict.eligible() || verdict.provisional
            || verdict.rank == TierRank::O1 && !self.page.is_settled() {
            if let Some(p) = probes { p.inactive += 1; }
            return Ok(None);
        }
        let directory = self.detail()?;
        let arena = &directory.arena;
        let id = match row.flags {
            0 => arena.lookup(&sym),
            n => arena.at(n - 1, &sym),
        }.ok_or(invalid("source function identity"))?;
        if !arena.has_code(id)
            || arena.mode(id) != verdict.mode || row.family.is_zero() || row.object_id.is_zero()
            || row.cert_digest.is_zero() || row.dep_summary_digest.is_zero() || row.proof_len == 0 {
            return Err(invalid("source function"));
        }
        let pack = directory.pack(row.pack_idx)?;
        let locator = locator(pack, row.frame_id, row.raw_off, row.raw_len);
        let entry = FunctionEntry { fn_code_key: row.family, cert_digest: row.cert_digest,
            object_id: row.object_id, dep_summary_digest: row.dep_summary_digest, cert_locator: None, verdict, locator };
        Ok(Some((entry, pack)))
    }

    /// Decode DataMeta only with the verified DataRecord it describes.
    pub fn data(&self, id: Id) -> Result<Option<(DataEntry, BlockPack, Id, &[u8])>, String> {
        read(|| {
            let directory = self.detail()?;
            let Some(&i) = directory.data.get(&id) else { return Ok(None) };
            let item = self.page.fast_data_plan()?.get(i as usize)?;
            let plan = FastExterns(&self.page.fast_bindings()?.externs.0[..self.lookup.external]);
            let mut input = WireReader::new(plan.bytes(item.static_def_off, item.static_def_len)?);
            let data_id = Id(input.array()?);
            let size = input.u64()?;
            let align = input.u64()?;
            let (kind, flags) = match input.u8()? {
                0 => (DataKind::Immutable, 0), 1 => (DataKind::Mutable, FastDataItem::PRIVATE),
                2 => (DataKind::Bss, FastDataItem::BSS), 3 => (DataKind::Tls, FastDataItem::PRIVATE),
                4 => (DataKind::Vtable, FastDataItem::VTABLE), 5 => (DataKind::Static, FastDataItem::STATIC),
                _ => return Err(invalid("source data kind")),
            };
            let hash = Id(input.array()?);
            if data_id != id || !align.is_power_of_two() || flags != item.flags || item.raw_len == 0 || hash.is_zero() {
                return Err(invalid("source initializer"));
            }
            let pack = directory.pack(item.pack_idx)?;
            let locator = locator(pack, item.frame_id, item.raw_off, item.raw_len);
            Ok(Some((DataEntry { data_id, locator, size, align, kind }, pack, hash, input.take(input.remaining())?)))
        })
    }
}

const PER_BLOCK: usize = BLOCK_SIZE / FastColdRow::LEN;

pub(super) struct Stored<'a> {
    source: &'a Source,
    launch: FastLaunch<'a>,
    proofs: ProofColumn<'a>,
    blocks: Vec<FastRows<'a, FastColdRow>>,
    pub order: Vec<(u32, u32, u32, u32)>,
}

impl Stored<'_> {
    pub fn row(&self, slot: u32) -> Result<FastColdRow, WireError> {
        self.block(slot)?.get(slot as usize % PER_BLOCK)
    }

    fn block(&self, slot: u32) -> Result<FastRows<'_, FastColdRow>, WireError> {
        self.blocks.get(slot as usize / PER_BLOCK).copied().ok_or(WireError::Invalid { field: "source proof slot" })
    }

    pub fn function(&self, row: &FastColdRow, bytes: &mut Vec<u8>) -> Result<Option<(FunctionEntry, BlockPack)>, PoolOpError> {
        let Some(entry) = self.source.entry(row, None)? else { return Ok(None) };
        bytes.clear();
        self.proofs.expand(row, self.launch.feature_stamps, super::pool_cert::common_contexts(),
            &mut |slot| self.block(slot)?.sym(slot as usize % PER_BLOCK), &super::pool_pack::WireSha, bytes)?;
        Ok(Some(entry))
    }
}

#[cfg(all(test, unix))]
#[test]
fn projected_winners_match_the_pinned_pack_and_proof() {
    isolated_test!(projected_winners_match_the_pinned_pack_and_proof);
    use super::{pool_cert, pool_data::DataMeta, pool_pack::DetachedPack};
    use relax_pool_wire::{NeverCancel, PoolFile, PoolFileKind, record::{DataRecord, RecordKind, StampedFnRecord}};
    let src = r#"#![no_std]
        static VALUE: u64 = 19;
        #[inline(never)] pub extern "C" fn leaf() -> usize { &VALUE as *const u64 as usize }
        pub extern "C" fn main() -> usize { leaf() }
    "#;
    super::pool_runtime::with_precompiled_desktop(src, |_, boot| {
        let pin = &*boot.lease;
        let mut entry = pin.desktop_pages(boot.seal.key.app_id_digest).unwrap()[0];
        let other = AppSeal { feature_flags: boot.seal.feature_flags ^ 1, ..boot.seal };
        assert!(Source::open(pin, &entry, &other).unwrap().is_none());
        let source = Source::open(pin, &entry, &boot.seal).unwrap().unwrap();
        assert_eq!(source.seal, boot.seal);
        assert!(source.lookup.global.is_some());
        let mut probes = Probes::default();
        assert!(source.function(Id::ZERO, Id::ZERO, Some(&mut probes)).unwrap().is_none());
        let first = source.page.fast_cold_row(0).unwrap();
        assert!(source.function(first.sym, Id::ZERO, Some(&mut probes)).unwrap().is_none());
        assert_eq!((probes.absent, probes.revised, probes.inactive), (1, 1, 0));
        assert!(source.directory.get().is_none());
        let record = |pack: BlockPack, locator: &FrameLocator, id, kind| {
            let (pool, lease) = pin.backend();
            let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
            let read = pool.detach(lease, &[file]).unwrap();
            DetachedPack::open(pack, read, &NeverCancel).unwrap().record(locator, id, kind, &NeverCancel).unwrap()
        };
        let slots = source.page.fast_launch().unwrap().header.total_syms;
        assert!(slots >= 2);
        let stored = source.stored().unwrap();
        let mut scratch = Vec::new();
        assert_eq!(stored.order.len(), slots as usize);
        for i in 0..slots {
            let row = source.page.fast_cold_row(i).unwrap();
            let (f, pack, proof) = source.function(row.sym, row.family, None).unwrap().unwrap();
            assert_eq!(stored.row(i).unwrap(), row);
            assert_eq!(stored.function(&row, &mut scratch).unwrap(), Some((f, pack)));
            assert_eq!(scratch, proof);
            assert!(source.arena().unwrap().lookup(&row.sym).is_some());
            let cert = pool_cert::CertRecord::open(&proof, &f.cert_digest).unwrap();
            assert_eq!(cert.summary_digest(), f.dep_summary_digest);
            let bytes = record(pack, &f.locator, f.object_id, RecordKind::Fn);
            let body = StampedFnRecord::decode_verified_parts(&bytes, f.object_id, pool_cert::sha).unwrap().body;
            assert_eq!((body.fn_code_key, body.cert_digest), (f.fn_code_key, f.cert_digest));
        }
        let directory = source.directory().unwrap();
        assert!(!directory.data.is_empty());
        for &id in directory.data.keys() {
            let (d, pack, hash, meta) = source.data(id).unwrap().unwrap();
            let bytes = record(pack, &d.locator, id, RecordKind::Data);
            let data = DataRecord::decode_verified_parts(&bytes, hash, pool_cert::sha).unwrap();
            assert_eq!(DataMeta::decode(meta, &data).unwrap().data_id, id);
        }
        entry.seal = Id::ZERO;
        assert!(Source::open(pin, &entry, &boot.seal).is_err());
    });
}
