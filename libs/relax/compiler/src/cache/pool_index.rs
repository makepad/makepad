//! The index of a pool that keeps a catalog and a page per app (relax_pool_wire::page): what reads
//! one app's tables, whichever form the store has, and the catalog's model. A desktop store is
//! paged, so that a launch and a publication cost what their own app holds and not what the
//! checkout's other apps do. A one-file root of schema 1 that a desktop store still names holds
//! nothing this build reads: the next publication starts afresh and drops it.

use super::pool_symbols::SymArena;
use super::pool_pack::{digest, read_root, read_whole, AppModel, IndexModel, PoolOpError, WireSha};
use relax_pool_wire::fast::{self, FastBindings, FastColdRow, FastDataItem, FastExterns, FastHeader, FastLaunch, FastRows, FastStartupFn, FastTarget, BLOCK_SIZE};
use relax_pool_wire::{MappedBytes, SectionDirRow};
use std::sync::{Arc, OnceLock, RwLock, atomic::{AtomicBool, AtomicUsize, Ordering}};
use relax_pool_wire::index::{Binding, FunctionEntry, Identity, Index, PackEntry, Section, Selection};
use relax_pool_wire::page::{encode_blocks, encode_catalog, encode_page, index_schema, page_head_len, read_blocks, seal_digest, BlockFile, BlockPack, BlockTable,
    Catalog, PageBlock, PageEntry, PageKind, PageTables, StoredBlock, StoredSection, PAGED_SCHEMA};
use relax_pool_wire::proofs::ProofColumn;
use relax_pool_wire::recipe::{AppKey, AppSeal};
use relax_pool_wire::{checked_mul, checked_range, frame, to_usize, Cancel, Digest32, FileHeader, FileId16, FrameLocator, GenTuple, LoweringMode, PoolError, PoolFile, PoolFileKind,
    PoolReader, SectionEncoding, WireError, WireReader};
use std::collections::{BTreeMap, HashMap, HashSet};

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

/// Whether a root is a catalog.
pub fn is_paged(root: &[u8]) -> bool { index_schema(root) == Some(PAGED_SCHEMA) }

/// The digest a catalog names `seal` by.
pub fn seal_id(seal: &AppSeal) -> Result<Digest32, WireError> { seal_digest(seal, &WireSha) }

/// Keep resumable builds in their own store profile. A completed install
/// can retire all its interrupted predecessors, even across a source edit,
/// without touching independently published live builds.
pub(super) fn checkpoint_key(key: AppKey) -> AppKey {
    let profile_digest = super::pool_cert::key_of(b"relax-precompile-store-v1", &[&key.profile_digest.0]);
    AppKey { profile_digest, ..key }
}

/// The generation observed by this compiler and its own last published
/// journal. A lost compare must not erase a concurrent writer's progress.
#[derive(Clone, Copy, Default)]
pub(super) struct InstallBase {
    pub generation: u64,
    pub checkpoint: Option<u64>,
}

impl InstallBase {
    pub fn can_save(self, catalog: &CatalogModel, key: AppKey, seal: Digest32) -> bool {
        !catalog.pages(key, PageKind::Image).any(|p| p.seal == seal && p.written > self.generation)
            && !catalog.pages(checkpoint_key(key), PageKind::Store).any(|p|
                p.seal == seal && p.written > self.generation && Some(p.written) != self.checkpoint)
    }

    pub fn retire(self, catalog: &mut CatalogModel, key: AppKey, seal: Digest32) {
        let checkpoints = checkpoint_key(key);
        if let Some(pages) = catalog.apps.get_mut(&checkpoints) {
            pages.retain(|p| p.kind != PageKind::Store || p.seal != seal && p.written > self.generation);
            if pages.is_empty() { catalog.apps.remove(&checkpoints); }
        }
    }
}

/// Opt-in writer for both catalog and app tables. Keep rows intact, including
/// when just one row is larger than the requested block size. The parent
/// stores the resulting head digest. The active schema still uses encode_page.
pub fn block_index(kind: BlockFile, generation: u64, tables: &[(BlockTable, &[u8])], goal: usize) -> Result<(Vec<u8>, Digest32), WireError> {
    let mut stored = Vec::new();
    for &(table, rows) in tables {
        let width = table.width();
        let size = (goal / width).max(1) * width;
        for raw in rows.chunks(size) {
            stored.push((table, raw, compressed(raw)?));
        }
    }
    let blocks: Vec<_> = stored.iter().map(|(table, raw, packed)| StoredBlock {
        table: *table, raw_len: raw.len() as u64, bytes: packed.as_deref().unwrap_or(raw),
        encoding: if packed.is_some() { SectionEncoding::Lz4Block } else { SectionEncoding::Raw },
    }).collect();
    let mut out = Vec::new();
    encode_blocks(kind, generation, &blocks, &WireSha, &mut out)?;
    let head = digest(out.get(..page_head_len(&out)?).ok_or(invalid("block head"))?);
    Ok((out, head))
}

/// Promote only pack rows whose entire entry matches the producer's proof.
/// A whole-file hash alone cannot authenticate a partial read.
fn pack_proof(id: FileId16, entry: &PackEntry, proofs: &BTreeMap<FileId16, BlockPack>) -> Result<BlockPack, WireError> {
    let proof = proofs.get(&id).ok_or(invalid("missing pack proof"))?;
    if id != entry.pack_id || entry != &proof.entry || proof.head_sha256.is_zero() || entry.file_len < frame::PackLayout::HEAD_LEN as u64 {
        return Err(invalid("wrong pack proof"));
    }
    Ok(*proof)
}

fn block_packs(packs: &BTreeMap<FileId16, PackEntry>, proofs: &BTreeMap<FileId16, BlockPack>) -> Result<Vec<u8>, WireError> {
    let mut bytes = Vec::new();
    for (id, entry) in packs {
        pack_proof(*id, entry, proofs)?.encode(&mut bytes)?;
    }
    Ok(bytes)
}

/// Derive a block-framed image directly from the same tables as an ordinary
/// page. No second application model or record stream is needed.
pub fn block_image(model: &IndexModel, proofs: &BTreeMap<FileId16, BlockPack>, written: u64, file: FileId16, goal: usize)
    -> Result<(AppKey, Vec<u8>, PageModel), WireError> {
    let (key, app) = only_app(model)?;
    let seal = seal_id(&app.recipe.seal)?;
    let mut tables = model.tables()?;
    for (s, bytes) in &mut tables {
        if *s == Section::Packs { *bytes = block_packs(&model.packs, proofs)?; }
    }
    let rows = tables.each_ref().map(|(s, bytes)| (BlockTable::Index(*s), bytes.as_slice()));
    let (bytes, head_sha256) = block_index(BlockFile::App, written, &rows, goal)?;
    let page = PageModel { kind: PageKind::Image, seal, written, file, file_len: bytes.len() as u64, head_sha256,
        packs: model.packs.keys().copied().collect() };
    Ok((key, bytes, page))
}

/// Only the authenticated directory is resident. A range query costs one
/// binary search and one decode per intersecting block.
pub struct BlockIndex {
    blocks: Vec<PageBlock>,
    file: PoolFile,
    read: super::pool_live::ReadFile,
}

impl BlockIndex {
    pub fn open(kind: BlockFile, id: FileId16, generation: u64, len: u64, head_sha256: Digest32,
        read: super::pool_live::ReadFile, cancel: &dyn Cancel) -> Result<Self, PoolOpError> {
        let file = PoolFile { kind: PoolFileKind::Index, id };
        if id.is_zero() || len < FileHeader::LEN as u64 { return Err(invalid("block file").into()); }
        super::pool_io::check_cancel(cancel)?;
        let mut prefix = [0; FileHeader::LEN];
        read(file, 0, &mut prefix)?;
        let size = page_head_len(&prefix)?;
        if size < prefix.len() || size as u64 > len { return Err(invalid("block head length").into()); }
        let mut head = Vec::new();
        head.try_reserve_exact(size).map_err(|_| PoolError::NoSpace)?;
        head.extend_from_slice(&prefix);
        head.resize(size, 0);
        read(file, prefix.len() as u64, &mut head[prefix.len()..])?;
        let mut blocks = Vec::new();
        read_blocks(kind, generation, len, head_sha256, &head, &WireSha, |block| { blocks.push(block); Ok(()) })?;
        Ok(Self { blocks, file, read })
    }

    pub fn count(&self, table: BlockTable) -> u64 {
        let end = self.blocks.partition_point(|b| b.table <= table);
        self.blocks[..end].last().filter(|b| b.table == table).map_or(0, |b| b.first + b.count())
    }

    /// Reads fixed-width rows, or byte ranges for variable-length tables.
    pub fn rows(&self, table: BlockTable, first: u64, count: u64, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
        let end = checked_range(first, count, self.count(table), "block range")?;
        let offset = |n| to_usize(checked_mul(n, table.width() as u64, "block rows")?, "block bytes");
        let mut out = Vec::new();
        out.try_reserve_exact(offset(count)?).map_err(|_| PoolError::NoSpace)?;
        let start = self.blocks.partition_point(|b| b.table < table || (b.table == table && b.first + b.count() <= first));
        for b in &self.blocks[start..] {
            if b.table != table || b.first >= end || count == 0 { break; }
            let stored = read_whole(b.stored_len(), cancel, &mut |at, bytes| (self.read)(self.file, b.offset() + at, bytes))?;
            let mut raw = Vec::new();
            let len = to_usize(b.raw_len(), "block bytes")?;
            raw.try_reserve_exact(len).map_err(|_| PoolError::NoSpace)?;
            raw.resize(len, 0);
            b.decode(&stored, &WireSha, &mut raw)?;
            out.extend_from_slice(&raw[offset(first.saturating_sub(b.first))?..offset((end - b.first).min(b.count()))?]);
        }
        Ok(out)
    }
}

/// Backends either own the mapping or keep the pinned file accessible for
/// selective reads. No slice outlives its backing store.
enum PageSource {
    Mapped(Arc<dyn MappedBytes>),
    Reads(PoolFile, super::pool_live::ReadFile),
}

impl PageSource {
    fn mapped(&self) -> Option<&[u8]> {
        match self { Self::Mapped(bytes) => Some(bytes.as_ref().as_ref()), Self::Reads(..) => None }
    }

    fn range(&self, offset: u64, len: u64) -> Result<SectionView, PoolOpError> {
        match self {
            Self::Mapped(bytes) => {
                let end = checked_range(offset, len, bytes.as_ref().as_ref().len() as u64, "mapped page")?;
                Ok(SectionView::Mapped(bytes.clone(), offset as usize..end as usize))
            }
            Self::Reads(file, read) => {
                let bytes = read_whole(len, &relax_pool_wire::NeverCancel, &mut |at, buf| read(*file, offset + at, buf))?;
                Ok(SectionView::Owned(bytes.into_boxed_slice()))
            }
        }
    }
}

pub(super) enum SectionView {
    Mapped(Arc<dyn MappedBytes>, std::ops::Range<usize>),
    Owned(Box<[u8]>),
}

impl SectionView {
    #[inline]
    pub(super) fn bytes(&self) -> &[u8] {
        match self {
            Self::Mapped(map, range) => &map.as_ref().as_ref()[range.clone()],
            Self::Owned(bytes) => bytes,
        }
    }

    fn decode(self, row: &SectionDirRow) -> Result<Self, PoolOpError> {
        PageTables::verify_section(row, self.bytes(), &WireSha)?;
        if row.encoding == SectionEncoding::Raw as u16 { return Ok(self); }
        if row.raw_len > row.stored_len.saturating_mul(frame::LZ4_MAX_EXPANSION) {
            return Err(invalid("page expansion").into());
        }
        let len = to_usize(row.raw_len, "decoded section")?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(len).map_err(|_| PoolError::NoSpace)?;
        raw.resize(len, 0);
        frame::lz4_decode(self.bytes(), &[], &mut raw)?;
        Ok(Self::Owned(raw.into_boxed_slice()))
    }
}

type LazyView = OnceLock<Result<SectionView, PoolOpError>>;

/// Only generic merge, compaction and export need expanded identities and
/// sorted function entries. A launch or cross-app lookup reads the original
/// projection in place, without allocating any of these columns.
struct Expanded {
    functions: Vec<u8>,
    bindings: Vec<u8>,
    identities: Vec<u8>,
}

impl Expanded {
    fn attach<'a>(&'a self, index: Index<'a>) -> Result<Index<'a>, WireError> {
        index.with_projection(&self.functions, &self.bindings, &self.identities)
    }

    fn read<'a>(section: impl FnMut(Section) -> Result<&'a [u8], PoolOpError>, workers: usize, cancel: &dyn Cancel)
        -> Result<Self, PoolOpError> {
        use crate::jit::pool_link::dictionary;
        let p = ProjectedPage::open(section)?;
        let arena = p.arena(workers)?;
        super::pool_io::check_cancel(cancel)?;
        let (rows, launch) = (p.rows, p.launch);
        let mut order = vec![u32::MAX; p.winners];
        for (i, row) in rows.iter().enumerate() {
            let (at, alias) = (p.ordinals.get(i)? as usize, row?.alias_target);
            if alias == u32::MAX {
                let slot = order.get_mut(at).ok_or(invalid("projection proof index"))?;
                if *slot != u32::MAX { return Err(invalid("duplicate projection proof").into()); }
                *slot = i as u32;
            } else if at != p.ordinals.get(alias as usize)? as usize {
                return Err(invalid("projection alias proof").into());
            }
        }
        let mut out = Expansion::new(p.identities);
        out.identities.try_reserve_exact(p.identities).map_err(|_| PoolError::NoSpace)?;
        let bytes = p.symbols.checked_mul(Binding::LEN).ok_or(invalid("projection bindings"))?;
        out.bindings.try_reserve_exact(bytes).map_err(|_| PoolError::NoSpace)?;
        out.fill(rows.len(), workers, cancel, |out, slots| {
            let mut scratch = Vec::new();
            for i in slots {
                let ProjectedFn { symbol: r, alias, entry } = p.function(&arena, i)?;
                let mode = arena.mode(r);
                out.push(arena.identity(arena.krate(r), r, &mut scratch), entry.fn_code_key, mode, Some(entry.selection()))?;
                if alias.is_none() { out.winners.push(entry); }
            }
            Ok(())
        })?;
        let other = |out: &mut Expansion, id: Identity<'_>| out.push(id, Digest32::ZERO, LoweringMode::Normal, None);
        out.fill(rows.len(), workers, cancel, |out, slots| {
            for i in slots {
                let row = rows.get(i)?;
                other(out, Identity { namespace: row.sym, tag: dictionary::NAME, payload: p.names.bytes(row.name_off, row.name_len)? })?;
            }
            Ok(())
        })?;
        out.fill(order.len(), workers, cancel, |out, proofs| {
            for &slot in &order[proofs] {
                let row = rows.get(slot as usize)?;
                let proof = super::pool_cert::expand_proof(&p.proofs, &row, launch.feature_stamps, &mut |slot| rows.sym(slot as usize))?.bytes;
                other(out, Identity { namespace: row.cert_digest, tag: dictionary::CERT, payload: &proof })?;
            }
            Ok(())
        })?;
        let rest = p.others(cancel)?;
        out.fill(rest.len(), workers, cancel, |out, ids| Ok(rest[ids].iter().try_for_each(|id| other(out, *id))?))?;
        let Expansion { identities, bindings, winners, .. } = out;
        if identities.len() != p.identities || bindings.len() != bytes { return Err(invalid("projection length").into()); }
        let mut sorted: Vec<_> = winners.iter().zip(0usize..).map(|(f, i)| (f.fn_code_key, f.cert_digest, i)).collect();
        sorted.sort_unstable();
        let mut functions = Vec::new();
        functions.try_reserve_exact(winners.len().checked_mul(FunctionEntry::LEN).ok_or(invalid("projection functions"))?)
            .map_err(|_| PoolError::NoSpace)?;
        for (_, _, i) in sorted { winners[i].encode(&mut functions)?; }
        Ok(Self { functions, bindings, identities })
    }
}

/// The identities and bindings of some rows, each identity from the start of this part's.
struct Expansion {
    /// The most bytes the identities may take.
    limit: usize,
    identities: Vec<u8>,
    bindings: Vec<u8>,
    winners: Vec<FunctionEntry>,
}

impl Expansion {
    fn new(limit: usize) -> Self { Self { limit, identities: Vec::new(), bindings: Vec::new(), winners: Vec::new() } }

    fn push(&mut self, id: Identity<'_>, family: Digest32, mode: LoweringMode, selected: Option<Selection>) -> Result<(), WireError> {
        let start = self.identities.len();
        if id.encoded_len() > self.limit - start { return Err(invalid("projection identity length")); }
        id.encode(&mut self.identities)?;
        Binding { symbol: digest(&self.identities[start..]), identity_off: start as u64, identity_len: id.encoded_len() as u64,
            fn_code_key: family, mode, selected }.encode(&mut self.bindings)
    }

    /// Appends the rows `f` gives for `0..n`, in their order.
    fn fill(&mut self, n: usize, workers: usize, cancel: &dyn Cancel, f: impl Fn(&mut Self, std::ops::Range<usize>) -> Result<(), PoolOpError> + Sync)
        -> Result<(), PoolOpError> {
        const STEP: usize = 512;
        let part = |i: usize| i * STEP..n.min((i + 1) * STEP);
        let parts = n.div_ceil(STEP);
        if workers <= 1 {
            for i in 0..parts {
                super::pool_io::check_cancel(cancel)?;
                f(self, part(i))?;
            }
            return Ok(());
        }
        let done = parallel(parts, workers, |i| {
            let mut out = Self::new(self.limit);
            f(&mut out, part(i)).map(|()| out)
        });
        for part in done {
            super::pool_io::check_cancel(cancel)?;
            let part = part?;
            if part.identities.len() > self.limit - self.identities.len() { return Err(invalid("projection identity length").into()); }
            let start = self.identities.len() as u64;
            self.identities.extend_from_slice(&part.identities);
            for b in part.bindings.chunks_exact(Binding::LEN) {
                let b = Binding::decode(&mut WireReader::new(b))?;
                Binding { identity_off: start + b.identity_off, ..b }.encode(&mut self.bindings)?;
            }
            self.winners.extend(part.winners);
        }
        Ok(())
    }
}

/// `f` of every number below `n`, in order.
pub(crate) fn parallel<T: Send>(n: usize, workers: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    parallel_with(n, workers, |i, _: &mut ()| f(i))
}

/// As `parallel`, with one scratch value per worker, retained across chunks.
pub(super) fn parallel_with<T: Send, S: Default>(n: usize, workers: usize, f: impl Fn(usize, &mut S) -> T + Sync) -> Vec<T> {
    let step = n.div_ceil(workers.max(1) * 8).max(1);
    let next = AtomicUsize::new(0);
    let run = || {
        let _kept = crate::zone_alloc::kept();
        let mut done = Vec::new();
        let mut scratch = S::default();
        loop {
            let at = next.fetch_add(step, Ordering::Relaxed);
            if at >= n { return done; }
            done.push((at, (at..n.min(at + step)).map(|i| f(i, &mut scratch)).collect::<Vec<_>>()));
        }
    };
    let mut parts = crate::pool::scope(|scope| {
        let jobs: Vec<_> = (1..workers.min(n.div_ceil(step))).map(|_| scope.spawn(run)).collect();
        let mut parts = run();
        // (a worker's panic is this one's)
        for job in jobs { parts.extend(job.join().unwrap_or_else(|e| std::panic::resume_unwind(e))); }
        parts
    });
    parts.sort_unstable_by_key(|p| p.0);
    parts.into_iter().flat_map(|p| p.1).collect()
}

/// A projected page's rows as its launch tables hold them, which [`Expanded`] makes the ordinary
/// columns of. The app's bindings are its slots, a name for each, a certificate for each winner,
/// and [`Self::others`].
pub struct ProjectedPage<'a> {
    dictionary: &'a [u8],
    launch: FastLaunch<'a>,
    rows: FastRows<'a, FastColdRow>,
    names: FastExterns<'a>,
    packs: Vec<FileId16>,
    plan: FastExterns<'a>,
    descriptors: WireReader<'a>,
    proofs: ProofColumn<'a>,
    data: &'a [u8],
    /// The place of each slot's certificate, and how many there are.
    ordinals: FastRows<'a, u32>,
    winners: usize,
    /// What follows the ordinals: the order of the other identities.
    metadata: WireReader<'a>,
    /// The length of the expanded identities.
    identities: usize,
    /// How many bindings the app has.
    symbols: usize,
}

/// A slot of a projected page: its symbol, the slot it is another name of, and what runs for it.
pub struct ProjectedFn {
    pub symbol: super::pool_symbols::SymRef,
    pub alias: Option<u32>,
    pub entry: FunctionEntry,
}

impl<'a> ProjectedPage<'a> {
    fn open(mut section: impl FnMut(Section) -> Result<&'a [u8], PoolOpError>) -> Result<Self, PoolOpError> {
        use crate::jit::pool_link::FAST_FORMAT;
        let launch = FastLaunch::decode(section(Section::FastLaunch)?)?;
        launch.check()?;
        let rows = FastRows::<FastColdRow>::decode(section(Section::FastColdIndex)?)?;
        let names = FastExterns(section(Section::FastNames)?);
        let mut hydration = WireReader::new(section(Section::ColdHydration)?);
        if hydration.take(FAST_FORMAT.len())? != FAST_FORMAT { return Err(invalid("projection format").into()); }
        let external = to_usize(hydration.u64()?, "projection plan")?;
        let plan = FastBindings::decode(section(Section::FastBindings)?, launch.header.bindings)?.externs.0;
        let proofs = ProofColumn::decode(plan.get(external..).ok_or(invalid("projection plan"))?)?;
        let plan = FastExterns(&plan[..external]);
        let (dictionary, descriptors) = super::pool_source::plan_descriptors(plan.0, launch.header.total_syms)?;
        let mut metadata = WireReader::new(section(Section::FastMetadata)?);
        let identities = to_usize(metadata.u64()?, "identity bytes")?;
        let winners = metadata.u32()? as usize;
        let symbols = section(Section::Symbols)?.len() / 8;
        if rows.len() != launch.header.total_syms as usize || winners == 0 || winners > rows.len() {
            return Err(invalid("projection counts").into());
        }
        let ordinals = FastRows::<u32>::decode(metadata.take(rows.len() * 4)?)?;
        let packs = section(Section::Packs)?.chunks_exact(PackEntry::LEN).map(|p| {
            Ok(PackEntry::decode(&mut WireReader::new(p))?.pack_id)
        }).collect::<Result<Vec<_>, WireError>>()?;
        let data = if launch.header.data_items == 0 { &[] } else { section(Section::FastDataPlan)? };
        Ok(Self { dictionary, launch, rows, names, packs, plan, descriptors, proofs, data, ordinals, winners, metadata, identities, symbols })
    }

    /// How many slots the app has: its first bindings.
    pub fn slots(&self) -> usize { self.rows.len() }

    /// The symbols of the page: what [`Self::function`] needs.
    pub fn arena(&self, workers: usize) -> Result<SymArena, PoolOpError> {
        Ok(SymArena::decode_with_workers(self.dictionary, workers).map_err(|_| invalid("projection dictionary"))?)
    }

    /// The code of a slot. None: it runs another slot's.
    pub fn code(&self, slot: usize) -> Result<Option<FunctionEntry>, WireError> {
        let row = self.rows.get(slot)?;
        if row.alias_target != u32::MAX { return Ok(None); }
        self.entry(&row).map(Some)
    }

    fn entry(&self, physical: &FastColdRow) -> Result<FunctionEntry, WireError> {
        if physical.object_id.is_zero() || physical.raw_len == 0 || physical.proof_len == 0 { return Err(invalid("missing projection field")); }
        let pack_id = *self.packs.get(physical.pack_idx as usize).ok_or(invalid("projection pack"))?;
        Ok(FunctionEntry { fn_code_key: physical.family, cert_digest: physical.cert_digest, object_id: physical.object_id,
            dep_summary_digest: physical.dep_summary_digest, cert_locator: None, verdict: physical.verdict()?,
            locator: FrameLocator { pack_id, frame_id: physical.frame_id.into(), raw_offset: physical.raw_off.into(), raw_len: physical.raw_len } })
    }

    pub fn function(&self, arena: &SymArena, slot: usize) -> Result<ProjectedFn, WireError> {
        self.function_in(arena, slot, None)
    }

    /// The publishing arena is in discovery order. Its dictionary permutation
    /// must agree with the stored ordinal as well as the full symbol.
    pub(super) fn function_in(&self, arena: &SymArena, slot: usize, ordinals: Option<&[u32]>) -> Result<ProjectedFn, WireError> {
        let row = self.rows.get(slot)?;
        let index = row.flags.checked_sub(1).ok_or(invalid("projection symbol"))?;
        let r = match ordinals {
            Some(order) => arena.lookup(&row.sym).filter(|r| order.get(r.index()) == Some(&index)),
            None => arena.at(index, &row.sym),
        }.ok_or(invalid("projection symbol"))?;
        let alias = (row.alias_target != u32::MAX).then_some(row.alias_target);
        let physical = match alias { None => row, Some(to) => self.rows.get(to as usize)? };
        let target = arena.resolve(r);
        if physical.alias_target != u32::MAX || physical.family != row.family
            || !arena.has_code(target) || arena.sym(target) != physical.sym {
            return Err(invalid("projection alias"));
        }
        if row.family.is_zero() || row.name_len == 0 { return Err(invalid("missing projection field")); }
        // (one family, checked above)
        let entry = self.entry(&physical)?;
        if !entry.eligible(row.family, arena.mode(r)) { return Err(invalid("projection verdict")); }
        Ok(ProjectedFn { symbol: r, alias, entry })
    }

    /// The identities after the slots', their names and the certificates: of symbols, data and
    /// definitions, in the order of the app's bindings.
    pub fn others(&self, cancel: &dyn Cancel) -> Result<Vec<Identity<'a>>, PoolOpError> {
        use crate::jit::pool_link::dictionary;
        let (mut desc, mut metadata) = (self.descriptors.clone(), self.metadata.clone());
        // Invert the launch plan's physical pack sort to recover the
        // recipe's data order, then replay the original interleaving.
        let items = FastRows::<FastDataItem>::decode(self.data)?;
        if items.len() != self.launch.header.data_items as usize { return Err(invalid("projection data count").into()); }
        let mut data = items.iter().map(|item| item.map(|i| (i.static_def_off, i.static_def_len))).collect::<Result<Vec<_>, _>>()?;
        data.sort_unstable();
        let mut descriptors = (0..desc.u32()?).map(|_| super::pool_source::descriptor(&mut desc)).peekable();
        let mut used = vec![false; data.len()];
        let mut out = Vec::new();
        while metadata.remaining() != 0 {
            super::pool_io::check_cancel(cancel)?;
            out.push(match metadata.u32()? {
                0 => {
                    let id = descriptors.next().ok_or(invalid("projection descriptor count"))??;
                    if id.tag != dictionary::SYMBOL { return Err(invalid("projection descriptor order").into()); }
                    id
                }
                1 => {
                    let id = Identity::read(&mut metadata)?;
                    // The plan retains only the paths needed to resolve
                    // storage and source sites, in original binding order.
                    if matches!(descriptors.peek(), Some(Ok(next)) if *next == id) { descriptors.next(); }
                    id
                }
                n => {
                    let i = (n - 2) as usize;
                    let &(offset, len) = data.get(i).ok_or(invalid("projection initializer"))?;
                    if std::mem::replace(&mut used[i], true) { return Err(invalid("duplicate projection initializer").into()); }
                    let mut r = WireReader::new(self.plan.bytes(offset, len)?);
                    let namespace = Digest32(r.array()?);
                    r.take(8 + 8 + 1)?; // size, alignment and data kind
                    Identity { tag: dictionary::DATA, namespace, payload: r.take(r.remaining())? }
                }
            });
        }
        if descriptors.next().is_some() || used.contains(&false) || 2 * self.rows.len() + self.winners + out.len() != self.symbols {
            return Err(invalid("projection length").into());
        }
        Ok(out)
    }
}

/// Mapped bytes need one bit per verified block. Only the first reader of
/// a block takes the word's lock. A read_at backend also retains the bytes.
enum ColdBlocks {
    Mapped(Vec<(AtomicUsize, std::sync::Mutex<()>)>),
    Reads(Vec<LazyView>),
}

impl ColdBlocks {
    fn new(count: usize, mapped: bool) -> Self {
        if mapped {
            Self::Mapped((0..count.div_ceil(usize::BITS as usize)).map(|_| Default::default()).collect())
        } else {
            Self::Reads((0..count).map(|_| OnceLock::new()).collect())
        }
    }

    fn block<'a>(&'a self, source: &'a PageSource, row: SectionDirRow, i: usize, hash: Digest32) -> Result<&'a [u8], PoolOpError> {
        let start = checked_mul(i as u64, BLOCK_SIZE as u64, "cold block")?;
        if start >= row.raw_len { return Err(invalid("cold block").into()); }
        let offset = row.offset + start;
        let len = (row.raw_len - start).min(BLOCK_SIZE as u64);
        match self {
            Self::Mapped(bits) => {
                let bytes = source.mapped().ok_or(invalid("cold map"))?;
                let block = &bytes[offset as usize..(offset + len) as usize];
                let width = usize::BITS as usize;
                let (word, lock) = &bits[i / width];
                let mask = 1 << (i % width);
                if word.load(Ordering::Acquire) & mask == 0 {
                    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if word.load(Ordering::Relaxed) & mask == 0 {
                        fast::verify_block(block, hash, &WireSha)?;
                        word.fetch_or(mask, Ordering::Release);
                    }
                }
                Ok(block)
            }
            Self::Reads(blocks) => blocks[i].get_or_init(|| {
                let block = source.range(offset, len)?;
                fast::verify_block(block.bytes(), hash, &WireSha)?;
                Ok(block)
            }).as_ref().map(SectionView::bytes).map_err(|e| *e),
        }
    }
}

fn page_file<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, cancel: &dyn Cancel) -> Result<PoolFile, PoolOpError> {
    super::pool_io::check_cancel(cancel)?;
    let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
    if entry.file_len < FileHeader::LEN as u64 || reader.file_len(lease, file)? != entry.file_len {
        return Err(invalid("page length").into());
    }
    Ok(file)
}

fn read_page_head<'a, R: PoolReader>(reader: &R, lease: &R::Lease, file: PoolFile, entry: &PageEntry, cancel: &dyn Cancel,
    head: &'a mut [u8; relax_pool_wire::page::MAX_PAGE_HEAD]) -> Result<&'a [u8], PoolOpError> {
    reader.read_at(lease, file, 0, &mut head[..FileHeader::LEN])?;
    let len = page_head_len(head)?;
    if !(FileHeader::LEN..=head.len()).contains(&len) || len as u64 > entry.file_len {
        return Err(invalid("page head length").into());
    }
    super::pool_io::check_cancel(cancel)?;
    reader.read_at(lease, file, FileHeader::LEN as u64, &mut head[FileHeader::LEN..len])?;
    Ok(&head[..len])
}

/// Authenticate the mapped FastLaunch section against an opened head and its catalog entry.
pub fn checked_launch<'a>(head: &ImageHead, entry: &PageEntry, bytes: &'a [u8]) -> Result<ImageLaunch<'a>, WireError> {
    if digest(bytes) != head.row(ImageSection::FastLaunch).sha256 { return Err(WireError::CorruptBlock); }
    let launch = ImageLaunch::decode(bytes)?;
    launch.check(head)?;
    if launch.head.seal.key != entry.key || seal_id(&launch.head.seal)? != entry.seal || entry.ref_count != head.pack_count() {
        return Err(invalid("catalog seal"));
    }
    Ok(launch)
}

/// Authenticate just the schema-4 head and FastLaunch. Coverage and refusal
/// never need to open a pack, decode the boot plan or fault in a cold table.
pub fn open_image_launch<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, cancel: &dyn Cancel)
    -> Result<Option<ImageElection>, PoolOpError> {
    let file = page_file(reader, lease, entry, cancel)?;
    let mut buffer = [0; relax_pool_wire::page::MAX_PAGE_HEAD];
    let bytes = read_page_head(reader, lease, file, entry, cancel, &mut buffer)?;
    if is_paged(bytes) { return Ok(None); }
    let head = ImageHead::open(bytes, entry, &WireSha)?;
    let row = head.row(ImageSection::FastLaunch);
    let bytes = read_whole(row.stored_len, cancel, &mut |at, out| reader.read_at(lease, file, row.offset + at, out))?;
    let launch = checked_launch(&head, entry, &bytes)?;
    Ok(Some(ImageElection { entry: *entry, launch: launch.head, slots: head.total_syms(), optional: head.optional }))
}

/// Look up the actual seal of a catalog entry even when its source or ABI
/// does not match the caller's. Each schema-2 app page has one recipe.
pub fn open_stored_seal<R>(pin: &super::pool_live::PoolGenerationLease<R>, entry: &PageEntry, cancel: &dyn Cancel)
    -> Result<AppSeal, PoolOpError>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    if let Some(image) = open_image_launch(pin, pin, entry, cancel)? { return Ok(image.launch.seal); }
    let page = MappedAppPage::open(pin, entry, cancel)?;
    let seal = relax_pool_wire::recipe::AppRecipe::decode(page.section(Section::Recipes)?)?.seal;
    if seal.key != entry.key || seal_id(&seal)? != entry.seal { return Err(invalid("catalog seal").into()); }
    Ok(seal)
}

/// One authenticated app directory. Raw launch tables borrow their mapping.
/// Cold block state is created only on first demand or symbolication.
pub struct MappedAppPage {
    source: PageSource,
    tables: PageTables,
    sections: [LazyView; relax_pool_wire::index::SECTIONS],
    header: OnceLock<Result<FastHeader, PoolOpError>>,
    bindings: OnceLock<Result<(SectionView, u32), PoolOpError>>,
    cold: OnceLock<ColdBlocks>,
    names: OnceLock<ColdBlocks>,
    expanded: OnceLock<Expanded>,
}

impl MappedAppPage {
    /// The offline compiler reads complete sections. Keep the sparse
    /// launch mapping policy local to the live linker.
    pub(super) fn scan(pin: &super::pool_runtime::desktop::Lease, entry: &PageEntry) -> Result<Self, PoolOpError> {
        use relax_pool_wire::NeverCancel;
        let file = page_file(pin, pin, entry, &NeverCancel)?;
        let Some(map) = pin.backend().1.map_for_scan(file)? else { return Self::open(pin, entry, &NeverCancel) };
        let tables = PageTables::open(map.as_ref().as_ref(), entry, &WireSha)?;
        Ok(Self::new(PageSource::Mapped(map), tables))
    }

    /// Open a catalog entry under the same pin used to discover it.
    pub fn open<R>(pin: &super::pool_live::PoolGenerationLease<R>, entry: &PageEntry, cancel: &dyn Cancel)
        -> Result<Self, PoolOpError>
    where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
        Self::open_with(pin, pin, entry, cancel, || {
            let pin = pin.clone();
            Ok(Box::new(move |file, off, out| pin.read_at(&pin, file, off, out)))
        })
    }

    fn open_with<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, cancel: &dyn Cancel,
        fallback: impl FnOnce() -> Result<super::pool_live::ReadFile, PoolError>) -> Result<Self, PoolOpError> {
        let file = page_file(reader, lease, entry, cancel)?;
        let (source, tables) = if let Some(map) = reader.map_file(lease, file)? {
            let tables = PageTables::open(map.as_ref().as_ref(), entry, &WireSha)?;
            (PageSource::Mapped(map), tables)
        } else {
            let mut head = [0; relax_pool_wire::page::MAX_PAGE_HEAD];
            let tables = PageTables::open_head(read_page_head(reader, lease, file, entry, cancel, &mut head)?, entry, &WireSha)?;
            (PageSource::Reads(file, fallback()?), tables)
        };
        Ok(Self::new(source, tables))
    }

    fn new(source: PageSource, tables: PageTables) -> Self {
        Self { source, tables, sections: std::array::from_fn(|_| OnceLock::new()),
            header: OnceLock::new(), bindings: OnceLock::new(), cold: OnceLock::new(), names: OnceLock::new(), expanded: OnceLock::new() }
    }

    /// The caller has already checked the image entry in this lease's catalog.
    pub(super) fn open_image<B: super::pool_runtime::LiveBackend>(reader: &B, lease: &B::Lease, entry: &PageEntry, cancel: &dyn Cancel)
        -> Result<Self, PoolOpError> {
        Self::open_with(reader, lease, entry, cancel, || {
            reader.detach(lease, &[PoolFile { kind: PoolFileKind::Index, id: entry.file }])
        })
    }

    pub fn open_desktop(reader: &super::pool_desktop::DesktopPool, lease: &super::pool_desktop::DesktopLease, tuple: GenTuple,
        seal: &AppSeal, verify_all: bool, cancel: &dyn Cancel) -> Result<Option<Arc<Self>>, PoolOpError> {
        let root = read_root(reader, lease, tuple, cancel)?;
        if !is_paged(&root) { return Ok(None); }
        let catalog = Catalog::decode(&root, tuple, &WireSha)?;
        let wanted = seal_id(seal)?;
        for entry in catalog.pages_of(seal.key, PageKind::Image)? {
            let entry = entry?;
            if entry.seal != wanted { continue; }
            let page = Self::open_image(reader, lease, &entry, cancel)?;
            if verify_all {
                let index = page.open_cold_index(cancel)?;
                index.check(&WireSha, cancel)?;
                if index.recipe(&index.app(seal.key)?)?.seal != *seal { return Err(invalid("page seal").into()); }
                if page.fast_link() {
                    let launch = page.fast_launch()?;
                    page.fast_bindings()?;
                    page.fast_startup_fns()?;
                    page.fast_data_plan()?;
                    for (section, hashes) in [(Section::FastColdIndex, launch.cold_hashes), (Section::FastNames, launch.name_hashes)] {
                        for i in 0..hashes.len() {
                            super::pool_io::check_cancel(cancel)?;
                            page.block(section, i, hashes)?;
                        }
                    }
                }
            }
            return Ok(Some(Arc::new(page)));
        }
        Ok(None)
    }

    pub fn fast_link(&self) -> bool { self.tables.features().contains(relax_pool_wire::PoolFeatureFlags::FAST_LINK) }

    /// Each O1 body is a cold decision of the precompile's walk: a streamed install
    /// states it, and a live delta keeps it while it adds no body below O3.
    pub(super) fn is_settled(&self) -> bool {
        self.tables.features().contains(relax_pool_wire::PoolFeatureFlags::SETTLED)
    }

    /// A fast launch uses ranges of the already pinned and authenticated page.
    pub(crate) fn mapped_tables(&self) -> Option<(&Arc<dyn MappedBytes>, &PageTables)> {
        let PageSource::Mapped(map) = &self.source else { return None };
        Some((map, &self.tables))
    }

    fn section(&self, section: Section) -> Result<&[u8], PoolOpError> {
        if section == Section::FastBindings { return Ok(self.binding_section()?.0.bytes()); }
        self.sections[section as usize].get_or_init(|| self.load_section(section)).as_ref().map(SectionView::bytes).map_err(|e| *e)
    }

    fn load_section(&self, section: Section) -> Result<SectionView, PoolOpError> {
        let Some(row) = self.tables.row(section) else { return Ok(SectionView::Owned(Box::default())) };
        self.source.range(row.offset, row.stored_len)?.decode(&row)
    }

    fn header(&self) -> Result<&FastHeader, PoolOpError> {
        self.header.get_or_init(|| {
            let launch = FastLaunch::decode(self.section(Section::FastLaunch)?)?;
            launch.check()?;
            let h = launch.header;
            let count = |s| self.tables.row(s).map_or(0, |row| row.count);
            if count(Section::FastStartupFns) != u64::from(h.startup_fns) || count(Section::FastDataPlan) != u64::from(h.data_items)
                || count(Section::FastColdIndex) != u64::from(h.total_syms)
                || count(Section::FastNames).div_ceil(BLOCK_SIZE as u64) != launch.name_hashes.len() as u64
                || count(Section::Packs) != launch.pack_heads.len() as u64 {
                return Err(invalid("launch counts").into());
            }
            Ok(h)
        }).as_ref().map_err(|e| *e)
    }

    pub fn fast_launch(&self) -> Result<FastLaunch<'_>, PoolOpError> {
        self.header()?;
        Ok(FastLaunch::decode(self.section(Section::FastLaunch)?)?)
    }

    pub fn fast_startup_fns(&self) -> Result<FastRows<'_, FastStartupFn>, PoolOpError> {
        self.header()?;
        Ok(FastRows::decode(self.section(Section::FastStartupFns)?)?)
    }

    pub fn fast_data_plan(&self) -> Result<FastRows<'_, FastDataItem>, PoolOpError> {
        self.header()?;
        Ok(FastRows::decode(self.section(Section::FastDataPlan)?)?)
    }

    #[inline(always)]
    fn binding_section(&self) -> Result<&(SectionView, u32), PoolOpError> {
        // The binding table is the one section whose framing depends on the
        // launch header. Publish both together for the relocation loop.
        self.bindings.get_or_init(|| {
            let count = self.header()?.bindings;
            Ok((self.load_section(Section::FastBindings)?, count))
        }).as_ref().map_err(|e| *e)
    }

    #[inline(always)]
    pub fn fast_bindings(&self) -> Result<FastBindings<'_>, PoolOpError> {
        let (view, count) = self.binding_section()?;
        Ok(FastBindings::decode(view.bytes(), *count)?)
    }

    #[inline(always)]
    pub fn lookup_binding(&self, sym: &Digest32) -> Result<Option<FastTarget>, PoolOpError> {
        Ok(self.fast_bindings()?.lookup(sym)?)
    }

    pub fn fast_pack(&self, pack_idx: u32) -> Result<BlockPack, PoolOpError> {
        let head_sha256 = self.fast_launch()?.pack_heads.get(pack_idx as usize)?;
        let at = to_usize(u64::from(pack_idx) * PackEntry::LEN as u64, "fast pack")?;
        let entry = PackEntry::decode(&mut relax_pool_wire::WireReader::new(&self.section(Section::Packs)?[at..]))?;
        if entry.file_len < frame::PackLayout::HEAD_LEN as u64 { return Err(invalid("short fast pack").into()); }
        Ok(BlockPack { entry, head_sha256 })
    }

    fn block(&self, section: Section, i: usize, hashes: FastRows<'_, Digest32>) -> Result<&[u8], PoolOpError> {
        let state = match section {
            Section::FastColdIndex => &self.cold,
            Section::FastNames => &self.names,
            _ => return Err(invalid("cold section").into()),
        };
        let row = self.tables.row(section).ok_or(invalid("cold section"))?;
        let hash = hashes.get(i)?;
        state.get_or_init(|| ColdBlocks::new(hashes.len(), self.source.mapped().is_some())).block(&self.source, row, i, hash)
    }

    /// One block of slots authenticated against the pinned launch's hash table.
    pub(crate) fn fast_cold_block(&self, i: usize) -> Result<FastRows<'_, FastColdRow>, PoolOpError> {
        let block = self.block(Section::FastColdIndex, i, self.fast_launch()?.cold_hashes)?;
        Ok(FastRows::decode(block)?)
    }

    pub fn fast_cold_row(&self, sym_idx: u32) -> Result<FastColdRow, PoolOpError> {
        if sym_idx >= self.header()?.total_syms { return Err(invalid("cold symbol").into()); }
        let per_block = BLOCK_SIZE / FastColdRow::LEN;
        let row = self.fast_cold_block(sym_idx as usize / per_block)?.get(sym_idx as usize % per_block)?;
        self.check_cold_name(&row)?;
        Ok(row)
    }

    pub(super) fn check_cold_name(&self, row: &FastColdRow) -> Result<(), PoolOpError> {
        checked_range(row.name_off, u64::from(row.name_len), self.tables.row(Section::FastNames).map_or(0, |r| r.raw_len), "fast name")?;
        Ok(())
    }

    pub fn fast_name(&self, sym_idx: u32) -> Result<std::borrow::Cow<'_, str>, PoolOpError> {
        self.fast_row_name(&self.fast_cold_row(sym_idx)?)
    }

    /// The name an authenticated cold row points at. Only the name blocks it spans are read, each
    /// checked against the launch's hash table on its first read.
    pub(crate) fn fast_row_name(&self, row: &FastColdRow) -> Result<std::borrow::Cow<'_, str>, PoolOpError> {
        use std::borrow::Cow;
        if row.name_len == 0 { return Ok(Cow::Borrowed("")); }
        checked_range(row.name_off, u64::from(row.name_len), self.tables.row(Section::FastNames).map_or(0, |r| r.raw_len), "fast name")?;
        let hashes = self.fast_launch()?.name_hashes;
        let start = to_usize(row.name_off, "name offset")?;
        let end = start.checked_add(row.name_len as usize).ok_or(invalid("name end"))?;
        let (first, last) = (start / BLOCK_SIZE, (end - 1) / BLOCK_SIZE);
        let mut joined = Vec::new();
        for i in first..=last {
            let block = self.block(Section::FastNames, i, hashes)?;
            let at = i * BLOCK_SIZE;
            let part = &block[start.saturating_sub(at)..(end - at).min(block.len())];
            if first == last {
                return Ok(Cow::Borrowed(std::str::from_utf8(part).map_err(|_| invalid("fast name utf8"))?));
            }
            if self.source.mapped().is_none() { joined.extend_from_slice(part); }
        }
        if let Some(map) = self.source.mapped() {
            let at = self.tables.row(Section::FastNames).ok_or(invalid("names"))?.offset as usize;
            return Ok(Cow::Borrowed(std::str::from_utf8(&map[at + start..at + end]).map_err(|_| invalid("fast name utf8"))?));
        }
        Ok(Cow::Owned(String::from_utf8(joined).map_err(|_| invalid("fast name utf8"))?))
    }

    pub fn cold_hydration(&self) -> Result<&[u8], PoolOpError> { self.section(Section::ColdHydration) }

    /// An image page contains exactly one recipe. Authenticate it without
    /// decoding the cold functions, identities or data tables.
    pub(super) fn image_seal(&self) -> Result<AppSeal, PoolOpError> {
        Ok(relax_pool_wire::recipe::AppRecipe::decode(self.section(Section::Recipes)?)?.seal)
    }

    fn cold_section(&self, section: Section, cancel: &dyn Cancel) -> Result<&[u8], PoolOpError> {
        super::pool_io::check_cancel(cancel)?;
        // A refused allocation is transient. Do not cache it in the
        // section's OnceLock. A mapped read can still fault in every page.
        if self.sections[section as usize].get().is_none() {
            if let Some(row) = self.tables.row(section) {
                let scratch = if row.encoding == SectionEncoding::Raw as u16 { 0 } else { row.raw_len };
                super::pool_publish::staging_room(row.stored_len.saturating_add(scratch))?;
            }
        }
        self.section(section)
    }

    pub fn open_cold_index(&self, cancel: &dyn Cancel) -> Result<Index<'_>, PoolOpError> {
        super::pool_io::check_cancel(cancel)?;
        let index = self.tables.cold_index(|section| self.cold_section(section, cancel))?;
        if self.tables.row(Section::FastMetadata).is_none() { return Ok(index); }
        if self.expanded.get().is_none() {
            let expanded = Expanded::read(|s| self.cold_section(s, cancel), 1, cancel)?;
            let _ = self.expanded.set(expanded);
        }
        Ok(self.expanded.get().ok_or(invalid("missing projection"))?.attach(index)?)
    }
}

/// A release image has no editable index or data records. A replacement
/// can reuse its immutable function records by exact object identity.
pub(super) enum MergePage {
    Tables(MergeTables),
    Image { packs: Vec<PackEntry>, locations: HashMap<Digest32, FrameLocator>, shared: HashSet<Digest32> },
}

pub(super) struct MergeTables {
    tables: PageTables,
    sections: [Option<SectionView>; relax_pool_wire::index::SECTIONS],
    expanded: Option<Expanded>,
}

struct ImageReader<'a, R: PoolReader> {
    reader: &'a R,
    lease: &'a R::Lease,
    file: PoolFile,
    packs: Vec<PackEntry>,
    locations: HashMap<Digest32, FrameLocator>,
    shared: HashSet<Digest32>,
}

impl<R: PoolReader> image::ImageSource for ImageReader<'_, R> {
    type Error = PoolOpError;

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), PoolOpError> {
        Ok(self.reader.read_at(self.lease, self.file, offset, out)?)
    }

    fn packs(&mut self, packs: &[PackEntry], _: &[Digest32]) -> Result<(), PoolOpError> {
        self.packs.extend_from_slice(packs);
        Ok(())
    }

    fn function(&mut self, _: u32, p: &image::Placement, id: &Digest32) -> Result<(), PoolOpError> {
        let pack = self.packs.get(p.pack_idx as usize).ok_or(invalid("image pack"))?;
        // Only canonical records can be reused outside their sealed generation.
        if pack.pack_flags == PackEntry::STARTUP { return Ok(()); }
        let loc = FrameLocator { pack_id: pack.pack_id, frame_id: p.frame_id.into(), raw_offset: p.raw_off.into(), raw_len: p.raw_len };
        if self.locations.insert(*id, loc).is_some() { return Err(invalid("duplicate image object").into()); }
        Ok(())
    }

    fn shared(&mut self, slot: u32, p: &image::Placement, id: &Digest32) -> Result<(), PoolOpError> {
        self.function(slot, p, id)?;
        self.shared.insert(*id);
        Ok(())
    }

    fn data(&mut self, _: &image::FastDataMap) -> Result<(), PoolOpError> { Ok(()) }
}

impl MergePage {
    pub(super) fn read<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, cancel: &dyn Cancel)
        -> Result<Self, PoolOpError> {
        use super::pool_io::check_cancel;
        let file = page_file(reader, lease, entry, cancel)?;
        let mut head = [0; relax_pool_wire::page::MAX_PAGE_HEAD];
        let head = read_page_head(reader, lease, file, entry, cancel, &mut head)?;
        if image::is_image(head) {
            let head = ImageHead::open(head, entry, &WireSha)?;
            Self::authenticate(reader, lease, file, head.rows().map(|(_, r)| r), cancel)?;
            let mut source = ImageReader { reader, lease, file, packs: Vec::new(), locations: HashMap::new(), shared: HashSet::new() };
            let seal = image::verify_image(&head, &mut source, &WireSha, cancel)?.launch.seal;
            if seal.key != entry.key || seal_id(&seal)? != entry.seal || head.pack_count() != entry.ref_count {
                return Err(invalid("image catalog").into());
            }
            return Ok(Self::Image { packs: source.packs, locations: source.locations, shared: source.shared });
        }
        let tables = PageTables::open_head(head, entry, &WireSha)?;
        tables.decoded_len()?;
        let projected = tables.row(Section::FastMetadata).is_some();
        let needed = |r: &SectionDirRow| projected && [Section::FastLaunch, Section::FastBindings, Section::FastColdIndex, Section::FastNames, Section::FastDataPlan]
            .iter().any(|&s| s as u16 == r.section);
        Self::authenticate(reader, lease, file, tables.projection_rows().filter(|r| !needed(r)).copied(), cancel)?;

        // Decode the largest temporary inputs first. Raw sections stay
        // in place, so read them after releasing all compressed buffers.
        let mut rows: Vec<_> = tables.index_rows().chain(tables.projection_rows().filter(|r| needed(r))).collect();
        rows.sort_unstable_by_key(|r| (r.encoding == SectionEncoding::Raw as u16, std::cmp::Reverse(r.stored_len)));
        let mut sections = std::array::from_fn(|_| None);
        for row in rows {
            check_cancel(cancel)?;
            let stored = read_whole(row.stored_len, cancel, &mut |at, bytes| reader.read_at(lease, file, row.offset + at, bytes))?;
            check_cancel(cancel)?;
            sections[row.section as usize] = Some(SectionView::Owned(stored.into_boxed_slice()).decode(row)?);
        }
        check_cancel(cancel)?;
        let expanded = if projected {
            let expanded = Expanded::read(|s| Ok(sections[s as usize].as_ref().map_or(&[][..], SectionView::bytes)), 1, cancel)?;
            for row in tables.projection_rows() { sections[row.section as usize] = None; }
            Some(expanded)
        } else { None };
        Ok(Self::Tables(MergeTables { tables, sections, expanded }))
    }

    /// Even the sections discarded by a replacement must authenticate.
    fn authenticate<R: PoolReader>(reader: &R, lease: &R::Lease, file: PoolFile,
        rows: impl Iterator<Item = SectionDirRow>, cancel: &dyn Cancel) -> Result<(), PoolOpError> {
        use super::pool_io::{check_cancel, CHUNK};
        let mut buf = Vec::new();
        for row in rows {
            let chunk = row.stored_len.min(CHUNK as u64) as usize;
            if chunk > buf.len() {
                buf.try_reserve_exact(chunk - buf.len()).map_err(|_| PoolError::NoSpace)?;
                buf.resize(chunk, 0);
            }
            let end = row.stored_end()?;
            let mut off = row.offset;
            let mut sha = makepad_core_util::sha256::Sha256::new();
            while off < end {
                check_cancel(cancel)?;
                let n = (end - off).min(chunk as u64) as usize;
                reader.read_at(lease, file, off, &mut buf[..n])?;
                sha.update(&buf[..n]);
                off += n as u64;
            }
            if Digest32(sha.finalize()) != row.sha256 { return Err(invalid("section sha256").into()); }
        }
        Ok(())
    }
}

/// Whether the page file of `entry` holds every byte its digests name, decoding none of it.
pub(super) fn check_page<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry) -> Result<(), PoolOpError> {
    let cancel = &relax_pool_wire::NeverCancel;
    let file = page_file(reader, lease, entry, cancel)?;
    let mut head = [0; relax_pool_wire::page::MAX_PAGE_HEAD];
    let head = read_page_head(reader, lease, file, entry, cancel, &mut head)?;
    if image::is_image(head) {
        let head = ImageHead::open(head, entry, &WireSha)?;
        for gap in head.gaps() {
            let mut zeros = vec![0; to_usize(gap.end - gap.start, "image gap")?];
            reader.read_at(lease, file, gap.start, &mut zeros)?;
            if zeros.iter().any(|&b| b != 0) { return Err(invalid("image gap").into()); }
        }
        return MergePage::authenticate(reader, lease, file, head.rows().map(|(_, r)| r), cancel);
    }
    let tables = PageTables::open_head(head, entry, &WireSha)?;
    MergePage::authenticate(reader, lease, file, tables.index_rows().chain(tables.projection_rows()).copied(), cancel)
}

impl MergeTables {
    pub(super) fn index(&self) -> Result<Index<'_>, WireError> {
        let index = self.tables.cold_index(|s| self.sections[s as usize].as_ref().map(SectionView::bytes).ok_or(invalid("missing index section")))?;
        match &self.expanded { Some(x) => x.attach(index), None => Ok(index) }
    }
}

/// One app's page, read and checked.
pub struct OpenPage {
    file: SectionView,
    decoded: Vec<u8>,
    tables: PageTables,
    expanded: Option<Expanded>,
}

impl OpenPage {
    pub fn read<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, cancel: &dyn Cancel) -> Result<OpenPage, PoolOpError> {
        OpenPage::read_parallel(reader, lease, entry, 1, cancel)
    }

    /// `read`, checking and decoding on `workers` threads.
    pub fn read_parallel<R: PoolReader>(reader: &R, lease: &R::Lease, entry: &PageEntry, workers: usize, cancel: &dyn Cancel) -> Result<OpenPage, PoolOpError> {
        let file = page_file(reader, lease, entry, cancel)?;
        let bytes = read_whole(entry.file_len, cancel, &mut |off, out| reader.read_at(lease, file, off, out))?;
        OpenPage::load(SectionView::Owned(bytes.into()), entry, workers, cancel)?.expand(workers, cancel)
    }

    pub fn open(file: Vec<u8>, entry: &PageEntry, cancel: &dyn Cancel) -> Result<OpenPage, PoolOpError> {
        OpenPage::load(SectionView::Owned(file.into()), entry, 1, cancel)?.expand(1, cancel)
    }

    /// The page as it is stored, for a reader that takes a projected one's rows from
    /// [`Self::projection`]. A mapped file is checked and used in place, as [`MappedAppPage`] does.
    pub fn read_tables<R: PoolReader + Sync>(reader: &R, lease: &R::Lease, entry: &PageEntry, workers: usize, cancel: &dyn Cancel)
        -> Result<OpenPage, PoolOpError> where R::Lease: Sync {
        let file = page_file(reader, lease, entry, cancel)?;
        let file = match reader.map_file(lease, file)? {
            Some(map) => {
                let len = map.as_ref().as_ref().len();
                if len as u64 != entry.file_len { return Err(invalid("page length").into()); }
                SectionView::Mapped(map, 0..len)
            }
            None => SectionView::Owned(read_whole_parallel(reader, lease, file, entry.file_len, workers)?.into()),
        };
        OpenPage::load(file, entry, workers, cancel)
    }

    fn load(file: SectionView, entry: &PageEntry, workers: usize, cancel: &dyn Cancel) -> Result<OpenPage, PoolOpError> {
        let tables = PageTables::open(file.bytes(), entry, &WireSha)?;
        let mut decoded = vec![0; tables.decoded_len()?];
        if workers <= 1 {
            tables.load(file.bytes(), &mut decoded, &WireSha, cancel)?;
        } else {
            super::pool_io::check_cancel(cancel)?;
            // The longest first: one section alone is most of a page.
            let mut parts: Vec<_> = tables.stored(file.bytes(), &mut decoded)?.into_iter().flatten().collect();
            parts.sort_by_key(|p| std::cmp::Reverse(p.stored_len()));
            let parts: Vec<_> = parts.into_iter().map(|p| std::sync::Mutex::new(Some(p))).collect();
            let load = |i: usize| parts[i].lock().unwrap_or_else(|e| e.into_inner()).take().map_or(Ok(()), |p| p.load(&WireSha));
            parallel(parts.len(), workers, load).into_iter().collect::<Result<(), _>>()?;
        }
        Ok(OpenPage { file, decoded, tables, expanded: None })
    }

    fn expand(mut self, workers: usize, cancel: &dyn Cancel) -> Result<OpenPage, PoolOpError> {
        if self.tables.row(Section::FastMetadata).is_some() {
            let index = self.tables.index(self.file.bytes(), &self.decoded)?;
            self.expanded = Some(Expanded::read(|s| Ok(index.bytes(s)), workers, cancel)?);
        }
        Ok(self)
    }

    /// The rows of a projected page. None: the page holds the ordinary columns.
    pub fn projection(&self) -> Result<Option<ProjectedPage<'_>>, PoolOpError> {
        if self.tables.row(Section::FastMetadata).is_none() { return Ok(None); }
        let index = self.tables.index(self.file.bytes(), &self.decoded)?;
        ProjectedPage::open(|s| Ok(index.bytes(s))).map(Some)
    }

    pub fn index(&self) -> Result<Index<'_>, WireError> {
        let index = self.tables.index(self.file.bytes(), &self.decoded)?;
        match &self.expanded { Some(x) => x.attach(index), None => Ok(index) }
    }
}

/// The whole of `file` (`len` bytes), read on `workers` threads.
fn read_whole_parallel<R: PoolReader + Sync>(reader: &R, lease: &R::Lease, file: PoolFile, len: u64, workers: usize)
    -> Result<Vec<u8>, PoolOpError> where R::Lease: Sync {
    const CHUNK: usize = 1 << 20;
    // (zeroed by the system, a page at a time, where a thread first writes)
    let mut out = vec![0; to_usize(len, "file length")?];
    let chunks: Vec<_> = out.chunks_mut(CHUNK).map(std::sync::Mutex::new).collect();
    parallel(chunks.len(), workers, |i| {
        reader.read_at(lease, file, (i * CHUNK) as u64, &mut chunks[i].lock().unwrap_or_else(|e| e.into_inner()))
    }).into_iter().collect::<Result<(), _>>()?;
    drop(chunks);
    Ok(out)
}

/// The bytes [`open_app`]'s index borrows.
#[derive(Default)]
pub struct IndexBytes {
    root: Vec<u8>,
    page: Option<OpenPage>,
    mapped: Option<Box<MappedAppPage>>,
}

/// Where a generation holds an app: its page, or the generation's one file, and the packs its
/// records are in.
pub struct AppAt {
    pub(super) page: Option<PageEntry>,
    pub packs: Vec<PackEntry>,
}

/// A checked selection. Schema 4 carries the tier counts in its launch manifest.
pub enum Election<'a> {
    Tables(Index<'a>),
    Image(ImageElection),
}

pub struct ImageElection {
    entry: PageEntry,
    pub launch: image::LaunchHead,
    pub slots: u32,
    pub optional: u64,
}

impl ImageElection {
    /// Only a promotion of an incomplete image, after front attachment,
    /// needs individual candidates. Each physical body has one winning row.
    pub fn visit_winners<R: PoolReader>(&self, reader: &R, lease: &R::Lease, cancel: &dyn Cancel,
        mut visit: impl FnMut(FastColdRow) -> Result<(), WireError>) -> Result<(), PoolOpError> {
        let file = page_file(reader, lease, &self.entry, cancel)?;
        let map = reader.map_file(lease, file)?.ok_or(invalid("image mapping"))?;
        let image = MappedImage::open(&map, &self.entry)?;
        for id in 0..image.total_syms() {
            if id % image::META_ROWS == 0 { super::pool_io::check_cancel(cancel)?; }
            let row = image.row(id)?;
            if row.raw_len != 0 { visit(row)?; }
        }
        Ok(())
    }
}

impl IndexBytes {
    fn find(&self, tuple: GenTuple, seal: &AppSeal) -> Result<Option<PageEntry>, PoolOpError> {
        let catalog = Catalog::decode(&self.root, tuple, &WireSha)?;
        let wanted = seal_id(seal)?;
        for page in catalog.pages_of(seal.key, PageKind::Image)? {
            let page = page?;
            if page.seal == wanted { return Ok(Some(page)); }
        }
        Ok(None)
    }

    /// Where the generation `tuple` holds the newest image, only if it matches `seal`.
    pub fn locate<R: PoolReader>(&mut self, reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, cancel: &dyn Cancel)
        -> Result<Option<AppAt>, PoolOpError> {
        self.root = read_root(reader, lease, tuple, cancel)?;
        if !is_paged(&self.root) {
            let index = Index::decode_with(&self.root, tuple, &WireSha, cancel)?;
            let Ok(app) = index.app(seal.key) else { return Ok(None) };
            if index.recipe(&app)?.seal != *seal { return Ok(None); }
            let packs = (0..index.count(Section::Packs)).map(|i| index.pack(i)).collect::<Result<_, _>>()?;
            return Ok(Some(AppAt { page: None, packs }));
        }
        let catalog = Catalog::decode(&self.root, tuple, &WireSha)?;
        let Some(page) = newest_page(&catalog, seal)? else { return Ok(None) };
        let packs = catalog.page_packs(&page).collect::<Result<_, _>>()?;
        Ok(Some(AppAt { page: Some(page), packs }))
    }

    /// The index of what [`Self::locate`] found, read on `workers` threads. That of a projected
    /// page has only the columns the page stores: its rows are those of [`OpenPage::projection`].
    pub fn open_tables<R: PoolReader + Sync>(&mut self, reader: &R, lease: &R::Lease, tuple: GenTuple, at: &AppAt, workers: usize, cancel: &dyn Cancel)
        -> Result<(Index<'_>, Option<&OpenPage>), PoolOpError> where R::Lease: Sync {
        let Some(page) = &at.page else { return Ok((Index::decode_with(&self.root, tuple, &WireSha, cancel)?, None)) };
        let page = &*self.page.insert(OpenPage::read_tables(reader, lease, page, workers, cancel)?);
        Ok((page.index()?, Some(page)))
    }

    /// A caller requiring the editable tables cannot use a schema-4 image.
    pub fn open_election<R>(&mut self, pin: &super::pool_live::PoolGenerationLease<R>, seal: &AppSeal, cancel: &dyn Cancel)
        -> Result<Option<Index<'_>>, PoolOpError>
    where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
        match self.open_selected(pin, seal, cancel)? {
            Some(Election::Tables(index)) => Ok(Some(index)),
            Some(Election::Image(_)) => Err(invalid("image has no editable index").into()),
            None => Ok(None),
        }
    }

    /// Open the exact selected generation for coverage and promotion planning.
    pub fn open_selected<R>(&mut self, pin: &super::pool_live::PoolGenerationLease<R>, seal: &AppSeal, cancel: &dyn Cancel)
        -> Result<Option<Election<'_>>, PoolOpError>
    where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
        use relax_pool_wire::PoolLease;
        let tuple = pin.selector().current;
        self.root = read_root(pin, pin, tuple, cancel)?;
        if !is_paged(&self.root) {
            let index = Index::decode_with(&self.root, tuple, &WireSha, cancel)?;
            return Ok(index.app(seal.key).is_ok().then_some(Election::Tables(index)));
        }
        let Some(entry) = self.find(tuple, seal)? else { return Ok(None) };
        if let Some(image) = open_image_launch(pin, pin, &entry, cancel)? {
            if image.launch.seal != *seal { return Err(invalid("page seal").into()); }
            return Ok(Some(Election::Image(image)));
        }
        let page = self.mapped.insert(Box::new(MappedAppPage::open(pin, &entry, cancel)?));
        let index = page.open_cold_index(cancel)?;
        index.check(&WireSha, cancel)?;
        if index.recipe(&index.app(seal.key)?)?.seal != *seal { return Err(invalid("page seal").into()); }
        Ok(Some(Election::Tables(index)))
    }
}

/// The index that holds the app of `seal` in the generation `tuple` names: its page, or the
/// one-file root of a store that keeps one, which holds it under its key. None: the generation
/// has no such app.
pub fn open_app<'a, R: PoolReader>(reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, bytes: &'a mut IndexBytes, cancel: &dyn Cancel)
    -> Result<Option<Index<'a>>, PoolOpError> {
    bytes.root = read_root(reader, lease, tuple, cancel)?;
    if !is_paged(&bytes.root) {
        let index = Index::decode_with(&bytes.root, tuple, &WireSha, cancel)?;
        return Ok(index.app(seal.key).is_ok().then_some(index));
    }
    let Some(page) = bytes.find(tuple, seal)? else { return Ok(None) };
    Ok(Some(bytes.page.insert(OpenPage::read(reader, lease, &page, cancel)?).index()?))
}

/// The file of the image the app of `seal` starts from in the generation `tuple` names: its
/// newest. None if that is of another seal.
pub fn newest_image<R: PoolReader>(reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, cancel: &dyn Cancel) -> Result<Option<FileId16>, PoolOpError> {
    let root = read_root(reader, lease, tuple, cancel)?;
    if !is_paged(&root) {
        let index = Index::decode_with(&root, tuple, &WireSha, cancel)?;
        let Ok(app) = index.app(seal.key) else { return Ok(None) };
        return Ok((index.recipe(&app)?.seal == *seal).then_some(tuple.index_id));
    }
    Ok(newest_page(&Catalog::decode(&root, tuple, &WireSha)?, seal)?.map(|p| p.file))
}

fn newest_page(catalog: &Catalog<'_>, seal: &AppSeal) -> Result<Option<PageEntry>, PoolOpError> {
    let wanted = seal_id(seal)?;
    let newest = catalog.pages_of(seal.key, PageKind::Image)?.next().transpose()?;
    Ok(newest.filter(|p| p.seal == wanted))
}

/// A page of a [`CatalogModel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageModel {
    pub kind: PageKind,
    pub seal: Digest32,
    pub written: u64,
    pub file: FileId16,
    pub file_len: u64,
    pub head_sha256: Digest32,
    pub packs: Vec<FileId16>,
}

impl PageModel {
    /// The row a reader opens the page by.
    pub fn entry(&self, key: AppKey) -> PageEntry {
        PageEntry { key, kind: self.kind, seal: self.seal, written: self.written, file: self.file, file_len: self.file_len, head_sha256: self.head_sha256,
            first_ref: 0, ref_count: self.packs.len() as u64 }
    }
}

/// One generation's catalog, owned: what a publication edits. An app's pages are by kind, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogModel {
    pub packs: BTreeMap<FileId16, PackEntry>,
    pub apps: BTreeMap<AppKey, Vec<PageModel>>,
    pub(super) bases: HashMap<FileId16, FileId16>,
}

impl CatalogModel {
    /// The seals an app keeps an image for: its current source, and earlier ones an edit undone or
    /// a branch switched back starts from again. An older one's code is still in the app's store.
    pub const HISTORY: usize = 8;
    /// The stores an app keeps: a JIT or options that changed find none of the code before, and the
    /// one they replace serves the builds still running or switched back to.
    pub const STORES: usize = 2;

    pub fn decode(catalog: &Catalog<'_>) -> Result<CatalogModel, WireError> {
        let mut m = CatalogModel::default();
        for i in 0..catalog.pack_count() {
            let p = catalog.pack(i)?;
            m.packs.insert(p.pack_id, p);
        }
        for (i, page) in catalog.pages().enumerate() {
            let p = page?;
            if let Some(base) = catalog.page_base(i as u64)? {
                if p.kind != PageKind::Image || base == p.file || m.bases.insert(p.file, base).is_some() {
                    return Err(invalid("page base"));
                }
            }
            let packs = catalog.page_packs(&p).map(|e| Ok(e?.pack_id)).collect::<Result<Vec<_>, WireError>>()?;
            m.apps.entry(p.key).or_default().push(PageModel { kind: p.kind, seal: p.seal, written: p.written, file: p.file, file_len: p.file_len, head_sha256: p.head_sha256, packs });
        }
        if m.bases.values().any(|id| m.bases.contains_key(id)) { return Err(invalid("chained page base")); }
        Ok(m)
    }

    fn page_rows(&self) -> Result<(Vec<u8>, Vec<u8>), WireError> {
        let (mut pages, mut refs) = (Vec::new(), Vec::new());
        let mut at = HashMap::new();
        for (i, id) in self.packs.keys().enumerate() {
            at.insert(*id, u32::try_from(i).map_err(|_| WireError::Overflow { field: "pack count" })?);
        }
        for (key, all) in &self.apps {
            for page in all {
                PageEntry { first_ref: (refs.len() / 4) as u64, ..page.entry(*key) }.encode(&mut pages)?;
                for id in &page.packs { refs.extend_from_slice(&at.get(id).ok_or(invalid("page pack"))?.to_le_bytes()); }
            }
        }
        Ok((pages, refs))
    }

    pub fn block_catalog(&self, generation: u64, proofs: &BTreeMap<FileId16, BlockPack>, goal: usize) -> Result<(Vec<u8>, Digest32), WireError> {
        if !self.bases.is_empty() { return Err(invalid("desktop delta in block catalog")); }
        let packs = block_packs(&self.packs, proofs)?;
        let (pages, refs) = self.page_rows()?;
        block_index(BlockFile::Catalog, generation, &[(BlockTable::Index(Section::Packs), &packs), (BlockTable::Pages, &pages),
            (BlockTable::Refs, &refs)], goal)
    }

    pub fn encode(&self, generation: u64) -> Result<Vec<u8>, WireError> {
        let mut packs = Vec::new();
        for p in self.packs.values() { p.encode(&mut packs)?; }
        let (pages, refs) = self.page_rows()?;
        let mut out = Vec::new();
        if self.bases.is_empty() {
            encode_catalog(generation, &packs, &pages, &refs, &mut out)?;
        } else {
            let mut bases = Vec::new();
            for page in self.apps.values().flatten() {
                bases.extend_from_slice(&self.bases.get(&page.file).copied().unwrap_or(FileId16::ZERO).0);
            }
            relax_pool_wire::page::encode_catalog_with_bases(generation, &packs, &pages, &refs, &bases, &mut out)?;
        }
        Ok(out)
    }

    /// The pages of `key` of one kind, newest first.
    pub fn pages(&self, key: AppKey, kind: PageKind) -> impl Iterator<Item = &PageModel> {
        self.apps.get(&key).into_iter().flatten().filter(move |p| p.kind == kind)
    }

    /// Puts `page` among its app's by its age, in place of the one it was made from and of one with
    /// its seal, and lets the oldest of its kind go.
    pub fn add(&mut self, key: AppKey, page: PageModel, replaces: Option<FileId16>, packs: &BTreeMap<FileId16, PackEntry>) {
        self.packs.extend(packs.iter().map(|(id, p)| (*id, *p)));
        let pages = self.apps.entry(key).or_default();
        pages.retain(|p| (p.kind, p.seal) != (page.kind, page.seal) && Some(p.file) != replaces);
        let place = |p: &PageModel| (p.kind, std::cmp::Reverse(p.written));
        let (kind, mut left) = (page.kind, if page.kind == PageKind::Store { Self::STORES } else { Self::HISTORY });
        pages.insert(pages.partition_point(|p| place(p) < place(&page)), page);
        pages.retain(|p| p.kind != kind || { let kept = left != 0; left = left.saturating_sub(1); kept });
    }

    /// Drops the packs no page reads.
    pub fn prune(&mut self) {
        let used: std::collections::HashSet<FileId16> = self.apps.values().flatten().flat_map(|p| p.packs.iter().copied()).collect();
        self.packs.retain(|id, _| used.contains(id));
        if !self.bases.is_empty() {
            let pages: std::collections::HashSet<_> = self.apps.values().flatten().map(|p| p.file).collect();
            self.bases.retain(|file, _| pages.contains(file));
        }
    }

    /// Every file a reader of this generation can open, its root aside.
    pub fn files(&self) -> impl Iterator<Item = PoolFile> + '_ {
        self.packs.keys().map(|id| PoolFile { kind: PoolFileKind::Pack, id: *id })
            .chain(self.apps.values().flatten().map(|p| PoolFile { kind: PoolFileKind::Index, id: p.file }))
            .chain(self.bases.values().map(|&id| PoolFile { kind: PoolFileKind::Index, id }))
    }
}

/// A model's one app and its key.
pub(super) fn only_app(model: &IndexModel) -> Result<(AppKey, &AppModel), WireError> {
    let mut apps = model.apps.iter();
    match (apps.next(), apps.next()) {
        (Some((key, app)), None) => Ok((*key, app)),
        _ => Err(invalid("page app")),
    }
}

/// The publisher supplies its elected plan. Counts, prefix buckets and
/// authentication tables are derived from these slices by the writer.
pub struct FastAppPageInput<'a> {
    pub root_crate: Digest32,
    pub frontier_slots: u32,
    pub roots: &'a [u32],
    pub ctors: &'a [u32],
    pub callbacks: &'a [u32],
    pub ro_len: u64,
    pub rw_len: u64,
    pub exec_len: u64,
    pub feature_stamps: &'a [(relax_pool_wire::record::TargetArch, relax_pool_wire::record::BodyFeatureStamp)],
    pub proofs: &'a BTreeMap<FileId16, BlockPack>,
    pub startup_fns: &'a [FastStartupFn],
    pub data_plan: &'a [FastDataItem],
    pub bindings: &'a [fast::FastBindingRow],
    pub externs: fast::FastExterns<'a>,
    pub cold: &'a [FastColdRow],
    pub names: &'a str,
    pub hydration: &'a [u8],
}

pub fn encode_fast_app_page(model: &IndexModel, input: &FastAppPageInput<'_>, written: u64, file: FileId16)
    -> Result<(AppKey, Vec<u8>, PageModel), WireError> {
    let (key, app) = only_app(model)?;
    let seal = seal_id(&app.recipe.seal)?;
    let count = |n: usize| u32::try_from(n).map_err(|_| WireError::Overflow { field: "launch count" });
    let header = FastHeader {
        root_crate: input.root_crate, frontier_slots: input.frontier_slots, total_syms: count(input.cold.len())?,
        startup_fns: count(input.startup_fns.len())?, data_items: count(input.data_plan.len())?, bindings: count(input.bindings.len())?,
        ro_len: input.ro_len, rw_len: input.rw_len, exec_len: input.exec_len,
    };
    let mut heads = Vec::with_capacity(model.packs.len());
    for (id, entry) in &model.packs {
        heads.push(pack_proof(*id, entry, input.proofs)?.head_sha256);
    }
    let valid_pack = |i: u32| (i as usize) < heads.len();
    let mut startup = Vec::new();
    let mut prev = None;
    for row in input.startup_fns {
        let key = (row.pack_idx, row.frame_id, row.raw_off);
        if prev.is_some_and(|p| p > key) || !valid_pack(row.pack_idx) || row.slot_id >= header.frontier_slots {
            return Err(invalid("startup plan"));
        }
        checked_range(row.exec_off, u64::from(row.code_len), header.exec_len, "startup code")?;
        row.encode(&mut startup)?;
        prev = Some(key);
    }
    let mut data = Vec::new();
    prev = None;
    for row in input.data_plan {
        let key = (row.pack_idx, row.frame_id, row.raw_off);
        if prev.is_some_and(|p| p > key) || !valid_pack(row.pack_idx) { return Err(invalid("data plan")); }
        input.externs.bytes(row.static_def_off, row.static_def_len)?;
        row.encode(&mut data)?;
        prev = Some(key);
    }
    let mut cold = Vec::new();
    for row in input.cold {
        let end = checked_range(row.name_off, u64::from(row.name_len), input.names.len() as u64, "fast name")?;
        if !input.names.is_char_boundary(row.name_off as usize) || !input.names.is_char_boundary(end as usize)
            || (row.raw_len != 0 && !valid_pack(row.pack_idx)) { return Err(invalid("cold symbol")); }
        row.encode(&mut cold)?;
    }
    let mut bindings = Vec::new();
    FastBindings::encode(input.bindings, input.externs, &mut bindings)?;
    let mut launch = Vec::new();
    let slots = fast::LaunchInput { roots: input.roots, ctors: input.ctors, callbacks: input.callbacks,
        feature_stamps: input.feature_stamps, pack_heads: &heads };
    FastLaunch::encode(header, slots, &cold, input.names.as_bytes(), &WireSha, &mut launch)?;
    let tables = model.tables()?;
    let mut packed = Vec::new();
    let mut sections = Vec::new();
    for (section, bytes) in [(Section::FastLaunch, launch.as_slice()), (Section::FastStartupFns, &startup),
        (Section::FastDataPlan, &data), (Section::FastBindings, &bindings), (Section::FastColdIndex, &cold),
        (Section::FastNames, input.names.as_bytes())] {
        if !bytes.is_empty() {
            sections.push(StoredSection { section, encoding: SectionEncoding::Raw, raw_len: bytes.len() as u64, bytes });
        }
    }
    for (section, bytes) in tables.iter().map(|(s, b)| (*s, b.as_slice())).chain([(Section::ColdHydration, input.hydration)]) {
        if bytes.is_empty() { continue; }
        let raw_len = bytes.len() as u64;
        if section == Section::Packs {
            sections.push(StoredSection { section, encoding: SectionEncoding::Raw, raw_len, bytes });
        } else {
            let mut stored = Vec::new();
            frame::lz4_encode(bytes, &[], &mut stored)?;
            packed.push((section, raw_len, stored));
        }
    }
    for (section, raw_len, bytes) in &packed {
        sections.push(StoredSection { section: *section, encoding: SectionEncoding::Lz4Block, raw_len: *raw_len, bytes });
    }
    write_page(model, key, PageKind::Image, seal, written, file, &sections)
}

/// `model`, of one app (that of `store`, for a store page), as a page file of the generation
/// `written`: the app's key, the file and its catalog row under `file`.
pub(super) fn encode_app_page(model: &IndexModel, store: Option<(AppKey, Digest32)>, written: u64, file: FileId16) -> Result<(AppKey, Vec<u8>, PageModel), WireError> {
    let (key, kind, seal) = match store {
        Some((key, seal)) => (key, PageKind::Store, seal),
        None => { let (key, app) = only_app(model)?; (key, PageKind::Image, seal_id(&app.recipe.seal)?) }
    };
    let tables = model.tables()?;
    let stored = tables.iter().filter(|(_, raw)| !raw.is_empty()).map(|(section, raw)| Ok((*section, raw, compressed(raw)?)))
        .collect::<Result<Vec<(Section, &Vec<u8>, Option<Vec<u8>>)>, WireError>>()?;
    let sections: Vec<StoredSection<'_>> = stored.iter().map(|(section, raw, packed)| StoredSection {
        section: *section, raw_len: raw.len() as u64,
        encoding: if packed.is_some() { SectionEncoding::Lz4Block } else { SectionEncoding::Raw },
        bytes: packed.as_ref().unwrap_or(raw),
    }).collect();
    write_page(model, key, kind, seal, written, file, &sections)
}

fn write_page(model: &IndexModel, key: AppKey, kind: PageKind, seal: Digest32, written: u64, file: FileId16, sections: &[StoredSection<'_>])
    -> Result<(AppKey, Vec<u8>, PageModel), WireError> {
    let mut out = Vec::new();
    encode_page(written, sections, &WireSha, &mut out)?;
    let head = out.get(..page_head_len(&out)?).ok_or(invalid("page head"))?;
    let page = PageModel { kind, seal, written, file, file_len: out.len() as u64, head_sha256: digest(head), packs: model.packs.keys().copied().collect() };
    Ok((key, out, page))
}

/// `raw` as one LZ4 block, where that saves half: rows of digests shrink less, and a start reads
/// them as they are sooner than it decodes them. A long table's middle tells for all of it.
fn compressed(raw: &[u8]) -> Result<Option<Vec<u8>>, WireError> {
    const PROBE: usize = 64 << 10;
    let packed = |raw: &[u8]| -> Result<Option<Vec<u8>>, WireError> {
        let mut out = Vec::with_capacity(raw.len() / 2);
        frame::lz4_encode(raw, &[], &mut out)?;
        Ok((out.len() <= raw.len() / 2).then_some(out))
    };
    if raw.len() > 4 * PROBE && packed(&raw[raw.len() / 2..][..PROBE])?.is_none() { return Ok(None); }
    packed(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::pool_gc::{collect, compact_packs, retire_app, retire_previous, CompactPolicy, GcPolicy};
    use crate::cache::pool_pack::{publish_merge, tests::*, AppChange, FileIds, MergeBatch, MutationGate, RecipeSpec, Writer};
    use relax_pool_wire::{index, NeverCancel, PoolLease, SelectorV2, SourceFence, TierRank};
    use std::cell::Cell;
    use std::sync::Mutex;

    #[test]
    fn parallel_data_map_checks_order_between_chunks_and_authenticates_the_tail() {
        use relax_pool_wire::{blocks::STREAM_BLOCK, image::FastDataMap};
        let block = STREAM_BLOCK as usize;
        let per = block.div_ceil(FastDataMap::LEN);
        let mut bytes = Vec::new();
        for i in 1..=2 * per {
            let mut row = FastDataMap::default();
            row.data_id.0[..8].copy_from_slice(&(i as u64).to_be_bytes());
            row.encode(&mut bytes).unwrap();
        }
        let hashes = |bytes: &[u8]| bytes.chunks(block).flat_map(|b| digest(b).0).collect::<Vec<_>>();
        let good = hashes(&bytes);
        let map = VerifiedBlocks::new(&bytes, FastRows::decode(&good).unwrap(), None).unwrap();
        let parallel = decode_data_map(&map, 2, &NeverCancel).unwrap();
        assert_eq!(parallel, decode_data_map(&map, 1, &NeverCancel).unwrap());
        assert_eq!(parallel.len(), 2 * per);
        let stop = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(decode_data_map(&map, 2, &stop).unwrap_err(), PoolOpError::Pool(PoolError::Cancelled));
        let at = per * FastDataMap::LEN;
        bytes.copy_within(at - FastDataMap::LEN..at, at);
        let stale = VerifiedBlocks::new(&bytes, FastRows::decode(&good).unwrap(), None).unwrap();
        assert_eq!(decode_data_map(&stale, 2, &NeverCancel).unwrap_err(), PoolOpError::Wire(WireError::CorruptBlock));
        let duplicate = VerifiedBlocks::new(&bytes, FastRows::decode(&hashes(&bytes)).unwrap(), None).unwrap();
        assert_eq!(decode_data_map(&duplicate, 2, &NeverCancel).unwrap_err(), PoolOpError::Wire(invalid("image data order")));
    }

    #[cfg(unix)]
    #[test]
    fn projected_desktop_index_recovers_canonical_columns() {
        isolated_test!(projected_desktop_index_recovers_canonical_columns);
        let src = r#"#![no_std]
            static VALUE: usize = 7;
            #[inline(never)] fn read(x: usize) -> usize { x + VALUE }
            pub extern "C" fn main() -> usize { read(20) }
        "#;
        super::super::pool_runtime::with_precompiled_desktop(src, |_, boot| {
            let pin = &*boot.lease;
            let entry = pin.desktop_pages(boot.seal.key.app_id_digest).unwrap()[0];
            let mapped = MappedAppPage::scan(pin, &entry).unwrap();
            assert!(mapped.expanded.get().is_none());
            assert!(mapped.tables.features().contains(relax_pool_wire::PoolFeatureFlags::PROJECTED));
            for s in [Section::Functions, Section::Bindings, Section::Identities] {
                assert!(mapped.tables.row(s).is_none());
            }
            let mut bad = mapped.section(Section::FastMetadata).unwrap().to_vec();
            bad[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(Expanded::read(|s| if s == Section::FastMetadata { Ok(bad.as_slice()) }
                else { mapped.section(s) }, 1, &NeverCancel).is_err());
            let index = mapped.open_cold_index(&NeverCancel).unwrap();
            index.check(&WireSha, &NeverCancel).unwrap();
            let expected = IndexModel::decode(&index).unwrap().tables().unwrap();
            let MergePage::Tables(merged) = MergePage::read(pin, pin, &entry, &NeverCancel).unwrap() else { panic!() };
            let opened = OpenPage::read(pin, pin, &entry, &NeverCancel).unwrap();
            let threads = OpenPage::read_parallel(pin, pin, &entry, 4, &NeverCancel).unwrap();
            for view in [index, merged.index().unwrap(), opened.index().unwrap(), threads.index().unwrap()] {
                for (s, bytes) in &expected { assert_eq!(view.bytes(*s), bytes, "{s:?}"); }
            }

            // The launch rows give the code the ordinary columns do.
            let stored = OpenPage::read_tables(pin, pin, &entry, 4, &NeverCancel).unwrap();
            let (p, columns) = (stored.projection().unwrap().unwrap(), opened.index().unwrap());
            let mut codes: Vec<_> = (0..p.slots()).filter_map(|i| p.code(i).unwrap()).collect();
            codes.sort_unstable_by_key(|f| (f.fn_code_key, f.cert_digest));
            let mut bytes = Vec::new();
            for f in &codes { f.encode(&mut bytes).unwrap(); }
            assert_eq!(bytes, columns.bytes(Section::Functions));
            let (arena, app) = (p.arena(4).unwrap(), columns.app(entry.key).unwrap());
            let mut name = Vec::new();
            for i in 0..p.slots() {
                let (f, b) = (p.function(&arena, i).unwrap(), columns.binding(&app, i as u64).unwrap());
                assert_eq!(arena.identity(arena.krate(f.symbol), f.symbol, &mut name), columns.identity(&b).unwrap());
                assert_eq!(Some(f.entry.selection()), b.selected);
            }
            let first = app.binding_count - p.others(&NeverCancel).unwrap().len() as u64;
            for (id, i) in p.others(&NeverCancel).unwrap().into_iter().zip(first..) {
                assert_eq!(id, columns.identity(&columns.binding(&app, i).unwrap()).unwrap());
            }

            // No thread takes a byte its section's digest does not cover.
            for s in [Section::Apps, Section::Packs, Section::FastLaunch, Section::FastBindings, Section::FastColdIndex, Section::FastNames, Section::FastMetadata] {
                let row = opened.tables.row(s).unwrap();
                let mut file = opened.file.bytes().to_vec();
                file[row.offset as usize] ^= 1;
                for workers in [1, 4] {
                    assert!(OpenPage::load(SectionView::Owned(file.clone().into()), &entry, workers, &NeverCancel).is_err());
                }
            }
        });
    }

    #[test]
    fn precompile_rebase_preserves_concurrent_checkpoints_and_completed_images() {
        let key = super::super::pool_pack::tests::seal(1).key;
        let store = checkpoint_key(key);
        let mut catalog = CatalogModel::default();
        let page = |kind, seal, written| PageModel { kind, seal, written, file: FileId16([written as u8; 16]),
            file_len: 1, head_sha256: d(10), packs: Vec::new() };
        let mut base = InstallBase { generation: 1, checkpoint: None };
        catalog.add(store, page(PageKind::Store, d(1), 1), None, &BTreeMap::new());
        assert!(base.can_save(&catalog, key, d(1)));
        catalog.add(store, page(PageKind::Store, d(1), 2), None, &BTreeMap::new());
        assert!(!base.can_save(&catalog, key, d(1)));
        base.checkpoint = Some(2);
        assert!(base.can_save(&catalog, key, d(1)));
        catalog.add(store, page(PageKind::Store, d(2), 3), None, &BTreeMap::new());
        base.retire(&mut catalog, key, d(1));
        assert_eq!(catalog.pages(store, PageKind::Store).map(|p| p.seal).collect::<Vec<_>>(), [d(2)]);
        catalog.add(key, page(PageKind::Image, d(1), 4), None, &BTreeMap::new());
        assert!(!base.can_save(&catalog, key, d(1)));
        let next = InstallBase { generation: 4, checkpoint: None };
        next.retire(&mut catalog, key, d(3));
        assert!(!catalog.apps.contains_key(&store));
    }

    fn fast_fixture(extra_names: usize) -> (Vec<u8>, PageEntry, IndexModel) {
        use crate::cache::pool_pack::{merge_generation, DataCandidate};
        use relax_pool_wire::record::DataKind;
        let ids = FileIds::seeded(500);
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O1, 96);
        let data = DataCandidate { record: data_record(d(30), DataKind::Rodata, &[9; 32]), static_item: false };
        let batch = MergeBatch { functions: bodies.candidates(), apps: vec![install(1, &[1], 1, &[d(30)])], data: vec![data] };
        let plan = merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &ids).unwrap();
        let proofs = plan.packs.iter().map(|p| (p.entry.pack_id, p.block_entry().unwrap())).collect();
        let pack = |id| plan.model.packs.keys().position(|k| *k == id).unwrap() as u32;
        let f = plan.model.functions.values().next().unwrap();
        let startup = FastStartupFn { object_id: f.object_id, code_len: 96, pack_idx: pack(f.locator.pack_id),
            frame_id: f.locator.frame_id as u32, raw_off: f.locator.raw_offset as u32, raw_len: f.locator.raw_len, ..Default::default() };
        let loc = plan.model.data[&d(30)].locator;
        let item = FastDataItem { pack_idx: pack(loc.pack_id), frame_id: loc.frame_id as u32, raw_off: loc.raw_offset as u32,
            raw_len: loc.raw_len, ..Default::default() };
        let target = FastTarget { tag: fast::FastTag::Slot, flags: 0, aux: 0, a: 0, b: 0 };
        let bindings: Vec<_> = (0..256).step_by(2).map(|i| fast::FastBindingRow { sym: d(i), target }).collect();
        let mut cold = vec![FastColdRow::default(); 257];
        cold[0] = FastColdRow { sym: d(8), name_len: 3, ..Default::default() };
        cold[256] = FastColdRow { sym: d(9), name_off: BLOCK_SIZE as u64 - 1, name_len: 2, ..Default::default() };
        let names = format!("run{}é{}", "x".repeat(BLOCK_SIZE - 4), "y".repeat(extra_names));
        let input = FastAppPageInput { root_crate: d(3), frontier_slots: 1, roots: &[0, 0], ctors: &[0, 0], callbacks: &[0],
            ro_len: 32, rw_len: 0, exec_len: 96, feature_stamps: &[], proofs: &proofs, startup_fns: &[startup],
            data_plan: &[item], bindings: &bindings, externs: fast::FastExterns::default(), cold: &cold, names: &names,
            hydration: b"deferred metadata" };
        let (key, bytes, page) = encode_fast_app_page(&plan.model, &input, 1, ids.next()).unwrap();
        (bytes, page.entry(key), plan.model)
    }

    fn check_hot(page: &MappedAppPage) {
        assert!(page.fast_link());
        assert_eq!(page.fast_launch().unwrap().header.total_syms, 257);
        let startup = page.fast_startup_fns().unwrap().get(0).unwrap();
        assert_eq!(startup.code_len, 96);
        assert!(!page.fast_pack(startup.pack_idx).unwrap().head_sha256.is_zero());
        assert_eq!(page.fast_data_plan().unwrap().len(), 1);
        assert_eq!(page.lookup_binding(&d(8)).unwrap().unwrap().tag, fast::FastTag::Slot);
        assert_eq!(page.lookup_binding(&d(9)).unwrap(), None);
        assert!(page.names.get().is_none() && page.cold.get().is_none());
        assert!(page.sections[Section::ColdHydration as usize].get().is_none());
    }

    #[derive(Clone)]
    struct Ranges {
        selector: SelectorV2,
        bytes: Vec<u8>,
        reads: Arc<Mutex<Vec<(u64, usize)>>>,
    }

    impl PoolLease for Ranges {
        fn selector(&self) -> &SelectorV2 { &self.selector }
    }

    impl PoolReader for Ranges {
        type Lease = Self;
        fn pin_generation(&self) -> Result<Option<Self>, PoolError> { Ok(Some(self.clone())) }
        fn file_len(&self, _: &Self, _: PoolFile) -> Result<u64, PoolError> { Ok(self.bytes.len() as u64) }
        fn read_at(&self, _: &Self, _: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            self.reads.lock().unwrap().push((offset, out.len()));
            out.copy_from_slice(&self.bytes[offset as usize..][..out.len()]);
            Ok(())
        }
    }

    #[test]
    fn open_stored_seal_and_open_image_launch_read_only_the_authenticated_prefix() {
        use crate::cache::pool_live::PoolGenerationLease;
        use image::{ImageInput, LaunchHead, Slot, OPT_BASELINE_O3_COMPLETE};
        let tuple = GenTuple { generation: 1, index_id: FileId16([9; 16]), root_len: 512, root_sha256: d(10) };
        let pin = |bytes| PoolGenerationLease::pin(Arc::new(Ranges {
            selector: SelectorV2::new(tuple, None).unwrap(), bytes, reads: Arc::default(),
        })).unwrap().unwrap();
        let (bytes, entry, _) = fast_fixture(0);
        let legacy = pin(bytes);
        assert!(open_image_launch(&legacy, &legacy, &entry, &NeverCancel).unwrap().is_none());
        assert_eq!(open_stored_seal(&legacy, &entry, &NeverCancel).unwrap(), seal(1));

        let launch = LaunchHead { seal: seal(1), sealed_inputs: d(2), root_crate: d(3), ro_len: 0, rw_len: 0, exec_len: 0,
            mapped_o1: 1, mapped_o3_baseline: 1, mapped_o3_pgo: 0, startup_slot_count: 0 };
        let input = ImageInput { generation: 1, launch, roots: &[0, 0], ctors: &[1, 1], callbacks: &[],
            feature_stamps: &[], packs: &[], pack_heads: &[], profile_gens: &[], cert_scopes: &[], startup: &[], slots: &[Slot::default(); 2],
            descriptors: &[], desc_pool: &[], data: Default::default(), import_count: 0, plan: &[], dict: &[], proofs: &[], names: &[] };
        assert!(input.encode_with_options(OPT_BASELINE_O3_COMPLETE | 2, &WireSha).is_err());
        for optional in [0, OPT_BASELINE_O3_COMPLETE] {
            let mut bytes = input.encode_with_options(optional, &WireSha).unwrap();
            let entry = PageEntry { ref_count: 0, file_len: bytes.len() as u64, head_sha256: digest(&bytes[..image::HEAD_LEN]), ..entry };
            let head = ImageHead::open(&bytes, &entry, &WireSha).unwrap();
            let mut encoded = Vec::new();
            head.encode(&mut encoded).unwrap();
            assert_eq!(encoded, bytes[..image::HEAD_LEN]);
            let end = head.range(ImageSection::FastLaunch).end;
            assert!(end < 60 << 10);
            bytes[end as usize..].fill(0xff);
            let lease = pin(bytes.clone());
            let info = open_image_launch(&lease, &lease, &entry, &NeverCancel).unwrap().unwrap();
            assert_eq!((info.launch, info.optional, info.slots), (launch, optional, 2));
            assert_eq!(open_stored_seal(&lease, &entry, &NeverCancel).unwrap(), launch.seal);
            let reads = lease.backend().0.reads.lock().unwrap();
            assert!(reads.iter().all(|&(at, len)| at + len as u64 <= end));
            assert_eq!(reads.iter().map(|&(_, n)| n as u64).sum::<u64>(), 2 * end);
            drop(reads);
            assert!(open_stored_seal(&lease, &PageEntry { seal: d(33), ..entry }, &NeverCancel).is_err());
            bytes[end as usize - 1] ^= 1;
            assert!(open_stored_seal(&pin(bytes), &entry, &NeverCancel).is_err());
        }
    }

    /// A generation of one page: its catalog, and the page as a reader gives it out.
    #[derive(Clone)]
    struct OnePage { root: Arc<Vec<u8>>, page: Ranges }

    impl PoolLease for OnePage {
        fn selector(&self) -> &SelectorV2 { &self.page.selector }
    }

    impl PoolReader for OnePage {
        type Lease = Self;
        fn pin_generation(&self) -> Result<Option<Self>, PoolError> { Ok(Some(self.clone())) }
        fn file_len(&self, _: &Self, file: PoolFile) -> Result<u64, PoolError> {
            Ok(if file.id == self.page.selector.current.index_id { self.root.len() } else { self.page.bytes.len() } as u64)
        }
        fn read_at(&self, lease: &Self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            if file.id != self.page.selector.current.index_id { return self.page.read_at(&lease.page, file, offset, out); }
            out.copy_from_slice(&self.root[offset as usize..][..out.len()]);
            Ok(())
        }
    }

    #[test]
    fn desktop_image_reads_the_seal_of_a_large_page_and_no_proof() {
        use crate::cache::pool_live::PoolGenerationLease;
        let (bytes, entry, model) = fast_fixture(8 << 20);
        let mut catalog = CatalogModel { packs: model.packs.clone(), ..CatalogModel::default() };
        catalog.apps.insert(entry.key, vec![PageModel { kind: entry.kind, seal: entry.seal, written: entry.written, file: entry.file,
            file_len: entry.file_len, head_sha256: entry.head_sha256, packs: model.packs.keys().copied().collect() }]);
        let root = Arc::new(catalog.encode(1).unwrap());
        let tuple = GenTuple { generation: 1, index_id: FileId16([9; 16]), root_len: root.len() as u64, root_sha256: digest(&root) };
        let pin = |bytes: Vec<u8>| PoolGenerationLease::pin(Arc::new(OnePage { root: root.clone(),
            page: Ranges { selector: SelectorV2::new(tuple, None).unwrap(), bytes, reads: Arc::default() } })).unwrap().unwrap();
        let app = entry.key.app_id_digest;

        let row = MappedAppPage::open(&pin(bytes.clone()), &entry, &NeverCancel).unwrap().tables.row(Section::Recipes).unwrap();
        let (at, len) = (row.offset as usize, row.stored_len as usize);
        let head = page_head_len(&bytes).unwrap();

        // (each look at a page reads its head as an image's, then as an index's)
        // Everything but the head and the recipe can be damaged: nothing else is read, let alone expanded.
        let mut only = vec![0xff; bytes.len()];
        for part in [0..head, at..at + len] { only[part.clone()].copy_from_slice(&bytes[part]); }
        let lease = pin(only.clone());
        assert_eq!(lease.desktop_image(app, Some).unwrap(), Some(seal(1)));
        assert_eq!(lease.desktop_image(app, |_| None::<()>).unwrap(), None);
        let read = lease.backend().0.page.reads.lock().unwrap().iter().map(|r| r.1).sum::<usize>();
        assert!(read <= 2 * (2 * head + len) && read < bytes.len() / 100, "{read} of {} bytes", bytes.len());

        only[at + len / 2] ^= 1;
        assert!(pin(only).desktop_image(app, Some).is_err(), "a damaged seal was taken");
        let mut other = bytes;
        other[head - 1] ^= 1;
        assert!(pin(other).desktop_image(app, Some).is_err(), "a damaged head was taken");
    }

    #[test]
    fn merge_authenticates_the_whole_page_and_retains_only_index_tables() {
        use crate::cache::pool_io::CHUNK;
        let (bytes, entry, model) = fast_fixture(CHUNK);
        let tuple = GenTuple { generation: 1, index_id: FileId16([9; 16]), root_len: 512, root_sha256: d(10) };
        let mut r = Ranges { selector: SelectorV2::new(tuple, None).unwrap(), bytes, reads: Arc::default() };
        let MergePage::Tables(page) = MergePage::read(&r, &r, &entry, &NeverCancel).unwrap() else { panic!() };
        let index = page.index().unwrap();
        index.check(&WireSha, &NeverCancel).unwrap();
        assert_eq!(IndexModel::decode(&index).unwrap(), model);
        assert_eq!(index.bytes(Section::ColdHydration), b"deferred metadata");
        assert!(page.tables.projection_rows().all(|row| page.sections[row.section as usize].is_none()));
        let reads = std::mem::take(&mut *r.reads.lock().unwrap());
        let names = page.tables.row(Section::FastNames).unwrap();
        assert!(reads.contains(&(names.offset, CHUNK)));
        assert!(reads.contains(&(names.offset + CHUNK as u64, names.stored_len as usize - CHUNK)));
        assert_eq!(reads.iter().map(|(_, n)| *n as u64).sum::<u64>(), page_head_len(&r.bytes).unwrap() as u64
            + page.tables.projection_rows().chain(page.tables.index_rows()).map(|row| row.stored_len).sum::<u64>());

        struct StopAt<'a>(&'a Ranges, u64);
        impl Cancel for StopAt<'_> {
            fn cancelled(&self) -> bool { self.0.reads.lock().unwrap().last() == Some(&(self.1, CHUNK)) }
        }
        assert_eq!(MergePage::read(&r, &r, &entry, &StopAt(&r, names.offset)).err(), Some(PoolOpError::Pool(PoolError::Cancelled)));
        assert_eq!(r.reads.lock().unwrap().last(), Some(&(names.offset, CHUNK)));
        assert!(MergePage::read(&r, &r, &PageEntry { file_len: entry.file_len - 1, ..entry }, &NeverCancel).is_err());
        for row in page.tables.projection_rows().chain(page.tables.index_rows()) {
            let last = row.stored_end().unwrap() as usize - 1;
            r.bytes[last] ^= 1;
            assert_eq!(MergePage::read(&r, &r, &entry, &NeverCancel).err(), Some(PoolOpError::Wire(invalid("section sha256"))));
            r.bytes[last] ^= 1;
        }
    }

    #[test]
    fn fast_selective_reads_authenticate_once_and_defer_damage() {
        use crate::cache::pool_live::PoolGenerationLease;
        let (bytes, entry, model) = fast_fixture(0);
        let tuple = GenTuple { generation: 1, index_id: FileId16([9; 16]), root_len: 512, root_sha256: d(10) };
        let reads = Arc::new(Mutex::new(Vec::new()));
        let open = |bytes| {
            let r = Ranges { selector: SelectorV2::new(tuple, None).unwrap(), bytes, reads: reads.clone() };
            let pin = PoolGenerationLease::pin(Arc::new(r)).unwrap().unwrap();
            MappedAppPage::open(&pin, &entry, &NeverCancel)
        };
        let page = open(bytes.clone()).unwrap();
        let head = page_head_len(&bytes).unwrap();
        assert!(head < 2048);
        assert_eq!(*reads.lock().unwrap(), [(0, FileHeader::LEN), (FileHeader::LEN as u64, head - FileHeader::LEN)]);
        let row = |s| page.tables.row(s).unwrap();
        let order = [Section::FastLaunch, Section::FastStartupFns, Section::FastDataPlan, Section::FastBindings,
            Section::Packs, Section::FastColdIndex, Section::FastNames, Section::ColdHydration];
        let mut end = head as u64;
        for s in order {
            let r = row(s);
            assert!(r.offset >= end && r.offset % (16 << 10) == 0);
            end = r.stored_end().unwrap();
        }
        check_hot(&page);
        check_hot(&page);
        let cold = row(Section::FastColdIndex);
        let names = row(Section::FastNames);
        assert_eq!(reads.lock().unwrap().len(), 2 + 5);
        assert!(reads.lock().unwrap().iter().all(|&(at, n)| at + n as u64 <= cold.offset));
        reads.lock().unwrap().clear();
        for _ in 0..2 {
            assert_eq!(page.fast_cold_row(0).unwrap().sym, d(8));
            assert_eq!(page.fast_name(0).unwrap(), "run");
        }
        assert_eq!(*reads.lock().unwrap(), [(cold.offset, BLOCK_SIZE), (names.offset, BLOCK_SIZE)]);
        assert_eq!(page.fast_name(256).unwrap(), "é");
        assert_eq!(reads.lock().unwrap().len(), 4);
        assert!(page.fast_cold_row(257).is_err());
        assert_eq!(page.cold_hydration().unwrap(), b"deferred metadata");
        let index = page.open_cold_index(&NeverCancel).unwrap();
        index.check(&WireSha, &NeverCancel).unwrap();
        assert_eq!(IndexModel::decode(&index).unwrap(), model);
        assert!(page.open_cold_index(&std::sync::atomic::AtomicBool::new(true)).is_err());
        let damage = |at: u64| { let mut b = bytes.clone(); b[at as usize] ^= 1; open(b) };
        assert!(damage(48).is_err());
        for s in [Section::FastColdIndex, Section::FastNames, Section::ColdHydration] {
            let bad = damage(row(s).stored_end().unwrap() - 1).unwrap();
            check_hot(&bad);
            assert_eq!(bad.fast_name(0).unwrap(), "run");
            match s {
                Section::FastColdIndex => assert!(bad.fast_cold_row(256).is_err()),
                Section::FastNames => assert!(bad.fast_name(256).is_err()),
                _ => assert!(bad.cold_hydration().is_err()),
            }
        }
        assert!(damage(row(Section::FastBindings).offset).unwrap().lookup_binding(&d(8)).is_err());
        assert!(damage(row(Section::FastLaunch).offset).unwrap().fast_launch().is_err());
        let legacy = OpenPage::open(bytes, &entry, &NeverCancel).unwrap();
        assert_eq!(IndexModel::decode(&legacy.index().unwrap()).unwrap(), model);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn fast_mmap_mincore_keeps_cold_pages_nonresident() {
        use crate::cache::{Mode, pool_desktop::{DesktopPool, tests::TempRoot}};
        use relax_pool_wire::SelectorV2;
        use std::io::Write;
        use std::os::fd::AsRawFd;
        extern "C" {
            fn mincore(addr: *mut u8, len: usize, vec: *mut u8) -> i32;
            fn getpagesize() -> i32;
            #[cfg(target_os = "linux")]
            fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
            #[cfg(target_os = "macos")]
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        // mincore includes the shared file cache. Use a disk-backed fixture
        // and evict the writer's pages before opening the reader.
        let (bytes, entry, model) = fast_fixture(0);
        let base = std::env::current_exe().unwrap();
        let dir = TempRoot(base.parent().unwrap().join(format!("relax-fast-{}-{}", std::process::id(), crate::pack::nonce())));
        let pool = DesktopPool::open(&dir.0, Mode::On).unwrap();
        let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
        let mut output = std::fs::File::create_new(pool.layout().file(file)).unwrap();
        #[cfg(target_os = "macos")]
        // SAFETY: F_NOCACHE takes a live file descriptor and a boolean integer.
        assert_eq!(unsafe { fcntl(output.as_raw_fd(), 48, 1i32) }, 0);
        output.write_all(&bytes).unwrap();
        output.sync_all().unwrap();
        #[cfg(target_os = "linux")]
        // SAFETY: POSIX_FADV_DONTNEED applies to this test file alone.
        assert_eq!(unsafe { posix_fadvise(output.as_raw_fd(), 0, 0, 4) }, 0);
        drop(output);
        let mut catalog = CatalogModel::default();
        catalog.add(entry.key, PageModel { kind: entry.kind, seal: entry.seal, written: entry.written, file: entry.file,
            file_len: entry.file_len, head_sha256: entry.head_sha256, packs: model.packs.keys().copied().collect() }, None, &model.packs);
        let root = catalog.encode(1).unwrap();
        let tuple = GenTuple { generation: 1, index_id: FileId16([9; 16]), root_len: root.len() as u64, root_sha256: digest(&root) };
        std::fs::write(pool.layout().file(PoolFile { kind: PoolFileKind::Index, id: tuple.index_id }), &root).unwrap();
        std::fs::write(pool.layout().selector(), SelectorV2::new(tuple, None).unwrap().encode().unwrap()).unwrap();
        let lease = pool.pin_generation().unwrap().unwrap();
        let page = MappedAppPage::open_desktop(&pool, &lease, tuple, &seal(1), false, &NeverCancel).unwrap().unwrap();
        let map = page.source.mapped().unwrap();
        // SAFETY: getpagesize has no preconditions.
        let size = unsafe { getpagesize() } as usize;
        assert_eq!(crate::os::mem::page_size() as usize, size);
        // Check the actual writer's section layout for both receiver
        // granules, including the boundary between hot and cold tables.
        for granule in [4096u64, 16384] {
            let mut end = 0;
            for section in [Section::FastLaunch, Section::FastStartupFns, Section::FastDataPlan, Section::FastBindings,
                Section::Packs, Section::FastColdIndex, Section::FastNames, Section::ColdHydration] {
                let row = page.tables.row(section).unwrap();
                assert_eq!(row.offset % granule, 0, "{section:?}");
                assert!(row.offset >= end, "{section:?} shares a VM page");
                end = (row.offset + row.stored_len).next_multiple_of(granule);
            }
        }
        let resident = |section| {
            let r = page.tables.row(section).unwrap();
            let addr = map[r.offset as usize..].as_ptr().cast_mut();
            let len = r.stored_len as usize;
            let mut bits = vec![0u8; len.div_ceil(size)];
            assert_eq!(addr as usize % size, 0);
            // SAFETY: the live read-only map covers the checked row. One
            // writable result byte is reserved for each intersecting page.
            assert_eq!(unsafe { mincore(addr, len, bits.as_mut_ptr()) }, 0);
            bits.iter().filter(|b| **b & 1 != 0).count()
        };
        let cold = [Section::FastColdIndex, Section::FastNames, Section::ColdHydration];
        let before = cold.map(resident);
        check_hot(&page);
        let after = cold.map(resident);
        eprintln!("mincore page_size={size} {cold:?} open={before:?} hot={after:?}");
        assert_eq!(before, [0; 3]);
        assert_eq!(after, [0; 3]);
        assert!(resident(Section::FastBindings) > 0);
        assert_eq!(page.fast_name(0).unwrap(), "run");
        assert!(resident(Section::FastColdIndex) > 0 && resident(Section::FastNames) > 0);
        assert_eq!(page.fast_name(256).unwrap(), "é");
        assert_eq!(page.cold_hydration().unwrap(), b"deferred metadata");
        assert!(resident(Section::ColdHydration) > 0);
        if std::env::var_os("RELAX_JIT_OBS").is_some() {
            let keys: Vec<_> = (0..256).step_by(2).map(d).collect();
            let peak = crate::memstat::peak_start();
            let start = std::time::Instant::now();
            let mut found = 0;
            for _ in 0..4096 {
                for key in &keys {
                    found += usize::from(std::hint::black_box(page.lookup_binding(std::hint::black_box(key)).unwrap()).is_some());
                }
            }
            let elapsed = start.elapsed();
            assert_eq!(found, keys.len() * 4096);
            assert_eq!(crate::memstat::peak_end(peak), 0);
            eprintln!("mapped binding hits={found} keys={} ns/hit={:.2}", keys.len(), elapsed.as_nanos() as f64 / found as f64);
        }
    }

    #[test]
    fn block_reader_authenticates_only_intersecting_catalog_or_page_slices() {
        use std::sync::{Arc, Mutex};
        let raw: Vec<u8> = (0..4096).flat_map(|i| [1u8 + (i / 512) as u8; 8]).collect();
        for (kind, table) in [(BlockFile::Catalog, BlockTable::Refs), (BlockFile::App, BlockTable::Index(Section::Symbols))] {
            let encode = || block_index(kind, 7, &[(table, &raw)], 4096).unwrap();
            let (mut file, hash) = encode();
            assert_eq!(encode(), (file.clone(), hash));
            let head = page_head_len(&file).unwrap();
            let len = file.len() as u64;
            let reads = Arc::new(Mutex::new(Vec::new()));
            let calls = reads.clone();
            file[head] ^= 1;
            let index = BlockIndex::open(kind, FileId16([3; 16]), 7, len, hash, Box::new(move |_, off, out| {
                calls.lock().unwrap().push((off, out.len() as u64));
                out.copy_from_slice(&file[off as usize..][..out.len()]);
                Ok(())
            }), &NeverCancel).unwrap();
            assert_eq!(index.blocks.len(), 8);
            assert_eq!(reads.lock().unwrap().iter().map(|(_, n)| n).sum::<u64>(), head as u64);
            reads.lock().unwrap().clear();
            let b = &index.blocks[6];
            assert!(b.stored_len() < b.raw_len());
            assert_eq!(index.rows(table, b.first + 1, 1, &NeverCancel).unwrap(), vec![7; table.width()]);
            assert_eq!(*reads.lock().unwrap(), [(b.offset(), b.stored_len())]);
            let rows = index.rows(table, b.first - 1, 2, &NeverCancel).unwrap();
            assert_eq!(rows, &raw[6 * 4096 - table.width()..6 * 4096 + table.width()]);
            assert!(index.rows(table, 0, 1, &NeverCancel).is_err());
            assert!(index.rows(table, u64::MAX, 2, &NeverCancel).is_err());
            assert!(index.rows(table, index.count(table), 1, &NeverCancel).is_err());
            assert!(index.rows(table, index.count(table), 0, &NeverCancel).unwrap().is_empty());
        }
    }

    #[test]
    fn catalog_to_cold_body_uses_the_same_pack_as_the_ordinary_image() {
        use crate::cache::pool_pack::{merge_generation, DetachedPack};
        use relax_pool_wire::{index::FunctionEntry, record::{Record, RecordKind}, WireReader};
        let ids = FileIds::seeded(700);
        let mut bodies = Bodies::default();
        for f in 0..8 { bodies.add(f, shared_cert(f, 1), TierRank::O1, 1200); }
        let batch = MergeBatch { functions: bodies.candidates(), apps: vec![install(1, &(0..8).collect::<Vec<_>>(), 1, &[])], data: vec![] };
        let plan = merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &ids).unwrap();
        let proofs = plan.packs.iter().map(|p| (p.entry.pack_id, p.block_entry().unwrap())).collect();
        assert!(block_image(&plan.model, &BTreeMap::new(), 1, ids.next(), 512).is_err());
        let (key, page, entry) = block_image(&plan.model, &proofs, 1, ids.next(), 512).unwrap();
        let mut catalog = CatalogModel::default();
        catalog.add(key, entry, None, &plan.model.packs);
        let (root, hash) = catalog.block_catalog(1, &proofs, 512).unwrap();
        let read = |file: Vec<u8>| -> crate::cache::pool_live::ReadFile {
            Box::new(move |_, off, out| {
                out.copy_from_slice(&file[off as usize..][..out.len()]);
                Ok(())
            })
        };
        let root = BlockIndex::open(BlockFile::Catalog, ids.next(), 1, root.len() as u64, hash, read(root), &NeverCancel).unwrap();
        let page_row = root.rows(BlockTable::Pages, 0, 1, &NeverCancel).unwrap();
        let p = PageEntry::decode(&mut WireReader::new(&page_row)).unwrap();
        assert_eq!((p.key, p.seal), (key, seal_id(&seal(1)).unwrap()));
        let index = BlockIndex::open(BlockFile::App, p.file, p.written, p.file_len, p.head_sha256, read(page), &NeverCancel).unwrap();
        let raw = index.rows(BlockTable::Index(Section::Functions), 7, 1, &NeverCancel).unwrap();
        let f = FunctionEntry::decode(&mut WireReader::new(&raw)).unwrap();
        let raw = index.rows(BlockTable::Index(Section::Packs), 0, 1, &NeverCancel).unwrap();
        let pack = BlockPack::decode(&mut WireReader::new(&raw)).unwrap();
        let file = plan.packs.into_iter().find(|p| p.entry.pack_id == pack.entry.pack_id).unwrap();
        let reader = DetachedPack::open(pack, read(file.bytes), &NeverCancel).unwrap();
        let bytes = reader.record(&f.locator, f.object_id, RecordKind::Fn, &NeverCancel).unwrap();
        assert_eq!(Record::decode(&bytes).unwrap(), Record::Fn(batch.functions[7].record));
    }

    struct Store { pool: MemPool, gate: MutationGate, ids: FileIds }

    impl Store {
        fn paged(seed: u64) -> Store {
            let pool = MemPool::default();
            pool.lock().paged = true;
            Store { pool, gate: MutationGate::new(), ids: FileIds::seeded(seed) }
        }

        fn write<T>(&self, f: impl FnOnce(&Writer<'_>) -> T) -> T { f(&writer(&self.gate, &self.ids, &|| SourceFence::default())) }

        /// App `app` at source `edit` over families `fns`, each compiled at `tier`.
        fn store(&self, app: u32, edit: u32, fns: std::ops::Range<u32>, tier: u32) {
            let mut bodies = Bodies::default();
            for f in fns.clone() { bodies.add(f, shared_cert(f, tier), TierRank::O1, 700); }
            let AppChange::Install { recipe, bindings } = install(app, &fns.collect::<Vec<_>>(), 2, &[]) else { unreachable!() };
            let recipe = RecipeSpec { seal: edited(app, edit), ..recipe };
            let batch = MergeBatch { functions: bodies.candidates(), data: vec![], apps: vec![AppChange::Install { recipe, bindings }] };
            committed(self.write(|w| publish_merge(&self.pool, w, &batch, &mut prove_fixture, &small_goals())).unwrap());
        }

        fn catalog(&self) -> CatalogModel {
            let lease = self.pool.pin_generation().unwrap().unwrap();
            let tuple = lease.selector().current;
            CatalogModel::decode(&Catalog::decode(&read_root(&self.pool, &lease, tuple, &NeverCancel).unwrap(), tuple, &WireSha).unwrap()).unwrap()
        }

        /// The functions a launch of `app` at `edit` finds; None: nothing is stored for it.
        fn launch(&self, app: u32, edit: u32) -> Option<u64> {
            let lease = self.pool.pin_generation().unwrap().unwrap();
            let mut bytes = IndexBytes::default();
            open_app(&self.pool, &lease, lease.selector().current, &edited(app, edit), &mut bytes, &NeverCancel).unwrap().map(|i| i.count(Section::Functions))
        }

        fn sweep(&self) -> crate::cache::pool_gc::GcReport {
            collect(&self.pool, &self.gate, &GcPolicy { sweep: true, measure_dead: true }, &NeverCancel).unwrap()
        }
    }

    fn edited(app: u32, edit: u32) -> AppSeal { AppSeal { source_seal: d(5000 + edit), ..seal(app) } }

    /// The processor's SHA-256 gives what the wire crate's own code gives, at every length around
    /// a block's and a chunk's end.
    #[test]
    fn processor_and_software_sha256_agree() {
        let bytes = code(7, 70_000);
        for len in (0..200).chain([4095, 4096, 16383, 16384, 16385, 65_535, 70_000]) {
            assert_eq!(Ok(digest(&bytes[..len])), index::sha256(&bytes[..len], &NeverCancel), "{len} bytes");
        }
    }

    /// A publication writes its app's page and the catalog, and reads no other app's; a launch
    /// reads its own page.
    #[test]
    fn an_app_costs_its_own_page_whatever_else_is_stored() {
        let s = Store::paged(1);
        for app in 0..20 { s.store(app, 0, 0..6, 1); }
        let before = s.catalog();
        let files: std::collections::HashSet<PoolFile> = s.pool.lock().files.keys().copied().collect();
        // every other app's files are gone: nothing asks for them
        let own: Vec<PoolFile> = {
            let page = &before.apps[&key(3)][0];
            page.packs.iter().map(|id| PoolFile { kind: PoolFileKind::Pack, id: *id }).chain([PoolFile { kind: PoolFileKind::Index, id: page.file }]).collect()
        };
        let root = s.pool.lock().selector.unwrap().current.index_id;
        s.pool.lock().files.retain(|f, _| own.contains(f) || f.id == root);
        assert_eq!((s.launch(3, 0), s.launch(3, 1)), (Some(6), None));
        s.store(3, 1, 0..7, 1);
        let after = s.catalog();
        let new = s.pool.lock().files.keys().filter(|f| !files.contains(f)).count();
        assert_eq!(new, 3, "a pack of the one new function, the page and the catalog");
        assert_eq!((s.launch(3, 1), s.launch(3, 0)), (Some(7), Some(6)), "the source before the edit starts from its own page");
        for app in (0..20).filter(|a| *a != 3) { assert_eq!(after.apps[&key(app)], before.apps[&key(app)]); }
    }

    /// An app keeps the pages of its last sources, newest first, and what only older ones read is
    /// collected; a source stored again is its app's newest.
    #[test]
    fn an_apps_old_pages_go_and_so_do_their_packs() {
        let s = Store::paged(2);
        let last = CatalogModel::HISTORY as u32 + 3;
        for edit in 0..last { s.store(1, edit, edit * 4..edit * 4 + 4, 1); }
        s.store(1, last - 2, (last - 2) * 4..(last - 2) * 4 + 4, 1);
        let pages = s.catalog().apps.remove(&key(1)).unwrap();
        assert_eq!(pages.len(), CatalogModel::HISTORY);
        assert!(pages.windows(2).all(|p| p[0].written > p[1].written));
        assert_eq!(pages[0].seal, seal_id(&edited(1, last - 2)).unwrap());
        committed(s.write(|w| retire_previous(&s.pool, w)).unwrap().unwrap());
        s.sweep();
        let left = |kind| s.pool.lock().files.keys().filter(|f| f.kind == kind).count();
        assert_eq!((left(PoolFileKind::Index), left(PoolFileKind::Pack)), (CatalogModel::HISTORY + 1, CatalogModel::HISTORY));
        assert_eq!((s.launch(1, 0), s.launch(1, last - 1)), (None, Some(4)));
        committed(s.write(|w| retire_app(&s.pool, w, key(1))).unwrap());
        assert!(s.catalog().apps.is_empty() && s.catalog().packs.is_empty());
    }

    #[test]
    fn catalog_retains_a_delta_base_only_until_its_last_reader_leaves() {
        let s = Store::paged(4);
        s.store(1, 0, 0..4, 1);
        s.store(1, 1, 0..3, 1);
        let mut catalog = s.catalog();
        let pages = catalog.apps.get_mut(&key(1)).unwrap();
        let base = pages.pop().unwrap().file;
        let delta = pages[0].file;
        catalog.bases.insert(delta, base);
        catalog.prune();
        let root = catalog.encode(2).unwrap();
        let tuple = GenTuple { generation: 2, index_id: FileId16([9; 16]), root_len: root.len() as u64, root_sha256: digest(&root) };
        let mut read = CatalogModel::decode(&Catalog::decode(&root, tuple, &WireSha).unwrap()).unwrap();
        assert_eq!(read.bases[&delta], base);
        assert!(read.files().any(|file| file.kind == PoolFileKind::Index && file.id == base));
        read.apps.clear();
        read.prune();
        assert_eq!(read.files().count(), 0);
    }

    /// Compaction rewrites the pages that read a mostly dead pack, each where it was.
    #[test]
    fn compaction_keeps_every_pages_place() {
        let s = Store::paged(3);
        s.store(1, 0, 0..40, 1);
        s.store(1, 1, 0..3, 1);
        s.store(2, 0, 0..5, 1);
        for edit in 2..2 + CatalogModel::HISTORY as u32 - 1 { s.store(1, edit, 0..3, 1); }
        let before = s.catalog();
        let policy = CompactPolicy { dead_ratio: (1, 2), goals: small_goals() };
        let (_, report) = committed(s.write(|w| compact_packs(&s.pool, w, &policy)).unwrap().unwrap());
        assert_eq!((report.packs_retired, report.records_written), (1, 3));
        let after = s.catalog();
        let ages = |c: &CatalogModel| c.apps[&key(1)].iter().map(|p| (p.seal, p.written)).collect::<Vec<_>>();
        assert_eq!(ages(&after), ages(&before));
        assert_eq!(after.apps[&key(2)], before.apps[&key(2)]);
        check_closure(&s.pool);
        committed(s.write(|w| retire_previous(&s.pool, w)).unwrap().unwrap());
        assert_eq!(s.sweep().dead_in_pack_bytes, 0);
        assert!(s.write(|w| compact_packs(&s.pool, w, &policy)).unwrap().is_none());
    }

    /// A store of the one-file schema starts a paged build cold, and its next publication drops
    /// it whole: damaged or not, nothing of it is read.
    #[test]
    fn a_one_file_store_is_replaced_whole() {
        for damaged in [false, true] {
            let s = Store::paged(4);
            s.pool.lock().paged = false;
            s.store(1, 0, 0..6, 1);
            s.store(2, 0, 0..6, 1);
            s.pool.lock().paged = true;
            let old = s.pool.lock().selector.unwrap().current;
            assert_eq!(s.launch(9, 0), None);
            if !damaged {
                let lease = s.pool.pin_generation().unwrap().unwrap();
                let newest = [(1, 0), (1, 1), (9, 0)].map(|(app, edit)| newest_image(&s.pool, &lease, old, &edited(app, edit), &NeverCancel).unwrap());
                assert_eq!(newest, [Some(old.index_id), None, None]);
            }
            if damaged {
                let root = PoolFile { kind: PoolFileKind::Index, id: old.index_id };
                let mut st = s.pool.lock();
                let MemFile::Bytes(b) = &st.files[&root] else { unreachable!() };
                let mut b = b.to_vec();
                b[200] ^= 1;
                st.files.insert(root, MemFile::Bytes(std::sync::Arc::new(b)));
            }
            s.store(1, 0, 0..4, 1);
            let now = s.pool.lock().selector.unwrap();
            assert_eq!((now.current.generation, now.previous), (old.generation + 1, None));
            assert_eq!(s.catalog().apps.len(), 1);
            s.sweep();
            assert_eq!(s.pool.lock().files.len(), 3, "a catalog, a page and a pack");
            assert_eq!((s.launch(1, 0), s.launch(2, 0)), (Some(4), None));
        }
    }

    /// Two apps of one import share what both name, and each page lists its own data alone.
    #[test]
    fn apps_of_one_batch_share_their_records() {
        let s = Store::paged(5);
        let mut bodies = Bodies::default();
        for f in 0..6 { bodies.add(f, shared_cert(f, 1), TierRank::O1, 700); }
        let bytes = [3u8; 64];
        let data: Vec<_> = (0..3).map(|n| crate::cache::pool_pack::DataCandidate {
            record: data_record(d(900 + n), relax_pool_wire::record::DataKind::Rodata, &bytes), static_item: false }).collect();
        let batch = MergeBatch { functions: bodies.candidates(), data, apps: vec![install(1, &[0, 1, 2, 3], 2, &[d(900), d(901)]), install(2, &[2, 3, 4, 5], 2, &[d(901), d(902)])] };
        let proofs = Cell::new(0);
        let (_, report) = committed(s.write(|w| publish_merge(&s.pool, w, &batch, &mut |a, f| { proofs.set(proofs.get() + 1); prove_fixture(a, f) }, &small_goals())).unwrap());
        assert_eq!((report.apps_installed, report.records_written), (2, 9));
        let (_, all) = check_closure(&s.pool);
        assert_eq!((all.functions.len(), all.data.len(), all.apps.len()), (6, 3, 2));
        let c = s.catalog();
        let lease = s.pool.pin_generation().unwrap().unwrap();
        for (app, ids) in [(1, [d(900), d(901)]), (2, [d(901), d(902)])] {
            let page = OpenPage::read(&s.pool, &lease, &c.apps[&key(app)][0].entry(key(app)), &NeverCancel).unwrap();
            let index = page.index().unwrap();
            assert_eq!(index.count(Section::Data), 2);
            for id in ids { index.data_number(id).unwrap(); }
        }
    }
}

use relax_pool_wire::{blocks::VerifiedBlocks, image::{self, ImageSection, ImageHead, ImageLaunch, ColdDigest, ColdMeta}, proofs};

/// An immutable image pin. Decoded blocks are shared by all readers of the same
/// generation. A failed authentication never exposes a partially decoded row.
// Count even a second access to an already verified mapping in launch tests.
#[cfg(test)]
pub(crate) struct ImageBlocks(VerifiedBlocks<'static>, std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl std::ops::Deref for ImageBlocks {
    type Target = VerifiedBlocks<'static>;

    fn deref(&self) -> &Self::Target {
        self.1.fetch_add(1, Ordering::Relaxed);
        &self.0
    }
}

#[cfg(not(test))]
type ImageBlocks = VerifiedBlocks<'static>;

type DecodedBlocks = Vec<OnceLock<Result<Box<[u8]>, WireError>>>;

/// A compressed section and the blocks of it decoded so far.
struct ImageStream {
    blocks: ImageBlocks,
    decoded: RwLock<Arc<DecodedBlocks>>,
}

impl ImageStream {
    fn new(blocks: ImageBlocks, count: usize) -> Self {
        Self { blocks, decoded: RwLock::new(Self::empty(count)) }
    }

    fn empty(count: usize) -> Arc<DecodedBlocks> { Arc::new((0..count).map(|_| OnceLock::new()).collect()) }

    /// One reader's hold on the decoded blocks, across a release.
    fn view(&self) -> StreamView<'_> {
        StreamView { blocks: &self.blocks, decoded: self.decoded.read().unwrap_or_else(|e| e.into_inner()).clone() }
    }

    /// Drop the decoded blocks. The next reader of one decodes it from the mapping again.
    fn release(&self) {
        let mut decoded = self.decoded.write().unwrap_or_else(|e| e.into_inner());
        let empty = Self::empty(decoded.len());
        let old = std::mem::replace(&mut *decoded, empty);
        drop(decoded);
        drop(old);
    }

    #[cfg(test)]
    fn decoded_bytes(&self) -> usize {
        self.view().decoded.iter().filter_map(|b| b.get()?.as_ref().ok()).map(|b| b.len()).sum()
    }
}

struct StreamView<'a> {
    blocks: &'a ImageBlocks,
    decoded: Arc<DecodedBlocks>,
}

impl StreamView<'_> {
    fn block(&self, i: u32) -> Result<&[u8], WireError> {
        self.decoded.get(i as usize).ok_or(invalid("image block"))?.get_or_init(|| {
            let table = self.blocks.table(&WireSha)?;
            let mut buf = vec![0; table.head.raw_of(i)? as usize];
            self.blocks.decode(i as usize, &mut buf, &WireSha)?;
            Ok(buf.into_boxed_slice())
        }).as_deref().map_err(|e| *e)
    }

    fn span(&self, off: u64, len: u32) -> Result<std::borrow::Cow<'_, [u8]>, WireError> {
        let table = self.blocks.table(&WireSha)?;
        let range = table.blocks_of(off, u64::from(len))?;
        let size = u64::from(table.head.block_raw);
        if range.len() == 1 {
            let at = (off % size) as usize;
            return Ok(std::borrow::Cow::Borrowed(&self.block(range.start)?[at..at + len as usize]));
        }
        let mut bytes = Vec::new();
        for i in range {
            let block = self.block(i)?;
            let at = off.saturating_sub(u64::from(i) * size) as usize;
            let n = (block.len() - at).min(len as usize - bytes.len());
            bytes.extend_from_slice(&block[at..at + n]);
        }
        Ok(std::borrow::Cow::Owned(bytes))
    }
}

// An authenticated projection of compulsory roots in the compiler's boot
// declarations. Code always comes from a pack. Later reads of the cold
// tables must agree with the corresponding launch inputs.
const ROOTS: &[u8] = b"RELAX-ROOTS-1\0";

#[derive(Default)]
struct RootPlan {
    rows: BTreeMap<u32, RootRow>,
    symbols: BTreeMap<u32, Digest32>,
    descriptors: BTreeMap<Digest32, Vec<u8>>,
    files: BTreeMap<Digest32, Vec<u8>>,
}

struct RootRow {
    slot: image::Slot,
    name: Vec<u8>,
    proof: Vec<u8>,
}

impl RootPlan {
    fn encode(&self) -> Result<Vec<u8>, WireError> {
        use relax_pool_wire::WireWriter;
        let mut bytes = ROOTS.to_vec();
        let count = |n| u32::try_from(n).map_err(|_| invalid("root plan length"));
        bytes.put_u32(count(self.rows.len())?)?;
        for (&id, root) in &self.rows {
            bytes.put_u32(id)?;
            root.slot.digest.encode(&mut bytes)?;
            ColdMeta::encode_block(&[root.slot.meta], &mut bytes)?;
            bytes.put(&root.name)?;
            bytes.put_u32(count(root.proof.len())?)?;
            bytes.put(&root.proof)?;
        }
        bytes.put_u32(count(self.symbols.len())?)?;
        for (&id, sym) in &self.symbols {
            bytes.put_u32(id)?;
            bytes.put(&sym.0)?;
        }
        for table in [&self.descriptors, &self.files] {
            bytes.put_u32(count(table.len())?)?;
            for (key, payload) in table {
                bytes.put(&key.0)?;
                bytes.put_u32(count(payload.len())?)?;
                bytes.put(payload)?;
            }
        }
        Ok(bytes)
    }

    fn decode(key: Digest32, bytes: &[u8], count: u32) -> Result<Self, WireError> {
        if digest(bytes) != key { return Err(invalid("root declaration digest")); }
        let mut r = relax_pool_wire::WireReader::new(&bytes[ROOTS.len()..]);
        let mut plan = Self::default();
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let digest = ColdDigest::decode(r.take(ColdDigest::LEN)?)?;
            let meta = image::MetaBlock::new(r.take(ColdMeta::LEN)?)?.row(0)?;
            let slot = image::Slot { digest, meta };
            let name = r.take(meta.name_len as usize)?.to_vec();
            let n = r.u32()?;
            let proof = r.take(n as usize)?.to_vec();
            if id >= count || meta.placed() == proof.is_empty()
                || plan.rows.insert(id, RootRow { slot, name, proof }).is_some() {
                return Err(invalid("root row"));
            }
        }
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let sym = Digest32(r.array()?);
            if id >= count || sym.is_zero() || plan.rows.contains_key(&id) || plan.symbols.insert(id, sym).is_some() {
                return Err(invalid("root dependency"));
            }
        }
        for table in [&mut plan.descriptors, &mut plan.files] {
            for _ in 0..r.u32()? {
                let key = Digest32(r.array()?);
                let len = r.u32()?;
                if key.is_zero() || table.insert(key, r.take(len as usize)?.to_vec()).is_some() {
                    return Err(invalid("root descriptor"));
                }
            }
        }
        r.finish()?;
        Ok(plan)
    }
}

pub(super) fn root_declaration(slots: &[image::Slot], roots: &[u32], ctors: &[u32], names: &[u8],
    certs: &[proofs::ProofCert<'_>], batch: &super::pool_pack::MergeBatch<'_>,
    descriptors: &BTreeMap<Digest32, super::pool_data::PoolSymDesc>, targets: &[(Digest32, FastTarget)], payload: &[u8],
    resolve: impl Fn(&Digest32) -> Option<u32>) -> Result<Vec<u8>, WireError> {
    use super::{pool_cert::{CertRecord, Subject}, pool_data::PoolSymDesc as Desc};
    let mut ids: std::collections::BTreeSet<_> = roots.iter().chain(ctors).copied().collect();
    for (i, slot) in slots.iter().enumerate() {
        if slot.meta.alias_target != u32::MAX {
            ids.insert(i as u32);
            ids.insert(slot.meta.alias_target);
        }
    }
    let mut plan = RootPlan::default();
    for desc in descriptors.values() {
        if let Desc::Site { file, .. } = desc { plan.files.entry(*file).or_default(); }
    }
    let mut keys = std::collections::BTreeSet::new();
    let mut families = std::collections::BTreeSet::new();
    let mut proofs = certs.iter();
    for (i, &slot) in slots.iter().enumerate() {
        let m = slot.meta;
        let canonical = if !m.placed() { &[][..] } else {
            let cert = proofs.next().filter(|c| c.owner == slot.digest.sym).ok_or(invalid("root proof order"))?;
            cert.canonical
        };
        if !ids.contains(&(i as u32)) { continue; }
        if m.placed() {
            families.insert((slot.digest.family, slot.digest.cert_digest));
            let proof = CertRecord::open(canonical, &slot.digest.cert_digest).map_err(|_| invalid("root proof"))?;
            for read in proof.reads() {
                if let Subject::Code(s) | Subject::InlineOnly(s) = read.subject { keys.insert(s); }
            }
        }
        let name = names.get(m.name_off as usize..).and_then(|b| b.get(..m.name_len as usize)).ok_or(invalid("root name"))?;
        plan.rows.insert(i as u32, RootRow { slot, name: name.into(), proof: canonical.into() });
    }
    for f in &batch.functions {
        let r = &f.record;
        if !families.contains(&(r.fn_code_key, r.cert_digest)) { continue; }
        for key in r.syms.iter() {
            if key == relax_pool_wire::record::SELF_SYM { continue; }
            let Some(desc) = descriptors.get(&key) else { keys.insert(key); continue };
            match desc {
                Desc::ThreadLocal(_) | Desc::Foreign(_) | Desc::Missing(_) | Desc::Provided { .. } | Desc::Rt { .. } => continue,
                Desc::Thunk(s) | Desc::TierRec { slot: s, .. } => { keys.insert(*s); }
                Desc::Site { file, .. } => {
                    if let Ok(i) = targets.binary_search_by_key(file, |v| v.0) {
                        let t = targets[i].1;
                        if t.tag != fast::FastTag::TlsSpec || t.a == 0 { return Err(invalid("root file")); }
                        let path = payload.get(t.b as usize..).and_then(|b| b.get(..t.a as usize)).ok_or(invalid("root path"))?;
                        plan.files.insert(*file, path.into());
                    }
                }
                _ => {}
            }
            if !plan.descriptors.contains_key(&key) { desc.encode(plan.descriptors.entry(key).or_default())?; }
        }
    }
    for sym in keys {
        if let Some(id) = resolve(&sym).filter(|id| !ids.contains(id)) { plan.symbols.insert(id, sym); }
    }
    plan.encode()
}

pub(super) fn remap_root_declaration(tag: u16, key: Digest32, bytes: &[u8], slot: impl Fn(u32) -> Result<u32, WireError>,
    row: impl Fn(u32) -> Result<(u32, u32, u32, u64, u64, u32, u64), WireError>)
    -> Result<Option<(Digest32, Vec<u8>)>, WireError> {
    if tag != image::FastBootPlan::DEF || !bytes.starts_with(ROOTS) { return Ok(None); }
    let mut plan = RootPlan::decode(key, bytes, u32::MAX)?;
    for (old, mut root) in std::mem::take(&mut plan.rows) {
        let m = &mut root.slot.meta;
        let (pack, frame, off, len, proof, size, name) = row(old)?;
        if m.record_len() != len { return Err(invalid("root object length")); }
        if m.alias_target != u32::MAX { m.alias_target = slot(m.alias_target)?; }
        if len != 0 { (m.pack_idx, m.frame_id, m.raw_off, m.proof_off, m.proof_len) = (pack, frame, off, proof, size); }
        m.name_off = name;
        if plan.rows.insert(slot(old)?, root).is_some() { return Err(invalid("root slot collision")); }
    }
    for (id, sym) in std::mem::take(&mut plan.symbols) {
        if plan.symbols.insert(slot(id)?, sym).is_some() { return Err(invalid("root dependency collision")); }
    }
    let out = plan.encode()?;
    Ok(Some((digest(&out), out)))
}

/// Decode the eager plan once. Reopening its framing in each launch phase
/// would walk the complete startup order once per phase.
pub(crate) struct ImageBoot {
    roots: RootPlan,
    resident: BTreeMap<Digest32, u32>,
    pub aliases: Box<[image::Alias]>,
    pub symbol_count: u32,
    pub traits: Arc<[u8]>,
    pub startup: Vec<u32>,
    pub order: Vec<u32>,
    pub statics: Box<[Digest32]>,
    pub declarations: Vec<(u16, Digest32, Box<[u8]>)>,
    pub imports: Vec<(Digest32, Box<[u8]>)>,
    pub vtables: Vec<(Digest32, String, Vec<u32>)>,
}

impl ImageBoot {
    fn decode(bytes: &[u8], count: u32) -> Result<Self, WireError> {
        let plan = image::FastBootPlan::decode(bytes, count)?;
        let mut declarations = Vec::with_capacity(plan.declarations().len());
        let mut roots = None;
        for row in plan.declarations() {
            let (tag, id, bytes) = row?;
            if tag == image::FastBootPlan::DEF && bytes.starts_with(ROOTS) {
                if roots.is_some() { return Err(invalid("duplicate root declaration")); }
                roots = Some(RootPlan::decode(id, bytes, count)?);
                continue;
            }
            declarations.push((tag, id, bytes.into()));
        }
        let mut imports = Vec::with_capacity(plan.imports().len());
        for row in plan.imports() {
            let (id, bytes) = row?;
            imports.push((id, bytes.into()));
        }
        let mut vtables = Vec::with_capacity(plan.vtables().len());
        for row in plan.vtables() {
            let (id, name, makers) = row?;
            vtables.push((id, name.to_owned(), makers.iter().collect::<Result<_, _>>()?));
        }
        let roots = roots.unwrap_or_default();
        let mut resident = BTreeMap::new();
        for (&slot, row) in &roots.rows {
            if resident.insert(row.slot.digest.sym, slot).is_some() { return Err(invalid("duplicate root symbol")); }
        }
        for (&slot, &sym) in &roots.symbols {
            if sym.is_zero() || resident.insert(sym, slot).is_some() { return Err(invalid("duplicate root dependency")); }
        }
        Ok(Self { roots, resident, symbol_count: plan.symbol_count, traits: plan.traits.into(), declarations, imports, vtables,
            aliases: plan.aliases.iter().collect::<Result<_, _>>()?, startup: plan.startup.iter().collect::<Result<_, _>>()?,
            order: plan.order.iter().collect::<Result<_, _>>()?, statics: plan.statics.iter().collect::<Result<_, _>>()? })
    }
}

pub(crate) struct StartupWinner {
    pub row: FastColdRow,
    pub name: Arc<str>,
    pub stamp: usize,
}

/// Workers authenticate and decode disjoint rows. Each starts with the
/// preceding identity so an out-of-order pair cannot hide at a boundary.
fn decode_data_map(map: &VerifiedBlocks<'_>, workers: usize, cancel: &(dyn Cancel + Sync))
    -> Result<Box<[image::FastDataMap]>, PoolOpError> {
    use image::FastDataMap;
    let len = map.stored_len();
    if len % FastDataMap::LEN != 0 { return Err(invalid("data map length").into()); }
    let n = len / FastDataMap::LEN;
    let block = (relax_pool_wire::blocks::STREAM_BLOCK as usize).div_ceil(FastDataMap::LEN);
    let per = n.div_ceil(workers.max(1)).max(block);
    let mut data = Vec::with_capacity(n);
    crate::pool::scope(|scope| -> Result<(), PoolOpError> {
        let mut jobs = Vec::new();
        let mut at = 0;
        for out in data.spare_capacity_mut()[..n].chunks_mut(per) {
            if cancel.cancelled() { return Err(PoolError::Cancelled.into()); }
            let end = at + out.len() * FastDataMap::LEN;
            // Authenticate on the decoding worker too. Include the preceding
            // row so each chunk can check its lower bound independently.
            let mut fill = move || -> Result<(), PoolOpError> {
                let prev = usize::from(at != 0);
                let rows = FastRows::<FastDataMap>::decode(map.range(at - prev * FastDataMap::LEN..end, &WireSha)?)?;
                let mut last = if prev == 0 { Digest32::ZERO } else { rows.get(0)?.data_id };
                for (i, dst) in out.iter_mut().enumerate() {
                    if cancel.cancelled() { return Err(PoolError::Cancelled.into()); }
                    let row = rows.get(i + prev)?;
                    if row.data_id <= last { return Err(invalid("image data order").into()); }
                    last = row.data_id;
                    dst.write(row);
                }
                Ok(())
            };
            if end < len { jobs.push(scope.spawn(fill)); } else { fill()?; }
            at = end;
        }
        for job in jobs { job.join().map_err(|_| invalid("data map worker"))??; }
        Ok(())
    })?;
    // SAFETY: every one of the n spare slots was written by its chunk
    // before all workers joined successfully. Errors leave the length zero.
    unsafe { data.set_len(n); }
    Ok(data.into_boxed_slice())
}

struct ImagePrefetch {
    workers: usize,
    cancel: Arc<AtomicBool>,
    map_ready: OnceLock<Result<(), PoolOpError>>,
}

/// A published page's columns, each block checked on its first read.
pub(crate) struct Columns {
    map: Arc<dyn MappedBytes>,
    pub head: ImageHead,
    pub dict: VerifiedBlocks<'static>,
    pub data: VerifiedBlocks<'static>,
    pub data_map: ImageBlocks,
    data_rows: OnceLock<Box<[image::FastDataMap]>>,
    pub descriptors: ImageBlocks,
    desc_pool: ImageStream,
    digests: ImageBlocks,
    lookup: ImageBlocks,
    meta: ImageBlocks,
    rows: Vec<OnceLock<Result<Box<[ColdMeta]>, WireError>>>,
    names: ImageStream,
    proofs: ImageStream,
    common: [Digest32; 5],
}

/// Where an app's functions, data and names are.
enum Store {
    Columns(Box<Columns>),
    Archive(Box<super::pool_app::ArchiveApp>),
}

/// One app of a generation or of a release archive, opened for a launch.
pub(crate) struct MappedImage {
    store: Store,
    linking_roots: std::sync::atomic::AtomicBool,
    launch: Box<[u8]>,
    pub boot: ImageBoot,
    pub packs: Vec<BlockPack>,
    complete_o3: bool,
    pub(crate) startup: Box<[OnceLock<StartupWinner>]>,
    prefetch: OnceLock<ImagePrefetch>,
    data_prefaulted: OnceLock<()>,
    startup_hash: OnceLock<Digest32>,
    startup_symbols: OnceLock<HashMap<Digest32, u32>>,
    certs: Box<[OnceLock<super::pool_cert::ProofGroup>]>,
    #[cfg(test)]
    pub(crate) certificate_reads: std::sync::atomic::AtomicUsize,
}

impl Columns {
    fn prefault(&self, section: ImageSection) {
        let r = self.head.range(section);
        MappedImage::prefault_range(&self.map.as_ref().as_ref()[r.start as usize..r.end as usize]);
    }
}

impl MappedImage {
    /// The columns of a page. A release archive has none.
    pub(crate) fn columns(&self) -> Result<&Columns, WireError> {
        if let Store::Columns(c) = &self.store { Ok(c) } else { Err(invalid("columns of a release archive")) }
    }

    pub(crate) fn archive(&self) -> Option<&super::pool_app::ArchiveApp> {
        if let Store::Archive(app) = &self.store { Some(app) } else { None }
    }

    pub(crate) fn total_syms(&self) -> u32 {
        match &self.store { Store::Columns(c) => c.head.total_syms(), Store::Archive(app) => app.count() }
    }

    /// Whether each body below O3 is its walk's deliberate cold decision.
    pub(crate) fn complete_o3(&self) -> bool { self.complete_o3 }

    /// Whether the startup bodies are the first slots, linked from operands instead of symbols.
    pub(crate) fn sealed(&self) -> bool { !self.startup.is_empty() || self.archive().is_some() }

    /// The app of `file` that `seal` names, None if it holds no such app. Its objects are laid out
    /// and its boot plan is decoded: every later read is of one function.
    pub(crate) fn from_archive(file: &Arc<super::pool_app::ReleaseArchive>, seal: &AppSeal, inputs: Digest32, workers: usize)
        -> Result<Option<Self>, PoolOpError> {
        let Some((app, plan)) = super::pool_app::ArchiveApp::open(file, seal, inputs, workers)? else { return Ok(None) };
        let boot = ImageBoot { roots: RootPlan { files: plan.files.into_iter().collect(), ..RootPlan::default() }, resident: BTreeMap::new(),
            aliases: plan.aliases.into(), symbol_count: plan.symbol_count, traits: plan.traits.into(), startup: Vec::new(), order: plan.order,
            statics: plan.statics.into(), declarations: plan.declarations, imports: plan.imports, vtables: plan.vtables };
        let image = Self { launch: plan.launch, boot, packs: Vec::new(), complete_o3: plan.complete_o3, linking_roots: Default::default(),
            startup: (0..app.startup()).map(|_| OnceLock::new()).collect(), prefetch: OnceLock::new(), data_prefaulted: OnceLock::new(), startup_hash: OnceLock::new(), startup_symbols: OnceLock::new(),
            certs: Box::default(),
            #[cfg(test)]
            certificate_reads: Default::default(),
            store: Store::Archive(Box::new(app)) };
        #[cfg(test)]
        assert!(std::ptr::eq(image.prepared_data_rows().unwrap(), image.archive().unwrap().data_rows()));
        Ok(Some(image))
    }

    /// Keep a single forward readahead stream before workers split a mapped section.
    pub(crate) fn prefault_range(bytes: &[u8]) {
        if bytes.is_empty() { return; }
        #[cfg(feature = "makepados")]
        {
            for page in bytes.chunks(crate::os::mem::page_size() as usize) { std::hint::black_box(page[0]); }
            std::hint::black_box(bytes[bytes.len() - 1]);
        }
        #[cfg(all(unix, not(feature = "makepados")))]
        {
            unsafe extern "C" { fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32; }
            const MADV_WILLNEED: i32 = 3;
            let ptr = bytes.as_ptr();
            let offset = ptr.addr() % crate::os::mem::page_size() as usize;
            // SAFETY: this read-only hint covers the VM pages intersecting the pinned slice.
            unsafe { madvise(ptr.wrapping_sub(offset).cast_mut(), bytes.len() + offset, MADV_WILLNEED); }
        }
    }

    /// Only the slab writers need the whole first section. Import setup
    /// and sparse placement lookups never wait on the full data map.
    pub(crate) fn prefault_data(&self) {
        if let Some(app) = self.archive() {
            self.data_prefaulted.get_or_init(|| app.prefault_data());
            return;
        }
        if !self.startup.is_empty() {
            if let Ok(c) = self.columns() { self.data_prefaulted.get_or_init(|| c.prefault(ImageSection::FastDataImage)); }
        }
    }

    pub(crate) fn open(map: &Arc<dyn MappedBytes>, entry: &PageEntry) -> Result<Self, WireError> {
        Self::open_verified(map, entry, None)
    }

    /// The repacker already decoded this pinned page's authenticated plan
    /// in verify_image. A fresh launch always decodes from the mapping.
    pub(super) fn open_verified(map: &Arc<dyn MappedBytes>, entry: &PageEntry, plan_bytes: Option<&[u8]>) -> Result<Self, WireError> {
        use ImageSection::*;
        let bytes = map.as_ref().as_ref();
        if bytes.len() as u64 != entry.file_len { return Err(invalid("image file length")); }
        let head = ImageHead::open(bytes, entry, &WireSha)?;
        let range = |section| {
            let r = head.range(section);
            r.start as usize..r.end as usize
        };
        let eager = |section| {
            let data = &bytes[range(section)];
            if digest(data) != head.row(section).sha256 { return Err(WireError::CorruptBlock); }
            Ok(data)
        };
        let launch = &bytes[range(FastLaunch)];
        let l = checked_launch(&head, entry, launch)?;
        let entries = eager(Packs)?.chunks_exact(PackEntry::LEN);
        let mut packs = Vec::with_capacity(entries.len());
        for (i, row) in entries.enumerate() {
            let entry = PackEntry::decode(&mut relax_pool_wire::WireReader::new(row))?;
            if entry.pack_flags != 0 && (i != 0 || l.head.startup_slot_count == 0) { return Err(invalid("startup pack ordinal")); }
            packs.push(BlockPack { entry, head_sha256: l.pack_heads.get(i)? });
        }
        // A baked cohort has its own authenticated placement table. Defer
        // reading it until the data slabs and their map are in memory.
        if l.head.startup_slot_count == 0 {
            for item in FastRows::<FastStartupFn>::decode(eager(FastStartupFns)?)?.iter() {
                let item = item?;
                if item.slot_id >= head.total_syms() || item.pack_idx as usize >= packs.len()
                    || item.exec_off.checked_add(u64::from(item.code_len) + u64::from(item.unwind_len)).is_none_or(|end| end > l.head.exec_len) {
                    return Err(invalid("image startup placement"));
                }
            }
        } else if head.row(FastStartupFns).count != u64::from(l.head.startup_slot_count) {
            return Err(invalid("startup count"));
        }
        let prefix = if packs.first().is_some_and(|p| p.entry.pack_flags == PackEntry::STARTUP) {
            l.head.startup_slot_count
        } else { 0 };
        let startup = move || {
            let _kept = crate::zone_alloc::kept();
            (0..prefix).map(|_| OnceLock::new()).collect::<Box<[_]>>()
        };
        let decode = || {
            let plan = eager(FastBootPlan)?;
            if relax_pool_wire::blocks::BlockHead::decode(plan)?.block_raw != relax_pool_wire::blocks::STREAM_BLOCK {
                return Err(invalid("boot block size"));
            }
            let raw;
            let boot = match plan_bytes {
                Some(bytes) => bytes,
                None => {
                    raw = relax_pool_wire::blocks::decode_blocks(plan)?;
                    &raw
                }
            };
            ImageBoot::decode(boot, head.total_syms())
        };
        // The authenticated launch bounds the winner table independently
        // of the boot plan. Fault in its pages alongside the sequential read.
        let (boot, startup) = if prefix != 0 && plan_bytes.is_none() && crate::cache::image_workers() > 1 {
            crate::pool::scope(|scope| {
                let cells = scope.spawn(startup);
                Ok::<_, WireError>((decode()?, cells.join().map_err(|_| invalid("startup table worker"))?))
            })?
        } else { (decode()?, startup()) };
        let lazy = |s: ImageSection| VerifiedBlocks::mapped(map.clone(), range(s), l.hashes(s).ok_or(invalid("section hashes"))?, s.block_raw());
        let cold = |s| {
            let blocks = lazy(s)?;
            #[cfg(test)]
            let blocks = ImageBlocks(blocks, Default::default());
            Ok::<_, WireError>(blocks)
        };
        let stream = |s| {
            let blocks = cold(s)?;
            let n = l.hashes(s).ok_or(invalid("stream hashes"))?.len() - 1;
            Ok::<_, WireError>(ImageStream::new(blocks, n))
        };
        let n = head.total_syms().div_ceil(image::META_ROWS);
        if l.meta_hashes.len() != n as usize + 1 { return Err(invalid("meta blocks")); }
        let complete_o3 = head.optional & image::OPT_BASELINE_O3_COMPLETE != 0;
        let columns = Columns { map: map.clone(), head, dict: lazy(FastDict)?, data: lazy(FastDataImage)?,
            data_map: cold(FastDataMap)?, data_rows: OnceLock::new(), descriptors: cold(FastDescLookup)?, desc_pool: stream(FastDescPool)?,
            digests: cold(FastColdDigests)?, lookup: cold(FastSlotLookup)?, meta: cold(FastColdMeta)?,
            rows: (0..n).map(|_| OnceLock::new()).collect(), names: stream(FastNames)?, proofs: stream(FastProofs)?,
            common: proofs::common_contexts(&WireSha) };
        Ok(Self { store: Store::Columns(Box::new(columns)), linking_roots: Default::default(), launch: launch.into(), boot, packs, complete_o3,
            startup, prefetch: OnceLock::new(), data_prefaulted: OnceLock::new(), startup_symbols: OnceLock::new(),
            certs: (0..n).map(|_| OnceLock::new()).collect(), startup_hash: OnceLock::new(),
            #[cfg(test)]
            certificate_reads: Default::default() })
    }

    pub(crate) fn launch(&self) -> Result<ImageLaunch<'_>, WireError> { ImageLaunch::decode(&self.launch) }

    pub(crate) fn linking_roots(&self, active: bool) {
        self.linking_roots.store(active, Ordering::Release);
    }

    /// Archive placement already owns these rows. A page publishes them after prefetch.
    pub(crate) fn prepared_data_rows(&self) -> Option<&[image::FastDataMap]> {
        match &self.store {
            Store::Columns(c) => c.data_rows.get().map(Box::as_ref),
            Store::Archive(app) => Some(app.data_rows()),
        }
    }

    /// Where the image has every object, for a launch that places them itself. Only the launch of a
    /// sealed page has read a page's rows ahead: any other reads them here.
    pub(crate) fn data_rows(&self, workers: usize) -> Result<&[image::FastDataMap], PoolOpError> {
        if self.archive().is_none() {
            self.begin_prefetch(workers, Arc::default());
            self.prepare_data_map()?;
        }
        self.prepared_data_rows().ok_or(invalid("image data rows").into())
    }

    pub(crate) fn data_head(&self) -> Result<image::DataHead, WireError> { Ok(super::pool_data::DataSlabs::of(self)?.head) }

    /// Hands `put` the final bytes of the objects `rows`, for a launch whose slabs hold the others.
    /// `at` is where that launch has an object. One that starts as zeros has no bytes.
    pub(crate) fn fill_rows(&self, rows: &[u32], at: impl Fn(u32) -> Option<u64>, callable: impl Fn(u32) -> u64, imports: &[u64],
        mut put: impl FnMut(u32, &[u8])) -> Result<(), WireError> {
        use image::FastDataReloc;
        if let Store::Archive(app) = &self.store { return app.fill_rows(rows, at, callable, imports, put); }
        if rows.is_empty() { return Ok(()); }
        // (its blocks are checked as they are read)
        let objects = super::pool_data::ImageObjects::read(self)?;
        let mut bytes = Vec::new();
        for &row in rows {
            let m = objects.rows.get(row as usize).ok_or(invalid("object row"))?;
            let Some(init) = objects.init(m)? else { continue };
            bytes.clear();
            bytes.extend_from_slice(init);
            for p in objects.patches(m) {
                let to = match p.target_kind {
                    FastDataReloc::RO | FastDataReloc::RW => {
                        let to = objects.at(p.target_kind, p.target_idx)?;
                        let i = objects.rows.binary_search_by_key(&to.data_id, |m| m.data_id).map_err(|_| invalid("image data order"))?;
                        at(i as u32).filter(|&v| v != 0).and_then(|v| v.checked_add(u64::from(p.target_idx - to.offset)))
                    }
                    FastDataReloc::SLOT if p.target_idx < self.total_syms() => Some(callable(p.target_idx)),
                    FastDataReloc::IMPORT => imports.get(p.target_idx as usize).copied(),
                    _ => None,
                }.filter(|&v| v != 0).ok_or(invalid("data address"))?;
                let off = (p.dst_off - m.offset) as usize;
                bytes.get_mut(off..off + 8).ok_or(invalid("data pointer extent"))?.copy_from_slice(&to.to_le_bytes());
            }
            put(row, &bytes);
        }
        Ok(())
    }

    /// Row `i` of the app's objects, which are ascending by identity.
    pub(crate) fn data_row(&self, i: usize) -> Result<image::FastDataMap, WireError> {
        match self.prepared_data_rows() {
            Some(rows) => rows.get(i).copied().ok_or(invalid("image data index")),
            None => super::pool_data::data_map_row(&self.columns()?.data_map, i),
        }
    }

    fn resident(&self, sym: &Digest32) -> Option<&RootRow> {
        self.boot.roots.rows.get(self.boot.resident.get(sym)?)
    }

    pub(crate) fn digest(&self, slot: u32) -> Result<ColdDigest, WireError> {
        let c = match &self.store { Store::Columns(c) => c, Store::Archive(app) => return app.digest(slot) };
        if slot >= c.head.total_syms() { return Err(invalid("image slot")); }
        let root = self.boot.roots.rows.get(&slot);
        if self.linking_roots.load(Ordering::Acquire) {
            if let Some(root) = root { return Ok(root.slot.digest); }
        }
        let at = slot as usize * ColdDigest::LEN;
        let d = ColdDigest::decode(c.digests.range(at..at + ColdDigest::LEN, &WireSha)?)?;
        if root.is_some_and(|r| r.slot.digest != d) || self.boot.roots.symbols.get(&slot).is_some_and(|s| *s != d.sym)
            || self.boot.resident.get(&d.sym).is_some_and(|&id| id != slot) {
            return Err(invalid("root digest mismatch"));
        }
        Ok(d)
    }

    pub(crate) fn slot(&self, sym: &Digest32) -> Result<Option<u32>, WireError> {
        let c = match &self.store { Store::Columns(c) => c, Store::Archive(app) => return app.slot(sym) };
        // The authenticated boot declaration also includes the referenced
        // slots of root functions. Cold lookups still check the index.
        if self.linking_roots.load(Ordering::Acquire) {
            if let Some(&slot) = self.boot.resident.get(sym) { return Ok(Some(slot)); }
        }
        c.lookup.slot(sym, c.head.total_syms(), &WireSha, |i| {
            if self.linking_roots.load(Ordering::Acquire) {
                if let Some(&s) = self.boot.roots.symbols.get(&i) { return Ok(s); }
            }
            Ok(self.digest(i)?.sym)
        })
    }

    /// The slots of an app's kept startup cohort are named beside it: an archive takes the names
    /// that fit its keys instead of deriving them. False: `sym` is not the symbol of `slot`.
    pub(crate) fn learn(&self, slot: u32, sym: &Digest32) -> bool {
        self.archive().is_none_or(|app| app.learn(slot, sym).unwrap_or(false))
    }

    /// `slot` for a kept cohort's symbol (`learn`).
    pub(crate) fn slot_learned(&self, sym: &Digest32) -> Option<u32> {
        match self.archive() { Some(app) => app.slot_learned(sym), None => self.slot(sym) }.ok()?
    }

    /// The slot's row. A shared record's length is in `raw_len` as its own would be: readers take
    /// either through `PackDirectory::function_spans` and `StampedFnRecord::decode_as`.
    pub(crate) fn row(&self, slot: u32) -> Result<FastColdRow, WireError> {
        if let Store::Archive(app) = &self.store {
            let row = app.row(slot)?;
            self.check_tier(slot, (row.raw_len != 0).then(|| row.verdict()).transpose()?)?;
            return Ok(row);
        }
        self.checked_row(slot, self.digest(slot)?, self.meta(slot)?)
    }

    /// The slot's stored placement, which tells a shared record from its own.
    pub(crate) fn meta(&self, slot: u32) -> Result<ColdMeta, WireError> {
        let c = self.columns()?;
        let root = self.boot.roots.rows.get(&slot);
        if self.linking_roots.load(Ordering::Acquire) {
            if let Some(root) = root { return Ok(root.slot.meta); }
        }
        let i = (slot / image::META_ROWS) as usize;
        let rows = c.rows[i].get_or_init(|| {
            let h = c.meta.table(&WireSha)?.head;
            if h.raw_len != u64::from(c.head.total_syms()) * ColdMeta::LEN as u64 { return Err(invalid("meta length")); }
            let mut bytes = vec![0; h.raw_of(i as u32)? as usize];
            c.meta.decode(i, &mut bytes, &WireSha)?;
            Ok(image::MetaBlock::new(&bytes)?.rows().collect())
        }).as_ref().map_err(|e| *e)?;
        let m = rows[(slot % image::META_ROWS) as usize];
        if root.is_some_and(|r| r.slot.meta != m) { return Err(invalid("root metadata mismatch")); }
        Ok(m)
    }

    pub(super) fn check_tier(&self, slot: u32, tier: Option<relax_pool_wire::TierVerdict>) -> Result<(), WireError> {
        let flags = *self.boot.traits.get(slot as usize).ok_or(invalid("image slot"))?;
        if flags & !15 != 0 || tier.is_some_and(|v| v.mode as u8 != flags & image::FastBootPlan::MODE)
            || (flags & image::FastBootPlan::O3 != 0) != tier.is_some_and(|v| v.rank >= relax_pool_wire::TierRank::O3Baseline) {
            return Err(invalid("image slot flags"));
        }
        Ok(())
    }

    fn checked_row(&self, slot: u32, d: ColdDigest, m: ColdMeta) -> Result<FastColdRow, WireError> {
        let generation = self.launch()?.profile_gen(slot)?;
        // Variable payload bounds are checked by span when the field is requested.
        let limits = image::SlotLimits { total_syms: self.total_syms(), packs: self.packs.len() as u64,
            names_len: u64::MAX, proofs_len: u64::MAX };
        let class = m.class(slot, &d, generation, &limits)?;
        let tier = if matches!(class, image::SlotClass::Physical | image::SlotClass::Shared) { Some(m.tier(generation)?) } else { None };
        self.check_tier(slot, tier)?;
        let code_align = if tier.is_some() { m.code_align()? } else { 0 };
        Ok(FastColdRow { sym: d.sym, family: d.family, object_id: d.object_id, cert_digest: d.cert_digest,
            flags: m.dict_ord.checked_add(1).ok_or(invalid("dictionary ordinal"))?, pack_idx: m.pack_idx, frame_id: m.frame_id,
            raw_off: m.raw_off, raw_len: m.record_len(), alias_target: m.alias_target, code_len: m.code_len, unwind_len: m.unwind_len,
            reloc_count: m.reloc_count, code_align, verdict_packed: m.verdict_packed(), profile_gen: generation,
            name_off: m.name_off, name_len: m.name_len, proof_off: m.proof_off, proof_len: m.proof_len, ..Default::default() })
    }

    pub(crate) fn name(&self, row: &FastColdRow) -> Result<std::borrow::Cow<'_, str>, WireError> {
        let c = match &self.store { Store::Columns(c) => c, Store::Archive(app) => return app.name(row, &mut app.reader()).map(std::borrow::Cow::Owned) };
        let root = self.resident(&row.sym);
        if let Some(r) = root.filter(|_| self.linking_roots.load(Ordering::Acquire)) {
            return Ok(std::borrow::Cow::Borrowed(std::str::from_utf8(&r.name).map_err(|_| invalid("root name"))?));
        }
        let names = c.names.view();
        let bytes = names.span(row.name_off, row.name_len)?;
        if root.is_some_and(|r| r.name.as_slice() != bytes.as_ref()) { return Err(invalid("root name mismatch")); }
        let s = std::str::from_utf8(&bytes).map_err(|_| invalid("image name"))?;
        Ok(std::borrow::Cow::Owned(s.to_owned()))
    }

    pub(crate) fn begin_prefetch(&self, workers: usize, cancel: Arc<AtomicBool>) {
        self.prefetch.get_or_init(|| ImagePrefetch { workers, cancel, map_ready: OnceLock::new() });
    }

    /// Each stage can be completed by its first reader if the worker has
    /// not reached it yet. Standalone index readers need no placement map.
    pub(crate) fn prepare_data_map(&self) -> Result<(), PoolOpError> {
        let Some(p) = self.prefetch.get() else { return Ok(()) };
        *p.map_ready.get_or_init(|| {
            let _kept = crate::zone_alloc::kept();
            self.prefault_data();
            if p.cancel.cancelled() { return Err(PoolError::Cancelled.into()); }
            let c = self.columns()?;
            c.prefault(ImageSection::FastDataMap);
            let rows = decode_data_map(&c.data_map, p.workers, &*p.cancel)?;
            c.data_rows.set(rows).map_err(|_| invalid("duplicate data placement"))?;
            Ok(())
        })
    }

    fn startup_bytes(&self) -> Result<&[u8], WireError> {
        let c = self.columns()?;
        let range = c.head.range(ImageSection::FastStartupFns);
        Ok(&c.map.as_ref().as_ref()[range.start as usize..range.end as usize])
    }

    /// The mapping pins these exact bytes for the life of this generation.
    /// Starting the read early does not admit a row or change the fallback.
    pub(crate) fn startup_hash(&self) -> Result<Digest32, PoolOpError> {
        self.prepare_data_map()?;
        let bytes = self.startup_bytes()?;
        Ok(*self.startup_hash.get_or_init(|| {
            Self::prefault_range(bytes);
            digest(bytes)
        }))
    }

    pub(crate) fn startup_rows(&self, n: u32) -> Result<FastRows<'_, FastStartupFn>, WireError> {
        if n == 0 || n > self.total_syms() { return Err(invalid("startup prefix")); }
        let hash = self.startup_hash().map_err(|e| match e {
            PoolOpError::Wire(e) => e, _ => invalid("startup data map"),
        })?;
        if hash != self.columns()?.head.row(ImageSection::FastStartupFns).sha256 { return Err(WireError::CorruptBlock); }
        let rows = FastRows::<FastStartupFn>::decode(self.startup_bytes()?)?;
        if rows.len() != n as usize { return Err(invalid("startup rows")); }
        Ok(rows)
    }

    /// Validate uniqueness before linking. The owner already has the slot
    /// for each name, so it needs no persistent reverse index.
    pub(crate) fn check_startup(&self) -> Result<(), WireError> {
        let mut symbols = Vec::with_capacity(self.startup.len());
        for cell in &self.startup {
            symbols.push(cell.get().ok_or(invalid("missing sealed winner"))?.row.sym);
        }
        symbols.sort_unstable();
        if symbols.windows(2).any(|p| p[0] == p[1]) { return Err(invalid("duplicate sealed winner")); }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn startup_indexed(&self) -> bool {
        self.startup_symbols.get().is_some()
    }

    pub(crate) fn startup_row(&self, slot: u32) -> Result<Option<FastColdRow>, WireError> {
        if let Some(w) = self.startup.get(slot as usize).and_then(OnceLock::get) { return Ok(Some(w.row)); }
        // Every alias and its target are compulsory boot declarations.
        // publish_group names them in the same owner turn as the winner.
        if !self.startup.is_empty() {
            if let Some(root) = self.boot.roots.rows.get(&slot) {
                if (root.slot.meta.alias_target as usize) < self.startup.len() {
                    return self.checked_row(slot, root.slot.digest, root.slot.meta).map(Some);
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn startup_name(&self, row: &FastColdRow) -> Option<&str> {
        if (row.alias_target as usize) < self.startup.len() {
            return std::str::from_utf8(&self.resident(&row.sym)?.name).ok();
        }
        // A canonical cold row has no projected summary. A cancelled
        // prelink may leave some cells empty. Never cache a partial index.
        if row.dep_summary_digest.is_zero() { return None; }
        if self.startup_symbols.get().is_none() {
            let mut names = HashMap::with_capacity(self.startup.len());
            for (i, cell) in self.startup.iter().enumerate() {
                if names.insert(cell.get()?.row.sym, i as u32).is_some() { return None; }
            }
            let _ = self.startup_symbols.set(names);
        }
        let i = *self.startup_symbols.get()?.get(&row.sym)?;
        let item = self.startup.get(i as usize)?.get()?;
        (item.row == *row).then_some(&item.name)
    }

    /// Allocated only for blocks whose certificates were opened. Linking a sealed
    /// prefix opens none until a callback or hydration needs reads.
    pub(crate) fn proof_group(&self, id: u32) -> Result<&super::pool_cert::ProofGroup, WireError> {
        let group = self.certs.get((id / image::META_ROWS) as usize).ok_or(invalid("certificate slot"))?;
        Ok(group.get_or_init(|| super::pool_cert::ProofGroup::new(image::META_ROWS)))
    }

    /// Before a pass over the whole image: keep what it decodes until `release_decoded`. The
    /// columns keep theirs anyway.
    pub(crate) fn retain_decoded(&self) {
        if let Store::Archive(app) = &self.store { app.retain(); }
    }

    /// Drop everything a pass over the whole image decoded and the mapping can decode again.
    pub(crate) fn release_decoded(&self) {
        match &self.store {
            Store::Columns(c) => for stream in [&c.names, &c.proofs, &c.desc_pool] { stream.release(); },
            Store::Archive(app) => app.release(),
        }
        for group in self.certs.iter().filter_map(OnceLock::get) { group.release(); }
    }

    /// The launch is over: what it decoded of an archive goes. A page's columns are its launch's
    /// and its links' alike.
    pub(crate) fn release_launch(&self) {
        if let Store::Archive(app) = &self.store { app.release(); }
    }

    /// Before the whole image links: that pass then decodes little again (`ArchiveApp::settle`).
    pub(crate) fn settle(&self, cancel: &dyn Cancel) -> Result<(), WireError> {
        if let Store::Archive(app) = &self.store { app.settle(cancel)?; }
        Ok(())
    }

    /// Bytes of decoded names, proofs and descriptors in memory, or of an archive's blocks.
    #[cfg(test)]
    pub(crate) fn decoded_bytes(&self) -> usize {
        if let Store::Archive(app) = &self.store { return app.decoded_bytes(); }
        self.columns().map_or(0, |c| [&c.names, &c.proofs, &c.desc_pool].map(ImageStream::decoded_bytes).iter().sum())
    }

    pub(crate) fn startup_prefix(&self, rows: FastRows<'_, FastStartupFn>) -> Result<(), WireError> {
        let n = rows.len() as u32;
        let limit = self.launch()?.head.exec_len;
        let c = self.columns()?;
        c.digests.range(0..n as usize * ColdDigest::LEN, &WireSha)?;
        let (mut end, mut code_end) = (0, 0);
        for slot in 0..n {
            let r = self.row(slot)?;
            let p = rows.get(slot as usize)?;
            if p.slot_id != slot || p.pack_idx != 0 || p.object_id != r.object_id || r.code_align == 0
                || p.verdict_packed != r.verdict_packed || p.exec_off < code_end || p.exec_off % u64::from(r.code_align) != 0
                || (p.code_len, p.unwind_len, p.frame_id, p.raw_off, p.raw_len)
                    != (r.code_len, r.unwind_len, r.frame_id, r.raw_off, r.raw_len) {
                return Err(invalid("startup winner"));
            }
            code_end = p.exec_off.checked_add(u64::from(r.code_len) + u64::from(r.unwind_len))
                .filter(|&v| v <= limit).ok_or(invalid("startup placement"))?;
            end = end.max(r.proof_off.checked_add(u64::from(r.proof_len)).ok_or(invalid("proof extent"))?);
        }
        let table = c.proofs.blocks.table(&WireSha)?;
        let proofs = c.proofs.view();
        for block in table.blocks_of(0, end)? { proofs.block(block)?; }
        Ok(())
    }

    pub(crate) fn certificate(&self, row: &FastColdRow) -> Result<Vec<u8>, WireError> {
        #[cfg(test)]
        self.certificate_reads.fetch_add(1, Ordering::Relaxed);
        let c = self.columns()?;
        let launch = self.launch()?;
        let root = self.resident(&row.sym);
        if let Some(r) = root.filter(|_| self.linking_roots.load(Ordering::Acquire)) { return Ok(r.proof.clone()); }
        let env = proofs::ProofEnv { feature_stamps: launch.feature_stamps, sealed_inputs: launch.head.sealed_inputs,
            cert_scopes: launch.cert_scopes, common: c.common };
        let proofs = c.proofs.view();
        let word = |i: u64| -> Result<u32, WireError> {
            let bytes = proofs.span(i * 4, 4)?;
            Ok(u32::from_le_bytes(bytes.as_ref().try_into().unwrap()))
        };
        let count = u64::from(word(0)?);
        let start = 4 + count * 4;
        let end = if count == 0 { start } else { start + u64::from(word(count)?) };
        if row.proof_off < end { return Err(invalid("certificate offset")); }
        let mut shared = |i: usize| {
            let i = i as u64;
            if i >= count { return Err(invalid("shared read")); }
            let lo = if i == 0 { 0 } else { word(i)? };
            let hi = word(i + 1)?;
            if hi <= lo || start + u64::from(hi) > end { return Err(invalid("shared read range")); }
            proofs.span(start + u64::from(lo), hi - lo)
        };
        let compact = proofs.span(row.proof_off, row.proof_len)?;
        let mut bytes = Vec::new();
        proofs::expand_cert_with(&compact, &row.sym, &env, &mut shared, &mut |i| Ok(self.digest(i)?.sym), &WireSha, &mut bytes)?;
        if root.is_some_and(|r| r.proof != bytes) { return Err(invalid("root proof mismatch")); }
        Ok(bytes)
    }

    pub(crate) fn has_startup_roots(&self) -> bool {
        self.boot.roots.rows.keys().any(|&id| (id as usize) < self.startup.len())
    }

    pub(crate) fn has_root(&self, slot: u32) -> bool {
        self.boot.roots.rows.contains_key(&slot)
    }

    pub(crate) fn root_descriptors(&self) -> impl Iterator<Item = Digest32> + '_ {
        self.boot.roots.descriptors.keys().copied()
    }

    /// The symbol of a compulsory root or of a slot one names.
    pub(crate) fn root_symbol(&self, slot: u32) -> Result<Option<Digest32>, WireError> {
        if let Some(app) = self.archive() { return app.sym(slot).map(Some); }
        Ok(self.boot.roots.rows.get(&slot).map(|r| r.slot.digest.sym)
            .or_else(|| self.boot.roots.symbols.get(&slot).copied()))
    }

    pub(crate) fn root_descriptor(&self, key: &Digest32) -> Option<&[u8]> {
        self.boot.roots.descriptors.get(key).map(Vec::as_slice)
    }

    pub(crate) fn site_files(&self) -> impl Iterator<Item = Digest32> + '_ {
        self.boot.roots.files.keys().copied()
    }

    pub(crate) fn root_file(&self, key: &Digest32) -> Option<&[u8]> {
        self.boot.roots.files.get(key).map(Vec::as_slice)
    }

    #[cfg(test)]
    pub(crate) fn cold_accesses(&self) -> [usize; 8] {
        let c = self.columns().unwrap();
        [&c.descriptors, &c.desc_pool.blocks, &c.digests, &c.meta, &c.proofs.blocks,
            &c.names.blocks, &c.lookup, &c.data_map].map(|b| b.1.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn cold_blocks(&self) -> [usize; 6] {
        let c = self.columns().unwrap();
        [&c.descriptors, &c.desc_pool.blocks, &c.digests, &c.meta, &c.proofs.blocks, &c.names.blocks]
            .map(|b| b.verified_count())
    }

    pub(crate) fn payload(&self, t: FastTarget) -> Result<Vec<u8>, WireError> {
        Ok(self.columns()?.desc_pool.view().span(t.b, t.a)?.into_owned())
    }

    #[cfg(test)]
    pub(crate) fn touched(&self) -> usize {
        let c = self.columns().unwrap();
        [&c.dict, &c.data, &c.data_map, &c.descriptors, &c.desc_pool.blocks, &c.digests, &c.lookup, &c.meta,
            &c.names.blocks, &c.proofs.blocks].into_iter().map(VerifiedBlocks::verified_count).sum()
    }
}
