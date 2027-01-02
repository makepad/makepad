//! One writer per mounted pool. Only the maintenance worker takes the writer lock.
//! Readers keep the backend's generation lease, independently of both that lock and
//! the front cache's Store mappings. External writers still arbitrate by selector CAS.
#![forbid(unsafe_code)]

mod release;
#[path = "slab_build.rs"]
pub mod slab_build;
use release::Prior;

use super::pool_desktop::{DesktopLease, DesktopPool, DesktopStage, IndexSpan};
use super::pool_gc::{self, CollectBackend, CompactPolicy, GcPolicy, GcReport};
use super::pool_index::{is_paged, MappedAppPage, OpenPage};
use super::pool_io::{check_cancel, parts_len, pool_error, PoolLayout};
use super::pool_live::LiveChange;
use super::pool_runtime::LiveBackend;
use super::pool_pack::{self, AppChange, BindingSpec, DataCandidate, FileIds, FnCandidate, IndexModel, MergeBatch, MergeReport, MutationGate,
    PackGoals, PackRecord, PackStream, PoolOpError, Prove, Published, Share, WireSha, Writer};
use relax_pool_wire::index::{DataKind, Index, Section};
use relax_pool_wire::page::Catalog;
use relax_pool_wire::recipe::AppKey;
use relax_pool_wire::record::{DataRecord, Record, StampedFnRecord};
use relax_pool_wire::{crc32_ieee, to_usize, Cancel, Digest32, FileId16, GenTuple, PoolError, PoolFile, PoolFileKind, PoolLease,
    PoolPublisher as ComparePublish, PoolReader, PoolStager, PublishOutcome as Commit, SelectorV2, SourceFence, StageOutcome, WireError, WireReader};
use std::cell::Cell;
use crate::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::sync::{Arc, Mutex, Weak};

/// The receiver captures both source clocks when it proves the batch. Desktop
/// sources have only the first clock. A retry never refreshes either proof.
#[derive(Clone, Copy)]
pub struct PublishRequest<'a> {
    pub source: SourceFence,
    pub overlay_gen: u64,
    pub attempts: u32,
    pub cancel: &'a dyn Cancel,
}

/// Each pack of an image with the digest of its head.
type PackProofs = BTreeMap<FileId16, relax_pool_wire::page::BlockPack>;

/// Storage capabilities used by the coordinator. Only a transaction implementing
/// the wire publisher can translate the extra RAM source clock to the backend.
pub trait PoolBackend: PoolReader + PoolStager + CollectBackend {
    fn compare(&self, expected: Option<&SelectorV2>, source: &SourceFence, overlay_gen: u64, candidate: &SelectorV2) -> Result<Commit, PoolError>;

    fn layout(&self) -> Option<&PoolLayout> { None }

    /// The stored `file` of the generation `lease` holds, open for longer than the lease.
    fn stored_file(&self, _lease: &Self::Lease, file: PoolFile) -> Result<Arc<File>, PoolError> {
        File::open(self.layout().ok_or(PoolError::Io)?.file(file)).map(Arc::new).map_err(pool_error)
    }

    fn collect(&self, gate: &MutationGate, policy: &GcPolicy, cancel: &dyn Cancel) -> Result<GcReport, PoolOpError> where Self: Sized {
        pool_gc::collect(self, gate, policy, cancel)
    }

    /// Starts deriving the slabs of the app just published. Only a pool of files has any.
    fn derive_slabs(self: &Arc<Self>, _seal: &relax_pool_wire::recipe::AppSeal, _sequence: u64) -> Option<std::thread::JoinHandle<()>> where Self: Sized { None }

    /// The pool whose slabs are linked beside their image ([`slab_build::Ahead::start`]).
    fn slab_pool(self: &Arc<Self>) -> Option<Arc<DesktopPool>> where Self: Sized { None }

    /// Gives the thread that links them the image, whose packs are staged ([`slab_build::Linking::link`]).
    fn link_slabs(&self, _slabs: &mut slab_build::Linking, _model: &IndexModel, _proofs: &PackProofs, _beside: bool) -> bool { false }

    /// Gives those slabs the image of the generation `tuple`. None: they are not for it.
    fn publish_slabs(&self, _slabs: slab_build::Linking, _tuple: relax_pool_wire::GenTuple, _page: &relax_pool_wire::page::PageEntry,
        _walked: super::pool_symbols::SymArena) -> Option<std::thread::JoinHandle<()>> { None }

    /// Place one section of an index file at its final offset ahead of the
    /// rest. Only a backend with positional writes returns a span.
    fn stage_span<'a>(&self, _stage: &Self::Stage, _file: PoolFile, _offset: u64, _bytes: &'a [u8],
        _cancel: &dyn Cancel) -> Result<Option<IndexSpan<'a>>, PoolError> {
        Ok(None)
    }

    /// Stage one immutable file from its parts in file order. A whole-file
    /// store commits a single buffer, so check the host can back it first.
    fn stage_page(&self, stage: &mut Self::Stage, file: PoolFile, parts: &[&[u8]], span: Option<IndexSpan<'_>>,
        cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        if span.is_some() { return Err(invalid("staged index span").into()); }
        let len = parts_len(parts)?;
        staging_room(len)?;
        let len = to_usize(len, "staged file length")?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| PoolError::NoSpace)?;
        for part in parts { bytes.extend_from_slice(part); }
        self.stage_immutable(stage, file, &bytes, cancel)
    }

    /// Stage one immutable file of `len` bytes that `fill` writes in file order, so no side
    /// needs it whole. A backend that cannot stream gathers it in pieces of at most
    /// `STAGE_CHUNK` bytes and stages those as parts. `fill` writes the same bytes on every
    /// call: a backend may call it again to compare with a file that appeared meanwhile.
    fn stage_page_stream(&self, stage: &mut Self::Stage, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
        cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        staging_room(len)?;
        let mut pieces = Pieces { pieces: Vec::new(), left: len };
        fill(&mut pieces)?;
        if pieces.left != 0 { return Err(invalid("staged file length").into()); }
        let parts: Vec<&[u8]> = pieces.pieces.iter().map(Vec::as_slice).collect();
        self.stage_page(stage, file, &parts, None, cancel)
    }
}

/// The largest piece a streamed file moves in: PAL v23's `PAL_STAGE_CHUNK_MAX`.
pub const STAGE_CHUNK: usize = 2 << 20;

/// Takes a staged file's bytes in file order, a chunk at a time. Refuses bytes past its length.
pub trait StageWriter {
    fn write(&mut self, bytes: &[u8]) -> Result<(), PoolError>;
}

/// Writes a staged file's bytes in file order. A backend may run it again from the start to
/// compare them with a file already there.
pub type StageFill<'a> = dyn FnMut(&mut dyn StageWriter) -> Result<(), PoolError> + 'a;

/// The fill of a file staged from parts already in memory.
pub fn write_parts<'a>(parts: &'a [&'a [u8]]) -> impl FnMut(&mut dyn StageWriter) -> Result<(), PoolError> + 'a {
    move |w| parts.iter().try_for_each(|part| w.write(part))
}

/// A streamed file gathered in pieces of at most `STAGE_CHUNK` bytes.
struct Pieces {
    pieces: Vec<Vec<u8>>,
    left: u64,
}

impl StageWriter for Pieces {
    fn write(&mut self, mut bytes: &[u8]) -> Result<(), PoolError> {
        if bytes.len() as u64 > self.left { return Err(invalid("staged file length").into()); }
        self.left -= bytes.len() as u64;
        while !bytes.is_empty() {
            if self.pieces.last().is_none_or(|last| last.len() == STAGE_CHUNK) {
                // Exactly what this piece will hold: the rest of the file, up to a whole chunk.
                let mut piece = Vec::new();
                piece.try_reserve_exact((STAGE_CHUNK as u64).min(bytes.len() as u64 + self.left) as usize)
                    .map_err(|_| PoolError::NoSpace)?;
                self.pieces.try_reserve(1).map_err(|_| PoolError::NoSpace)?;
                self.pieces.push(piece);
            }
            let last = self.pieces.last_mut().expect("a piece with room");
            let (now, rest) = bytes.split_at((STAGE_CHUNK - last.len()).min(bytes.len()));
            last.extend_from_slice(now);
            bytes = rest;
        }
        Ok(())
    }
}

impl PoolBackend for DesktopPool {
    fn layout(&self) -> Option<&PoolLayout> { Some(self.layout()) }

    fn stored_file(&self, lease: &DesktopLease, file: PoolFile) -> Result<Arc<File>, PoolError> { lease.stored_file(file) }

    fn derive_slabs(self: &Arc<Self>, seal: &relax_pool_wire::recipe::AppSeal, sequence: u64) -> Option<std::thread::JoinHandle<()>> {
        slab_build::start(self.clone(), *seal, sequence)
    }

    fn slab_pool(self: &Arc<Self>) -> Option<Arc<DesktopPool>> { Some(self.clone()) }

    fn link_slabs(&self, slabs: &mut slab_build::Linking, model: &IndexModel, proofs: &PackProofs, beside: bool) -> bool { slabs.link(self, model, proofs, beside) }

    fn publish_slabs(&self, slabs: slab_build::Linking, tuple: relax_pool_wire::GenTuple, page: &relax_pool_wire::page::PageEntry,
        walked: super::pool_symbols::SymArena) -> Option<std::thread::JoinHandle<()>> {
        slabs.publish(self, tuple, page, walked)
    }

    fn compare(&self, expected: Option<&SelectorV2>, source: &SourceFence, _: u64, candidate: &SelectorV2) -> Result<Commit, PoolError> {
        self.compare_publish(expected, source, candidate)
    }

    fn stage_span<'a>(&self, stage: &DesktopStage, file: PoolFile, offset: u64, bytes: &'a [u8],
        cancel: &dyn Cancel) -> Result<Option<IndexSpan<'a>>, PoolError> {
        DesktopPool::stage_span(self, stage, file, offset, bytes, cancel)
    }

    fn stage_page(&self, stage: &mut DesktopStage, file: PoolFile, parts: &[&[u8]], span: Option<IndexSpan<'_>>,
        cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        self.finish_parts(stage, file, parts, span, cancel)
    }

    /// Streams the file straight into its claim: no side holds it whole.
    fn stage_page_stream(&self, stage: &mut DesktopStage, file: PoolFile, len: u64, fill: &mut StageFill<'_>,
        cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        self.finish_stream(stage, file, len, fill, None, cancel)
    }
}

/// A reader can outlive the requesting domain. Dropping its last guard closes
/// open files and releases the backend lease, including both unopened closures.
pub struct GenerationLeaseGuard<B: PoolBackend> {
    lease: B::Lease,
    backend: Arc<B>,
}

impl<B: PoolBackend> PoolLease for GenerationLeaseGuard<B> {
    fn selector(&self) -> &SelectorV2 { self.lease.selector() }
}

impl GenerationLeaseGuard<DesktopPool> {
    pub(super) fn map_for_scan(&self, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        self.lease.map(file, true)
    }
}

impl<B: PoolBackend> GenerationLeaseGuard<B> {
    pub fn file_len(&self, file: PoolFile) -> Result<u64, PoolError> {
        self.backend.file_len(&self.lease, file)
    }

    pub fn read_at(&self, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        self.backend.read_at(&self.lease, file, offset, out)
    }
}

#[derive(Debug)]
pub enum PublishOutcome<T> {
    Committed(T),
    Contended { attempts: u32 },
    Indeterminate { expected: Option<SelectorV2>, candidate: SelectorV2 },
    /// A cleanup failure can follow a durable compaction. Retry the sweep
    /// without treating that selector transition as a failed compare.
    Failed { error: PoolOpError, committed: Option<SelectorV2> },
}

#[derive(Debug)]
pub struct Publication {
    pub selector: SelectorV2,
    pub report: MergeReport,
    pub attempts: u32,
    /// Encoded packs and roots actually written, including abandoned CAS attempts.
    pub temporary_cow_bytes: u64,
}

#[derive(Debug)]
pub struct Collection {
    /// Named, superseded, lease-only and staged/orphan files, counted once each.
    pub files: GcReport,
    /// Detached file handles kept after their generation was released and swept.
    pub unlinked_pinned_bytes: u64,
    pub temporary_cow_bytes: u64,
    pub compaction: Option<Publication>,
}

// A detached snapshot pins just one file (e.g. for an old frame), never a
// generation or a front mapping. No lease gets the handle of another: under one
// name another mount may have another file.
#[derive(Default)]
struct FilePins(Mutex<HashMap<PoolFile, Vec<Weak<File>>>>);

impl FilePins {
    fn note(&self, file: PoolFile, handle: &Arc<File>) {
        let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let held = files.entry(file).or_default();
        held.retain(|f| f.strong_count() != 0 && !std::ptr::eq(f.as_ptr(), Arc::as_ptr(handle)));
        held.push(Arc::downgrade(handle));
    }

    fn unlinked(&self, layout: &PoolLayout) -> Result<u64, PoolError> {
        let held = {
            let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
            files.retain(|_, held| { held.retain(|f| f.strong_count() != 0); !held.is_empty() });
            files.clone()
        };
        let mut bytes = 0;
        for (file, held) in held {
            let Some(handle) = held.iter().find_map(Weak::upgrade) else { continue };
            if !layout.file(file).try_exists().map_err(pool_error)? {
                bytes += handle.metadata().map_err(pool_error)?.len();
            }
        }
        Ok(bytes)
    }
}

struct Frozen<B: PoolBackend> {
    incumbent: Option<GenerationLeaseGuard<B>>,
    _claims: B::Stage,
    candidate: SelectorV2,
}

/// During a cold run the first publication and the last batch usually
/// belong to the same writer. Save the elected model, not another decoded
/// index. It can only be used under a lease for the identical catalog row.
pub(crate) struct RecordedImage {
    pub(super) selected: Option<GenTuple>,
    page: super::pool_index::PageModel,
    pub(super) model: IndexModel,
    checked: CheckedSymbols,
}

impl RecordedImage {
    pub(super) fn winners(&self) -> impl Iterator<Item = (Digest32, Digest32)> + '_ {
        let packed = self.checked.placed.iter().flat_map(|p| p.bodies.iter().map(|(_, f)| &f.entry));
        self.model.functions.values().chain(packed).map(|f| (f.fn_code_key, f.object_id))
    }

    /// Only selected functions survive the election. A tiny post-miss
    /// receipt needs just the submitted families, even on a large image.
    pub(super) fn winner(&self, family: Digest32, candidate: Digest32) -> Option<Digest32> {
        if let Some(p) = &self.checked.placed { return Some(p.function(&family)?.1.entry.object_id); }
        let mut selected = self.model.functions.range((family, Digest32::ZERO)..)
            .take_while(|((key, _), _)| *key == family).map(|(_, f)| f.object_id);
        let first = selected.next()?;
        // A stronger incumbent may win without an explicit refusal. With
        // several distinct winners only an exact match is conclusive.
        let mut unique = true;
        for id in std::iter::once(first).chain(selected) {
            if id == candidate { return Some(id); }
            unique &= id == first;
        }
        unique.then_some(first)
    }
}

/// Placement information absent from the canonical function directory.
/// A migration obtains it from each verified incumbent pack while that
/// pack is open. Later promotions can reuse the previous fast row.
struct BodyShape {
    code_len: u32,
    unwind_len: u32,
    code_align: u32,
    reloc_count: u32,
}

impl BodyShape {
    fn of(body: &relax_pool_wire::record::FnRecord<'_>) -> Result<Self, WireError> {
        let count = |n: usize| u32::try_from(n).map_err(|_| invalid("fast body length"));
        let mut unwind_len = count(body.unwind.len())?;
        if let Some(p) = body.part {
            // Both the root linker and demand reconstruct this trailer
            // after the host and outlined part's unwind records.
            if p.unwind.len() % 4 != 0 || p.unwind.len() / 4 > 0xff_ffff { return Err(invalid("part unwind size")); }
            let trailer = relax_backend::rir::part_trailer_words(p.offset as u32, p.unwind.len() / 4);
            unwind_len = unwind_len.checked_add(count(p.unwind.len() + std::mem::size_of_val(&trailer))?)
                .ok_or(invalid("fast unwind length"))?;
        }
        Ok(Self { code_len: count(body.code.len())?, unwind_len,
            code_align: u32::from(body.code_align), reloc_count: count(body.relocs.len())? })
    }
}

/// Only valid alongside the exact committed page. Upgrade preserves every
/// existing identity and its slot. A new winner still needs its own proof.
#[derive(Default)]
pub(crate) struct CheckedSymbols {
    prewarmed: bool,
    pub(super) baked: super::pool_data::BakedRefs,
    /// The makers this delta adds to the vtables among `baked`, which bring no row of their own.
    pub(super) makers: FxHashMap<Digest32, Vec<Digest32>>,
    pub(super) arena: Arc<super::pool_symbols::SymArena>,
    slots: Vec<CheckedSlot>,
    dictionary: Option<FastDictionary>,
    pub(super) global: Option<Digest32>,
    pub(super) placed: Option<Arc<super::pool_stream::Placements>>,
    /// The packs of the initializers no earlier image holds. Only the first plan takes them.
    packs: Option<pool_pack::PreparedData>,
    pub(super) proofs: Option<ProofJob>,
}

type Stamp = (relax_pool_wire::record::TargetArch, relax_pool_wire::record::BodyFeatureStamp);
/// The proof column of the slots, with the feature stamps it numbers.
type PreparedProofs = (Vec<Stamp>, super::pool_cert::CompactProofs);

/// The proof column of a frozen install, made while the image is encoded and placed: most workers
/// wait then, and none does once the slabs link. It ends with its owner.
pub(super) struct ProofJob(Digest32, Option<std::thread::JoinHandle<Result<PreparedProofs, WireError>>>);

impl ProofJob {
    /// None: there is no thread for it, and [`fast_image`] makes the column itself.
    pub(super) fn start(checked: &CheckedSymbols, seal: &relax_pool_wire::recipe::AppSeal, abi: Digest32,
        slots: Vec<(super::pool_symbols::SymRef, Digest32)>) -> Option<Self> {
        let environment = super::pool_runtime::AppFactEnv::new(seal, abi).ok()?.environment;
        let (arena, placed) = (checked.arena.clone(), checked.placed.clone()?);
        let job = crate::run_threads::spawn("relax-proofs", move || CheckedSymbols::proofs(&arena, &placed, environment, &slots)).ok()?;
        Some(Self(environment, Some(job)))
    }

    /// The column for `environment`. One made for another environment ends before this returns.
    fn finish(mut self, environment: Digest32) -> Result<Option<PreparedProofs>, WireError> {
        if self.0 != environment { return Ok(None); }
        let Some(job) = self.1.take() else { return Ok(None) };
        let _budget = crate::pool::suspend();
        job.join().map_err(|_| invalid("proof column worker"))?.map(Some)
    }
}

impl Drop for ProofJob {
    fn drop(&mut self) {
        if let Some(job) = self.1.take() {
            let _budget = crate::pool::suspend();
            let _ = job.join();
        }
    }
}

impl CheckedSymbols {
    pub(super) fn is_install(&self) -> bool { !self.arena.is_empty() }

    pub(crate) fn packed_count(&self) -> usize { self.placed.as_ref().map_or(0, |p| p.bodies.len()) }

    pub(super) fn bind(&mut self, slots: Vec<CheckedSlot>, prepared: Option<(FastDictionary, pool_pack::PreparedData)>) {
        if self.is_install() { self.slots = slots; }
        if let Some((dictionary, packs)) = prepared {
            self.dictionary = Some(dictionary);
            self.packs = Some(packs);
        }
    }

    pub(super) fn dictionary(&self) -> Result<FastDictionary, WireError> {
        let mut dictionary = FastDictionary::default();
        dictionary.encode(&self.arena, self.global)?;
        Ok(dictionary)
    }

    /// What [`fast_image`] makes of the certificates of `slots` while it checks each winner.
    fn proofs(arena: &super::pool_symbols::SymArena, placed: &super::pool_stream::Placements, environment: Digest32,
        slots: &[(super::pool_symbols::SymRef, Digest32)]) -> Result<PreparedProofs, WireError> {
        u32::try_from(slots.len()).map_err(|_| invalid("fast table length"))?;
        let mut ordinals = vec![u32::MAX; arena.len()];
        for (i, (r, _)) in slots.iter().enumerate() { ordinals[r.index()] = i as u32; }
        // Each winner lies elsewhere in memory. The certificates and the stamps keep slot order.
        let prepare = |part: &[(super::pool_symbols::SymRef, Digest32)]| {
            let (mut certs, mut stamps) = (Vec::with_capacity(part.len()), Vec::<Stamp>::new());
            for &(r, family) in part {
                if arena.alias(r).is_some() { continue; }
                let (_, body) = placed.function(&family).ok_or(invalid("missing packed winner"))?;
                if !stamps.contains(&body.shape.features) { stamps.push(body.shape.features); }
                let canonical = body.shape.certificate.get(IDENTITY_HEAD..).ok_or(invalid("short packed proof"))?;
                certs.push(relax_pool_wire::proofs::ProofCert { canonical, owner: arena.sym(r) });
            }
            Ok::<_, WireError>((certs, stamps))
        };
        let per = slots.len().div_ceil(crate::cache::image_workers().max(1)).max(1);
        let parts = crate::pool::scope(|scope| {
            let prepare = &prepare;
            let jobs: Vec<_> = slots.chunks(per).map(|part| scope.spawn(move || prepare(part))).collect();
            jobs.into_iter().map(|job| job.join().map_err(|_| invalid("proof input worker"))?).collect::<Result<Vec<_>, WireError>>()
        })?;
        let (mut certs, mut stamps) = (Vec::with_capacity(slots.len()), Vec::new());
        for (part, used) in parts {
            certs.extend(part);
            for stamp in used { if !stamps.contains(&stamp) { stamps.push(stamp); } }
        }
        let column = super::pool_cert::compact_proofs(&certs, &stamps, environment,
            &|sym| arena.lookup(sym).map(|r| ordinals[r.index()]).filter(|&s| s != u32::MAX), crate::cache::image_workers())?;
        Ok((stamps, column))
    }
}

/// Compress before allocating FastBindings. The compressed dictionary's
/// actual size, not the sum of all expanded identities, determines capacity.
#[derive(Default)]
pub(super) struct FastDictionary {
    ordinals: Vec<u32>,
    bytes: Vec<u8>,
}

impl FastDictionary {
    fn encode(&mut self, arena: &super::pool_symbols::SymArena, global: Option<Digest32>) -> Result<(), WireError> {
        if !self.bytes.is_empty() { return Ok(()); }
        arena.append_desktop_dict(&mut self.bytes, crate::cache::image_workers(), global, Some(&mut self.ordinals))
    }
}

pub(super) struct CheckedSlot {
    symbol: Digest32,
    reference: super::pool_symbols::SymRef,
    features: Option<(relax_pool_wire::record::TargetArch, relax_pool_wire::record::BodyFeatureStamp)>,
}

impl CheckedSlot {
    pub(super) fn new(reference: super::pool_symbols::SymRef, identity: &pool_pack::BindingBytes) -> Self {
        Self { reference, symbol: identity.symbol(), features: None }
    }
}

/// A sparse promotion can change the selections of *every* binding of a
/// touched family. Include those, the roots and all overlapping dictionary
/// and storage identities in the ordinary upgrade election. All other
/// slots keep their exact installed selection and ordinal.
struct Affected {
    full: IndexModel,
    slots: Vec<u64>,
    appended: Vec<pool_pack::BindingModel>,
    compile_only: u64,
}

impl Affected {
    fn project(full: IndexModel, delta: &crate::jit::cache_target::TargetPool, cancel: &dyn Cancel)
        -> Result<(Option<Self>, IndexModel, pool_pack::RecipeSpec, Vec<BindingSpec>), PoolOpError> {
        use crate::jit::pool_link::dictionary;
        use relax_pool_wire::index::Identity;
        let (key, app) = super::pool_index::only_app(&full)?;
        if delta.recipe.seal != app.recipe.seal { return Err(PoolOpError::SourceMoved); }
        let mut families = FxHashSet::default();
        let mut symbols = FxHashMap::default();
        let mut metadata = FxHashMap::default();
        let mut exclude = vec![false; delta.bindings.len()];
        // Appended metadata has no recipe ordinal. Identical descriptors
        // need neither a second dictionary entry nor another election.
        // Keep CERT and DATA proofs for body stamps and initializer validation.
        let executable = delta.bindings.iter().rposition(|b| !b.fn_code_key.is_zero()).map_or(0, |i| i + 1);
        let mut tail = executable;
        let recipe = &app.recipe;
        for i in [recipe.main, recipe.entry].into_iter().chain(recipe.lang_item).chain(recipe.ctors.iter().copied()) {
            families.insert(app.bindings[i as usize].fn_code_key);
        }
        for (i, b) in delta.bindings.iter().enumerate() {
            check_cancel(cancel)?;
            if b.fn_code_key.is_zero() {
                let id = Identity::decode(&b.identity)?;
                if id.tag == dictionary::CERT { tail = tail.max(i + 1); }
                if metadata.insert((id.tag, id.namespace), i).is_some() {
                    return Ok((None, full, delta.recipe.clone(), delta.bindings.clone()));
                }
            } else if symbols.insert(pool_pack::digest(&b.identity), i).is_some() {
                return Err(invalid("duplicate upgrade symbol").into());
            }
        }
        // References to already bound slots do not propose a new winner.
        // Confirm their complete identities before omitting them. Keep the
        // roots, new slots, and every family with a body in this capture.
        for n in delta.recipe.startup_slots() {
            let b = delta.bindings.get(n as usize).ok_or(invalid("delta launch slot"))?;
            if b.fn_code_key.is_zero() { return Err(invalid("delta launch binding").into()); }
            families.insert(b.fn_code_key);
        }
        for f in &delta.functions { families.insert(f.family); }
        // A complete proposal replaces cold/order. A partial proposal can
        // supply an observation missing from an older writer's recipe.
        // Leave both to the full merge unless every old ordinal is fixed.
        let mut covered = vec![0u8; app.bindings.len()];
        for &n in &recipe.order { covered[n as usize] |= 1; }
        for n in recipe.startup_slots().chain(recipe.cold.iter().copied()) { covered[n as usize] |= 2; }
        for n in [recipe.main, recipe.entry].into_iter().chain(recipe.lang_item).chain(recipe.ctors.iter().copied()) {
            covered[n as usize] |= 4;
        }
        let mut complete = true;
        for (ordinal, b) in app.bindings.iter().enumerate() {
            if !b.fn_code_key.is_zero() && covered[ordinal] & 3 != 3 {
                return Ok((None, full, delta.recipe.clone(), delta.bindings.clone()));
            }
            let Some(i) = symbols.remove(&b.symbol) else {
                if !b.fn_code_key.is_zero() && covered[ordinal] & 4 == 0 { complete = false; }
                continue;
            };
            let wanted = &delta.bindings[i];
            if b.fn_code_key != wanted.fn_code_key || b.identity != wanted.identity || b.mode != wanted.mode {
                return Err(PoolOpError::Conflict { what: "upgrade binding", id: b.symbol });
            }
            if !families.contains(&b.fn_code_key) { exclude[i] = true; }
        }
        if complete || !delta.recipe.startup.is_empty() || delta.recipe.cold.iter().chain(&delta.recipe.order)
            .any(|&n| n >= executable as u64 || delta.bindings[n as usize].fn_code_key.is_zero()) {
            return Ok((None, full, delta.recipe.clone(), delta.bindings.clone()));
        }
        for &i in symbols.values() { families.insert(delta.bindings[i].fn_code_key); }
        let mut data: FxHashSet<_> = delta.recipe.data_ids().collect();
        for (bytes, _) in &delta.data {
            data.insert(DataRecord::decode_hot(bytes)?.data_id);
        }
        let mut subset = IndexModel::default();
        let mut bindings = Vec::new();
        let mut slots = Vec::new();
        let mut local = vec![u64::MAX; app.bindings.len()];
        let mut compile_only = 0;
        for (i, b) in app.bindings.iter().enumerate() {
            check_cancel(cancel)?;
            let include = if b.fn_code_key.is_zero() {
                let id = Identity::decode(&b.identity)?;
                match metadata.get(&(id.tag, id.namespace)) {
                    Some(&j) if j >= executable && !matches!(id.tag, dictionary::CERT | dictionary::DATA)
                        && b.identity == delta.bindings[j].identity && b.mode == delta.bindings[j].mode => {
                        exclude[j] = true;
                        false
                    }
                    Some(&j) => {
                        // A changed descriptor can require a vtable union
                        // or conflict with an incumbent. Let upgrade decide.
                        tail = tail.max(j + 1);
                        true
                    }
                    None => false,
                }
            } else {
                families.contains(&b.fn_code_key)
            };
            if !include {
                compile_only += u64::from(b.selected.is_none());
                continue;
            }
            if let Some(selected) = b.selected {
                let id = (b.fn_code_key, selected.cert_digest);
                subset.functions.insert(id, full.functions[&id]);
            }
            local[i] = bindings.len() as u64;
            slots.push(i as u64);
            bindings.push(b.clone());
        }
        let slot = |n: u64| local[n as usize];
        let keep = |ids: &[u64]| ids.iter().copied().map(slot).filter(|n| *n != u64::MAX).collect();
        let objects = |ids: &[Digest32]| ids.iter().copied().filter(|id| data.contains(id)).collect();
        let selected = pool_pack::RecipeSpec {
            seal: recipe.seal, entry: slot(recipe.entry), main: slot(recipe.main), lang_item: recipe.lang_item.map(slot),
            ctors: recipe.ctors.iter().copied().map(slot).collect(), startup: keep(&recipe.startup),
            cold: keep(&recipe.cold), order: keep(&recipe.order), data: objects(&recipe.data),
            statics: objects(&recipe.statics), vtables: objects(&recipe.vtables),
        };
        subset.data.extend(data.iter().filter_map(|id| full.data.get_key_value(id).map(|(&k, &v)| (k, v))));
        subset.packs = full.packs.clone();
        subset.apps.insert(key, pool_pack::AppModel { recipe: selected, bindings });
        subset.prune();
        let mut incoming = delta.recipe.clone();
        let mut proposal = Vec::new();
        let mut appended = Vec::new();
        let mut remap = vec![None; delta.bindings.len()];
        for (i, b) in delta.bindings.iter().enumerate() {
            if exclude[i] { continue; }
            // This suffix is entirely new metadata. It has no family,
            // stamps or recipe ordinals. Check each identity once and
            // append in the same order as the full upgrade.
            if i >= tail {
                appended.push(pool_pack::BindingModel::new(b.identity.clone(), b.fn_code_key, b.mode, None)?);
                continue;
            }
            remap[i] = Some(proposal.len() as u64);
            proposal.push(b.clone());
        }
        let required = |n: u64| remap.get(n as usize).copied().flatten().ok_or(invalid("delta root"));
        incoming.entry = required(incoming.entry)?;
        incoming.main = required(incoming.main)?;
        incoming.lang_item = incoming.lang_item.map(required).transpose()?;
        for n in incoming.ctors.iter_mut().chain(&mut incoming.startup) { *n = required(*n)?; }
        for ids in [&mut incoming.order, &mut incoming.cold] {
            if ids.iter().any(|&n| n >= remap.len() as u64) { return Err(invalid("delta order").into()); }
            ids.retain_mut(|n| match remap[*n as usize] {
                Some(to) => { *n = to; true }
                None => false,
            });
        }
        Ok((Some(Self { full, slots, appended, compile_only }), subset, incoming, proposal))
    }

    fn restore(self, plan: &mut pool_pack::MergePlan) -> Result<(), PoolOpError> {
        let Self { mut full, mut slots, appended, compile_only } = self;
        let (key, _) = super::pool_index::only_app(&full)?;
        let part = plan.model.apps.remove(&key).ok_or(invalid("missing upgrade app"))?;
        let app = full.apps.get_mut(&key).unwrap();
        let old = slots.len();
        if part.bindings.len() < old { return Err(invalid("removed upgrade slot").into()); }
        for (i, b) in part.bindings.into_iter().enumerate() {
            if i < old {
                app.bindings[slots[i] as usize] = b;
            } else {
                slots.push(app.bindings.len() as u64);
                app.bindings.push(b);
            }
        }
        plan.report.winners_changed += appended.len() as u64;
        plan.report.compile_only += appended.len() as u64;
        app.bindings.extend(appended);
        // The last batch carries no new startup observations. Original
        // observations, roots and the order of every old slot are stable.
        for (dst, src) in [(&mut app.recipe.cold, part.recipe.cold), (&mut app.recipe.order, part.recipe.order)] {
            dst.extend(src.into_iter().filter(|&n| n as usize >= old).map(|n| slots[n as usize]));
        }
        for (dst, src) in [(&mut app.recipe.data, part.recipe.data), (&mut app.recipe.vtables, part.recipe.vtables),
            (&mut app.recipe.statics, part.recipe.statics)] {
            let named: FxHashSet<_> = dst.iter().copied().collect();
            dst.extend(src.into_iter().filter(|id| !named.contains(id)));
        }
        for (&id, pack) in &plan.model.packs {
            if full.packs.insert(id, *pack).is_some_and(|p| p != *pack) {
                return Err(invalid("upgrade pack collision").into());
            }
        }
        full.functions.extend(std::mem::take(&mut plan.model.functions));
        full.data.extend(std::mem::take(&mut plan.model.data));
        // UpgradeExact never drops data. Only replaced functions can
        // strand a previous row or its pack.
        if plan.report.rows_dropped != 0 { full.prune(); }
        plan.model = full;
        plan.report.compile_only += compile_only;
        Ok(())
    }
}

pub struct PoolPublisher<B: PoolBackend> {
    backend: Arc<B>,
    gate: MutationGate,
    ids: FileIds,
    writer: Mutex<Option<Frozen<B>>>,
    pins: Arc<FilePins>,
    /// The slabs being derived from the last precompile published.
    slabs: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// The slabs' thread holds a lease of the pool: it ends no later than its publisher.
impl<B: PoolBackend> Drop for PoolPublisher<B> {
    fn drop(&mut self) { self.finish_slabs(); }
}

/// Waits for the slabs of the last precompile published, however the scope that holds it ends: a
/// process keeps its publisher, and with it their thread.
#[must_use]
pub(crate) struct SlabsEnd<'a, B: PoolBackend>(&'a PoolPublisher<B>);

impl<B: PoolBackend> Drop for SlabsEnd<'_, B> {
    fn drop(&mut self) { self.0.finish_slabs(); }
}

impl PoolPublisher<DesktopPool> {
    /// A resumable store never replaces the last launchable image. The
    /// compiler keeps all staged packs claimed even across a lost compare.
    pub(super) fn checkpoint(&self, request: PublishRequest<'_>, seal: &relax_pool_wire::recipe::AppSeal,
        model: &IndexModel, base: &mut super::pool_index::InstallBase) -> Result<bool, String> {
        if request.source.seal != seal.source_seal || !model.apps.is_empty() { return Err("unsealed checkpoint".into()); }
        let key = (super::pool_index::checkpoint_key(seal.key), super::pool_index::seal_id(seal).map_err(|e| e.to_string())?);
        let result = self.write(request, |tx, w| pool_pack::publish_rebased(tx, w, |inc| {
            let catalog = inc.map(pool_pack::Incumbent::catalog).transpose()?.unwrap_or_default();
            if !base.can_save(&catalog, seal.key, key.1) { return Ok(None); }
            if model.packs.iter().any(|(id, entry)| catalog.packs.get(id).is_some_and(|p| p != entry)) {
                return Err(invalid("conflicting checkpoint pack").into());
            }
            let page = pool_pack::PageEdit { model: model.clone(), store: Some(key), replaces: None, written: None };
            Ok(Some(pool_pack::PagedPlan { base: inc.map(|i| i.selector), catalog, pages: vec![page], packs: Vec::new(),
                advertise_previous: !inc.is_some_and(|i| matches!(i.root, pool_pack::Root::Old)), report: Default::default() }))
        }), Ok);
        match result {
            PublishOutcome::Committed(Some(p)) => {
                base.checkpoint = Some(p.selector.current.generation);
                Ok(true)
            }
            PublishOutcome::Committed(None) => Ok(false),
            other => Err(format!("pool checkpoint: {other:?}")),
        }
    }

    pub(super) fn begin_install(&self) -> Result<(Arc<DesktopPool>, DesktopStage), String> {
        self.gate.check().map_err(|e| e.to_string())?;
        Ok((self.backend.clone(), self.backend.begin_stage().map_err(|e| e.to_string())?))
    }

    pub fn source_sequence(&self) -> u64 { self.backend.source_sequence() }
    pub fn note_source_mutation(&self) { self.backend.note_source_mutation() }

    pub(crate) fn recover(&self, cancel: &dyn Cancel) -> Result<Self, String> {
        let backend = self.backend.remount()?;
        self.reopen(backend, cancel).map_err(|e| e.to_string())
    }
}

impl<B: LiveBackend> PoolPublisher<B> {
    /// LiveBackend::detach
    pub fn detach(&self, lease: &GenerationLeaseGuard<B>, files: &[PoolFile]) -> Result<super::pool_live::ReadFile, PoolError> {
        if !Arc::ptr_eq(&lease.backend, &self.backend) { return Err(PoolError::NotFound) }
        self.backend.detach(&lease.lease, files)
    }
}

impl<B: PoolBackend> PoolReader for PoolPublisher<B> {
    type Lease = GenerationLeaseGuard<B>;

    fn pin_generation(&self) -> Result<Option<Self::Lease>, PoolError> {
        Ok(self.backend.pin_generation()?.map(|lease| GenerationLeaseGuard { lease, backend: self.backend.clone() }))
    }

    fn pin_unrepaired(&self) -> Result<Option<Self::Lease>, PoolError> {
        Ok(self.backend.pin_unrepaired()?.map(|lease| GenerationLeaseGuard { lease, backend: self.backend.clone() }))
    }

    fn file_len(&self, lease: &Self::Lease, file: PoolFile) -> Result<u64, PoolError> {
        lease.file_len(file)
    }

    fn map_file(&self, lease: &Self::Lease, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        if !Arc::ptr_eq(&lease.backend, &self.backend) { return Err(PoolError::NotFound) }
        self.backend.map_file(&lease.lease, file)
    }

    fn read_at(&self, lease: &Self::Lease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        lease.read_at(file, offset, out)
    }
}

// This view exists only under the writer lock. It measures actual COW lengths
// at the write boundary, including the root and excluding deduplicated files.
struct Transaction<'a, B: PoolBackend> {
    pool: &'a PoolPublisher<B>,
    request: PublishRequest<'a>,
    bytes: Cell<u64>,
    // Claims on any accelerated image and its packs pass to stage_plan,
    // including the guard retained if publication's result is unknown.
    claimed: Cell<Option<B::Stage>>,
    recorded: Cell<Option<Box<RecordedImage>>>,
    /// The slabs of the image this attempt writes. They end with it unless it commits.
    slabs: Cell<Option<slab_build::Linking>>,
}

impl<B: PoolBackend> PoolReader for Transaction<'_, B> {
    type Lease = GenerationLeaseGuard<B>;

    fn pin_generation(&self) -> Result<Option<Self::Lease>, PoolError> { self.pool.pin_generation() }
    fn pin_unrepaired(&self) -> Result<Option<Self::Lease>, PoolError> { self.pool.pin_unrepaired() }
    fn file_len(&self, lease: &Self::Lease, file: PoolFile) -> Result<u64, PoolError> { lease.file_len(file) }
    fn map_file(&self, lease: &Self::Lease, file: PoolFile) -> Result<Option<Arc<dyn relax_pool_wire::MappedBytes>>, PoolError> {
        self.pool.map_file(lease, file)
    }
    fn read_at(&self, lease: &Self::Lease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
        lease.read_at(file, offset, out)
    }
}

impl<B: PoolBackend> PoolStager for Transaction<'_, B> {
    type Stage = B::Stage;

    fn paged_index(&self) -> bool { self.pool.backend.paged_index() }

    fn begin_stage(&self) -> Result<Self::Stage, PoolError> {
        self.claimed.take().map_or_else(|| self.pool.backend.begin_stage(), Ok)
    }

    fn stage_immutable(&self, stage: &mut Self::Stage, file: PoolFile, bytes: &[u8], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
        let result = self.pool.backend.stage_immutable(stage, file, bytes, cancel)?;
        self.account(result, bytes.len() as u64)
    }
}

impl<B: PoolBackend> Transaction<'_, B> {
    fn account(&self, result: StageOutcome, len: u64) -> Result<StageOutcome, PoolError> {
        if result == StageOutcome::Written {
            self.bytes.set(self.bytes.get().checked_add(len).ok_or(WireError::Overflow { field: "COW bytes" })?);
        }
        Ok(result)
    }

    // The ordinary collision fallback has no binding projection.
    // Publishing it would also lose a precompiled image's slot namespace.
    fn require_fast_page(&self) -> Result<(), PoolOpError> {
        let image = self.recorded.take().ok_or(PoolError::Exists)?;
        self.recorded.set(Some(image));
        Ok(())
    }

    fn stage_page(&self, stage: &mut B::Stage, file: PoolFile, parts: &[&[u8]], span: Option<IndexSpan<'_>>, cancel: &dyn Cancel)
        -> Result<StageOutcome, PoolError> {
        let len = parts_len(parts)?;
        let result = self.pool.backend.stage_page(stage, file, parts, span, cancel)?;
        self.account(result, len)
    }
}

impl<B: PoolBackend> ComparePublish for Transaction<'_, B> {
    fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<Commit, PoolError> {
        check_cancel(self.request.cancel)?;
        if *source != self.request.source { return Err(invalid("publication source").into()); }
        self.pool.backend.compare(expected, source, self.request.overlay_gen, candidate)
    }
}

impl<B: PoolBackend> PoolPublisher<B> {
    pub(crate) fn new(backend: B) -> Self {
        Self { backend: Arc::new(backend), gate: MutationGate::new(), ids: FileIds::new(),
            writer: Mutex::new(None), pins: Arc::default(), slabs: Mutex::new(None) }
    }

    pub fn is_frozen(&self) -> bool { self.gate.is_frozen() }

    /// Keep a file from this lease open beyond the lifetime of the generation.
    pub fn pin_file(&self, lease: &GenerationLeaseGuard<B>, file: PoolFile) -> Result<Arc<File>, PoolError> {
        if !Arc::ptr_eq(&lease.backend, &self.backend) { return Err(PoolError::NotFound) }
        let handle = self.backend.stored_file(&lease.lease, file)?;
        self.pins.note(file, &handle);
        Ok(handle)
    }

    fn write<'a, T>(&'a self, request: PublishRequest<'a>,
        plan: impl FnOnce(&Transaction<'a, B>, &Writer<'_>) -> Result<Option<Published<Transaction<'a, B>>>, PoolOpError>,
        finish: impl FnOnce(Option<Publication>) -> Result<T, PoolOpError>) -> PublishOutcome<T> {
        let mut holds = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = Transaction { pool: self, request, bytes: Cell::new(0), claimed: Cell::new(None),
            recorded: Cell::new(None), slabs: Cell::new(None) };
        let w = Writer { gate: &self.gate, ids: &self.ids, fence: &|| request.source, attempts: request.attempts, cancel: request.cancel };
        let result = self.gate.check().and_then(|()| {
            check_cancel(request.cancel)?;
            plan(&tx, &w)
        });
        let publication = match result {
            Ok(Some(Published::Unknown(h))) => {
                // publish_rebased froze the gate. Retain the guards before unlocking,
                // even if the caller immediately discards the outcome.
                *holds = Some(Frozen { incumbent: h.lease, _claims: h.stage, candidate: h.candidate });
                return PublishOutcome::Indeterminate { expected: h.expected, candidate: h.candidate };
            }
            Ok(Some(Published::Committed { selector, report, attempts })) =>
                Some(Publication { selector, report, attempts, temporary_cow_bytes: tx.bytes.get() }),
            Ok(None) => None,
            Err(PoolOpError::Contended { attempts }) => return PublishOutcome::Contended { attempts },
            Err(error) => return PublishOutcome::Failed { error, committed: None },
        };
        let committed = publication.as_ref().map(|p| p.selector);
        match finish(publication) {
            Ok(value) => PublishOutcome::Committed(value),
            Err(error) => PublishOutcome::Failed { error, committed },
        }
    }

    pub fn publish_promotion(&self, request: PublishRequest<'_>, batch: &MergeBatch<'_>, prove: &mut Prove<'_>, goals: &PackGoals)
        -> PublishOutcome<Publication> {
        self.write(request, |tx, w| pool_pack::publish_merge(tx, w, batch, prove, goals).map(Some), required)
    }
}

impl<B: PoolBackend> PoolPublisher<B> {
    /// The matching cold run can reuse its own election once. The publisher
    /// itself survives runs and must never retain an app's compiler state.
    /// `dispatch_abi` is the ABI the batch's records were proved against.
    pub(super) fn publish_image(&self, request: PublishRequest<'_>, batch: &MergeBatch<'_>, dispatch_abi: Digest32,
        prove: &mut Prove<'_>, mut checked: CheckedSymbols, retained: &mut Option<Box<RecordedImage>>,
        source_current: impl Fn() -> bool) -> PublishOutcome<Publication> {
        let (recipe, bindings) = match batch.apps.as_slice() {
            [AppChange::Install { recipe, bindings }] => (recipe, bindings),
            [AppChange::UpgradeExact { source, recipe, bindings }] => {
                if *source != request.source { return PublishOutcome::Failed { error: PoolOpError::SourceMoved, committed: None }; }
                (recipe, bindings)
            }
            _ => return PublishOutcome::Failed { error: invalid("pool image").into(), committed: None },
        };
        let offline = checked.is_install();
        let prewarmed = checked.prewarmed;
        let global = checked.global;
        let placed = checked.placed.clone();
        // An offline compiler proves its records against this host's ABI.
        if offline && recipe.seal.abi != crate::codegen_id::pool_abi().0 {
            return PublishOutcome::Failed { error: invalid("offline install ABI").into(), committed: None };
        }
        if !offline && !self.backend.paged_index() {
            return self.publish_promotion(request, batch, prove, &PackGoals::default());
        }
        // A release image is read by its sealed startup pack and by hydration in pack order, so
        // its cold frames share compression across bodies, with or without a startup profile. A
        // recorded desktop run also needs fast probes of individual alternatives.
        let release = recipe.seal.key.profile_digest == release_profile();
        let goals = if release { PackGoals::release() }
            else if recipe.startup.is_empty() && !recipe.order.is_empty() { PackGoals::store() } else { desktop_goals() };
        // Reading every other image of the store is for the machine that builds them all.
        let share = if !release { Share::None } else if cfg!(feature = "makepados") { Share::Install } else { Share::Store };
        let compact = checked.dictionary.is_some();
        let slots = checked.slots.len();
        let mut linking = None;
        let published = self.write(request, |tx, w| {
            let committed = pool_pack::publish_rebased(tx, w, |inc| {
                // A rebase must retain the structural identities that occur
                // only in proofs, outside the binding column.
                if let Some(previous) = tx.recorded.take() { checked.arena = previous.checked.arena; }
                drop(tx.slabs.take());
                if offline { crate::pack::release_scratch(); }
                let expanded;
                let mut column = None;
                let mut started = None;
                let mut proposal = batch;
                let built = checked.packs.take();
                let plan = if let Some(packs) = &placed {
                    checked.placed = Some(packs.clone());
                    let projection = if compact { Some(Projection::new(bindings, slots, packs)?) } else { None };
                    if let (Some(projection), Some(dictionary)) = (projection, checked.dictionary.as_mut()) {
                        // Only the executable ordinals participate in election.
                        // The immutable metadata never needs a BindingModel.
                        let arena = &checked.arena;
                        let refs = &checked.slots;
                        let pool = if offline && !release { self.backend.slab_pool() } else { None };
                        // (the slabs' thread holds the packs decoded from then on)
                        let early = pool.is_some() && backs(beside_need(packs.heads.values().map(|p| p.entry.file_len).sum(), table_bytes(bindings.iter().map(|b| b.identity.len()), slots)));
                        let (plan, tables, slabs) = crate::pool::scope(|scope| {
                            let dict = scope.spawn(|| dictionary.encode(arena, global));
                            let index = scope.spawn(|| projection.index(arena, refs, packs));
                            let slabs = pool.as_ref().map(|pool| scope.spawn(|| slab_build::Ahead::name(pool.layout().root(), recipe.seal, request.source.sequence, packs, arena, refs,
                                projection.names, projection.rest)
                                .ok().and_then(|ahead| ahead.start(pool, early))));
                            let names = pool_pack::map_data(projection.names, |_, b| Ok::<_, WireError>(b.clone()))?;
                            let election = projection.batch(batch, recipe, names);
                            let plan = pool_pack::plan_install(inc, &election, packs, built, true, &desktop_goals(), w.ids, w.cancel)?;
                            dict.join().map_err(|_| invalid("dictionary worker"))??;
                            // (an app without them gets its slabs from its image)
                            let slabs = slabs.and_then(|job| job.join().unwrap_or_else(|e| std::panic::resume_unwind(e)));
                            Ok::<_, PoolOpError>((plan, index.join().map_err(|_| invalid("symbol worker"))??, slabs))
                        })?;
                        started = slabs;
                        column = Some(tables);
                        plan
                    } else {
                        // A lost compare discarded the prepared dictionary.
                        // Recreate the complete ordinary proposal only here.
                        if let Some(projection) = projection {
                            expanded = projection.expand(batch, recipe, &checked.arena)?;
                            proposal = &expanded;
                        }
                        pool_pack::plan_install(inc, proposal, packs, built, false, &desktop_goals(), w.ids, w.cancel)?
                    }
                } else {
                    pool_pack::plan_merge(tx, inc, batch, prove, &goals, w.ids, share, w.cancel)?
                };
                if offline && !matches!(&plan, pool_pack::Plan::Pages(p) if p.report.refused.is_empty()) {
                    return Err(invalid("refused offline install").into());
                }
                if plan.app(&recipe.seal.key).map(|a| a.recipe.seal) != Some(recipe.seal) { return Err(PoolOpError::SourceMoved); }
                // The packs own their bytes. Index projection uses the
                // decoded lengths; only a rebase reads the objects again.
                checked.global = global;
                checked.prewarmed = prewarmed;
                let plan = crate::pool::scope(|scope| {
                    // Scratch pages go back beside the staging.
                    scope.spawn(|| if crate::pack::release_scratch() != 0 { crate::memstat::release_unused_heap_pages(); });
                    self.fast_pages(tx, inc, plan, w, proposal, dispatch_abi, None, std::mem::take(&mut checked), column, started)
                })?;
                if offline { tx.require_fast_page()?; }
                // An offline compiler has no live file watch. Recheck the
                // checkout after staging, before advancing the selector.
                if !source_current() { return Err(PoolOpError::SourceMoved); }
                Ok(Some(plan))
            })?;
            *retained = tx.recorded.take();
            linking = tx.slabs.take();
            Ok(committed)
        }, required);
        if let (true, PublishOutcome::Committed(done)) = (offline && !release, &published) {
            self.finish_slabs();
            let image = retained.as_deref_mut().filter(|_| linking.is_some());
            let next = image.and_then(|image| {
                // Nothing reads the walk's symbols again: the slabs' names were made of them.
                let walked = Arc::into_inner(std::mem::take(&mut image.checked.arena)).unwrap_or_default();
                self.backend.publish_slabs(linking.take()?, done.selector.current, &image.page.entry(recipe.seal.key), walked)
            }).or_else(|| self.backend.derive_slabs(&recipe.seal, request.source.sequence));
            let raced = std::mem::replace(&mut *self.slabs.lock().unwrap_or_else(|e| e.into_inner()), next);
            // (another publication of this process started its own meanwhile)
            if let Some(raced) = raced { let _ = raced.join(); }
        }
        published
    }

    fn fast_pages(&self, tx: &Transaction<'_, B>, inc: Option<&pool_pack::Incumbent<'_, Transaction<'_, B>>>,
        plan: pool_pack::Plan, w: &Writer<'_>, batch: &MergeBatch<'_>, dispatch_abi: Digest32, prior: Option<Prior>,
        checked: CheckedSymbols, column: Option<ProjectedTables<'_>>, slabs: Option<slab_build::Linking>)
        -> Result<pool_pack::Plan, PoolOpError> {
        use relax_pool_wire::frame::PackLayout;
        use relax_pool_wire::page::BlockPack;
        let pool_pack::Plan::Pages(mut next) = plan else { return Ok(plan) };
        let [edit] = next.pages.as_mut_slice() else { return Ok(next.into()) };
        // Release images have no canonical data pack. A merge can have placed new
        // functions and data together. Split those packs before staging any file.
        let release = matches!(prior, Some(Prior::Image(..))) || edit.store.is_none()
            && matches!(batch.apps.as_slice(), [AppChange::Install { .. }])
            && super::pool_index::only_app(&edit.model)?.0.profile_digest == release_profile();
        if release {
            let model = &mut edit.model;
            let with_data: FxHashSet<_> = model.data.values().map(|d| d.locator.pack_id).collect();
            let mut output = Vec::new();
            for p in next.packs {
                if !with_data.contains(&p.entry.pack_id) { output.push(p); continue; }
                model.packs.remove(&p.entry.pack_id);
                let (sharers, mut functions): (Vec<_>, Vec<_>) = model.functions.values_mut()
                    .filter(|f| f.locator.pack_id == p.entry.pack_id).partition(|f| model.shared.contains(&f.object_id));
                if functions.is_empty() { continue; }
                functions.sort_unstable_by_key(|f| (f.locator.frame_id, f.locator.raw_offset));
                let stream = PackStream::open(&p.bytes, &p.entry)?;
                let lines = functions.iter().map(|f| stream.lines(&f.locator, &f.object_id)).collect::<Result<Vec<_>, _>>()?;
                let records = functions.iter().zip(&lines).map(|(f, lines)| Ok(stream.function(f)?.with_lines(lines))).collect::<Result<Vec<_>, WireError>>()?;
                let owners: FxHashMap<_, _> = functions.iter().map(|f| ((f.locator.frame_id, f.locator.raw_offset), f.object_id)).collect();
                let mut shared = pool_pack::LineSharers::new();
                for f in &sharers {
                    let owner = owners.get(&(f.locator.frame_id, f.locator.raw_offset)).ok_or(invalid("shared image record"))?;
                    shared.entry(*owner).or_default().push((f.object_id, stream.lines(&f.locator, &f.object_id)?));
                }
                let (packs, mut locations) = pool_pack::build_shared_packs(&records, &shared, &PackGoals::release(), w.ids)?;
                let mut moved = FxHashMap::default();
                for f in functions {
                    let at = locations.remove(&f.object_id).ok_or(invalid("image function"))?;
                    moved.insert((f.locator.frame_id, f.locator.raw_offset), at);
                    f.locator = at;
                }
                for f in sharers { f.locator = *moved.get(&(f.locator.frame_id, f.locator.raw_offset)).ok_or(invalid("shared image record"))?; }
                for p in packs {
                    if model.packs.insert(p.entry.pack_id, p.entry).is_some() { return Err(PoolError::Exists.into()); }
                    output.push(p);
                }
            }
            next.packs = output;
            let mut live: FxHashSet<_> = model.functions.values().map(|f| f.locator.pack_id).collect();
            if let Some(p) = &checked.placed { live.extend(p.bodies.iter().map(|(_, f)| f.entry.locator.pack_id)); }
            model.packs.retain(|id, _| live.contains(id));
        }
        let [page] = next.pages.as_slice() else { return Ok(next.into()) };
        if page.store.is_some() { return Ok(next.into()); }
        let (key, app) = super::pool_index::only_app(&page.model)?;
        if app.recipe.seal.source_seal != tx.request.source.seal { return Err(PoolOpError::SourceMoved); }
        let generation = next.base.map_or(Some(1), |s| s.current.generation.checked_add(1))
            .ok_or(WireError::Overflow { field: "generation" })?;
        let mut proofs = BTreeMap::new();
        if let Some(packed) = &checked.placed {
            for (&id, &head) in &packed.heads {
                if page.model.packs.get(&id) == Some(&head.entry) { proofs.insert(id, head); }
            }
        }
        let map = |id| {
            let lease = inc.ok_or(PoolError::NotFound)?.lease;
            tx.map_file(lease, PoolFile { kind: PoolFileKind::Pack, id })?.ok_or(PoolError::NotFound)
        };
        let (prior, inherited) = match prior {
            Some(Prior::Image(image, symbols, baked, makers)) => {
                for &p in &image.packs {
                    if page.model.packs.get(&p.entry.pack_id) == Some(&p.entry) { proofs.insert(p.entry.pack_id, p); }
                }
                (None, Some(release::Base { image, map: &map, symbols, baked, makers }))
            }
            Some(Prior::Tables(page)) if page.fast_link() => (Some(page), None),
            _ => (None, None),
        };
        if let Some(old) = &prior {
            for i in 0..old.fast_launch()?.pack_heads.len() {
                let proof = old.fast_pack(i as u32)?;
                let k = proof.entry.pack_id;
                if page.model.packs.get(&k) == Some(&proof.entry) { proofs.insert(k, proof); }
            }
        }
        for p in &next.packs {
            check_cancel(w.cancel)?;
            if next.catalog.packs.contains_key(&p.entry.pack_id) { return Ok(next.into()); }
            proofs.insert(p.entry.pack_id, p.block_entry()?);
        }
        // New bodies bring their shapes. A winner in an incumbent pack that
        // no earlier fast page proved has its record decoded from that pack.
        let mut shapes = FxHashMap::with_capacity_and_hasher(batch.functions.len(), Default::default());
        let mut missing = BTreeMap::new();
        if let Some(base) = &inherited {
            for slot in 0..base.image.total_syms() {
                check_cancel(w.cancel)?;
                let row = base.image.row(slot)?;
                if row.raw_len != 0 {
                    shapes.insert(row.object_id, BodyShape { code_len: row.code_len, unwind_len: row.unwind_len,
                        code_align: row.code_align, reloc_count: row.reloc_count });
                }
            }
        }
        if checked.placed.is_none() {
            for f in &batch.functions { shapes.insert(f.record.object_id, BodyShape::of(&f.record)?); }
            if page.model.packs.keys().any(|id| !proofs.contains_key(id)) {
                for f in page.model.functions.values() {
                    if !proofs.contains_key(&f.locator.pack_id) {
                        missing.entry(f.locator.pack_id).or_insert_with(Vec::new).push(f);
                    }
                }
            }
        }
        for (&id, &entry) in &page.model.packs {
            if proofs.contains_key(&id) { continue; }
            let inc = inc.ok_or(invalid("pack without generation"))?;
            let file = PoolFile { kind: PoolFileKind::Pack, id };
            let bytes = pool_pack::read_whole(entry.file_len, w.cancel, &mut |at, out| tx.read_at(inc.lease, file, at, out))?;
            if let Some(functions) = missing.remove(&id) {
                // The stream checks the length and digest of the whole pack.
                let stream = PackStream::open(&bytes, &entry)?;
                for f in functions {
                    check_cancel(w.cancel)?;
                    let body = match stream.function(f)? {
                        PackRecord::Plain(Record::Fn(body)) | PackRecord::Stamped(StampedFnRecord { body, .. }) => body,
                        _ => return Err(invalid("reused function record").into()),
                    };
                    if body.fn_code_key != f.fn_code_key || body.cert_digest != f.cert_digest || body.verdict != f.verdict {
                        return Err(invalid("reused function pairing").into());
                    }
                    shapes.insert(f.object_id, BodyShape::of(&body)?);
                }
            } else if pool_pack::digest(&bytes) != entry.sha256 { return Err(invalid("reused pack digest").into()); }
            let head = bytes.get(..PackLayout::HEAD_LEN).ok_or(invalid("short reused pack"))?;
            proofs.insert(id, BlockPack { entry, head_sha256: pool_pack::digest(head) });
        }
        if !missing.is_empty() { return Err(invalid("function without a pack").into()); }
        let model = &page.model;
        // The cold tables and the projection each expand the identities and
        // rows. Build both at once only when the host can back the two.
        let raw = table_bytes(app.bindings.iter().map(|b| b.identity.len()), model.functions.len());
        let parallel = !release && backs(raw.checked_mul(2));
        let id = w.ids.next();
        let begin = std::time::Instant::now();
        let mut stage = tx.begin_stage()?;
        let pack_count = next.packs.len();
        let projection = column.as_ref().map(|tables| tables.projection);
        let settled = match &prior {
            Some(old) => old.is_settled()
                && batch.functions.iter().all(|f| f.record.verdict.rank >= relax_pool_wire::TierRank::O3Baseline),
            // (a lost compare drops the projection, not the walk that placed these bodies)
            None => checked.placed.is_some(),
        };
        let mut column = column;
        let written = crate::pool::scope(|scope| -> Result<_, PoolOpError> {
            let tables = parallel.then(|| {
                let column = column.take();
                scope.spawn(move || cold_tables(model, column))
            });
            // Pack contents are final. Stage them alongside the canonical
            // index, retaining the file claims through selector publication.
            for p in &next.packs {
                let file = PoolFile { kind: PoolFileKind::Pack, id: p.entry.pack_id };
                match tx.stage_immutable(&mut stage, file, &p.bytes, w.cancel) {
                    Ok(StageOutcome::Written) => {}
                    // Let the normal stager reassign conflicting pack ids and
                    // rewrite the canonical locators together.
                    Ok(StageOutcome::Present) | Err(PoolError::Exists) => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
            }
            // The staged immutable files now own their bytes. No collision
            // can send us back to the normal pack stager after this point.
            next.packs.clear();
            let packs = begin.elapsed();
            // All the slabs hold is in the pool now. Link them beside the image where the host can back both.
            if let Some(mut slabs) = slabs {
                let held = model.packs.values().map(|p| p.file_len).sum();
                if self.backend.link_slabs(&mut slabs, model, &proofs, parallel && backs(beside_need(held, raw))) { tx.slabs.set(Some(slabs)); }
                relax_base::test_point!("slabs-linking");
            }
            if !parallel { staging_room(raw)?; }
            let base = checked.placed.as_ref().and_then(|_| self.backend.layout()).and_then(|layout| {
                next.catalog.pages(key, relax_pool_wire::page::PageKind::Image)
                    .find(|p| !next.catalog.bases.contains_key(&p.file))
                    .and_then(|page| super::pool_delta::Base::open(layout, page.entry(key)))
            });
            let mut sink = PageSink { tx, startup: None, stage: &mut stage, early: checked.placed.is_some() && base.is_none(), base, catalog: &next.catalog,
                key, ids: w.ids, cancel: w.cancel, packs: (pack_count, packs) };
            fast_image(model, release.then_some(batch), shapes, dispatch_abi, prior, inherited, checked, projection, settled, &proofs, page.written.unwrap_or(generation), id, w.cancel,
                &mut sink, move || match tables {
                    Some(job) => job.join().map_err(|_| invalid("cold index worker"))?,
                    None => cold_tables(model, column),
                }).map(|(image, checked)| Some((image, checked, sink.base.map(|b| b.entry.file), sink.startup)))
        })?;
        let Some((image, checked, base, startup)) = written else { return Ok(next.into()) };
        if let Some(pack) = startup {
            next.catalog.packs.insert(pack.pack_id, pack);
            next.report.packs_written += 1;
            next.report.bytes_written += pack.file_len;
        }
        if let Some(base) = base { next.catalog.bases.insert(image.file, base); }
        next.catalog.add(key, image.clone(), page.replaces, &page.model.packs);
        let model = next.pages.pop().unwrap().model;
        tx.recorded.set(Some(Box::new(RecordedImage { selected: None, page: image, model, checked })));
        tx.claimed.set(Some(stage));
        Ok(next.into())
    }
}

/// fast_image hands over its sealed page in two steps: the binding table
/// at its final offset, when the backend can place it before the rest of
/// the file, then the whole file under an index id no catalog row names.
struct PageSink<'s, 't, B: PoolBackend> {
    tx: &'s Transaction<'t, B>,
    stage: &'s mut B::Stage,
    early: bool,
    base: Option<super::pool_delta::Base>,
    catalog: &'s super::pool_index::CatalogModel,
    key: AppKey,
    ids: &'s FileIds,
    cancel: &'s dyn Cancel,
    packs: (usize, std::time::Duration),
    startup: Option<relax_pool_wire::index::PackEntry>,
}

impl<B: PoolBackend> PageSink<'_, '_, B> {
    fn place<'a>(&self, file: FileId16, offset: u64, bytes: &'a [u8]) -> Result<Option<IndexSpan<'a>>, PoolError> {
        let file = PoolFile { kind: PoolFileKind::Index, id: file };
        self.tx.pool.backend.stage_span(&*self.stage, file, offset, bytes, self.cancel)
    }

    fn finish(&mut self, key: AppKey, image: &mut super::pool_index::PageModel, parts: &[&[u8]], mut span: Option<IndexSpan<'_>>)
        -> Result<(), PoolOpError> {
        if key != self.key { return Err(invalid("fast image key").into()); }
        let begin = std::time::Instant::now();
        loop {
            check_cancel(self.cancel)?;
            if !self.catalog.apps.values().flatten().any(|e| e.file == image.file) {
                let file = PoolFile { kind: PoolFileKind::Index, id: image.file };
                match self.tx.stage_page(&mut *self.stage, file, parts, span.take(), self.cancel) {
                    Ok(StageOutcome::Written) => break,
                    Ok(StageOutcome::Present) | Err(PoolError::Exists) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            span.take();
            image.file = self.ids.next();
        }
        if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            let (count, packs) = self.packs;
            eprintln!("relax pool: staged {} packs in {:.1} ms, image in {:.1} ms",
                count, packs.as_secs_f64() * 1e3, begin.elapsed().as_secs_f64() * 1e3);
        }
        Ok(())
    }
}

impl<B: PoolBackend> PoolPublisher<B> {
    /// A run's publication in its app's store, of a paged pool.
    pub fn publish_live(&self, request: PublishRequest<'_>, change: &LiveChange<'_>) -> PublishOutcome<Publication> {
        self.write(request, |tx, w| {
            if request.source.seal.is_zero() { return Err(PoolOpError::SourceMoved); }
            pool_pack::publish_rebased(tx, w, |inc| pool_pack::plan_live(inc, change, &PackGoals::store(), w.ids, w.cancel).map(Some))
        }, required)
    }

    pub fn retire_app(&self, request: PublishRequest<'_>, key: AppKey) -> PublishOutcome<Publication> {
        self.write(request, |tx, w| pool_gc::retire_app(tx, w, key).map(Some), required)
    }

    /// Waits for the slabs of the last precompile published.
    pub(super) fn finish_slabs(&self) {
        let slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(slabs) = slabs { let _ = slabs.join(); }
    }

    pub(super) fn slabs_end(&self) -> SlabsEnd<'_, B> { SlabsEnd(self) }

    /// Dropping the advertised fallback is a separate policy decision from compaction.
    pub fn retire_previous(&self, request: PublishRequest<'_>) -> PublishOutcome<Option<Publication>> {
        // A precompile's last step: its process ends next, and would take the slabs' thread along.
        self.finish_slabs();
        self.write(request, |tx, w| pool_gc::retire_previous(tx, w), Ok)
    }

    /// With no compaction policy this only accounts or sweeps. Never sweep after
    /// an uncertain or rejected compaction, or on an incomplete reachability mark.
    pub fn run_gc_and_compact(&self, request: PublishRequest<'_>, policy: &GcPolicy, compact: Option<&CompactPolicy>) -> PublishOutcome<Collection> {
        self.write(request, |tx, w| match compact {
            Some(p) => pool_gc::compact_packs(tx, w, p),
            None => Ok(None),
        }, |compaction| {
            let files = self.backend.collect(&self.gate, policy, request.cancel)?;
            let unlinked_pinned_bytes = self.backend.layout().map_or(Ok(0), |layout| self.pins.unlinked(layout))?;
            let temporary_cow_bytes = compaction.as_ref().map_or(0, |p| p.temporary_cow_bytes);
            Ok(Collection { files, unlinked_pinned_bytes, temporary_cow_bytes, compaction })
        })
    }
}

// A desktop demand probe usually reads one record, with no locality
// between consecutive calls. Keep the whole record when it exceeds a page.
pub(super) fn desktop_goals() -> PackGoals {
    PackGoals { frame_raw: 4 << 10, ..PackGoals::store() }
}

impl<B: LiveBackend> PoolPublisher<B> {
    /// A sparse write owns proofs for the new builds only. Rebase them
    /// against the checked winners of the same sealed image, reading its
    /// tables once per compare attempt.
    pub(super) fn publish_delta(&self, request: PublishRequest<'_>, image: &crate::jit::cache_target::TargetPool,
        retained: &mut Option<Box<RecordedImage>>) -> PublishOutcome<Publication> {
        use relax_pool_wire::page::PageKind;
        use pool_pack::{PageEdit, PagedPlan, Plan};
        self.write(request, |tx, w| {
            let seal = image.recipe.seal;
            let key = seal.key;
            if request.source.seal != seal.source_seal { return Err(PoolOpError::SourceMoved); }
            let committed = pool_pack::publish_rebased(tx, w, |inc| crate::pool::scope(|scope| {
                tx.recorded.take();
                let t = std::time::Instant::now();
                let ms = || t.elapsed().as_secs_f64() * 1e3;
                let inc = inc.ok_or(PoolOpError::NoApp { key })?;
                let catalog = inc.catalog()?;
                let incumbent = catalog.pages(key, PageKind::Image).next().ok_or(PoolOpError::NoApp { key })?;
                let entry = incumbent.entry(key);
                if entry.seal != super::pool_index::seal_id(&seal)? { return Err(PoolOpError::SourceMoved); }
                let page = Prior::open(&*self.backend, &inc.lease.lease, &entry, image, w.cancel)?;
                let records = scope.spawn(|| image.checked_records());
                let saved = retained.take();
                // A sealed image has no canonical data pack. Even a matching
                // receipt is not a complete input for a new image.
                let base = match &page {
                    Prior::Image(map, ..) => {
                        drop(saved);
                        Some(release::election(map, &catalog, &seal, image.abi, w.cancel)?)
                    }
                    Prior::Tables(_) => saved.filter(|old| old.checked.placed.is_none() && &old.page == incumbent
                        && old.model.packs.iter().all(|(id, p)| catalog.packs.get(id) == Some(p)))
                        .map(|old| (old.model, old.checked)),
                };
                let local = base.is_some() && matches!(page, Prior::Tables(_));
                let scratch;
                let (index, affected, symbols, recipe, bindings) = if let Some((model, checked)) = base {
                    let (affected, part, recipe, bindings) = Affected::project(model, image, w.cancel)?;
                    scratch = part.tables()?;
                    let tables = scratch.iter().filter(|(_, b)| !b.is_empty())
                        .map(|(s, bytes)| relax_pool_wire::index::Page { section: *s, bytes });
                    (Index::from_tables(tables, &WireSha, w.cancel)?, affected, checked, recipe, bindings)
                } else {
                    let Prior::Tables(page) = &page else { return Err(invalid("missing sealed election").into()) };
                    let mut symbols = CheckedSymbols::default();
                    if page.fast_link() {
                        let lookup = super::pool_source::BindingIndex::open(page)?;
                        symbols.global = lookup.global;
                        if lookup.global.is_some() {
                            symbols.arena = super::pool_source::decode_arena(page.fast_bindings()?.externs.0, lookup.external)?.into();
                        }
                    }
                    (page.open_cold_index(w.cancel)?, None, symbols, image.recipe.clone(), image.bindings.clone())
                };
                let global = symbols.global;
                if global != image.checked.global { return Err(PoolOpError::SourceMoved); }
                let opened = ms();
                if !local { index.check(&WireSha, w.cancel)?; }
                let checked = ms();
                let app = index.app(key)?;
                if index.count(Section::Apps) != 1 || index.recipe(&app)?.seal != seal { return Err(PoolOpError::SourceMoved); }
                // A winner stays proved for this seal only while this host's
                // body feature epochs match its certificate's. The page lists
                // every winner's stamp, so only a retired stamp needs a look
                // at each certificate. This process's last image was proved
                // whole when it was written.
                let mut stale = false;
                if !local {
                    let stamps = match &page {
                        Prior::Image(img, ..) => Some(img.launch()?.feature_stamps),
                        Prior::Tables(page) if page.fast_link() => Some(page.fast_launch()?.feature_stamps),
                        _ => None,
                    };
                    if let Some(stamps) = stamps {
                        for s in stamps.iter() { stale |= !super::pool_cert::features_current(s?); }
                    } else { stale = true; }
                }
                // check() already matched each binding against the sorted
                // function table. Collect only those elected rows in one
                // linear pass, without another search per selected slot.
                // The merge drops retired rows before it asks for a proof.
                let mut proved = FxHashMap::with_capacity_and_hasher(index.count(Section::Functions) as usize + image.functions.len(), Default::default());
                for slot in 0..app.binding_count {
                    let b = index.binding(&app, slot)?;
                    let Some(s) = b.selected else { continue };
                    proved.insert(s.object_id, (b.fn_code_key, s.cert_digest, None));
                }
                for n in 0..index.count(Section::Functions) {
                    let row = index.function(n)?;
                    let Some((family, cert, digest)) = proved.get_mut(&row.object_id) else { continue };
                    if (*family, *cert) != (row.fn_code_key, row.cert_digest) { return Err(invalid("pool upgrade winner").into()); }
                    *digest = Some(row.dep_summary_digest);
                }
                let records = records.join().map_err(|_| invalid("pool proof worker"))?
                    .map_err(|_| invalid("pool upgrade records"))?;
                let batch = image.propose(&index, request.source, recipe, bindings, records)
                    .map_err(|_| invalid("pool upgrade proof"))?;
                for f in &batch.functions {
                    let r = f.record;
                    proved.insert(r.object_id, (r.fn_code_key, r.cert_digest, Some(f.dep_summary_digest)));
                }
                let proved_at = ms();
                let mut merged = pool_pack::merge_retiring(Some((&inc.selector, &index)), stale, &batch, &mut |app, row| {
                    Ok(app == &seal && proved.get(&row.object_id) == Some(&(row.fn_code_key, row.cert_digest, Some(row.dep_summary_digest))))
                }, &desktop_goals(), w.ids)?;
                let elected = ms();
                if let Some(affected) = affected { affected.restore(&mut merged)?; }
                if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("relax pool: delta {} written, {} reused, {} refused, {} retired (retained={local}, open {opened:.1} ms, check {:.1} ms, prove {:.1} ms, merge {:.1} ms, restore {:.1} ms)",
                        merged.report.records_written, merged.report.records_reused, merged.report.refused.len(), merged.report.rows_retired, checked - opened,
                        proved_at - checked, elected - proved_at, ms() - elected);
                }
                let edit = PageEdit { model: merged.model, store: None, replaces: Some(entry.file), written: None };
                let plan = Plan::Pages(PagedPlan { base: merged.base, catalog, pages: vec![edit], packs: merged.packs,
                    advertise_previous: merged.advertise_previous, report: merged.report });
                let sealed = matches!(page, Prior::Image(..));
                let plan = self.fast_pages(tx, Some(inc), plan, w, &batch, image.abi, Some(page), symbols, None, None)?;
                if global.is_some() || sealed { tx.require_fast_page()?; }
                Ok(Some(plan))
            }))?;
            *retained = tx.recorded.take();
            Ok(committed)
        }, required)
    }
}

/// A host may back large allocations on first touch. An address-space
/// reservation alone cannot protect the foreground's physical memory.
pub(crate) fn staging_room(bytes: u64) -> Result<(), PoolError> {
    if crate::jit::available_ram().is_some_and(|n| bytes <= n) { return Ok(()); }
    // A previous stage can have dropped its buffers into the allocator's
    // warm lists. Give their pages back before refusing the next stage.
    crate::memstat::release_unused_heap_pages();
    let available = crate::jit::available_ram().unwrap_or(0);
    if bytes <= available { return Ok(()); }
    eprintln!("relax pool: publication needs {bytes} bytes, {available} available above the host reserve");
    Err(PoolError::NoSpace)
}

use relax_pool_wire::WireWriter;

type ColdTables = Vec<(Section, usize, Vec<u8>)>;

const IDENTITY_HEAD: usize = relax_pool_wire::index::Identity::HEAD_LEN;

/// The streamed proposal binds each family to its name row. The receiver
/// reconstructs the executable identities before these three columns.
#[derive(Clone, Copy)]
struct Projection<'a> {
    names: &'a [BindingSpec],
    proofs: &'a [BindingSpec],
    rest: &'a [BindingSpec],
}

/// The rows the app's table lists, with the canonical hash of each executable one.
struct ProjectedTables<'a> {
    projection: Projection<'a>,
    packs: &'a super::pool_stream::Placements,
    functions: Vec<Digest32>,
    size: usize,
}

impl<'a> Projection<'a> {
    fn new(rows: &'a [BindingSpec], slots: usize, packs: &super::pool_stream::Placements) -> Result<Self, WireError> {
        let (names, tail) = rows.split_at_checked(slots).ok_or(invalid("short packed names"))?;
        let (proofs, rest) = tail.split_at_checked(packs.bodies.len()).ok_or(invalid("short packed proofs"))?;
        if tail.iter().any(|b| !b.fn_code_key.is_zero() || b.mode != relax_pool_wire::LoweringMode::Normal) {
            return Err(invalid("metadata mode"));
        }
        Ok(Self { names, proofs, rest })
    }

    fn batch<'r>(&self, batch: &MergeBatch<'r>, recipe: &pool_pack::RecipeSpec, bindings: Vec<BindingSpec>) -> MergeBatch<'r> {
        MergeBatch { functions: batch.functions.clone(), data: batch.data.clone(),
            apps: vec![AppChange::Install { recipe: recipe.clone(), bindings }] }
    }

    fn expand<'r>(&self, batch: &MergeBatch<'r>, recipe: &pool_pack::RecipeSpec, arena: &super::pool_symbols::SymArena)
        -> Result<MergeBatch<'r>, WireError> {
        use relax_pool_wire::index::Identity;
        let mut bindings = Vec::with_capacity(self.count());
        let mut scratch = Vec::new();
        for b in self.names {
            let name = Identity::decode(&b.identity)?;
            let r = arena.lookup(&name.namespace).ok_or(invalid("missing rebase symbol"))?;
            if name.tag != Identity::NAME || arena.mode(r) != b.mode { return Err(invalid("rebase identity")); }
            let mut bytes = Vec::new();
            arena.identity(arena.krate(r), r, &mut scratch).encode(&mut bytes)?;
            bindings.push(BindingSpec { identity: bytes.into(), fn_code_key: b.fn_code_key, mode: b.mode });
        }
        bindings.extend(self.names.iter().map(|b| BindingSpec { identity: b.identity.clone(),
            fn_code_key: Digest32::ZERO, mode: relax_pool_wire::LoweringMode::Normal }));
        bindings.extend_from_slice(self.proofs);
        bindings.extend_from_slice(self.rest);
        Ok(self.batch(batch, recipe, bindings))
    }

    fn count(&self) -> usize { self.names.len() * 2 + self.proofs.len() + self.rest.len() }

    /// Symbols is a permutation of the *canonical* identity hashes, including
    /// aliases and proof-only rows. Hash one spelling at a time per worker.
    fn index(self, arena: &super::pool_symbols::SymArena, slots: &[CheckedSlot], packs: &'a super::pool_stream::Placements)
        -> Result<ProjectedTables<'a>, WireError> {
        use relax_pool_wire::index::Identity;
        let mut functions = vec![Digest32::ZERO; slots.len()];
        let size = crate::pool::scope(|scope| {
            let mut jobs = Vec::new();
            let per = slots.len().div_ceil(crate::cache::image_workers().max(1)).max(1);
            for (dst, part) in functions.chunks_mut(per).zip(slots.chunks(per)) {
                jobs.push(scope.spawn(move || {
                    let mut scratch = Vec::new();
                    let mut header = [0; IDENTITY_HEAD];
                    let mut size = 0usize;
                    for (dst, slot) in dst.iter_mut().zip(part) {
                        let r = slot.reference;
                        let id = arena.identity(arena.krate(r), r, &mut scratch);
                        let mut writer = relax_pool_wire::SliceWriter::new(&mut header);
                        Identity::encode_header(id.namespace, id.tag, id.payload.len(), &mut writer)?;
                        writer.finish()?;
                        size = size.checked_add(id.encoded_len()).ok_or(invalid("identity bytes"))?;
                        *dst = super::pool_cert::sha(&[&header, id.payload]);
                    }
                    Ok::<_, WireError>(size)
                }));
            }
            total(jobs)
        })?;
        Ok(ProjectedTables { projection: self, packs, functions, size })
    }
}

fn total(jobs: Vec<crate::pool::ScopedJoinHandle<'_, Result<usize, WireError>>>) -> Result<usize, WireError> {
    jobs.into_iter().try_fold(0usize, |n, job| {
        n.checked_add(job.join().map_err(|_| invalid("identity worker"))??).ok_or(invalid("identity bytes"))
    })
}

impl ProjectedTables<'_> {
    /// Hashes the rows that need no symbols, beside the image. The metadata, and the hash of every row.
    fn finish(self, recipe: &pool_pack::RecipeSpec) -> Result<(ColdTable, Vec<Digest32>), WireError> {
        use relax_pool_wire::index::Identity;
        let Self { projection, packs, functions: mut hashes, size } = self;
        let slots = hashes.len();
        hashes.resize(projection.count(), Digest32::ZERO);
        let others = crate::pool::scope(|scope| {
            let mut jobs = Vec::new();
            let per = slots.div_ceil(crate::cache::image_workers().max(1)).max(1);
            let mut tail = &mut hashes[slots..];
            for (rows, proofs) in [(projection.names, false), (projection.proofs, true), (projection.rest, false)] {
                let (out, next) = tail.split_at_mut(rows.len());
                tail = next;
                for (k, (dst, part)) in out.chunks_mut(per).zip(rows.chunks(per)).enumerate() {
                    jobs.push(scope.spawn(move || {
                        let mut size = 0usize;
                        for (i, (dst, row)) in dst.iter_mut().zip(part).enumerate() {
                            // Check each mapped proof in completion order while its bytes
                            // are resident. Election checks the same immutable row by family.
                            if proofs {
                                let id = Identity::decode(&row.identity)?;
                                if id.tag != Identity::CERT || id.namespace != packs.bodies[k * per + i].1.entry.cert_digest {
                                    return Err(invalid("moved packed proof"));
                                }
                            }
                            *dst = row.identity.symbol();
                            size = size.checked_add(row.identity.len()).ok_or(invalid("identity bytes"))?;
                            row.identity.end_row();
                        }
                        Ok::<_, WireError>(size)
                    }));
                }
            }
            total(jobs)
        })?;
        let size = size.checked_add(others).ok_or(invalid("identity bytes"))?;
        Ok((ColdTable::metadata(projection, size, packs, recipe)?, hashes))
    }

    /// Sorting needs only the canonical digests. Overlap it with checking
    /// winners and preparing the launch sections.
    fn symbols(hashes: Vec<Digest32>) -> Result<ColdTable, WireError> {
        let workers = crate::cache::image_workers().max(1);
        let count = hashes.len();
        let mut order: Vec<_> = hashes.iter().enumerate().map(|(i, h)|
            (u64::from_be_bytes(h.0[..8].try_into().unwrap()), i)).collect();
        pool_pack::sort_rows(&mut order, workers, |a, b| a.0.cmp(&b.0).then_with(|| hashes[a.1].cmp(&hashes[b.1])));
        if order.windows(2).any(|p| p[0].0 == p[1].0 && hashes[p[0].1] == hashes[p[1].1]) {
            return Err(invalid("duplicate app symbol"));
        }
        drop(hashes);
        let mut symbols = ColdTable::new(Section::Symbols, count * 8, ColdTable::group()?)?;
        for (_, i) in order { symbols.put_u64(i as u64)?; }
        Ok(symbols)
    }
}

struct ColdTable {
    raw_len: usize,
    group: usize,
    buffer: Vec<u8>,
    block: Option<relax_pool_wire::frame::Lz4Block>,
}

impl ColdTable {
    fn group() -> Result<usize, WireError> {
        crate::cache::image_workers().max(1).checked_mul(8 * relax_pool_wire::fast::BLOCK_SIZE)
            .ok_or(WireError::Overflow { field: "index compression batch" })
    }

    fn metadata(projection: Projection<'_>, size: usize, packs: &super::pool_stream::Placements,
        recipe: &pool_pack::RecipeSpec) -> Result<Self, WireError> {
        use super::pool_data::PoolSymDesc;
        use relax_pool_wire::index::Identity;
        let Projection { names, proofs, rest } = projection;
        let slots = names.len();
        let len = slots.checked_mul(4).and_then(|n| n.checked_add(12)).ok_or(invalid("metadata length"))?;
        let mut table = Self::new(Section::FastMetadata, len + rest.len() * 4, Self::group()?)?;
        table.put_u64(size as u64)?;
        table.put_u32(u32::try_from(proofs.len()).map_err(|_| invalid("metadata proofs"))?)?;
        for row in names {
            let (at, _) = packs.function(&row.fn_code_key).ok_or(invalid("metadata family"))?;
            table.put_u32(at as u32)?;
        }
        // The plan already owns the descriptor and initializer bytes.
        // Descriptors preserve binding order. Initializers follow the recipe.
        // Self thunks and cold-only paths have no required plan entry.
        // Leave those identities literal, including all diagnostic paths.
        let data = recipe.data_ids().enumerate().map(|(i, id)| (id, i)).collect::<FxHashMap<_, _>>();
        for row in rest {
            let id = Identity::decode(&row.identity)?;
            if id.tag == Identity::DATA {
                let i = *data.get(&id.namespace).ok_or(invalid("metadata data id"))?;
                table.put_u32(u32::try_from(i + 2).map_err(|_| invalid("metadata data ordinal"))?)?;
            } else if id.tag == Identity::SYMBOL && !PoolSymDesc::is_self_thunk(id.namespace, id.payload)? {
                table.put_u32(0)?;
            } else {
                table.put_u32(1)?;
                table.put(&row.identity)?;
            }
        }
        table.flush()?;
        Ok(table)
    }

    fn new(section: Section, len: usize, group: usize) -> Result<Self, WireError> {
        // The pack directory goes straight into the page. Other sections
        // reserve output space once, touching only their compressed bytes.
        let block = if section == Section::Packs { None } else {
            let capacity = len.checked_add(len / 255 + 16).ok_or(WireError::Overflow { field: "index table" })?;
            Some(relax_pool_wire::frame::Lz4Block::with_capacity(capacity)?)
        };
        let need = if block.is_some() { len.min(group) } else { len };
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
        Ok(Self { raw_len: 0, group, buffer, block })
    }

    fn flush(&mut self) -> Result<(), WireError> {
        use relax_pool_wire::{fast::BLOCK_SIZE, frame::Lz4Chunk};
        let Some(block) = &mut self.block else { return Ok(()) };
        let bytes = self.buffer.as_slice();
        if bytes.is_empty() { return Ok(()); }
        if bytes.len() <= BLOCK_SIZE {
            block.append(bytes, &[Lz4Chunk::encode(bytes)?])?;
        } else {
            crate::pool::scope(|scope| {
                let per = bytes.len().div_ceil(BLOCK_SIZE).div_ceil(crate::cache::image_workers().max(1));
                fn encode(part: &[u8]) -> Result<Vec<Lz4Chunk<'_>>, WireError> {
                    part.chunks(BLOCK_SIZE).map(Lz4Chunk::encode).collect()
                }
                let mut parts = bytes.chunks(per * BLOCK_SIZE);
                let first = parts.next().unwrap();
                let jobs: Vec<_> = parts.map(|piece| scope.spawn(move || encode(piece))).collect();
                let mut chunks = encode(first)?;
                for job in jobs {
                    chunks.extend(job.join().map_err(|_| invalid("index compression worker"))??);
                }
                block.append(bytes, &chunks)
            })?;
        }
        self.buffer.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, WireError> {
        self.flush()?;
        match self.block {
            Some(block) => block.finish(),
            None => Ok(self.buffer),
        }
    }
}

impl pool_pack::TableWriter for ColdTable {
    fn raw_len(&self) -> usize { self.raw_len }
}

impl WireWriter for ColdTable {
    fn put(&mut self, mut bytes: &[u8]) -> Result<(), WireError> {
        self.raw_len = self.raw_len.checked_add(bytes.len()).ok_or(WireError::Overflow { field: "index table" })?;
        if self.block.is_none() { return self.buffer.put(bytes); }
        while !bytes.is_empty() {
            let n = bytes.len().min(self.group - self.buffer.len());
            self.buffer.put(&bytes[..n])?;
            if self.buffer.len() == self.group { self.flush()?; }
            bytes = &bytes[n..];
        }
        Ok(())
    }
}

/// Batch several compression blocks per worker without changing the
/// chunk boundaries on disk.
fn cold_tables(model: &IndexModel, column: Option<ProjectedTables<'_>>) -> Result<ColdTables, WireError> {
    let group = ColdTable::group()?;
    let open = |section, len| ColdTable::new(section, len, group);
    let mut out = Vec::new();
    let mut finish = |section, table: ColdTable| -> Result<(), WireError> {
        let len = table.raw_len;
        if len != 0 { out.push((section, len, table.finish()?)); }
        Ok(())
    };
    if let Some(column) = column {
        use relax_pool_wire::{index::{AppEntry, DataEntry, PackEntry}, recipe::{AppRecipe, Ordinals}};
        // The compact election has only executable rows. The app directory
        // covers the complete set reconstructed by the projected reader.
        let (key, app) = super::pool_index::only_app(model)?;
        let r = &app.recipe;
        if key != r.seal.key || !model.live.is_empty() || !model.functions.is_empty() {
            return Err(invalid("projected install"));
        }
        let (metadata, hashes) = column.finish(r)?;
        let mut packs = open(Section::Packs, model.packs.len() * PackEntry::LEN)?;
        for p in model.packs.values() { p.encode(&mut packs)?; }
        let mut data = open(Section::Data, model.data.len() * DataEntry::LEN)?;
        for d in model.data.values() { d.encode(&mut data)?; }
        let ordinal: FxHashMap<_, _> = model.data.keys().zip(0u64..).collect();
        let ids = |keys: &[Digest32]| keys.iter().map(|k| ordinal.get(k).copied().ok_or(invalid("recipe data")))
            .collect::<Result<Vec<_>, _>>();
        let mut recipes = open(Section::Recipes, 0)?;
        AppRecipe { seal: r.seal, entry: r.entry, main: r.main, lang_item: r.lang_item,
            startup: Ordinals::new(&r.startup), cold: Ordinals::new(&r.cold), data: Ordinals::new(&ids(&r.data)?),
            statics: Ordinals::new(&ids(&r.statics)?), vtables: Ordinals::new(&ids(&r.vtables)?),
            ctors: Ordinals::new(&r.ctors), order: Ordinals::new(&r.order) }.encode(&mut recipes)?;
        let mut apps = open(Section::Apps, AppEntry::LEN)?;
        AppEntry { key, first_binding: 0, binding_count: hashes.len() as u64, recipe_off: 0,
            recipe_len: recipes.raw_len as u64 }.encode(&mut apps)?;
        finish(Section::Packs, packs)?;
        finish(Section::Data, data)?;
        finish(Section::Symbols, ProjectedTables::symbols(hashes)?)?;
        finish(Section::FastMetadata, metadata)?;
        finish(Section::Apps, apps)?;
        finish(Section::Recipes, recipes)?;
    } else {
        for (section, table) in model.write_tables(None, open)? { finish(section, table)?; }
    }
    Ok(out)
}

/// Borrow the sealed sections in file order. A gap across the hot/cold
/// boundary can span several alignment units.
fn page_parts<'a>(head: &'a [u8], layout: &relax_pool_wire::page::PageLayout<'a>) -> Vec<&'a [u8]> {
    const ZEROS: &[u8] = &[0; relax_pool_wire::page::FAST_ALIGN as usize];
    let mut parts = vec![head];
    let mut at = head.len() as u64;
    for (offset, section) in layout.sections() {
        while at < offset {
            let len = (offset - at).min(ZEROS.len() as u64);
            parts.push(&ZEROS[..len as usize]);
            at += len;
        }
        parts.push(section.bytes);
        at = offset + section.bytes.len() as u64;
    }
    parts
}

/// A projection of the selected image, sealed and staged alongside its canonical
/// tables. No addresses, allocator ids or runtime bindings cross generations.
// MakepadOS seals the release profile as two length-prefixed fields (jit_manifest).
// Editable desktop generations keep their schema-2 election and repair tables.
pub(crate) fn release_profile() -> Digest32 {
    super::pool_cert::sha(&[&8u64.to_le_bytes(), b"MKPPRF02", &7u64.to_le_bytes(), b"release"])
}

impl crate::jit::cache_target::TargetPool {
    /// The target walk produces O3 for all bodies except explicit
    /// skip_cold_o3 decisions. A resident cold capture cannot attest this.
    pub fn mark_prewarmed(&mut self) { self.checked.prewarmed = true; }

    #[cfg(test)]
    pub(crate) fn is_prewarmed(&self) -> bool { self.checked.prewarmed }

    /// The published diagnostic names and their full structural symbols.
    /// A caller importing names must disambiguate overloads by digest.
    pub fn startup_names(&self) -> Result<Vec<(&str, Digest32)>, String> {
        let mut names = Vec::new();
        for b in self.bindings.iter().filter(|b| self.checked.dictionary.is_some() || b.fn_code_key.is_zero()) {
            let row = relax_pool_wire::index::Identity::decode(&b.identity).map_err(|e| e.to_string())?;
            if row.tag == crate::jit::pool_link::dictionary::NAME {
                names.push((std::str::from_utf8(row.payload).map_err(|e| e.to_string())?, row.namespace));
            }
        }
        Ok(names)
    }

    /// Each function binding's ordinal by structural symbol.
    fn binding_ordinals(&self) -> Result<impl Fn(&Digest32) -> Option<u64> + '_, String> {
        let mut fallback = super::pool_symbols::SymArena::new();
        let mut ordinals = FxHashMap::default();
        let streamed = !self.checked.slots.is_empty();
        if streamed {
            // Streamed desktop installs have name rows in place of identities.
            for (i, row) in self.checked.slots.iter().enumerate() {
                if ordinals.insert(row.reference, i as u64).is_some() { return Err("duplicate startup binding".into()); }
            }
        } else {
            for (i, b) in self.bindings.iter().enumerate().filter(|(_, b)| !b.fn_code_key.is_zero()) {
                let identity = relax_pool_wire::index::Identity::decode(&b.identity).map_err(|e| e.to_string())?;
                let r = fallback.intern_identity(&identity).map_err(|e| e.to_string())?;
                if ordinals.insert(r, i as u64).is_some() { return Err("duplicate startup binding".into()); }
            }
        }
        Ok(move |sym: &Digest32| {
            let arena = if streamed { &self.checked.arena } else { &fallback };
            arena.lookup(sym).and_then(|r| ordinals.get(&arena.resolve(r)).copied())
        })
    }

    /// Import execution order from another generation without importing
    /// any of its ordinals, elections, or code. Missing symbols are cold.
    pub fn set_startup_cohort(&mut self, startup_cohort: &[Digest32]) -> Result<(), String> {
        let ordinal = self.binding_ordinals()?;
        let added: Vec<_> = startup_cohort.iter().filter_map(ordinal).collect();
        // An ahead install already contains compulsory native and allocator callbacks.
        let mut seen: FxHashSet<_> = self.recipe.startup.iter().copied().collect();
        self.recipe.startup.extend(added.into_iter().filter(|&n| seen.insert(n)));
        let hot: FxHashSet<_> = self.recipe.startup_slots().collect();
        self.recipe.cold = self.bindings.iter().enumerate().filter(|(_, b)| !b.fn_code_key.is_zero())
            .map(|(i, _)| i as u64).filter(|n| !hot.contains(n)).collect();
        Ok(())
    }

    /// Seal what an app's startup reaches into the startup pack, so a fresh install links it before
    /// its first frame. The startup functions come first, whole and in order, then while `budget`
    /// lasts the nearest to them: a direct call is one step, and an address taken or a pointer in
    /// the data a body uses (a vtable's methods, a table's functions) is two, since nothing shows
    /// that it is called. Among equally near ones the lowest `rank` goes first (the app's own, its
    /// libraries by distance, then the rest): a rank alone brings nothing in.
    /// A recorded cohort already names what startup calls through pointers: with one, only direct
    /// calls are followed.
    /// The bodies `cold` calls `Coldness::Soft` and what they lead to follow after all of these.
    /// `Coldness::Hard` bodies stay on demand, other ones below O3 unless soft-cold, and one that
    /// would take the pack past the budget.
    /// `hints` steer the walk of a build without a recorded cohort.
    pub fn promote_app_closure(&mut self, rank: impl Fn(&str) -> Option<u32>, cold: impl Fn(&str) -> Coldness, budget: PackBudget, hints: ClosureHints<'_>)
        -> Result<AppClosure, String> {
        let recorded = !self.recipe.startup.is_empty();
        let mut walk = ClosureWalk::new(self, rank, cold, budget, hints, recorded)?;
        let (startup, roots) = (std::mem::take(&mut walk.startup), std::mem::take(&mut walk.roots));
        walk.take_reached(startup, roots, |c, steps| if steps == 1 { &mut c.callees } else { &mut c.reached });
        // The soft-cold bodies met so far, and what lies behind them.
        walk.soft = true;
        let met = std::mem::take(&mut walk.deferred);
        walk.take_reached(met, Vec::new(), |c, _| &mut c.soft);
        let ClosureWalk { mut closure, promoted, .. } = walk;
        self.set_startup_cohort(&promoted)?;
        closure.slots = self.recipe.startup_slots().collect::<FxHashSet<_>>().len();
        Ok(closure)
    }

    /// The functions of the recorded startup cohort this build still has.
    pub fn startup_cohort_len(&self) -> usize { self.recipe.startup.len() }
}

/// How an app closure treats a function by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coldness {
    No,
    /// Taken only with what the rest of the closure leaves of the budget.
    Soft,
    /// Never taken, nor followed.
    Hard,
}

/// What a caller knows by name of an app's startup, matched anywhere in a function's diagnostic
/// name. Both are empty by default.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClosureHints<'a> {
    /// These run at startup though only pointers lead to them: taken as if the startup functions
    /// called them.
    pub extra_root_substrings: &'a [&'a str],
    /// `Coldness::Soft` for what the caller's `cold` gives `Coldness::No`, roots included.
    pub soft_cold_substrings: &'a [&'a str],
}

/// What a startup pack may hold: code and unwind bytes, and functions. Each function links before
/// the first frame, so their number is launch time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackBudget { pub bytes: u64, pub slots: usize }

struct ClosureBody {
    sym: Digest32,
    slot: u64,
    bytes: u64,
    rank: u32,
    coldness: Coldness,
    o3: bool,
    names: Vec<Digest32>,
}

impl ClosureBody {
    /// Whether it may go into the pack, `soft` once the soft-cold bodies have their turn. The
    /// build keeps cold code below O3, formatting with it: only for the soft-cold is that no sign.
    fn admitted(&self, soft: bool) -> bool {
        match self.coldness {
            Coldness::No => self.o3,
            Coldness::Soft => soft,
            Coldness::Hard => false,
        }
    }
}

#[derive(Clone, Copy)]
enum ClosureNode {
    /// A body by its own name: a call.
    Body(usize),
    /// A body by its thunk: its address is taken.
    Thunk(usize),
    Data(usize),
}

/// The walk of `TargetPool::promote_app_closure`. Bodies are in capture order, which makes every
/// choice the same for the same input.
struct ClosureWalk {
    bodies: Vec<ClosureBody>,
    /// The names each object holds pointers to.
    data: Vec<Vec<Digest32>>,
    /// What a name in a body or an object stands for.
    nodes: FxHashMap<Digest32, ClosureNode>,
    startup: Vec<usize>,
    /// The bodies `ClosureHints::extra_root_substrings` names.
    roots: Vec<usize>,
    taken: FxHashSet<u64>,
    /// Bodies the walk has come to, each at its least distance.
    met: Vec<bool>,
    seen_data: Vec<bool>,
    /// Follow direct calls only.
    calls_only: bool,
    soft: bool,
    deferred: Vec<usize>,
    promoted: Vec<Digest32>,
    budget: PackBudget,
    closure: AppClosure,
}

impl ClosureWalk {
    fn new(pool: &crate::jit::cache_target::TargetPool, rank: impl Fn(&str) -> Option<u32>, cold: impl Fn(&str) -> Coldness, budget: PackBudget,
        hints: ClosureHints<'_>, calls_only: bool) -> Result<Self, String> {
        use super::{pool_capture::sym_desc_id, pool_data::PoolSymDesc as Desc};
        let names: FxHashMap<_, _> = pool.startup_names()?.into_iter().map(|(name, sym)| (sym, name)).collect();
        let ordinal = pool.binding_ordinals()?;
        let desc = |d: Desc| sym_desc_id(&d).map_err(|e| e.to_string());
        let names_one = |parts: &[&str], name: &str| parts.iter().any(|part| name.contains(part));
        let cold = |name: &str| match cold(name) {
            Coldness::No if names_one(hints.soft_cold_substrings, name) => Coldness::Soft,
            coldness => coldness,
        };
        let mut roots = Vec::new();
        let mut nodes = FxHashMap::default();
        let mut by_slot = FxHashMap::default();
        let mut bodies = Vec::with_capacity(pool.functions.len());
        for f in &pool.functions {
            let Some(slot) = ordinal(&f.sym) else { continue };
            let index = match by_slot.get(&slot) {
                Some(&index) => index,
                None => {
                    let body = StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body;
                    let name = names.get(&f.sym);
                    bodies.push(ClosureBody { sym: f.sym, slot, bytes: (body.code.len() + body.unwind.len()) as u64,
                        rank: name.and_then(|name| rank(name)).unwrap_or(u32::MAX), coldness: name.map_or(Coldness::No, |name| cold(name)),
                        o3: body.verdict.rank >= relax_pool_wire::TierRank::O3Baseline, names: body.syms.iter().collect() });
                    by_slot.insert(slot, bodies.len() - 1);
                    if name.is_some_and(|name| names_one(hints.extra_root_substrings, name)) { roots.push(bodies.len() - 1); }
                    bodies.len() - 1
                }
            };
            // A call names its target. An address-taken use, in code or data, names its thunk.
            nodes.insert(f.sym, ClosureNode::Body(index));
            nodes.insert(desc(Desc::Thunk(f.sym))?, ClosureNode::Thunk(index));
        }
        let mut data = Vec::new();
        for (bytes, _) in &pool.data {
            let object = DataRecord::decode_hot(bytes).map_err(|e| e.to_string())?;
            if object.syms.is_empty() { continue; }
            let id = object.data_id;
            for name in [id, desc(Desc::Data(id))?, desc(Desc::Made(id))?, desc(Desc::Static(id))?, desc(Desc::StaticAddr(id))?, desc(Desc::Rw(id))?] {
                nodes.insert(name, ClosureNode::Data(data.len()));
            }
            data.push(object.syms.iter().collect());
        }
        let mut taken = FxHashSet::default();
        let mut startup = Vec::new();
        let mut startup_bytes = 0;
        for slot in pool.recipe.startup_slots() {
            if !taken.insert(slot) { continue; }
            let Some(&i) = by_slot.get(&slot) else { continue };
            startup_bytes += bodies[i].bytes;
            if bodies[i].coldness != Coldness::Hard { startup.push(i); }
        }
        Ok(Self { seen_data: vec![false; data.len()], met: vec![false; bodies.len()], bodies, data, nodes, startup, roots, taken, calls_only, soft: false, deferred: Vec::new(), promoted: Vec::new(),
            budget, closure: AppClosure { startup_bytes, bytes: startup_bytes, ..Default::default() } })
    }

    /// Adds what body `i` calls to `near`, and what it or its data points to to `far`. An object is
    /// no step of its own: what it points to is as near as the object. Each object is opened once,
    /// from the nearest body that uses it.
    fn step(&mut self, i: usize, near: &mut Vec<usize>, far: &mut Vec<usize>) {
        let mut objects = Vec::new();
        for name in &self.bodies[i].names {
            match self.nodes.get(name) {
                Some(&ClosureNode::Body(n)) => near.push(n),
                Some(_) if self.calls_only => {}
                Some(&ClosureNode::Thunk(n)) => far.push(n),
                Some(&ClosureNode::Data(d)) => objects.push(d),
                None => {}
            }
        }
        while let Some(d) = objects.pop() {
            if std::mem::replace(&mut self.seen_data[d], true) { continue; }
            for name in &self.data[d] {
                match self.nodes.get(name) {
                    Some(&ClosureNode::Body(n) | &ClosureNode::Thunk(n)) => far.push(n),
                    Some(&ClosureNode::Data(d)) => objects.push(d),
                    None => {}
                }
            }
        }
    }

    /// Takes body `i` into the pack if it may go there and fits.
    fn take(&mut self, i: usize, count: impl Fn(&mut AppClosure) -> &mut usize) {
        let body = &self.bodies[i];
        if !body.admitted(self.soft) || self.taken.contains(&body.slot) { return; }
        if self.closure.bytes + body.bytes > self.budget.bytes || self.taken.len() >= self.budget.slots {
            self.closure.over_budget += 1;
            return;
        }
        self.taken.insert(body.slot);
        self.closure.bytes += body.bytes;
        self.promoted.push(body.sym);
        *count(&mut self.closure) += 1;
    }

    /// Takes `from`, with `called` one step from it, and what they reach, nearest first and by rank
    /// at each distance. `count` is given the distance.
    fn take_reached(&mut self, from: Vec<usize>, called: Vec<usize>, count: impl Fn(&mut AppClosure, usize) -> &mut usize) {
        // What lies this many steps away, one more, and two more. A body can be in several.
        let [mut at, mut near, mut far] = [from, called, Vec::new()];
        let mut steps = 0;
        while !(at.is_empty() && near.is_empty() && far.is_empty()) {
            // (the first ones are in their own order: measured, for a recorded startup)
            if steps != 0 { at.sort_by_key(|&i| self.bodies[i].rank); }
            for i in at.drain(..) {
                if std::mem::replace(&mut self.met[i], true) { continue; }
                let body = &self.bodies[i];
                // The startup functions are in the pack whatever their tier.
                if !body.admitted(self.soft) && !self.taken.contains(&body.slot) {
                    if body.coldness == Coldness::Soft && !self.soft {
                        self.met[i] = false;
                        self.deferred.push(i);
                    }
                    continue;
                }
                self.take(i, |c| count(c, steps));
                self.step(i, &mut near, &mut far);
            }
            (at, near, far) = (near, far, at);
            steps += 1;
        }
    }
}

/// What `promote_app_closure` sealed into the startup pack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppClosure {
    /// The functions it added that the startup functions call, or the hints name as roots.
    pub callees: usize,
    /// Those further away, and those only soft-cold code leads to, with that code.
    pub reached: usize,
    pub soft: usize,
    /// Code and unwind bytes of the pack's functions before and after.
    pub startup_bytes: u64,
    pub bytes: u64,
    /// The pack's slots after.
    pub slots: usize,
    /// Candidates the budget left on demand.
    pub over_budget: usize,
}

/// Launch and hydration both authenticate independent 64 KiB table blocks.
fn block_hashes(bytes: &[u8], workers: usize) -> Vec<Digest32> {
    use relax_pool_wire::fast::BLOCK_SIZE;
    let blocks = bytes.len().div_ceil(BLOCK_SIZE);
    if blocks <= 1 || workers <= 1 { return bytes.chunks(BLOCK_SIZE).map(pool_pack::digest).collect(); }
    let per = blocks.div_ceil(workers);
    let mut digests = vec![Digest32::ZERO; blocks];
    crate::pool::scope(|scope| {
        for (out, chunk) in digests.chunks_mut(per).zip(bytes.chunks(per * BLOCK_SIZE)) {
            scope.spawn(move || {
                for (dst, block) in out.iter_mut().zip(chunk.chunks(BLOCK_SIZE)) {
                    *dst = pool_pack::digest(block);
                }
            });
        }
    });
    digests
}

/// What the identities and rows of an app take in memory.
fn table_bytes(identities: impl ExactSizeIterator<Item = usize>, functions: usize) -> u64 {
    let rows = identities.len();
    identities.sum::<usize>() as u64
        + (rows * (relax_pool_wire::index::Binding::LEN + 8)) as u64
        + (functions * relax_pool_wire::index::FunctionEntry::LEN) as u64
}

/// What the slabs of packs of `held` bytes take beside an image whose tables take `raw`.
fn beside_need(held: u64, raw: u64) -> Option<u64> { held.checked_mul(4)?.checked_add(raw.checked_mul(2)?) }

/// Whether the host has `need` left, without its probe: by the machine and this process's cgroup.
fn backs(need: Option<u64>) -> bool {
    need.is_some_and(|need| crate::jit::available_ram().is_some_and(|free| free >= need && crate::unit_cache::worker_headroom() >= need))
}

/// The length of parts that follow each other.
fn total_len(parts: impl IntoIterator<Item = usize>) -> Result<usize, PoolError> {
    parts.into_iter().try_fold(0usize, |n, len| n.checked_add(len)).ok_or(PoolError::NoSpace)
}

/// Makes `bytes` `len` long, with zeros for what is new. They stay as they are if there is no room.
fn resize_zeroed(bytes: &mut Vec<u8>, len: usize) -> Result<(), PoolError> {
    bytes.try_reserve_exact(len.saturating_sub(bytes.len())).map_err(|_| PoolError::NoSpace)?;
    bytes.resize(len, 0);
    Ok(())
}

/// Puts the proof tail after the first `len` bytes of `index`, which has room for it already where
/// its size was known.
fn append_proofs(index: &mut Vec<u8>, len: usize, proofs: &[Vec<u8>]) -> Result<(), PoolError> {
    resize_zeroed(index, total_len(std::iter::once(len).chain(proofs.iter().map(Vec::len)))?)?;
    let mut free = &mut index[len..];
    crate::pool::scope(|scope| for piece in proofs {
        let (out, rest) = std::mem::take(&mut free).split_at_mut(piece.len());
        free = rest;
        scope.spawn(move || out.copy_from_slice(piece));
    });
    Ok(())
}

/// Hydration covers two independent block runs: the lookup table and the external rows. The proof
/// tail belongs to the section digest alone.
fn binding_hashes(index: &[u8], lookup_len: usize, workers: usize, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
    let mut hashes = Vec::new();
    hashes.put(relax_pool_wire::fast::FAST_FORMAT)?;
    hashes.put_u64((index.len() - lookup_len) as u64)?;
    let (lookup, externs) = index.split_at(lookup_len);
    for bytes in [lookup, externs] {
        for hash in block_hashes(bytes, workers) { hashes.put(&hash.0)?; }
        check_cancel(cancel)?;
    }
    Ok(hashes)
}

/// What a FastPage keeps of an initializer before its proof: identity, size, alignment, kind.
const DATA_HEAD: usize = Digest32::LEN + 8 + 8 + 1;

/// Whether the initializers of `kind` lie in the read-only part, and their flags.
fn data_class(kind: DataKind) -> (bool, u32) {
    use relax_pool_wire::fast::FastDataItem;
    match kind {
        DataKind::Immutable => (true, 0),
        DataKind::Vtable => (true, FastDataItem::VTABLE),
        DataKind::Bss => (false, FastDataItem::BSS),
        DataKind::Static => (false, FastDataItem::STATIC),
        DataKind::Mutable | DataKind::Tls => (false, FastDataItem::PRIVATE),
    }
}

/// The rows of an image that name no slot, by what they describe.
#[derive(Default)]
struct Metadata<'a> {
    certs: FxHashMap<Digest32, &'a [u8]>,
    labels: FxHashMap<Digest32, &'a str>,
    /// Each initializer with its proof. The recipe visits them by storage class, so they meet
    /// here before that permutation.
    data: FxHashMap<Digest32, (Option<&'a relax_pool_wire::index::DataEntry>, Option<&'a [u8]>)>,
    /// A sparse upgrade can append target slots after their descriptors: just the lookup needed
    /// at emission, never decoded strings.
    symbols: Vec<(u16, Digest32, &'a [u8], Option<super::pool_data::FastRoute>)>,
    paths: FxHashSet<&'a [u8]>,
    defs: FxHashSet<Digest32>,
    files: FxHashSet<Digest32>,
    tls: super::pool_data::TlsBindings,
}

impl<'a> Metadata<'a> {
    /// The initializers alone: [`Self::new`] has all but them.
    fn initializers(model: &'a IndexModel) -> Self { Self { data: model.data.iter().map(|(&key, data)| (key, (Some(data), None))).collect(), ..Self::default() } }

    fn new(model: &'a IndexModel, labels: usize, rows: usize, statics: usize) -> Self {
        let some = |n| FxHashSet::with_capacity_and_hasher(n, Default::default());
        Self {
            certs: FxHashMap::with_capacity_and_hasher(model.functions.len(), Default::default()),
            labels: FxHashMap::with_capacity_and_hasher(labels, Default::default()),
            data: FxHashMap::default(),
            symbols: Vec::with_capacity(rows.saturating_sub(model.data.len())),
            paths: FxHashSet::with_capacity_and_hasher(statics, Default::default()),
            defs: some(statics), files: some(statics), tls: Default::default(),
        }
    }

    fn add(&mut self, identity: &relax_pool_wire::index::Identity<'a>, statics: &FxHashSet<Digest32>) -> Result<(), PoolOpError> {
        use crate::jit::pool_link::dictionary;
        use super::pool_data::{PoolSymDesc as Desc, RouteRef};
        let (key, bytes) = (identity.namespace, identity.payload);
        let duplicate = match identity.tag {
            dictionary::CERT => self.certs.insert(key, bytes).is_some(),
            dictionary::NAME => self.labels.insert(key, std::str::from_utf8(bytes).map_err(|_| invalid("fast name"))?).is_some(),
            dictionary::DATA => self.data.entry(key).or_default().1.replace(bytes).is_some(),
            dictionary::SYMBOL | dictionary::DEF | dictionary::FILE => {
                // A sparse upgrade can add storage with an app-scoped key.
                // One declaration must still bind to exactly one address.
                if identity.tag == dictionary::DEF && statics.contains(&key) && !self.paths.insert(bytes) {
                    return Err(invalid("duplicate static definition").into());
                }
                let route = if identity.tag != dictionary::SYMBOL { None } else {
                    let Some((route, dependency)) = Desc::fast_route(key, bytes)? else { return Ok(()) };
                    match dependency {
                        RouteRef::Tls(t) => {
                            self.tls.insert(key, &t)?;
                            if !self.defs.insert(t.def) { return Err(invalid("duplicate TLS definition").into()); }
                        }
                        RouteRef::Import(def) => {
                            if !self.defs.insert(def) { return Err(invalid("duplicate import definition").into()); }
                        }
                        RouteRef::Site(file) => { self.files.insert(file); }
                        RouteRef::None => {}
                    }
                    Some(route)
                };
                self.symbols.push((identity.tag, key, bytes, route));
                false
            }
            _ => return Err(invalid("fast metadata").into()),
        };
        if duplicate { return Err(invalid("duplicate fast metadata").into()); }
        Ok(())
    }
}

fn fast_image<'m, B: PoolBackend>(model: &'m IndexModel, release: Option<&MergeBatch<'_>>, shapes: FxHashMap<Digest32, BodyShape>, dispatch_abi: Digest32,
    prior: Option<MappedAppPage>, inherited: Option<release::Base<'_>>, checked: CheckedSymbols, projection: Option<Projection<'_>>, settled: bool,
    proofs: &PackProofs, written: u64, file: FileId16, cancel: &dyn Cancel,
    sink: &mut PageSink<'_, '_, B>, ready: impl FnOnce() -> Result<ColdTables, WireError>)
    -> Result<(super::pool_index::PageModel, CheckedSymbols), PoolOpError> {
    use crate::jit::pool_link::dictionary;
    use super::{pool_cert, pool_data::{FastRoute as Route, PoolSymDesc as Desc}, pool_index};
    use relax_pool_wire::{fast::{FastBindingRow, FastColdRow, FastDataItem, FastExterns, FastStartupFn, FastTag, FastTarget},
        index::Identity, proofs::ProofCert, WireWriter};
    let (_, app) = pool_index::only_app(model)?;
    let recipe = &app.recipe;
    let facts = super::pool_runtime::AppFactEnv::new(&recipe.seal, dispatch_abi).map_err(|_| invalid("fast image environment"))?;
    let count = |n: usize| u32::try_from(n).map_err(|_| invalid("fast table length"));
    let small = |n: u64| u32::try_from(n).map_err(|_| invalid("fast table offset"));
    let t = std::time::Instant::now();
    let ms = || t.elapsed().as_secs_f64() * 1e3;
    let CheckedSymbols { mut arena, slots: mut checked, placed, mut dictionary, global, prewarmed, proofs: column, .. } = checked;
    let positions = dictionary.as_mut().map(|d| std::mem::take(&mut d.ordinals));
    if placed.as_ref().is_some_and(|p| p.seal != Some(recipe.seal)) { return Err(invalid("changed placement seal").into()); }
    let retained = checked.len();
    let installing = prior.is_none() && (retained != 0 || placed.is_some());
    // (another image's job ends here, before the walk below adds to the symbols)
    let column = column.filter(|_| installing && projection.is_some());
    let reserve = retained.max(recipe.order.len()).max(recipe.cold.len());
    let mut rows = Vec::with_capacity(reserve);
    // SymRefs are dense and the arena already maps digests to them.
    let mut slots = vec![u32::MAX; arena.len()];
    // A recorder hands off exactly one name per slot and one proof per
    // completion. Check those spans alongside their winners. Upgrades and
    // rebases can present arbitrary metadata order and use the key maps.
    if projection.is_some() && app.bindings.len() != retained { return Err(invalid("short packed slots").into()); }
    let rest = projection.map_or(&[][..], |p| p.rest);
    let mut ordinals = Vec::with_capacity(app.bindings.len());
    let mut static_ids = recipe.statics.clone();
    if let Some(base) = &inherited {
        let added: FxHashSet<_> = recipe.statics.iter().copied().collect();
        static_ids.extend(base.image.boot.statics.iter().filter(|id| !added.contains(*id)).copied());
    }
    let statics: FxHashSet<_> = static_ids.iter().copied().collect();
    let describe = || Metadata::new(model, if projection.is_some() { 0 } else { reserve }, rest.len(), statics.len());
    let mut elect = |meta: &mut Metadata<'m>| {
        for b in &app.bindings {
            check_cancel(cancel)?;
            let identity = Identity::decode(&b.identity)?;
            let key = identity.namespace;
            if key.is_zero() { return Err(invalid("fast namespace").into()); }
            if identity.tag < dictionary::CERT {
                let slot = count(rows.len())?;
                let r = if let Some(old) = checked.get(slot as usize) {
                    if old.symbol != b.symbol { return Err(invalid("moved upgrade binding").into()); }
                    old.reference
                } else {
                    let r = Arc::get_mut(&mut arena).ok_or(invalid("shared fast symbols"))?.intern_identity(&identity).map_err(|_| invalid("fast structural identity"))?;
                    checked.push(CheckedSlot { symbol: b.symbol, reference: r, features: None });
                    r
                };
                if slots.len() < arena.len() { slots.resize(arena.len(), u32::MAX); }
                if b.mode != arena.mode(r) || b.fn_code_key.is_zero() || std::mem::replace(&mut slots[r.index()], slot) != u32::MAX {
                    return Err(invalid("fast binding identity").into());
                }
                rows.push((r, b));
                ordinals.push(Some(slot));
                b.identity.end_row();
            } else {
                if !b.fn_code_key.is_zero() || b.selected.is_some() { return Err(invalid("executable fast metadata").into()); }
                meta.add(&identity, &statics)?;
                ordinals.push(None);
            }
        }
        Ok::<_, PoolOpError>(())
    };
    let meta = if projection.is_some() {
        // Every slot's row comes first. The rows after them are metadata alone: neither walk needs the other.
        // The slots are checked in slices. This thread asks `cancel`, and ends the other walk with its own.
        let stop = std::sync::atomic::AtomicBool::new(false);
        // Only the initializers' rows fill their map: they get a walk of their own.
        let walk = |initializers: bool| {
            let mut meta = if initializers { Metadata::initializers(model) } else { describe() };
            for row in rest {
                check_cancel(&stop)?;
                let identity = Identity::decode(&row.identity)?;
                if (identity.tag == dictionary::DATA) != initializers { continue; }
                if identity.tag < dictionary::CERT || matches!(identity.tag, dictionary::NAME | dictionary::CERT) {
                    return Err(invalid("packed dictionary order").into());
                }
                if identity.namespace.is_zero() { return Err(invalid("fast namespace").into()); }
                meta.add(&identity, &statics)?;
            }
            Ok::<_, PoolOpError>(meta)
        };
        crate::pool::scope(|scope| {
            let others = scope.spawn(|| walk(false));
            let initializers = scope.spawn(|| walk(true));
            let elected = pool_pack::map_data(&app.bindings, |i, b| {
                let identity = Identity::decode(&b.identity)?;
                let old = checked.get(i).ok_or(invalid("short packed slots"))?;
                let r = old.reference;
                if old.symbol != b.symbol || identity.tag != dictionary::NAME || identity.namespace != arena.sym(r) || identity.namespace.is_zero() {
                    return Err(invalid("moved packed name"));
                }
                if b.mode != arena.mode(r) || b.fn_code_key.is_zero() { return Err(invalid("fast binding identity")); }
                b.identity.end_row();
                Ok((r, b))
            }).map_err(PoolOpError::from).and_then(|elected| {
                check_cancel(cancel)?;
                rows = elected;
                for (i, (r, _)) in rows.iter().enumerate() {
                    if std::mem::replace(&mut slots[r.index()], count(i)?) != u32::MAX { return Err(invalid("fast binding identity").into()); }
                }
                ordinals.extend((0..count(rows.len())?).map(Some));
                Ok(())
            });
            if elected.is_err() { stop.store(true, std::sync::atomic::Ordering::Relaxed); }
            elected?;
            let others = match others.join().map_err(|_| invalid("fast metadata worker")) {
                Ok(Ok(m)) => m,
                Ok(Err(e)) => { stop.store(true, std::sync::atomic::Ordering::Relaxed); return Err(e); }
                Err(e) => { stop.store(true, std::sync::atomic::Ordering::Relaxed); return Err(e.into()); }
            };
            let initializers = initializers.join().map_err(|_| invalid("fast metadata worker"))??;
            Ok::<_, PoolOpError>(Metadata { data: initializers.data, ..others })
        })?
    } else {
        let mut meta = Metadata { data: Metadata::initializers(model).data, ..describe() };
        elect(&mut meta)?;
        meta
    };
    ordinals.resize(app.bindings.len() + rest.len(), None);
    let Metadata { certs, labels, data: mut metadata, mut symbols, paths, mut defs, files, tls } = meta;
    let identities = ms();
    if crate::memstat::enabled() {
        crate::memstat::print("fast projection", &[
            ("binding rows".into(), std::mem::size_of_val(app.bindings.as_slice()) as u64),
            ("binding identities".into(), app.bindings.iter().map(|b| b.identity.len() as u64).sum()),
            ("function rows".into(), (model.functions.len() * std::mem::size_of::<relax_pool_wire::index::FunctionEntry>()) as u64),
            ("body shapes".into(), (shapes.len() * std::mem::size_of::<(Digest32, BodyShape)>()) as u64),
        ]);
    }
    // Code-only placement needs definitions for storage, TLS and imports.
    // Other definition and source paths stay in the canonical cold tables.
    if paths.len() != static_ids.len() { return Err(invalid("missing static definition").into()); }
    drop(paths);
    defs.extend(statics);
    symbols.retain(|(tag, key, ..)| match *tag {
        dictionary::DEF => defs.remove(key),
        dictionary::FILE => files.contains(key),
        _ => true,
    });
    // Reorder only the projection. All references (including aliases, data
    // relocations, descriptors and proofs) resolve through this permutation.
    let mut startup_count = 0u32;
    let mut pack_order: Vec<_> = model.packs.values().copied().collect();
    let mut source_ids = Vec::new();
    if release.is_some() {
        let mut rank = vec![u32::MAX; rows.len()];
        if !recipe.startup.is_empty() {
            // Keep Pack 0 comfortably below MakepadOS's 128 MiB STORE_PUT_MAX_BYTES limit so
            // large apps export cleanly over MKPJCP02 while any overflow stays in ordinary
            // chunked cold packs that link on demand or in the launch's background tail.
            const MAX_SEALED_PACK_RAW_BYTES: u64 = 64 << 20;
            let mut sealed_raw = 0u64;
            // Alias targets are compulsory too. Place each physical winner
            // once, before the observed calls, so roots share the first frames.
            let mut include = |slot: u32, required: bool| -> Result<(), WireError> {
                let physical = arena.resolve(rows[slot as usize].0);
                let id = slots[physical.index()] as usize;
                let (_, b) = rows.get(id).ok_or(invalid("startup target"))?;
                let Some(selected) = b.selected else {
                    return if required { Err(invalid("missing launch winner")) } else { Ok(()) };
                };
                if rank[id] == u32::MAX {
                    let est = placed.as_ref().and_then(|p| p.function(&b.fn_code_key)).map(|(_, p)| p.entry.locator.raw_len)
                        .or_else(|| model.functions.get(&(b.fn_code_key, selected.cert_digest)).map(|f| f.locator.raw_len))
                        .unwrap_or(0)
                        .saturating_add(256);
                    if !required && sealed_raw.saturating_add(est) > MAX_SEALED_PACK_RAW_BYTES {
                        return Ok(());
                    }
                    sealed_raw = sealed_raw.saturating_add(est);
                    rank[id] = startup_count;
                    startup_count += 1;
                }
                Ok(())
            };
            let ordinal = |n: u64| ordinals.get(n as usize).copied().flatten().ok_or(invalid("startup ordinal"));
            for n in [recipe.entry, recipe.main].into_iter().chain(recipe.lang_item).chain(recipe.ctors.iter().copied()) {
                include(ordinal(n)?, true)?;
            }
            for (i, &(r, _)) in rows.iter().enumerate() {
                if arena.alias(r).is_some() { include(count(i)?, true)?; }
            }
            for &n in &recipe.startup { include(ordinal(n)?, false)?; }
        }
        source_ids.extend(0..rows.len());
        source_ids.sort_unstable_by_key(|&i| (rank[i], arena.sym(rows[i].0)));
        for (new, &old) in source_ids.iter().enumerate() {
            let new = count(new)?;
            rank[old] = new;
            slots[rows[old].0.index()] = new;
        }
        for slot in ordinals.iter_mut().flatten() { *slot = rank[*slot as usize]; }
        rows = source_ids.iter().map(|&old| rows[old]).collect();
    }
    let packs: FxHashMap<_, _> = pack_order.iter().enumerate().map(|(i, p)| Ok((p.pack_id, count(i + usize::from(startup_count != 0))?))).collect::<Result<_, WireError>>()?;
    let slot = |ordinal: u64| ordinals.get(ordinal as usize).copied().flatten().ok_or(invalid("fast executable ordinal"));
    let roots = [recipe.entry, recipe.main].into_iter().chain(recipe.lang_item).map(slot).collect::<Result<Vec<_>, _>>()?;
    let ctors = recipe.ctors.iter().copied().map(slot).collect::<Result<Vec<_>, _>>()?;
    let root_crate = arena.krate(rows[roots[1] as usize].0);
    if !defs.is_empty() { return Err(invalid("missing fast definition").into()); }
    drop((defs, tls));
    let prior_slots = prior.as_ref().map(|p| p.fast_launch().map(|h| h.header.total_syms)).transpose()?.unwrap_or(0);
    if rows.len() < retained { return Err(invalid("short upgrade").into()); }
    let workers = crate::cache::image_workers();
    let per = rows.len().div_ceil(workers).max(1);
    // Each selection has its own proof and code shape. The only global
    // offsets are assigned in binding order once workers have authenticated
    // their portion of the image.
    let physical = |r: super::pool_symbols::SymRef| slots.get(r.index()).copied().filter(|&s| s != u32::MAX);
    let project = |i: usize, checked: &mut CheckedSlot| -> Result<_, PoolOpError> {
        let (r, b) = rows[i];
        let sym = arena.sym(r);
        let id = count(i)?;
        let name = if projection.is_some() {
            std::str::from_utf8(Identity::decode(&b.identity)?.payload).map_err(|_| invalid("fast name"))?
        } else { labels.get(&sym).copied().unwrap_or("") };
        // Dictionary ordinals belong to this projection alone. Zero denotes
        // a page whose receiver still has to look up full structural keys.
        let mut row = FastColdRow { sym, family: b.fn_code_key, flags: count(positions.as_ref().map_or(r.index(), |p| p[r.index()] as usize) + 1)?, name_len: count(name.len())?,
            alias_target: u32::MAX, ..Default::default() };
        let mut bytes = &[][..];
        let mut completion = None;
        // All three checks use the compact dictionary heads. Reading a node
        // here would rebuild its definition and type arguments for every slot.
        if let Some(target) = arena.alias(r) {
            let to = physical(target).ok_or(invalid("missing physical slot"))?;
            if arena.alias(target).is_some() || arena.mode(target) != b.mode || rows[to as usize].1.fn_code_key != b.fn_code_key {
                return Err(invalid("fast alias").into());
            }
            row.alias_target = to;
        } else if !arena.has_code(r) {
            return Err(invalid("fast non-code slot").into());
        } else if let Some(selected) = b.selected {
            let packed = placed.as_ref().map(|p| p.function(&b.fn_code_key).ok_or(invalid("missing packed winner"))).transpose()?;
            let f = match packed {
                Some((_, packed)) => &packed.entry,
                None => model.functions.get(&(b.fn_code_key, selected.cert_digest)).ok_or(invalid("missing fast winner"))?,
            };
            if f.selection() != selected || f.cert_locator.is_some() || pool_cert::admit(b.mode, &f.verdict).is_err() {
                return Err(invalid("fast election").into());
            }
            let proof = if let (Some(projection), Some((at, packed))) = (projection, packed) {
                completion = Some(at);
                let b = &projection.proofs[at];
                let expected = &*packed.shape.certificate;
                if !std::ptr::eq(expected, &*b.identity) && expected != &*b.identity {
                    return Err(invalid("moved packed proof").into());
                }
                // ProjectedTables::finish checks the header and extent before the page is staged.
                b.identity.get(IDENTITY_HEAD..).ok_or(invalid("short packed proof"))?
            } else { *certs.get(&f.cert_digest).ok_or(invalid("missing fast certificate"))? };
            let old = if let Some(old) = prior.as_ref().filter(|_| id < prior_slots) {
                Some(old.fast_cold_row(id)?).filter(|r| r.sym == sym && r.object_id == f.object_id)
            } else { None };
            if let Some((_, packed)) = packed {
                let shape = &packed.shape;
                if shape.owner != sym || (projection.is_none() && shape.proof()? != proof) {
                    return Err(invalid("packed election changed").into());
                }
                checked.features = Some(shape.features);
                row.code_len = shape.code_len;
                row.unwind_len = shape.unwind_len;
                row.code_align = shape.code_align;
                row.reloc_count = shape.reloc_count;
            } else if id as usize >= retained || !old.is_some_and(|r| r.family == b.fn_code_key && r.cert_digest == f.cert_digest
                && r.dep_summary_digest == f.dep_summary_digest) {
                let cert = pool_cert::CertRecord::open(proof, &f.cert_digest).map_err(|_| invalid("fast certificate"))?;
                if cert.summary_digest() != f.dep_summary_digest || !cert.validate(&sym, &facts).is_hit() {
                    return Err(invalid("unproved fast election").into());
                }
                checked.features = cert.features();
            }
            bytes = proof;
            row.proof_len = count(proof.len())?;
            row.object_id = f.object_id;
            row.set_verdict(f.verdict)?;
            row.cert_digest = f.cert_digest;
            row.dep_summary_digest = f.dep_summary_digest;
            row.pack_idx = *packs.get(&f.locator.pack_id).ok_or(invalid("missing function pack"))?;
            row.frame_id = small(f.locator.frame_id)?;
            row.raw_off = small(f.locator.raw_offset)?;
            row.raw_len = f.locator.raw_len;
            if placed.is_none() {
                if let Some(shape) = shapes.get(&row.object_id) {
                    row.code_len = shape.code_len;
                    row.unwind_len = shape.unwind_len;
                    row.code_align = shape.code_align;
                    row.reloc_count = shape.reloc_count;
                } else if let Some(shape) = old {
                    row.code_len = shape.code_len;
                    row.unwind_len = shape.unwind_len;
                    row.code_align = shape.code_align;
                    row.reloc_count = shape.reloc_count;
                }
            }
        } else {
            checked.features = None;
        }
        Ok((row, name, bytes, completion))
    };
    if let Some(batch) = release {
        use super::pool_data::{BakedData, DataMeta};
        use relax_pool_wire::{image::{self, ColdDigest, ColdMeta, ImageInput, LaunchHead, ProfileGen, Slot}, proofs::{cert_scopes, encode_sealed_proofs, ProofInputs}, TierRank};
        let resolve = |key: &Digest32| arena.lookup(key).and_then(physical);
        let mut stamps = Vec::new();
        let mut gens = Vec::new();
        let mut cold = Vec::with_capacity(rows.len());
        let mut names = Vec::new();
        let mut certs = Vec::new();
        let mut plan = Vec::new();
        let mut launch = LaunchHead { seal: recipe.seal, sealed_inputs: facts.environment, root_crate,
            ro_len: 0, rw_len: 0, exec_len: 0, mapped_o1: 0, mapped_o3_baseline: 0, mapped_o3_pgo: 0, startup_slot_count: startup_count };
        let mut traits = Vec::with_capacity(rows.len());
        for (i, &old) in source_ids.iter().enumerate() {
            check_cancel(cancel)?;
            let checked = &mut checked[old];
            let (r, name, proof, _) = project(i, checked)?;
            let mut m = ColdMeta { pack_idx: r.pack_idx, frame_id: r.frame_id, raw_off: r.raw_off, raw_len: r.raw_len,
                dict_ord: r.flags - 1, alias_target: r.alias_target, code_len: r.code_len, unwind_len: r.unwind_len,
                reloc_count: r.reloc_count, name_off: names.len() as u64, name_len: r.name_len, ..Default::default() };
            names.extend_from_slice(name.as_bytes());
            // The launch counts the bodies stored under their own identity.
            let shared = r.raw_len != 0 && model.shared.contains(&r.object_id);
            if shared { (m.raw_len, m.shared_len) = (0, small(r.raw_len)?); }
            let mut flags = rows[i].1.mode as u8 | (u8::from(arena.fn_ptr_arg(rows[i].0)) << 2);
            if r.raw_len != 0 {
                let v = r.verdict()?;
                m.verdict = ColdMeta::pack_verdict(&v, r.code_align)?;
                match v.rank {
                    _ if shared => {}
                    TierRank::InternalBase | TierRank::O2 => {}
                    TierRank::O1 => launch.mapped_o1 += 1,
                    TierRank::O3Baseline | TierRank::O3Full => launch.mapped_o3_baseline += 1,
                    TierRank::O3Pgo => {
                        launch.mapped_o3_pgo += 1;
                        gens.push(ProfileGen { slot_id: count(i)?, generation: v.profile_gen });
                    }
                }
                if v.rank >= TierRank::O3Baseline { flags |= 8; }
                if let Some(stamp) = checked.features {
                    if !stamps.contains(&stamp) { stamps.push(stamp); }
                }
                certs.push(ProofCert { canonical: proof, owner: r.sym });
            }
            traits.push(flags);
            cold.push(Slot { digest: ColdDigest { sym: r.sym, family: r.family, object_id: r.object_id, cert_digest: r.cert_digest }, meta: m });
        }
        // The cohort is a prefix of the slots and has a certificate in each.
        if certs.len() < startup_count as usize { return Err(invalid("startup proofs").into()); }
        let scopes = cert_scopes(&certs)?;
        let inputs = ProofInputs { stamps: &stamps, scopes: &scopes, sealed_inputs: launch.sealed_inputs };
        let (proof_bytes, spans) = encode_sealed_proofs(&certs, startup_count, &inputs, &resolve, &WireSha)?;
        check_cancel(cancel)?;
        for (s, (off, len)) in cold.iter_mut().filter(|s| s.meta.placed()).zip(spans) {
            s.meta.proof_off = off;
            s.meta.proof_len = len;
        }
        let mut startup = Vec::new();
        let mut included = FxHashSet::default();
        let compulsory = roots.iter().chain(&ctors).copied().filter(|_| startup_count == 0);
        for slot in (0..startup_count).chain(compulsory) {
            let id = match cold[slot as usize].meta.alias_target { u32::MAX => slot, to => to };
            if !included.insert(id) { continue; }
            let winner = &cold[id as usize];
            let m = &winner.meta;
            if startup_count != 0 && (id != slot || m.pack_idx == 0) { return Err(invalid("startup prefix").into()); }
            let at = launch.exec_len.checked_next_multiple_of(u64::from(m.code_align()?)).ok_or(invalid("startup alignment"))?;
            let shape = FastColdRow { code_len: m.code_len, unwind_len: m.unwind_len, reloc_count: m.reloc_count, ..Default::default() };
            launch.exec_len = at.checked_add(crate::jit::pool_demand::prelink_size(&shape)).ok_or(invalid("startup length"))?;
            startup.push(FastStartupFn { slot_id: id, exec_off: at, code_len: m.code_len, unwind_len: m.unwind_len,
                pack_idx: m.pack_idx, frame_id: m.frame_id, raw_off: m.raw_off, raw_len: m.record_len(),
                object_id: winner.digest.object_id, verdict_packed: m.verdict_packed() });
        }

        let mut payload = Vec::new();
        let mut targets = Vec::new();
        let mut imports = BTreeMap::new();
        let mut boot = Vec::new();
        let mut declarations = BTreeMap::new();
        let mut descriptors = FxHashMap::default();
        for (tag, key, bytes, route) in symbols {
            if startup_count != 0 && (tag == dictionary::SYMBOL || tag == dictionary::FILE) {
                descriptors.insert(key, bytes);
            }
            let (kind, a, aux, b) = match route {
                Some(Route::Thunk(id)) => (FastTag::Slot, resolve(&id).ok_or(invalid("unbound thunk"))?, 0, 0),
                Some(Route::Tier(id, field)) => (FastTag::TierRec, resolve(&id).ok_or(invalid("unbound tier record"))?, field, 0),
                _ => {
                    let kind = match route {
                        Some(Route::External(tag)) => tag,
                        None if tag == dictionary::DEF => FastTag::StaticDef,
                        None => FastTag::TlsSpec,
                        _ => unreachable!(),
                    };
                    let at = payload.len() as u64;
                    payload.put(bytes)?;
                    (kind, count(bytes.len())?, 0, at)
                }
            };
            if tag == dictionary::SYMBOL {
                if declarations.insert(key, Desc::decode(bytes)?).is_some() { return Err(invalid("duplicate image symbol").into()); }
                if matches!(kind, FastTag::Foreign | FastTag::Missing) {
                    imports.insert(key, bytes);
                }
            }
            if matches!(kind, FastTag::StaticDef | FastTag::Tls | FastTag::Provided | FastTag::Rt) {
                boot.push((tag, key, bytes));
            }
            targets.push((key, FastTarget { tag: kind, flags: u8::from(kind == FastTag::Slot), aux, a, b }));
        }
        targets.sort_unstable_by_key(|r| r.0);
        let mut imported = FxHashMap::default();
        for (key, bytes) in imports {
            imported.insert(key, count(imported.len())?);
            plan.put(&key.0)?;
            plan.put_u32(count(bytes.len())?)?;
            plan.put(bytes)?;
        }
        plan.put(&traits)?;
        // Sealed placements are already the complete prefix. Keep just
        // the predictions outside it, as in an on-device repack.
        plan.put_u32(0)?;
        let order = plan.len();
        plan.put_u32(0)?;
        for &n in &recipe.order {
            let id = slot(n)?;
            if id >= startup_count { plan.put_u32(id)?; }
        }
        let remaining = count((plan.len() - order - 4) / 4)?;
        plan[order..order + 4].copy_from_slice(&remaining.to_le_bytes());
        let records;
        let carried;
        let batch = if let Some(base) = &inherited {
            records = base.records(&cold, startup_count, &roots, &ctors, batch, model, cancel)?;
            carried = release::include(batch, &records)?;
            &carried
        } else { batch };
        let resident = pool_index::root_declaration(&cold, &roots, &ctors, &names, &certs, batch, &declarations, &targets, &payload, &resolve)?;
        boot.push((dictionary::DEF, pool_pack::digest(&resident), resident.as_slice()));
        plan.put_u32(count(boot.len())?)?;
        for &(tag, key, bytes) in &boot {
            plan.put_u16(tag)?;
            plan.put(&key.0)?;
            plan.put_u32(count(bytes.len())?)?;
            plan.put(bytes)?;
        }
        let mut data = Vec::with_capacity(batch.data.len());
        let mut vtables = Vec::new();
        for c in &batch.data {
            let id = c.record.data_id;
            let (d, proof) = metadata.remove(&id).ok_or(invalid("initializer"))?;
            let proof = proof.ok_or(invalid("initializer metadata"))?;
            match d.ok_or(invalid("initializer record"))?.kind {
                DataKind::Vtable => {
                    let meta = DataMeta::decode(proof.get(32..).ok_or(invalid("vtable metadata"))?, &c.record)?;
                    let name = meta.name.ok_or(invalid("vtable name"))?;
                    let makers = meta.vtable.ok_or(invalid("vtable"))?.makers;
                    vtables.push((id, name, makers));
                }
                DataKind::Static if !c.static_item => return Err(invalid("static data").into()),
                _ => {}
            }
            data.push((c.record, proof));
        }
        if !metadata.is_empty() { return Err(invalid("incomplete initializer set").into()); }
        // A delta carries a closed data graph. Only its declarations
        // refer to the unbaked initializers submitted this turn.
        if let Some(base) = &inherited {
            declarations.retain(|key, _| base.symbols.contains(key));
            let mut rows: FxHashMap<_, _> = vtables.iter().enumerate().map(|(i, v)| (v.0, i)).collect();
            for (id, name, makers) in &base.image.boot.vtables {
                let mut sites = makers.iter().map(|&slot| base.image.digest(slot).map(|d| d.sym)).collect::<Result<Vec<_>, _>>()?;
                sites.extend(base.makers.get(id).into_iter().flatten());
                let row = rows.get(id).copied();
                if let Some(i) = row {
                    if vtables[i].1 != *name { return Err(invalid("changed vtable name").into()); }
                    sites.append(&mut vtables[i].2);
                }
                sites.sort_unstable();
                sites.dedup();
                if let Some(i) = row { vtables[i].2 = sites; } else {
                    rows.insert(*id, vtables.len());
                    vtables.push((*id, name.clone(), sites));
                }
            }
        }
        let import = |key: &Digest32| imported.get(key).copied();
        let base = inherited.as_ref().map(|b| (&*b.image, &b.baked));
        let baked = BakedData::from_records(data, declarations, resolve, import, base)?;
        let data = baked.image();
        launch.ro_len = data.ro.len() as u64;
        launch.rw_len = data.rw_total_len;
        plan.put_u32(count(static_ids.len())?)?;
        for key in &static_ids { plan.put(&key.0)?; }
        plan.put_u32(count(vtables.len())?)?;
        for (key, name, makers) in vtables {
            plan.put(&key.0)?;
            plan.put_u32(count(name.len())?)?;
            plan.put(name.as_bytes())?;
            plan.put_u32(count(makers.len())?)?;
            for id in makers { plan.put_u32(resolve(&id).ok_or(invalid("vtable maker"))?)?; }
        }
        let mut dict = Vec::new();
        arena.append_desktop_dict(&mut dict, workers, global, None)?;
        let mut heads = Vec::new();
        for p in &pack_order {
            let proof = proofs.get(&p.pack_id).ok_or(invalid("image pack proof"))?;
            if proof.entry != *p || proof.head_sha256.is_zero() { return Err(invalid("image pack identity").into()); }
            heads.push(proof.head_sha256);
        }
        if startup_count != 0 {
            use pool_gc::startup::{Resolver, Winner};
            let records: FxHashMap<_, _> = batch.functions.iter().map(|f| (f.record.object_id, &f.record)).collect();
            let mut site_files: Vec<_> = files.into_iter().collect();
            site_files.sort_unstable();
            let resolver = Resolver {
                declarations: Resolver::declarations(boot.iter().copied())?, files: site_files,
                slot: &|key| Ok(resolve(&key)), import: &|key| imported.get(&key).copied(),
                desc: &|key| {
                    let desc = Desc::decode(descriptors.get(&key).ok_or(invalid("missing startup descriptor"))?)?;
                    if super::pool_capture::sym_desc_id(&desc)? != key { return Err(invalid("startup descriptor")); }
                    Ok(desc)
                },
                path: &|key| match descriptors.get(&key) {
                    None => Ok(String::new()),
                    Some(bytes) => std::str::from_utf8(bytes).ok().filter(|p| !p.is_empty() && !p.contains('\0'))
                        .map(str::to_owned).ok_or(invalid("startup path")),
                },
                data_len: data.map.len(), data: &|i| Ok(data.map[i]),
            };
            let id = sink.ids.next();
            if sink.catalog.packs.contains_key(&id) || packs.contains_key(&id) { return Err(PoolError::Exists.into()); }
            let (pack, locations) = pool_pack::stage_sealed_pack(&*sink.tx.pool.backend, sink.stage, id, startup_count, &mut |slot| {
                let i = slot as usize;
                let Slot { digest: d, meta: m } = cold[i];
                let r = *records.get(&d.object_id).ok_or(invalid("missing startup winner"))?;
                let (arch, stamp) = checked[source_ids[i]].features.ok_or(invalid("unstamped startup winner"))?;
                if arch != r.target_arch { return Err(invalid("startup architecture").into()); }
                let mut winner = Winner::default();
                winner.name = std::str::from_utf8(&names[m.name_off as usize..][..m.name_len as usize])
                    .map_err(|_| invalid("startup name"))?.to_owned();
                winner.prove(certs[i].canonical, d, &facts, &stamps, |key| Ok(resolve(key)))?;
                let bytes = resolver.encode(slot, winner, d, m, rows[i].1.mode, r.verdict.profile_gen,
                    launch.sealed_inputs, &stamps, StampedFnRecord { body: *r, stamp })?;
                Ok((d.object_id, bytes))
            }, cancel)?;
            sink.tx.account(StageOutcome::Written, pack.entry.file_len)?;
            sink.startup = Some(pack.entry);
            for (row, loc) in startup.iter_mut().zip(locations) {
                row.pack_idx = 0;
                row.frame_id = small(loc.frame_id)?;
                row.raw_off = small(loc.raw_offset)?;
                row.raw_len = loc.raw_len;
            }
            pack_order.insert(0, pack.entry);
            heads.insert(0, pack.head_sha256);
        }
        let complete = cold.iter().all(|s| s.meta.alias_target != u32::MAX || s.meta.placed())
            && (launch.mapped_o1 == 0 || prewarmed);
        let optional = if complete { image::OPT_BASELINE_O3_COMPLETE } else { 0 };
        let bytes = ImageInput { generation: written, launch, roots: &roots, ctors: &ctors, callbacks: &[],
            feature_stamps: &stamps, packs: &pack_order, pack_heads: &heads,
            cert_scopes: &scopes, profile_gens: &gens, startup: &startup, slots: &cold, descriptors: &targets, desc_pool: &payload,
            import_count: count(imported.len())?, data, plan: &plan, dict: &dict, proofs: &proof_bytes, names: &names }.encode_with_options(optional, &WireSha)?;
        let mut page = pool_index::PageModel { kind: relax_pool_wire::page::PageKind::Image, seal: pool_index::seal_id(&recipe.seal)?,
            written, file, file_len: bytes.len() as u64, head_sha256: pool_pack::digest(&bytes[..image::HEAD_LEN]),
            packs: pack_order.iter().map(|p| p.pack_id).collect() };
        sink.base = None;
        sink.finish(recipe.seal.key, &mut page, &[&bytes], None)?;
        // Release installs elect the full function directory. The receipt
        // must count each winner only once.
        return Ok((page, CheckedSymbols { arena, slots: checked, global, prewarmed, ..Default::default() }));
    }
    let mut names = Vec::new();
    use relax_pool_wire::fast::{FastBindings, BLOCK_SIZE};
    use pool_cert::{compact_proofs, CompactProofs};
    // Self thunks were omitted above. Every other symbol gets one row
    // and the external offsets are relative to the end of this table.
    let entries = rows.len() + symbols.iter().filter(|(_, _, _, route)| route.is_some()).count();
    let binding_count = count(entries)?;
    let lookup_len = FastBindings::index_len(binding_count)?;
    let mut bindings = Vec::with_capacity(entries);
    let mut cold_bytes = vec![0; rows.len() * FastColdRow::LEN];
    let mut aliases = Vec::new();
    let mut stamps = Vec::new();
    let (mut index, index_len, proof_pieces, data_plan, ro_len, rw_len) = crate::pool::scope(|scope| {
        let project = &project;
        let jobs: Vec<_> = checked.chunks_mut(per).enumerate().map(|(k, part)| scope.spawn(move || {
            let mut rows = Vec::with_capacity(part.len());
            let mut labels = String::new();
            let mut proofs = Vec::with_capacity(part.len());
            let mut stamps = Vec::new();
            for (i, checked) in part.iter_mut().enumerate() {
                let (mut row, name, proof, completion) = project(k * per + i, checked)?;
                row.name_off = labels.len() as u64;
                labels.push_str(name);
                if !proof.is_empty() { proofs.push((completion, ProofCert { canonical: proof, owner: row.sym })); }
                if let Some(stamp) = checked.features.filter(|s| !stamps.contains(s)) { stamps.push(stamp); }
                rows.push(row);
            }
            Ok::<_, PoolOpError>((rows, labels, proofs, stamps))
        })).collect();
        let dict = match dictionary {
            Some(d) => d.bytes,
            None => {
                let mut bytes = Vec::new();
                arena.append_desktop_dict(&mut bytes, workers, global, None)?;
                bytes
            }
        };
        let descriptors = symbols.iter().map(|(_, _, bytes, _)| 38 + bytes.len());
        let data = metadata.values().filter_map(|(_, bytes)| *bytes).map(|bytes| 49 + bytes.len());
        let streams = [recipe.startup.len() * 4, recipe.order.len() * 4, 12];
        let format = relax_pool_wire::fast::FAST_FORMAT;
        // The proofs follow the rows of the index. Room for them now saves a copy of it then.
        let column = column.map(|job| job.finish(facts.environment)).transpose()?.flatten();
        let tail = column.iter().flat_map(|(_, column)| &column.pieces).map(Vec::len);
        let capacity = total_len([lookup_len, format.len(), 8, dict.len()].into_iter().chain(streams).chain(descriptors).chain(data).chain(tail))?;
        // (the workers that fill it are the first to touch its pages)
        let mut index = super::pool_runtime::try_zeroed(capacity).ok_or(PoolError::NoSpace)?;
        let mut eager = relax_pool_wire::SliceWriter::new(&mut index[lookup_len..]);
        eager.put(format)?;
        eager.put_u64(dict.len() as u64)?;
        eager.put(&dict)?;
        drop(dict);
        for stream in [&recipe.startup, &recipe.order] {
            eager.put_u32(count(stream.len())?)?;
            for &n in stream { eager.put_u32(slot(n)?)?; }
        }
        // The independent descriptors can fill their final offsets while
        // workers check the winners and collect cold proof spans.
        eager.put_u32(count(symbols.len())?)?;
        for (tag, key, bytes, route) in symbols {
            eager.put_u16(tag)?;
            eager.put(&key.0)?;
            let len = count(bytes.len())?;
            eager.put_u32(len)?;
            let off = eager.position() as u64;
            eager.put(bytes)?;
            let (tag, a, aux) = match route {
                None => continue,
                Some(Route::External(tag)) => (tag, len, 0),
                Some(Route::Thunk(s)) => (FastTag::Slot, arena.lookup(&s).and_then(physical).ok_or(invalid("unbound thunk"))?, 0),
                Some(Route::Tier(s, field)) => (FastTag::TierRec, arena.lookup(&s).and_then(physical).ok_or(invalid("unbound tier record"))?, field),
            };
            bindings.push(FastBindingRow { sym: key, target: FastTarget { tag, flags: 0, aux, a, b: off } });
        }
        let data_at = lookup_len + eager.position();
        let mut parts = Vec::with_capacity(jobs.len());
        let mut completed = vec![false; projection.map_or(0, |p| p.proofs.len())];
        let mut certs = Vec::with_capacity(placed.as_ref().map_or(model.functions.len(), |p| p.bodies.len()));
        for job in jobs {
            let (part, labels, proofs, used) = job.join().map_err(|_| invalid("fast projection worker"))??;
            for (completion, cert) in proofs {
                if projection.is_some() {
                    let at = completion.ok_or(invalid("proof family"))?;
                    if std::mem::replace(&mut completed[at], true) { return Err(invalid("duplicate proof").into()); }
                }
                certs.push(cert);
            }
            for stamp in used { if !stamps.contains(&stamp) { stamps.push(stamp); } }
            parts.push((part, labels));
        }
        check_cancel(cancel)?;
        if projection.is_some() && certs.len() != completed.len() { return Err(invalid("incomplete packed projection").into()); }
        // The column of the frozen slots stands while they are the winners checked here.
        let column = column.filter(|(used, column)| *used == stamps && column.spans.len() == certs.len());
        let CompactProofs { pieces, spans } = match column {
            Some((_, column)) => column,
            None => compact_proofs(&certs, &stamps, facts.environment, &|sym| arena.lookup(sym).and_then(physical), workers)?,
        };
        drop(certs);
        let mut spans = spans.into_iter();
        // Each worker knows its relative offsets. Assign absolute ranges
        // in slot order and encode the cold rows directly into the page.
        names = vec![0; parts.iter().map(|(_, labels)| labels.len()).sum()];
        let mut free_names = names.as_mut_slice();
        let mut name_at = 0;
        let mut encoders = Vec::with_capacity(parts.len());
        for ((k, (part, labels)), out) in parts.into_iter().enumerate().zip(cold_bytes.chunks_mut(per * FastColdRow::LEN)) {
            check_cancel(cancel)?;
            let (names, free);
            (names, free) = std::mem::take(&mut free_names).split_at_mut(labels.len());
            free_names = free;
            let first_name = name_at;
            name_at += labels.len() as u64;
            let proofs: Vec<_> = spans.by_ref().take(part.iter().filter(|row| row.proof_len != 0).count()).collect();
            encoders.push(scope.spawn(move || {
                names.copy_from_slice(labels.as_bytes());
                drop(labels);
                let mut writer = relax_pool_wire::SliceWriter::new(out);
                let mut bindings = Vec::with_capacity(part.len());
                let mut aliases = Vec::new();
                let mut proofs = proofs.into_iter();
                for (i, mut row) in part.into_iter().enumerate() {
                    let id = count(k * per + i)?;
                    row.name_off += first_name;
                    if row.proof_len != 0 { (row.proof_off, row.proof_len) = proofs.next().ok_or(WireError::Invalid { field: "proof span" })?; }
                    bindings.push(FastBindingRow { sym: row.sym, target: FastTarget { tag: FastTag::Slot, flags: 0, aux: 0, a: id, b: 0 } });
                    if row.alias_target != u32::MAX { aliases.push(row.alias_target); }
                    row.encode(&mut writer)?;
                }
                writer.finish()?;
                Ok::<_, WireError>((bindings, aliases))
            }));
        }
        // Data placement and slot encoding write disjoint sections.
        // Workers find the rows. Their lengths and alignments then place
        // every one, so the proofs are copied to disjoint ranges as well.
        let ids: Vec<_> = recipe.data_ids().collect();
        let found = pool_pack::map_data(&ids, |_, key| {
            let (d, payload) = metadata.get(key).copied().unwrap_or_default();
            let d = d.ok_or(invalid("fast data identity"))?;
            let payload = payload.ok_or(invalid("missing fast data proof"))?;
            let (_, flags) = data_class(d.kind);
            Ok::<_, WireError>((payload, FastDataItem { flags, pack_idx: *packs.get(&d.locator.pack_id).ok_or(invalid("missing data pack"))?,
                frame_id: small(d.locator.frame_id)?, raw_off: small(d.locator.raw_offset)?, raw_len: d.locator.raw_len,
                static_def_len: small((DATA_HEAD + payload.len()) as u64)?, ..Default::default() }, d))
        })?;
        check_cancel(cancel)?;
        let mut data_plan = Vec::with_capacity(found.len());
        let (mut ro_len, mut rw_len) = (0u64, 0u64);
        let mut end = (data_at - lookup_len) as u64;
        for (_, item, d) in &found {
            let (is_ro, _) = data_class(d.kind);
            let cursor = if is_ro { &mut ro_len } else { &mut rw_len };
            let start = cursor.checked_next_multiple_of(d.align).ok_or(invalid("fast data alignment"))?;
            *cursor = start.checked_add(d.size).ok_or(invalid("fast data length"))?;
            let (ro_off, rw_off) = if is_ro { (start, 0) } else { (0, start) };
            data_plan.push(FastDataItem { ro_off, rw_off, static_def_off: end, ..*item });
            end = end.checked_add(u64::from(item.static_def_len)).ok_or(PoolError::NoSpace)?;
        }
        let index_len = total_len([lookup_len, usize::try_from(end).map_err(|_| PoolError::NoSpace)?])?;
        if index.len() < index_len { resize_zeroed(&mut index, index_len)?; }
        crate::pool::scope(|scope| {
            let mut free = &mut index[data_at..index_len];
            let jobs: Vec<_> = found.chunks(found.len().div_ceil(workers).max(1)).map(|part| {
                let (out, rest) = std::mem::take(&mut free).split_at_mut(part.iter().map(|(payload, ..)| DATA_HEAD + payload.len()).sum());
                free = rest;
                scope.spawn(move || {
                    let mut writer = relax_pool_wire::SliceWriter::new(out);
                    for (payload, _, d) in part {
                        writer.put(&d.data_id.0)?;
                        writer.put_u64(d.size)?;
                        writer.put_u64(d.align)?;
                        writer.put_u8(d.kind as u8)?;
                        writer.put(payload)?;
                    }
                    writer.finish()
                })
            }).collect();
            jobs.into_iter().try_for_each(|job| job.join().map_err(|_| invalid("data row worker"))?)
        })?;
        drop((ids, found));
        drop(metadata);
        pool_pack::sort_rows(&mut data_plan, workers, |a, b| (a.pack_idx, a.frame_id, a.raw_off).cmp(&(b.pack_idx, b.frame_id, b.raw_off)));
        for job in encoders {
            let (slots, targets) = job.join().map_err(|_| invalid("cold row worker"))??;
            bindings.extend(slots);
            aliases.extend(targets);
        }
        Ok::<_, PoolOpError>((index, index_len, pieces, data_plan, ro_len, rw_len))
    })?;
    let total_syms = count(rows.len())?;
    let observed = recipe.startup.iter().copied().map(slot).collect::<Result<Vec<_>, _>>()?;
    // All reads of the prior layout are complete. Unpin the old mapping
    // before faulting in the replacement.
    drop((rows, ordinals, shapes, certs, labels, prior));
    let mut startup = Vec::with_capacity(roots.len() + ctors.len());
    // Decode just the startup rows, roots and alias targets from
    // the final page instead of retaining a second cold index.
    let cold = relax_pool_wire::fast::FastRows::<FastColdRow>::decode(&cold_bytes)?;
    let mut seen = vec![false; cold.len()];
    let mut exec_len = 0u64;
    let elected = ms();
    for mut id in roots.iter().chain(&ctors).copied().chain(observed).chain(aliases) {
        let mut row = cold.get(id as usize)?;
        if row.alias_target != u32::MAX {
            id = row.alias_target;
            row = cold.get(id as usize)?;
        }
        if std::mem::replace(&mut seen[id as usize], true) { continue; }
        if row.raw_len == 0 { continue; }
        // A pre-acceleration incumbent can lack a layout hint. It remains
        // demand-linkable, and compulsory roots are always added by the receiver.
        if row.code_len == 0 { continue; }
        let (code, unwind, align) = (row.code_len, row.unwind_len, row.code_align);
        if !align.is_power_of_two() { return Err(invalid("fast code alignment").into()); }
        let at = exec_len.checked_next_multiple_of(u64::from(align)).ok_or(invalid("fast code alignment"))?;
        exec_len = at.checked_add(crate::jit::pool_demand::prelink_size(&row)).ok_or(invalid("fast exec length"))?;
        startup.push(FastStartupFn { slot_id: id, exec_off: at, code_len: code, unwind_len: unwind,
            pack_idx: row.pack_idx, frame_id: row.frame_id, raw_off: row.raw_off, raw_len: row.raw_len,
            object_id: row.object_id, verdict_packed: row.verdict_packed });
    }
    drop(seen);
    startup.sort_unstable_by_key(|r| (r.pack_idx, r.frame_id, r.raw_off));

    drop(slots);
    // Keep the full dictionary until the selector compare succeeds.
    let (checked, retired) = if installing {
        // The streamed projection proves every physical winner in place.
        // Its receipt keeps those placements instead of a second directory.
        let packed = placed.as_ref().filter(|_| projection.is_some());
        let dictionary = positions.map(|ordinals| FastDictionary { ordinals, bytes: Vec::new() });
        let slots = if packed.is_some() { std::mem::take(&mut checked) } else { Vec::new() };
        (CheckedSymbols { arena, slots, global, dictionary, placed: packed.cloned(), ..Default::default() }, Some(checked))
    } else { (CheckedSymbols { arena, slots: checked, global, prewarmed, ..Default::default() }, None) };
    use relax_pool_wire::{fast::{FastHeader, FastLaunch, LaunchInput}, frame,
        page::{self, PageKind, StoredSection}, SectionEncoding};
    // The launch block authenticates the cold rows and names. Its hashes
    // are independent of the eager binding blocks.
    let launch_sections = || {
        // All ordinals below come from the same model. Keep the pack heads
        // in the BTreeMap order used to assign pack_idx and encode Packs.
        let mut heads = Vec::with_capacity(model.packs.len());
        for (id, p) in &model.packs {
            let proof = proofs.get(id).ok_or(invalid("missing pack proof"))?;
            if p.pack_id != *id || proof.entry != *p || proof.head_sha256.is_zero() || p.file_len < frame::PackLayout::HEAD_LEN as u64 {
                return Err(invalid("wrong pack proof").into());
            }
            heads.push(proof.head_sha256);
        }
        let header = FastHeader { root_crate, total_syms, frontier_slots: total_syms,
            startup_fns: count(startup.len())?, data_items: count(data_plan.len())?, bindings: binding_count,
            ro_len, rw_len, exec_len };
        let launch = LaunchInput { roots: &roots, ctors: &ctors, callbacks: &[], feature_stamps: &stamps, pack_heads: &heads };
        let mut startup_bytes = Vec::with_capacity(startup.len() * FastStartupFn::LEN);
        for row in &startup { row.encode(&mut startup_bytes)?; }
        let mut data_bytes = Vec::with_capacity(data_plan.len() * FastDataItem::LEN);
        for row in &data_plan { row.encode(&mut data_bytes)?; }
        drop((startup, data_plan));
        let mut launch_bytes = Vec::new();
        let cold_hashes = block_hashes(&cold_bytes, workers);
        let name_hashes = block_hashes(&names, workers);
        FastLaunch::encode_with_hashes(header, launch, &cold_bytes, &names, &cold_hashes, &name_hashes, &mut launch_bytes)?;
        Ok::<_, PoolOpError>((launch_bytes, startup_bytes, data_bytes))
    };
    // The launch block, the cold sections and the binding order are
    // independent. Start their hashes before encoding the binding index.
    crate::pool::scope(|scope| {
        let launch = scope.spawn(launch_sections);
        let cold_digest = scope.spawn(|| pool_pack::digest(&cold_bytes));
        let name_digest = scope.spawn(|| pool_pack::digest(&names));
        let order = scope.spawn(move || {
            pool_pack::sort_rows(&mut bindings, workers, |a, b| a.sym.cmp(&b.sym));
            bindings
        });
        if let Some(projection) = projection {
            for b in projection.proofs { b.identity.end_row(); }
        }
        // The eager plan ends before the cold proofs. A descriptor must
        // never resolve into the proof tail, even while encoding the page.
        let external_len = index_len - lookup_len;
        let proof_len = total_len(proof_pieces.iter().map(Vec::len))?;
        let mapped = total_len([external_len, proof_len])?;
        let bindings = order.join().map_err(|_| invalid("binding order worker"))?;
        let (buckets, externs) = index[..index_len].split_at_mut(lookup_len);
        let externs = FastExterns(externs);
        let width = bindings.len().div_ceil(workers).max(BLOCK_SIZE / FastBindingRow::LEN);
        let first = bindings.len().min(width);
        let (head, rest) = buckets.split_at_mut(FastBindings::index_len(count(first)?)?);
        let encode = |start, out: &mut [u8]| {
            let mut writer = relax_pool_wire::SliceWriter::new(out);
            FastBindings::encode_range(&bindings, start..bindings.len().min(start + width), externs, &mut writer)?;
            writer.finish()
        };
        // Offsets and all ranges of the fixed-width table are independent.
        // Boundary keys remain visible to the worker checking each range.
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = rest.chunks_mut(width * FastBindingRow::LEN).enumerate().map(|(i, part)| {
                scope.spawn(move || encode((i + 1) * width, part))
            }).collect();
            encode(0, head)?;
            for job in jobs { job.join().map_err(|_| invalid("binding row worker"))??; }
            Ok::<_, WireError>(())
        })?;
        drop(bindings);
        if let Some(retired) = retired {
            crate::pack::release_scratch();
            crate::zone_alloc::compiler_hand_back_idle();
            scope.spawn(move || {
                drop(retired);
                crate::memstat::release_unused_heap_pages();
            });
        }
        append_proofs(&mut index, index_len, &proof_pieces)?;
        // The directory authenticates the whole section. Hash the final immutable
        // slice while its blocks are hashed and placed and the remaining sections finish.
        let binding_digest = scope.spawn(|| pool_pack::digest(&index));
        let hashes = binding_hashes(&index[..index_len], lookup_len, workers, cancel)?;
        let plan = ms();

        let (launch_bytes, startup_bytes, data_bytes) = launch.join().map_err(|_| invalid("launch hash worker"))??;
        let mut stored = Vec::new();
        frame::lz4_encode(&hashes, &[], &mut stored)?;
        let projected = ms();
        let mut sections = Vec::new();
        for (section, bytes) in [(Section::FastLaunch, launch_bytes.as_slice()), (Section::FastStartupFns, &startup_bytes),
            (Section::FastDataPlan, &data_bytes), (Section::FastBindings, &index), (Section::FastColdIndex, &cold_bytes),
            (Section::FastNames, &names)] {
            if !bytes.is_empty() {
                sections.push(StoredSection { section, encoding: SectionEncoding::Raw, raw_len: bytes.len() as u64, bytes });
            }
        }
        // The aligned hot sections precede every cold table. Place the
        // largest one while compression and its digest are still running.
        // finish_parts checks the final offset and the exact borrowed slice.
        let span = if sink.early {
            let layout = page::page_layout(&sections)?;
            let (at, _) = layout.sections().find(|(_, s)| s.section == Section::FastBindings)
                .ok_or(invalid("binding position"))?;
            sink.place(file, at, &index)?
        } else { None };
        let prefilled = ms();
        let mut tables = ready()?;
        let compressed = ms();
        if crate::memstat::enabled() {
            crate::memstat::print("fast sections", &tables.iter().map(|(section, len, data)| {
                (format!("{section:?} ({} MiB raw)", len >> 20), data.len() as u64)
            }).collect::<Vec<_>>());
        }
        tables.push((Section::ColdHydration, hashes.len(), stored));
        for (section, len, bytes) in &tables {
            let encoding = if *section == Section::Packs { SectionEncoding::Raw } else { SectionEncoding::Lz4Block };
            sections.push(StoredSection { section: *section, encoding, raw_len: *len as u64, bytes });
        }
        check_cancel(cancel)?;
        // Seal the directory over the exact slices the transaction will write.
        let offered = if settled { relax_pool_wire::PoolFeatureFlags::SETTLED } else { relax_pool_wire::PoolFeatureFlags::NONE };
        let layout = page::page_layout(&sections)?.offering(offered);
        let mut digests = [Digest32::ZERO; relax_pool_wire::index::SECTIONS];
        let span = crate::pool::scope(|scope| {
            let mut jobs = Vec::with_capacity(sections.len());
            for (_, s) in layout.sections() {
                if !matches!(s.section, Section::FastBindings | Section::FastColdIndex | Section::FastNames) {
                    jobs.push((s.section, scope.spawn(move || pool_pack::digest(s.bytes))));
                }
            }
            // Only the header depends on these digests. Continue the
            // private file in physical order while the workers hash it.
            let span = if let Some(mut claim) = span {
                for (offset, section) in layout.sections().skip_while(|(_, s)| s.section != Section::FastBindings).skip(1) {
                    claim = claim.append(offset, section.bytes, cancel)?;
                }
                Some(claim)
            } else { None };
            for (tag, job) in jobs { digests[tag as usize] = job.join().map_err(|_| invalid("page digest worker"))?; }
            Ok::<_, PoolOpError>(span)
        })?;
        digests[Section::FastBindings as usize] = binding_digest.join().map_err(|_| invalid("binding digest worker"))?;
        digests[Section::FastColdIndex as usize] = cold_digest.join().map_err(|_| invalid("cold digest worker"))?;
        digests[Section::FastNames as usize] = name_digest.join().map_err(|_| invalid("name digest worker"))?;
        check_cancel(cancel)?;
        let mut head = vec![0; layout.head_len()];
        let mut writer = relax_pool_wire::SliceWriter::new(&mut head);
        layout.encode_head(written, |s| digests[s.section as usize], &mut writer)?;
        writer.finish()?;
        let mut page = pool_index::PageModel { kind: PageKind::Image, seal: pool_index::seal_id(&recipe.seal)?,
            written, file, file_len: layout.file_len(), head_sha256: pool_pack::digest(&head), packs: model.packs.keys().copied().collect() };
        if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("relax pool: projection {:.1} ms identities, {:.1} ms winners, {:.1} ms plan, {:.1} ms rows, {:.1} ms bindings I/O, {:.1} ms awaiting tables, {:.1} ms encode ({} bytes, {} mapped, {} proof)",
                identities, elected - identities, plan - elected, projected - plan, prefilled - projected, compressed - prefilled, ms() - compressed, page.file_len, mapped, proof_len);
        }
        let parts = page_parts(&head, &layout);
        if parts_len(&parts)? != page.file_len { return Err(invalid("fast image length").into()); }
        let delta = sink.base.as_ref().and_then(|base| base.encode(&head, &layout, lookup_len, external_len).ok())
            .filter(|bytes| (bytes.len() as u64) < page.file_len);
        if let Some(delta) = delta {
            if crate::run::VERBOSE.load(std::sync::atomic::Ordering::Relaxed) {
                eprintln!("relax pool: index delta {} of {} bytes", delta.len(), page.file_len);
            }
            sink.finish(recipe.seal.key, &mut page, &[&delta], None)?;
        } else {
            sink.base = None;
            sink.finish(recipe.seal.key, &mut page, &parts, span)?;
        }
        Ok((page, checked))
    })
}

fn required(p: Option<Publication>) -> Result<Publication, PoolOpError> {
    p.ok_or(WireError::Invalid { field: "missing publication" }.into())
}

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

/// Borrow the archive (which may be mapped). The receiver supplies admission
/// policy for the target, app seals and optional release qualifications. Only
/// logical records cross into the merge, never the sender's file ids or selector.
impl<B: PoolBackend> PoolPublisher<B> {
    pub fn publish_import(&self, request: PublishRequest<'_>, archive: &[u8],
        admit: impl FnOnce(&Index<'_>, Option<&[u8]>) -> Result<(), WireError>, prove: &mut Prove<'_>, goals: &PackGoals)
        -> PublishOutcome<Publication> {
        self.write(request, |tx, w| {
            let mut reader = Archive::open(archive, w.cancel)?;
            let tuple = reader.root;
            let root = reader.entry(1, tuple.index_id, tuple.root_len, tuple.root_sha256)?;
            let index = Index::decode_with(&root, tuple, &WireSha, w.cancel)?;
            let model = IndexModel::decode(&index)?;
            if model.apps.is_empty() { return Err(invalid("empty import").into()) }

            // Group by physical pack once. A spanning record is read with the
            // same checked PackStream as locality compaction.
            let mut wanted = HashMap::new();
            for f in model.functions.values() {
                if f.cert_locator.is_some() {
                    // FnCandidate cannot represent a detached proof. Never drop one.
                    return Err(invalid("detached import certificate").into());
                }
                wanted.entry(f.locator.pack_id).or_insert_with(Vec::new).push((f.locator, f.object_id, Some(f)));
            }
            for d in model.data.values() {
                wanted.entry(d.locator.pack_id).or_default().push((d.locator, d.data_id, None));
            }
            let mut records = Vec::new();
            for p in model.packs.values() {
                let rows = wanted.remove(&p.pack_id).ok_or(invalid("unused import pack"))?;
                let bytes = reader.entry(2, p.pack_id, p.file_len, p.sha256)?;
                let stream = PackStream::open(&bytes, p)?;
                for (loc, id, function) in rows {
                    check_cancel(w.cancel)?;
                    records.push((loc, match function { Some(f) => stream.whole_function(f)?, None => stream.whole(&loc, id)? }));
                }
            }
            let meta = reader.finish()?;
            admit(&index, meta.as_deref())?;
            let mut batch = MergeBatch::default();
            for (loc, bytes) in &records {
                check_cancel(w.cancel)?;
                match pool_gc::decode_record(bytes)? {
                    // The merge authenticates the stamp again against the imported dictionary.
                    PackRecord::Plain(Record::Fn(record)) | PackRecord::Stamped(StampedFnRecord { body: record, .. }) => {
                        let f = model.functions.get(&(record.fn_code_key, record.cert_digest)).ok_or(invalid("import function"))?;
                        if f.locator != *loc || record.object_id != f.object_id || record.verdict != f.verdict {
                            return Err(invalid("import function pairing").into());
                        }
                        batch.functions.push(FnCandidate { record, dep_summary_digest: f.dep_summary_digest });
                    }
                    PackRecord::Plain(Record::Data(record)) => {
                        let d = model.data.get(&record.data_id).ok_or(invalid("import data"))?;
                        let static_item = d.kind == DataKind::Static;
                        if d.locator != *loc || (record.size, u64::from(record.align), pool_pack::index_data_kind(record.kind, static_item)?) != (d.size, d.align, d.kind) {
                            return Err(invalid("import data layout").into());
                        }
                        batch.data.push(DataCandidate { record, static_item });
                    }
                }
            }
            let mut required_slots = Vec::new();
            for app in model.apps.into_values() {
                for (slot, b) in app.bindings.iter().enumerate() {
                    if b.selected.is_some() { required_slots.push((app.recipe.seal.key, slot)); }
                }
                let bindings = app.bindings.into_iter().map(|b| BindingSpec { identity: b.identity, fn_code_key: b.fn_code_key, mode: b.mode }).collect();
                batch.apps.push(AppChange::Install { recipe: app.recipe, bindings });
            }
            pool_pack::publish_rebased(tx, w, |inc| {
                let plan = pool_pack::plan_merge(tx, inc, &batch, prove, goals, w.ids, Share::None, w.cancel)?;
                // A higher proved winner is welcome, but an import cannot silently
                // replace a promised slot with a compile-only one.
                for (key, slot) in &required_slots {
                    if plan.app(key).is_none_or(|app| app.bindings[*slot].selected.is_none()) {
                        return Err(invalid("unproved import slot").into());
                    }
                }
                Ok(Some(plan))
            })
        }, required)
    }
}

// MKPJCP02 (os/core/jit_cache_pack). The compiler depends only on the common
// wire crate. Walk the table in lockstep with the decoded, sorted pack table.
struct Archive<'a> {
    root: GenTuple,
    rows: WireReader<'a>,
    body: WireReader<'a>,
    left: u64,
    chunk: u64,
    cancel: &'a dyn Cancel,
}

impl<'a> Archive<'a> {
    fn open(bytes: &'a [u8], cancel: &'a dyn Cancel) -> Result<Self, PoolOpError> {
        let end = bytes.len().checked_sub(40).ok_or(invalid("archive trailer"))?;
        let (payload, trailer) = bytes.split_at(end);
        let mut r = WireReader::new(payload);
        let head = r.take(108)?;
        let mut h = WireReader::new(head);
        if h.take(8)? != b"MKPJCP02" || h.u32()? != 2 || crc32_ieee(head) != r.u32()? { return Err(invalid("archive header").into()) }
        h.zeros(4, "archive flags")?;
        let count = h.u64()?;
        let left = h.u64()?;
        let chunk = h.u64()?;
        if !chunk.is_power_of_two() || !(4096..=16 << 20).contains(&chunk) { return Err(invalid("archive chunk").into()) }
        let root = GenTuple { generation: h.u64()?, index_id: FileId16(h.array()?), root_len: h.u64()?, root_sha256: Digest32(h.array()?) };
        SelectorV2::new(root, None)?;
        h.zeros(4, "archive reserved")?;
        let table = r.take(to_usize(count.checked_mul(64).ok_or(invalid("archive count"))?, "archive table")?)?;
        if r.u32()? != crc32_ieee(table) || trailer[..8] != *b"MKPJCPZ2" || trailer[8..] != pool_pack::digest(payload).0 {
            return Err(invalid("archive integrity").into());
        }
        Ok(Self { root, rows: WireReader::new(table), body: r, left, chunk, cancel })
    }

    fn entry(&mut self, kind: u16, id: FileId16, len: u64, digest: Digest32) -> Result<Vec<u8>, PoolOpError> {
        if self.rows.u16()? != kind { return Err(invalid("archive entry order").into()) }
        self.rows.zeros(6, "archive entry flags")?;
        if self.rows.array()? != id.0 || self.rows.u64()? != len || self.rows.array()? != digest.0 || len == 0 || len > self.body.remaining() as u64 {
            return Err(invalid("archive entry").into());
        }
        self.left = self.left.checked_sub(len).ok_or(invalid("archive total"))?;
        let mut out = Vec::new();
        out.try_reserve_exact(to_usize(len, "archive length")?).map_err(|_| PoolError::NoSpace)?;
        while (out.len() as u64) < len {
            check_cancel(self.cancel)?;
            let n = self.body.u32()?;
            let crc = self.body.u32()?;
            if u64::from(n) != self.chunk.min(len - out.len() as u64) { return Err(invalid("chunk length").into()) }
            let data = self.body.take(n as usize)?;
            if crc32_ieee(data) != crc { return Err(invalid("chunk checksum").into()) }
            out.extend_from_slice(data);
        }
        // Index::decode and PackStream::open verify the other two digests.
        if kind == 3 && pool_pack::digest(&out) != digest { return Err(invalid("archive metadata").into()) }
        Ok(out)
    }

    fn finish(mut self) -> Result<Option<Vec<u8>>, PoolOpError> {
        let meta = if self.rows.remaining() == 64 {
            let mut row = self.rows.clone();
            row.take(24)?;
            Some(self.entry(3, FileId16::ZERO, row.u64()?, Digest32(row.array()?))?)
        } else { None };
        self.rows.finish()?;
        self.body.finish()?;
        if self.left != 0 { return Err(invalid("archive total").into()) }
        Ok(meta)
    }
}

impl<B: PoolBackend> PoolPublisher<B> {
    /// Keep old frame snapshots in the same accounting set across recovery.
    pub(crate) fn reopen(&self, backend: B, cancel: &dyn Cancel) -> Result<Self, PoolOpError> {
        let mut fresh = Self::new(backend);
        fresh.pins = self.pins.clone();
        fresh.verify_mount(self, cancel)?;
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok(fresh)
    }

    /// Verify a reopened mount before releasing any uncertain holds. A corrupt
    /// selector or a partial generation never authorizes orphan collection.
    pub(crate) fn verify_mount(&self, old: &Self, cancel: &dyn Cancel) -> Result<(), PoolOpError> {
        let (expected, candidate) = {
            let holds = old.writer.lock().unwrap_or_else(|e| e.into_inner());
            let h = holds.as_ref().ok_or(PoolOpError::Frozen)?;
            (h.incumbent.as_ref().map(|l| *l.selector()), h.candidate)
        };
        check_cancel(cancel)?;
        let Some(lease) = self.pin_generation()? else {
            return if expected.is_none() { Ok(()) } else { Err(PoolError::NotFound.into()) };
        };
        let selector = lease.selector();
        // A different process may already have advanced past either outcome.
        if Some(*selector) != expected && *selector != candidate && selector.current.generation < candidate.current.generation {
            return Err(invalid("recovery rollback").into());
        }
        for tuple in [Some(selector.current), selector.previous].into_iter().flatten() {
            let bytes = pool_pack::read_root(self, &lease, tuple, cancel)?;
            let mut packs = Vec::new();
            if is_paged(&bytes) {
                let catalog = Catalog::decode(&bytes, tuple, &WireSha)?;
                for page in catalog.pages() {
                    let page = page?;
                    let file = OpenPage::read_parallel(self, &lease, &page, super::image_workers(), cancel)?;
                    let index = file.index()?;
                    index.check(&WireSha, cancel)?;
                    if page.ref_count != index.count(Section::Packs) { return Err(invalid("recovery pack count").into()); }
                    for (n, pack) in catalog.page_packs(&page).enumerate() {
                        if pack? != index.pack(n as u64)? { return Err(invalid("recovery pack reference").into()); }
                    }
                    if page.kind == relax_pool_wire::page::PageKind::Image {
                        let recipe = index.recipe(&index.app(page.key)?)?;
                        if super::pool_index::seal_id(&recipe.seal)? != page.seal { return Err(invalid("recovery image seal").into()); }
                    }
                }
                for i in 0..catalog.pack_count() { packs.push(catalog.pack(i)?); }
            } else {
                let index = Index::decode_with(&bytes, tuple, &WireSha, cancel)?;
                for i in 0..index.count(Section::Packs) { packs.push(index.pack(i)?); }
            }
            let mut buf = vec![0; super::pool_io::CHUNK];
            for pack in packs {
                let file = PoolFile { kind: PoolFileKind::Pack, id: pack.pack_id };
                if lease.file_len(file)? != pack.file_len { return Err(invalid("recovery pack length").into()) }
                let mut hash = makepad_core_util::sha256::Sha256::new();
                let mut offset = 0;
                while offset < pack.file_len {
                    check_cancel(cancel)?;
                    let n = (pack.file_len - offset).min(buf.len() as u64) as usize;
                    lease.read_at(file, offset, &mut buf[..n])?;
                    hash.update(&buf[..n]);
                    offset += n as u64;
                }
                if hash.finalize() != pack.sha256.0 { return Err(invalid("recovery pack digest").into()) }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::pool_pack::tests::*;
    use relax_pool_wire::{NeverCancel, TierRank};

    fn request() -> PublishRequest<'static> {
        PublishRequest { source: SourceFence { sequence: 0, seal: seal(1).source_seal }, overlay_gen: 0, attempts: 3, cancel: &NeverCancel }
    }

    /// A fresh install's Pack 0 takes what startup reaches, nearest first: direct calls before
    /// vtables, however close to the app the latter's crate is. Never a cold or over-budget body,
    /// and soft-cold ones last.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn an_app_closure_seals_what_startup_reaches_nearest_first() {
        isolated_test!(an_app_closure_seals_what_startup_reaches_nearest_first);
        use crate::codegen_id::{self, TargetKeyOverride};
        use crate::jit::cache_target::MakepadOsTarget;
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-app-closure-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std] #![feature(lang_items)]
            // This unit has no core: what unsizing to a trait object asks of it.
            #[lang = "sized"] trait Sized: MetaSized {}
            #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
            #[lang = "pointee_sized"] trait PointeeSized {}
            #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
            #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
            impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
            #[lang = "coerce_unsized"] trait CoerceUnsized<T: PointeeSized> {}
            impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}
            trait Draw { fn draw(&self, x: u8) -> u8; }
            struct Quad(u8);
            impl Draw for Quad { #[inline(never)] fn draw(&self, x: u8) -> u8 { behind(x) ^ self.0 } }
            #[inline(never)] fn behind(x: u8) -> u8 { fmt_num(x) ^ 5 }
            #[inline(never)] fn fmt_num(x: u8) -> u8 { fmt_digit(x) ^ 6 }
            #[inline(never)] fn fmt_digit(x: u8) -> u8 { x ^ 7 }
            #[inline(never)] fn paint(d: &dyn Draw, x: u8) -> u8 { d.draw(x) }
            #[inline(never)] fn deep(x: u8) -> u8 { paint(&Quad(x), x) ^ 3 }
            #[inline(never)] fn leaf(x: u8) -> u8 { deep(x) ^ 42 }
            #[cold] #[inline(never)] fn rare(x: u8) -> u8 { x ^ 9 }
            #[inline(never)] fn aside(x: u8) -> u8 { x ^ 11 }
            #[inline(never)] fn panel(x: u8) -> u8 { if x == 200 { rare(x) } else { leaf(aside(x)) } }
            pub fn main() { let _v = panel(12); }"#);
        let keys = TargetKeyOverride::for_prewarm(&graph.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), target.test_seal(), &Default::default(), &[]).unwrap();
        drop(graph);
        let slots: Vec<_> = {
            let names = pool.startup_names().unwrap();
            let ordinal = pool.binding_ordinals().unwrap();
            ["::panel", "::leaf", "::deep", "::draw", "::behind", "::fmt_num", "::fmt_digit", "::rare", "::aside", "::paint"]
                .map(|end| ordinal(&names.iter().find(|(name, _)| name.ends_with(end)).unwrap_or_else(|| panic!("{end}: {names:?}")).1).unwrap()).into()
        };
        let [panel, leaf, deep, draw, behind, fmt_num, fmt_digit, rare, aside, paint] = slots[..] else { unreachable!() };
        let owned = |name: &str| name.ends_with("::panel").then_some(0);
        let cold = |name: &str| if name.contains("::fmt_") { Coldness::Soft } else { Coldness::No };
        let all = PackBudget { bytes: u64::MAX, slots: usize::MAX };
        let none = ClosureHints::default();
        let before = pool.recipe.clone();
        let at = |pool: &crate::jit::cache_target::TargetPool, slot: u64| pool.recipe.startup.iter().position(|&n| n == slot);
        // No room past the startup pack, in bytes or in functions: every candidate stays on demand.
        for budget in [PackBudget { bytes: 0, ..all }, PackBudget { slots: 0, ..all }] {
            let full = pool.promote_app_closure(owned, cold, budget, none).unwrap();
            assert_eq!((full.callees, full.reached, full.soft), (0, 0, 0));
            assert!(full.over_budget >= 7, "{full:?}");
            assert_eq!(full.bytes, full.startup_bytes);
            assert_eq!(pool.recipe.startup, before.startup);
        }
        // A hard-cold name stays out, with what only it leads to.
        let hard = pool.promote_app_closure(owned, |name| if name.ends_with("::leaf") { Coldness::Hard } else { cold(name) }, all, none).unwrap();
        assert!(hard.bytes > hard.startup_bytes && at(&pool, panel).is_some());
        assert!([leaf, deep, draw, behind, fmt_num].iter().all(|&n| at(&pool, n).is_none()));
        pool.recipe = before.clone();
        // One function of room goes to the nearest one.
        let room = |n| PackBudget { slots: before.startup_slots().collect::<FxHashSet<_>>().len() + n, ..all };
        pool.promote_app_closure(owned, cold, room(1), none).unwrap();
        assert!(at(&pool, panel).is_some() && at(&pool, leaf).is_none());
        pool.recipe = before.clone();
        // What startup calls comes before a direct library's function that only a vtable names,
        // whatever crate the called one is from.
        let library = |name: &str| (name.ends_with("::draw") || name.ends_with("::behind")).then_some(1);
        pool.promote_app_closure(library, cold, room(5), none).unwrap();
        assert!([panel, leaf, aside, deep, paint].iter().all(|&n| at(&pool, n).is_some()));
        assert!([draw, behind].iter().all(|&n| at(&pool, n).is_none()));
        // The app's rank decides only among equally near ones.
        for (end, first, second) in [("::leaf", leaf, aside), ("::aside", aside, leaf)] {
            pool.recipe = before.clone();
            pool.promote_app_closure(|name| name.ends_with(end).then_some(0), cold, room(2), none).unwrap();
            assert!(at(&pool, first).is_some() && at(&pool, second).is_none(), "{end}");
        }
        // A recorded cohort goes in whole, past the budget too, and only its calls are followed.
        let sym = |pool: &crate::jit::cache_target::TargetPool, slot| {
            let ordinal = pool.binding_ordinals().unwrap();
            pool.functions.iter().map(|f| f.sym).find(|sym| ordinal(sym) == Some(slot)).unwrap()
        };
        let (draw_sym, panel_sym) = (sym(&pool, draw), sym(&pool, panel));
        for (budget, called) in [(PackBudget { slots: 0, ..all }, false), (all, true)] {
            pool.recipe = before.clone();
            pool.set_startup_cohort(&[draw_sym]).unwrap();
            pool.promote_app_closure(owned, cold, budget, none).unwrap();
            assert_eq!(at(&pool, draw), Some(0));
            assert!([behind, panel, paint].iter().all(|&n| at(&pool, n).is_some() == called));
        }
        pool.recipe = before.clone();
        pool.set_startup_cohort(&[panel_sym]).unwrap();
        pool.promote_app_closure(owned, cold, all, none).unwrap();
        assert!(at(&pool, paint).is_some() && at(&pool, draw).is_none(), "the cohort did not call it");
        // What a previous build recorded and this one no longer has is ignored.
        pool.recipe = before.clone();
        pool.set_startup_cohort(&[Digest32([0xee; 32]), draw_sym, Digest32([0xdd; 32])]).unwrap();
        assert_eq!(pool.startup_cohort_len(), 1);
        pool.recipe = before.clone();
        pool.set_startup_cohort(&[Digest32([0xee; 32])]).unwrap();
        assert_eq!(pool.startup_cohort_len(), 0);
        // A named root goes in as if startup called it, before what only a vtable names. A
        // soft-cold name waits for the rest, root or not, and a hard-cold one stays out.
        let first = |pool: &mut crate::jit::cache_target::TargetPool, hints, cold: &dyn Fn(&str) -> Coldness, budget| {
            pool.recipe = before.clone();
            pool.promote_app_closure(owned, cold, budget, hints).unwrap()
        };
        let named = ClosureHints { extra_root_substrings: &["::behind"], ..none };
        first(&mut pool, named, &cold, room(4));
        assert!([behind, leaf].map(|n| at(&pool, n).expect("sealed")).is_sorted() && at(&pool, draw).is_none());
        first(&mut pool, ClosureHints { soft_cold_substrings: &["::behind"], ..named }, &cold, all);
        assert!([draw, behind].map(|n| at(&pool, n).expect("sealed")).is_sorted());
        first(&mut pool, named, &|name| if name.ends_with("::behind") { Coldness::Hard } else { cold(name) }, all);
        assert!(at(&pool, behind).is_none());
        pool.recipe = before;
        let closure = pool.promote_app_closure(owned, cold, all, none).unwrap();
        // Calls three deep, then through the vtable and past it; the soft-cold ones after them all.
        let order = [panel, leaf, deep, draw, behind, fmt_num, fmt_digit].map(|n| at(&pool, n).expect("sealed"));
        assert!(order.is_sorted(), "{order:?}");
        assert!(closure.reached >= 3 && closure.soft == 2 && closure.over_budget == 0, "{closure:?}");
        assert!(pool.recipe.cold.contains(&rare), "#[cold] stays on demand");
        let again = pool.promote_app_closure(owned, cold, all, none).unwrap();
        assert_eq!((again.startup_bytes, again.bytes, again.slots), (closure.bytes, closure.bytes, closure.slots));
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn body_shape_accounts_for_both_unwind_records_and_the_part_trailer() {
        let mut body = fn_record(&[0; 32], family(1), d(27), verdict(TierRank::O1));
        body.unwind = &[0; 16];
        assert_eq!(BodyShape::of(&body).unwrap().unwind_len, 16);
        body.part = Some(relax_pool_wire::record::FnPart { offset: 8, unwind: &[0; 24] });
        assert_eq!(BodyShape::of(&body).unwrap().unwind_len, 16 + 24 + 8);
        body.part = Some(relax_pool_wire::record::FnPart { offset: 8, unwind: &[0; 23] });
        assert!(BodyShape::of(&body).is_err());
    }

    #[test]
    fn projected_retry_restores_executable_identities_before_metadata() {
        use crate::cache::pool_symbols::{DefBytes, Node, SymArena};
        use crate::jit::pool_link::dictionary;
        use relax_pool_wire::index::Identity;
        let mut arena = SymArena::new();
        let r = arena.intern(d(7), Node::Instance { def: DefBytes(b"main"[..].into()), args: vec![] }).unwrap();
        let AppChange::Install { recipe, mut bindings } = install(1, &[1], 1, &[]) else { unreachable!() };
        bindings[0].identity = dictionary::row(Identity::NAME, arena.sym(r), b"main").unwrap().into();
        let proofs = [BindingSpec { identity: dictionary::row(Identity::CERT, d(8), b"proof").unwrap().into(),
            fn_code_key: Digest32::ZERO, mode: relax_pool_wire::LoweringMode::Normal }];
        let projection = Projection { names: &bindings, proofs: &proofs, rest: &[] };
        let batch = MergeBatch { functions: vec![], data: vec![], apps: vec![] };
        let expanded = projection.expand(&batch, &recipe, &arena).unwrap();
        let [AppChange::Install { bindings: rows, .. }] = expanded.apps.as_slice() else { unreachable!() };
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].fn_code_key, family(1));
        assert_eq!(arena.intern_identity(&Identity::decode(&rows[0].identity).unwrap()).unwrap(), r);
        assert_eq!(rows[1].identity, bindings[0].identity);
        assert_eq!(rows[2].identity, proofs[0].identity);
        assert!(rows[1..].iter().all(|b| b.fn_code_key.is_zero()));
    }

    #[test]
    fn streamed_tables_preserve_index_bytes_and_offsets() {
        use relax_pool_wire::{frame::lz4_decode, index::LiveKind, record::DataKind as Storage};
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 3), TierRank::O3Baseline, 128);
        let mut batch = MergeBatch {
            apps: vec![install(1, &[1, 2], 1, &[d(9)]), install(2, &[3, 1], 1, &[d(8)])],
            functions: bodies.candidates(),
            data: [8, 9].map(|n| DataCandidate { record: data_record(d(n), Storage::Rodata, &[9; 32]), static_item: false }).to_vec(),
        };
        let merge = |batch: &MergeBatch<'_>| {
            pool_pack::merge_generation(None, batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model
        };
        let resident = merge(&batch).encode(1).unwrap();
        let dir = std::env::temp_dir().join(format!("relax-identities-{}", crate::pack::nonce()));
        for change in &mut batch.apps {
            let AppChange::Install { bindings, .. } = change else { unreachable!() };
            BindingSpec::spill(bindings, &dir).unwrap();
        }
        let mut model = merge(&batch);
        assert_eq!(model.encode(1).unwrap(), resident);
        // A publication retry reads the same proof and identities after reclamation.
        assert_eq!(merge(&batch).encode(1).unwrap(), resident);
        drop(batch);
        for (n, needs) in [(8, vec![]), (9, vec![8])] {
            model.live.insert((n.into(), d(n)), pool_pack::LiveModel { kind: LiveKind::Data, tier: 0, age: 0, needs });
        }
        let raw = model.tables().unwrap();
        let tables = cold_tables(&model, None).unwrap();
        assert_eq!(tables.len(), raw.len());
        for ((section, len, bytes), (expected, source)) in tables.into_iter().zip(raw) {
            assert_eq!((section, len), (expected, source.len()));
            if section == Section::Packs {
                assert_eq!(bytes, source);
            } else {
                let mut decoded = vec![0; len];
                lz4_decode(&bytes, &[], &mut decoded).unwrap();
                assert_eq!(decoded, source);
            }
        }
        assert!(cold_tables(&IndexModel::default(), None).unwrap().is_empty());
        drop(model);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn fast_table_hashes_follow_wire_blocks_independent_of_workers() {
        use relax_pool_wire::fast::BLOCK_SIZE;
        let bytes = code(71, BLOCK_SIZE * 5 + 13);
        for n in [0, BLOCK_SIZE, BLOCK_SIZE + 1, bytes.len()] {
            let expected: Vec<_> = bytes[..n].chunks(BLOCK_SIZE).map(pool_pack::digest).collect();
            for workers in [1, 2, 4, 8] { assert_eq!(block_hashes(&bytes[..n], workers), expected); }
        }
    }

    #[test]
    fn a_proof_tail_fits_its_index_or_leaves_it_as_it_was() {
        let (head, pieces) = (code(71, 100), [code(75, 43), Vec::new(), code(77, 9)]);
        let whole = [head.clone(), pieces.concat()].concat();
        // No room made for the tail, exactly enough, and more than the rows came to need.
        for len in [head.len(), whole.len(), whole.len() + 31] {
            let mut index = head.clone();
            resize_zeroed(&mut index, len).unwrap();
            let at = index.as_ptr();
            append_proofs(&mut index, head.len(), &pieces).unwrap();
            assert_eq!(index, whole);
            if len >= whole.len() { assert_eq!(index.as_ptr(), at); }
        }
        assert_eq!(super::super::pool_runtime::try_zeroed(whole.len()), Some(vec![0; whole.len()]));
        assert_eq!(super::super::pool_runtime::try_zeroed(0), Some(Vec::new()));
        // A length no integer holds, and one no allocation has.
        for len in [usize::MAX, isize::MAX as usize] {
            assert_eq!(super::super::pool_runtime::try_zeroed(len), None);
            let mut index = head.clone();
            assert_eq!(append_proofs(&mut index, len, &pieces), Err(PoolError::NoSpace));
            assert_eq!(index, head);
        }
        assert_eq!(total_len([usize::MAX - 1, 1]), Ok(usize::MAX));
        assert_eq!(total_len([usize::MAX, 0, 1]), Err(PoolError::NoSpace));
    }

    /// A column of another environment is refused only once its thread has let go of its inputs.
    #[test]
    fn a_proof_job_for_another_environment_ends_before_it_is_refused() {
        let arena = Arc::new(crate::cache::pool_symbols::SymArena::new());
        let (held, kept) = (arena.clone(), Arc::downgrade(&arena));
        drop(arena);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let job = crate::run_threads::spawn("relax-proofs", move || {
            wait.recv().unwrap();
            // Long enough for a `finish` that does not wait to return first.
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
            Err(invalid("discarded"))
        }).unwrap();
        let job = ProofJob(d(1), Some(job));
        assert!(kept.upgrade().is_some());
        go.send(()).unwrap();
        assert!(matches!(job.finish(d(2)), Ok(None)));
        assert!(kept.upgrade().is_none());
    }

    #[test]
    fn binding_digest_includes_proofs_after_both_hydration_runs() {
        use relax_pool_wire::fast::{BindingBlocks, FastBindings, BLOCK_SIZE, FAST_FORMAT};
        let lookup = FastBindings::index_len(3).unwrap();
        let mut eager = code(71, lookup);
        eager.extend_from_slice(FAST_FORMAT);
        eager.extend(code(73, BLOCK_SIZE + 17));
        let pieces = [code(75, 43), Vec::new(), code(77, BLOCK_SIZE + 1)];
        let mut digest = makepad_core_util::sha256::Sha256::new();
        digest.update(&eager);
        for piece in &pieces { digest.update(piece); }
        let digest = Digest32(digest.finalize());
        for workers in [1, 3, 16] {
            let mut section = eager.clone();
            // (with and without room made for the proofs)
            if workers != 1 { section.resize(eager.len() + pieces.iter().map(Vec::len).sum::<usize>(), 0); }
            append_proofs(&mut section, eager.len(), &pieces).unwrap();
            let hashes = binding_hashes(&section[..eager.len()], lookup, workers, &NeverCancel).unwrap();
            let blocks = BindingBlocks::decode(&section, 3, &hashes).unwrap();
            assert_eq!(blocks.proofs, pieces.concat());
            for (bytes, hash) in blocks.blocks() { assert_eq!(hash.unwrap(), pool_pack::digest(bytes)); }
            assert_eq!(pool_pack::digest(&section), digest);
        }
    }

    #[test]
    fn cold_table_chunk_boundaries_do_not_depend_on_workers_or_writes() {
        use relax_pool_wire::{fast::BLOCK_SIZE, frame::lz4_decode};
        let source = code(71, BLOCK_SIZE * 5 + 13);
        let mut one = ColdTable::new(Section::Identities, source.len(), BLOCK_SIZE).unwrap();
        let mut two = ColdTable::new(Section::Identities, source.len(), 2 * BLOCK_SIZE).unwrap();
        one.put(&source).unwrap();
        for part in source.chunks(193) { two.put(part).unwrap(); }
        assert_eq!(two.buffer.len(), BLOCK_SIZE + 13);
        let bytes = two.finish().unwrap();
        assert_eq!(bytes, one.finish().unwrap());
        let mut decoded = vec![0; source.len()];
        lz4_decode(&bytes, &[], &mut decoded).unwrap();
        assert_eq!(decoded, source);
    }

    #[test]
    fn fast_image_parts_match_wire_layout() {
        use relax_pool_wire::{page::{self, StoredSection}, SectionEncoding::Raw};
        // The wire layout reorders sections and leaves a multi-page gap
        // between the last hot section and the cold names.
        let sections = [
            StoredSection { section: Section::FastNames, encoding: Raw, raw_len: 4, bytes: b"name" },
            StoredSection { section: Section::FastBindings, encoding: Raw, raw_len: 5, bytes: b"index" },
            StoredSection { section: Section::FastLaunch, encoding: Raw, raw_len: 6, bytes: b"launch" },
        ];
        let mut expected = Vec::new();
        page::encode_page(3, &sections, &WireSha, &mut expected).unwrap();
        let layout = page::page_layout(&sections).unwrap();
        let mut head = Vec::new();
        layout.encode_head(3, |s| pool_pack::digest(s.bytes), &mut head).unwrap();
        let parts = page_parts(&head, &layout);
        assert_eq!(parts_len(&parts).unwrap(), layout.file_len());
        assert_eq!(parts.concat(), expected);
    }

    #[test]
    fn retained_upgrade_matches_full_election_and_slot_order() {
        use relax_pool_wire::index::Identity;
        use relax_pool_wire::record::DataKind as Storage;
        let metadata = |n| {
            let mut identity = Vec::new();
            Identity { tag: crate::jit::pool_link::dictionary::NAME, namespace: d(n), payload: b"label" }.encode(&mut identity).unwrap();
            BindingSpec { identity: identity.into(), fn_code_key: Digest32::ZERO, mode: relax_pool_wire::LoweringMode::Normal }
        };
        let mut bodies = Bodies::default();
        for f in 1..=4 { bodies.add(f, shared_cert(f, 1), TierRank::O1, 96); }
        let mut base = install(1, &[1, 2, 3, 4, 5], 3, &[d(31), d(32)]);
        let AppChange::Install { recipe, bindings } = &mut base else { unreachable!() };
        recipe.ctors.push(1);
        recipe.order.swap(0, 3);
        bindings.extend([metadata(60), metadata(61)]);
        let batch = MergeBatch {
            apps: vec![base], functions: bodies.candidates(),
            data: [31, 32].map(|n| DataCandidate { record: data_record(d(n), Storage::Rodata, &[9; 32]), static_item: false }).to_vec(),
        };
        let original = pool_pack::merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let AppChange::Install { recipe, mut bindings } = install(1, &[3, 6, 4], 1, &[d(32)]) else { unreachable!() };
        bindings.extend([metadata(62), metadata(60), metadata(63)]);
        let mut delta = crate::jit::cache_target::TargetPool { abi: recipe.seal.abi, recipe, bindings, checked: CheckedSymbols::default(), functions: vec![], data: vec![] };
        let mut added = Bodies::default();
        added.add(3, shared_cert(3, 3), TierRank::O3Baseline, 80);
        added.add(6, shared_cert(6, 1), TierRank::O1, 64);
        let merge = |model: &IndexModel, delta: &crate::jit::cache_target::TargetPool, recipe, bindings| {
            let bytes = model.encode(1).unwrap();
            let tuple = GenTuple { generation: 1, index_id: FileId16([1; 16]), root_len: bytes.len() as u64,
                root_sha256: pool_pack::digest(&bytes) };
            let index = Index::decode_with(&bytes, tuple, &WireSha, &NeverCancel).unwrap();
            index.check(&WireSha, &NeverCancel).unwrap();
            let mut batch = delta.propose(&index, request().source, recipe, bindings, delta.checked_records().unwrap()).unwrap();
            batch.functions = added.candidates();
            let selector = SelectorV2::new(tuple, None).unwrap();
            pool_pack::merge_generation(Some((&selector, &index)), &batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(100)).unwrap()
        };
        let expected = merge(&original, &delta, delta.recipe.clone(), delta.bindings.clone());
        let (old, part, recipe, proposal) = Affected::project(original.clone(), &delta, &NeverCancel).unwrap();
        let old = old.unwrap();
        assert_eq!(old.slots, [0, 1, 2]);
        assert_eq!(old.appended.len(), 2);
        assert_eq!(proposal, delta.bindings[..2]);
        let mut merged = merge(&part, &delta, recipe, proposal);
        old.restore(&mut merged).unwrap();
        assert_eq!(merged.model, expected.model);
        assert_eq!(merged.report.compile_only, expected.report.compile_only);
        assert_eq!(merged.report, expected.report);
        assert_eq!(merged.report.records_written, 2);
        delta.bindings.push(metadata(63));
        assert!(Affected::project(original.clone(), &delta, &NeverCancel).unwrap().0.is_none());
        delta.bindings.pop();
        let mut partial = original.clone();
        let app = partial.apps.get_mut(&delta.recipe.seal.key).unwrap();
        app.recipe.order.retain(|&id| id != 3);
        assert!(Affected::project(partial, &delta, &NeverCancel).unwrap().0.is_none());
        let AppChange::Install { recipe, bindings } = install(1, &[3, 5, 4], 1, &[]) else { unreachable!() };
        delta.recipe = recipe;
        delta.bindings = bindings;
        let (projection, model, _, bindings) = Affected::project(original.clone(), &delta, &NeverCancel).unwrap();
        assert!(projection.is_none());
        assert_eq!(model, original);
        assert_eq!(bindings, delta.bindings);
        delta.recipe.seal.source_seal = d(77);
        assert!(matches!(Affected::project(original, &delta, &NeverCancel), Err(PoolOpError::SourceMoved)));
    }

    #[test]
    fn receipt_winner_is_conclusive_only_for_a_unique_or_exact_winner() {
        use relax_pool_wire::{index::FunctionEntry, page::PageKind};
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O1, 96);
        bodies.add(2, shared_cert(2, 1), TierRank::O1, 64);
        let batch = MergeBatch { apps: vec![install(1, &[1, 2], 1, &[])], functions: bodies.candidates(), data: vec![] };
        let model = pool_pack::merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let page = super::super::pool_index::PageModel { kind: PageKind::Image, seal: d(1), written: 1, file: FileId16([1; 16]),
            file_len: 0, head_sha256: d(2), packs: Vec::new() };
        let mut receipt = RecordedImage { selected: None, page, model, checked: CheckedSymbols::default() };
        let key = family(1);
        let now = receipt.model.functions[&(key, shared_cert(1, 1))];
        // A stronger incumbent can win without refusing the candidate.
        assert_eq!(receipt.winner(key, d(99)), Some(now.object_id));
        assert_eq!(receipt.winner(key, now.object_id), Some(now.object_id));
        assert_eq!(receipt.winner(family(99), now.object_id), None);
        let other = FunctionEntry { object_id: d(98), cert_digest: app_cert(1, 1, 2), ..now };
        receipt.model.functions.insert((key, other.cert_digest), other);
        assert_eq!(receipt.winner(key, now.object_id), Some(now.object_id));
        assert_eq!(receipt.winner(key, d(98)), Some(d(98)));
        assert_eq!(receipt.winner(key, d(99)), None);
        assert_eq!(receipt.winners().count(), 3);
    }

    #[test]
    fn whole_file_stores_stage_one_concatenated_page() {
        let backend = MemPool::default();
        let mut stage = backend.begin_stage().unwrap();
        let file = PoolFile { kind: PoolFileKind::Index, id: FileId16([4; 16]) };
        let parts: [&[u8]; 3] = [b"head", &[], b"tables"];
        assert_eq!(backend.stage_page(&mut stage, file, &parts, None, &NeverCancel).unwrap(), StageOutcome::Written);
        assert!(matches!(&backend.lock().files[&file], MemFile::Bytes(b) if b.as_slice() == b"headtables"));
        assert_eq!(backend.stage_page(&mut stage, file, &parts, None, &NeverCancel).unwrap(), StageOutcome::Present);
        let other: [&[u8]; 1] = [b"other"];
        assert!(matches!(backend.stage_page(&mut stage, file, &other, None, &NeverCancel), Err(PoolError::Exists)));
    }

    #[test]
    fn a_store_that_cannot_stream_gathers_a_streamed_page_in_bounded_pieces() {
        let len = 2 * STAGE_CHUNK + 5;
        let bytes: Vec<u8> = (0..len).map(|i| (i % 241) as u8).collect();
        let mut pieces = Pieces { pieces: Vec::new(), left: len as u64 };
        for part in bytes.chunks(STAGE_CHUNK / 3 + 1) { pieces.write(part).unwrap(); }
        assert_eq!(pieces.pieces.iter().map(|p| (p.len(), p.capacity())).collect::<Vec<_>>(),
            [(STAGE_CHUNK, STAGE_CHUNK), (STAGE_CHUNK, STAGE_CHUNK), (5, 5)]);
        assert_eq!(pieces.pieces.concat(), bytes);
        assert!(pieces.write(b"x").is_err(), "nothing past the file's length");
        let backend = MemPool::default();
        let mut stage = backend.begin_stage().unwrap();
        let file = PoolFile { kind: PoolFileKind::Index, id: FileId16([5; 16]) };
        let parts: [&[u8]; 2] = [&bytes[..7], &bytes[7..]];
        for outcome in [StageOutcome::Written, StageOutcome::Present] {
            assert_eq!(backend.stage_page_stream(&mut stage, file, len as u64, &mut write_parts(&parts), &NeverCancel).unwrap(), outcome);
            assert!(matches!(&backend.lock().files[&file], MemFile::Bytes(b) if b.as_slice() == bytes.as_slice()));
        }
        let short = backend.stage_page_stream(&mut stage, file, len as u64, &mut write_parts(&parts[..1]), &NeverCancel);
        assert!(short.is_err(), "a short fill stages nothing");
    }

    #[test]
    fn interrupted_and_uncertain_publications_hold_both_closures_until_verified() {
        for swapped in [false, true] {
            let backend = MemPool::default();
            backend.lock().paged = true;
            let pool = PoolPublisher::new(backend.clone());
            let mut bodies = Bodies::default();
            bodies.add(1, shared_cert(1, 1), TierRank::O1, 200);
            let batch = MergeBatch { apps: vec![install(1, &[1], 1, &[])], functions: bodies.candidates(), data: vec![] };
            let publish = |pool: &PoolPublisher<MemPool>| pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals());
            let PublishOutcome::Committed(first) = publish(&pool) else { panic!("initial publication") };
            // Same object, only the rewritten page and catalog precede CAS.
            backend.cut(Some((3, false)));
            assert!(matches!(publish(&pool), PublishOutcome::Failed { committed: None, .. }));
            assert_eq!(check_closure(&pool).0, first.selector);
            assert!(!pool.is_frozen());
            backend.cut(None);
            backend.lock().unknown = Some(swapped);
            let PublishOutcome::Indeterminate { expected, candidate } = publish(&pool) else { panic!("unknown outcome") };
            assert_eq!(expected, Some(first.selector));
            assert!(pool.is_frozen());
            assert!(matches!(publish(&pool), PublishOutcome::Failed { error: PoolOpError::Frozen, .. }));
            let policy = GcPolicy { sweep: true, measure_dead: false };
            assert!(matches!(pool.run_gc_and_compact(request(), &policy, None), PublishOutcome::Failed { error: PoolOpError::Frozen, .. }));
            let selected = if swapped { candidate } else { first.selector };
            assert_eq!(check_closure(&pool).0, selected);
            let file = PoolFile { kind: PoolFileKind::Index, id: selected.current.index_id };
            let root = backend.lock().files.remove(&file).unwrap();
            backend.remount();
            assert!(pool.reopen(backend.clone(), &NeverCancel).is_err());
            assert!(pool.is_frozen());
            assert_eq!(backend.lock().leases.len(), 1);
            assert_eq!(backend.lock().stages.len(), 1);
            backend.lock().files.insert(file, root);
            let recovered = pool.reopen(backend.clone(), &NeverCancel).unwrap();
            assert!(backend.lock().leases.is_empty());
            assert!(backend.lock().stages.is_empty());
            assert!(pool.is_frozen() && !recovered.is_frozen());
            assert!(matches!(publish(&recovered), PublishOutcome::Committed(_)));
        }
    }

    #[test]
    fn a_publisher_outlives_the_thread_of_its_slabs() {
        let pool = PoolPublisher::new(MemPool::default());
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let set = done.clone();
        *pool.slabs.lock().unwrap() = Some(std::thread::spawn(move || {
            let _ = wait.recv();
            std::thread::sleep(std::time::Duration::from_millis(10));
            set.store(true, std::sync::atomic::Ordering::Release);
        }));
        drop(go);
        drop(pool);
        assert!(done.load(std::sync::atomic::Ordering::Acquire));
    }

    fn occupy_first_pack(pool: &mut PoolPublisher<DesktopPool>) -> DesktopStage {
        pool.ids = FileIds::seeded(71);
        let occupied = PoolFile { kind: PoolFileKind::Pack, id: FileIds::seeded(71).next() };
        let mut stage = pool.backend.begin_stage().unwrap();
        assert_eq!(pool.backend.stage_immutable(&mut stage, occupied, b"other pack", &NeverCancel).unwrap(), StageOutcome::Written);
        stage
    }

    #[cfg(unix)]
    impl PoolPublisher<DesktopPool> {
        pub(crate) fn check_precompile_upgrade(&self, request: PublishRequest<'_>, image: &mut crate::jit::cache_target::TargetPool) {
            let mut other = PoolPublisher::new(self.backend.remount().unwrap());
            let selector = || *self.backend.pin_generation().unwrap().unwrap().selector();
            let original = selector();
            let global = image.checked.global.take().unwrap();
            let moved = other.publish_delta(request, image, &mut None);
            assert!(matches!(moved, PublishOutcome::Failed { error: PoolOpError::SourceMoved, committed: None }));
            assert_eq!(selector(), original);
            image.checked.global = Some(global);

            let _stage = occupy_first_pack(&mut other);
            let collision = other.publish_delta(request, image, &mut None);
            assert!(matches!(collision, PublishOutcome::Failed { error: PoolOpError::Pool(PoolError::Exists), committed: None }));
            assert_eq!(selector(), original);
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn with_release_tiers(run: impl FnOnce(&Arc<PoolPublisher<DesktopPool>>, PublishRequest<'static>,
        crate::jit::cache_target::TargetPool, Arc<crate::cache::pool_capture::CapturedFn>)) {
        use crate::cache::pool_capture::{CapturedBytes, CapturedFn};
        use crate::codegen_id::{self, TargetKeyOverride};
        use crate::jit::cache_target::MakepadOsTarget;
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-o2-release-{}", crate::pack::nonce()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(never)] fn f_base(x: u8) -> u8 { x + 1 }
            #[inline(never)] fn f_o2(x: u8) -> u8 { x ^ 3 }
            #[cold] fn f_cold(x: u8) -> u8 { x ^ 7 }
            pub fn main() { let _ = f_base(1) ^ f_o2(2) ^ f_cold(3); }"#);
        let keys = TargetKeyOverride::for_prewarm(&graph.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = release_profile();
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        assert!(pool.functions.len() >= 3);
        let [base, o2] = ["f_base", "f_o2"].map(|end| {
            let sym = pool.startup_names().unwrap().into_iter().find(|(name, _)| name.ends_with(end)).unwrap().1;
            pool.functions.iter().position(|f| f.sym == sym).unwrap()
        });
        let late = pool.functions[o2].clone();
        for (idx, rank) in [(base, TierRank::InternalBase), (o2, TierRank::O2)] {
            let orig = &pool.functions[idx];
            let mut rec = StampedFnRecord::decode_hot(&*orig.bytes).unwrap();
            rec.body.verdict.rank = rank;
            rec.body.verdict.profile_present = false;
            rec.body.verdict.profile_gen = 0;
            let object_id = rec.digest(&WireSha).unwrap();
            rec.body.object_id = object_id;
            let mut bytes = Vec::new();
            rec.encode(&mut bytes).unwrap();
            let cert = match &orig.bytes {
                CapturedBytes::Owned(_, cert) => cert.clone(),
                CapturedBytes::Mapped(..) => panic!("expected Owned captured bytes"),
            };
            pool.functions[idx] = std::sync::Arc::new(CapturedFn {
                object_id, family: orig.family, sym: orig.sym, symbols: orig.symbols.clone(),
                bytes: CapturedBytes::Owned(bytes, cert),
            });
        }
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        run(&publisher, PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }, pool, late);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn release_image_allows_o2_and_internal_base_tiers() {
        isolated_test!(release_image_allows_o2_and_internal_base_tiers);
        use relax_pool_wire::{image::{check_image, SliceSource}, page::{Catalog, PageKind}};
        with_release_tiers(|publisher, request, pool, _| {
            let winners = pool.functions.len() as u32;
            let pub_res = pool.publish(publisher, request).unwrap();
            let lease = publisher.backend.pin_generation().unwrap().unwrap();
            let root_bytes = pool_pack::read_root(&*publisher.backend, &lease, pub_res.selector.current, &NeverCancel).unwrap();
            let catalog = Catalog::decode(&root_bytes, pub_res.selector.current, &WireSha).unwrap();
            let entry = catalog.pages().next().unwrap().unwrap();
            assert_eq!(entry.kind, PageKind::Image);
            let mut page_bytes = vec![0; entry.file_len as usize];
            publisher.backend.read_at(&lease, relax_pool_wire::PoolFile { kind: PoolFileKind::Index, id: entry.file }, 0, &mut page_bytes).unwrap();
            let mut src = SliceSource(&page_bytes);
            let report = check_image(&page_bytes, Some(&entry), &mut src, &WireSha, &NeverCancel).unwrap();
            assert_eq!(report.physical, winners);
            assert_eq!(report.launch.mapped_o1 + report.launch.mapped_o3_baseline + report.launch.mapped_o3_pgo, winners - 2);
            drop(lease);
        });
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn promote_release_leaf(retain: bool) {
        use crate::cache::pool_index::{Election, IndexBytes};
        use crate::cache::pool_runtime::PoolGenerationLease;
        use crate::jit::{cache_target::TargetPool, pool_link::dictionary};
        use relax_pool_wire::index::Identity;
        with_release_tiers(|publisher, request, pool, late| {
            let seal = pool.recipe.seal;
            let count = pool.functions.len();
            let body = StampedFnRecord::decode_hot(&late.bytes).unwrap().body;
            assert_eq!(body.verdict.rank, TierRank::O3Baseline);
            assert!(late.symbols.is_empty() && body.syms.is_empty());
            // A prewarm burst has no launch roots. Its first build occupies
            // slot zero until the publisher restores the sealed entry and main.
            let bindings: Vec<_> = pool.bindings.iter().filter(|b| {
                if !b.fn_code_key.is_zero() { return b.fn_code_key == late.family; }
                let id = Identity::decode(&b.identity).unwrap();
                (id.tag == dictionary::NAME && id.namespace == late.sym)
                    || (id.tag == dictionary::CERT && id.namespace == body.cert_digest)
            }).cloned().collect();
            assert_eq!(bindings.len(), 3);
            assert_ne!(pool.bindings[pool.recipe.main as usize].fn_code_key, late.family);
            let delta = TargetPool {
                abi: pool.abi, bindings, functions: vec![late.clone()], data: vec![],
                checked: CheckedSymbols { global: pool.checked.global, ..Default::default() },
                recipe: pool_pack::RecipeSpec { seal, entry: 0, main: 0, lang_item: None, startup: vec![], cold: vec![],
                    ctors: vec![], order: vec![0], data: vec![], statics: vec![], vtables: vec![] },
            };
            let mut saved = None;
            let first = pool.write_image(publisher, request, false, &mut saved, || true).unwrap();
            let receipt = saved.as_mut().unwrap();
            receipt.selected = Some(first.selector.current);
            let roots = |receipt: &RecordedImage| {
                let app = &receipt.model.apps[&seal.key];
                app.recipe.startup_slots().map(|n| app.bindings[n as usize].symbol).collect::<Vec<_>>()
            };
            let original_roots = roots(receipt);
            if !retain { drop(saved.take()); }
            let pin = || PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            let selected = |pin: &PoolGenerationLease<PoolPublisher<DesktopPool>>| {
                let mut bytes = IndexBytes::default();
                let Some(Election::Image(image)) = bytes.open_selected(pin, &seal, &NeverCancel).unwrap() else {
                    panic!("expected a selected release image");
                };
                let mut winners = BTreeMap::new();
                image.visit_winners(pin, pin, &NeverCancel, |row| {
                    assert!(winners.insert(row.sym, (row.family, row.object_id, row.verdict()?)).is_none());
                    Ok(())
                }).unwrap();
                assert_eq!(winners.len(), count);
                (image.launch.mapped_o3_baseline, winners)
            };
            let old = pin();
            assert_eq!(old.selector(), &first.selector);
            assert_eq!(first.selector.current.generation, 1);
            let before = selected(&old);
            assert_eq!(before.1[&late.sym].2.rank, TierRank::O2);
            let stale = PublishRequest { source: SourceFence { seal: Digest32::ZERO, ..request.source }, ..request };
            let rejected = publisher.publish_delta(stale, &delta, &mut saved);
            assert!(matches!(rejected, PublishOutcome::Failed { error: PoolOpError::SourceMoved, committed: None }), "{rejected:?}");
            assert_eq!(pin().selector(), old.selector());
            assert_eq!(saved.is_some(), retain);
            let done = match publisher.publish_delta(request, &delta, &mut saved) {
                PublishOutcome::Committed(done) => done,
                other => panic!("sparse release promotion failed: {other:?}"),
            };
            assert!(done.report.refused.is_empty());
            assert_eq!(done.selector.current.generation, 2);
            assert_eq!(roots(saved.as_ref().unwrap()), original_roots);
            let current = pin();
            assert_eq!(current.selector(), &done.selector);
            let mut expected = before.clone();
            expected.0 += 1;
            expected.1.insert(late.sym, (late.family, late.object_id, body.verdict));
            assert_eq!(selected(&current), expected);
            assert_eq!(selected(&old), before);
        });
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn release_image_promotes_one_leaf_with_retained_receipt() {
        isolated_test!(release_image_promotes_one_leaf_with_retained_receipt);
        promote_release_leaf(true);
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn release_image_promotes_one_leaf_after_releasing_receipt() {
        isolated_test!(release_image_promotes_one_leaf_after_releasing_receipt);
        promote_release_leaf(false);
    }

    #[test]
    fn an_offline_pack_collision_cannot_publish_an_ordinary_page() {
        use crate::cache::pool_symbols::{DefBytes, Node, SymArena};
        let root = std::env::temp_dir().join(format!("relax-collision-{}", crate::pack::nonce()));
        let mut pool = PoolPublisher::new(DesktopPool::open(&root, crate::cache::Mode::On).unwrap());
        let stage = occupy_first_pack(&mut pool);
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O3Baseline, 512);
        let mut app = install(1, &[1], 1, &[]);
        let AppChange::Install { recipe, .. } = &mut app else { unreachable!() };
        recipe.seal.abi = crate::codegen_id::pool_abi().0;
        let batch = MergeBatch { apps: vec![app], functions: bodies.candidates(), data: vec![] };
        let mut arena = SymArena::new();
        arena.intern(d(7), Node::Instance { def: DefBytes(b"main"[..].into()), args: vec![] }).unwrap();
        let outcome = pool.publish_image(request(), &batch, crate::codegen_id::pool_abi().0, &mut prove_fixture,
            CheckedSymbols { arena: arena.into(), ..Default::default() }, &mut None, || true);
        assert!(matches!(outcome, PublishOutcome::Failed { error: PoolOpError::Pool(PoolError::Exists), committed: None }));
        assert!(pool.backend.pin_generation().unwrap().is_none());
        drop(stage);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn desktop_recovery_keeps_the_compilation_clock() {
        use crate::cache::pool_io::{cut_after, Step};
        let root = std::env::temp_dir().join(format!("relax-recover-{}", crate::pack::nonce()));
        let old = PoolPublisher::new(DesktopPool::open(&root, crate::cache::Mode::On).unwrap());
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O1, 512);
        let batch = MergeBatch { apps: vec![install(1, &[1], 1, &[])], functions: bodies.candidates(), data: vec![] };
        cut_after(Some(Step::SelectorRename));
        let result = old.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals());
        cut_after(None);
        assert!(matches!(result, PublishOutcome::Indeterminate { .. }));
        old.note_source_mutation();
        let fresh = old.recover(&NeverCancel).unwrap();
        assert_eq!(fresh.source_sequence(), 1);
        old.note_source_mutation();
        assert_eq!(fresh.source_sequence(), 2);
        let stale = fresh.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals());
        assert!(matches!(stale, PublishOutcome::Failed { error: PoolOpError::SourceMoved, committed: None }));
        assert_eq!(check_closure(&fresh).0.current.generation, 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detached_pack_survives_release_and_unlink_without_path_access() {
        use crate::cache::pool_runtime::PoolGenerationLease;
        use relax_pool_wire::{frame::PackLayout, page::BlockPack, record::RecordKind};
        let root = std::env::temp_dir().join(format!("relax-detached-{}", crate::pack::nonce()));
        let backend = DesktopPool::open(&root, crate::cache::Mode::On).unwrap();
        let pool = Arc::new(PoolPublisher::new(backend));
        let mut bodies = Bodies::default();
        bodies.add(1, shared_cert(1, 1), TierRank::O1, 512);
        let batch = MergeBatch { apps: vec![install(1, &[1], 1, &[])], functions: bodies.candidates(), data: vec![] };
        assert!(matches!(pool.publish_promotion(request(), &batch, &mut prove_fixture, &small_goals()), PublishOutcome::Committed(_)));
        let (_, model) = check_closure(&*pool);
        let row = model.functions[&(family(1), shared_cert(1, 1))];
        let entry = model.packs[&row.locator.pack_id];
        let path = pool.backend.layout().file(PoolFile { kind: PoolFileKind::Pack, id: entry.pack_id });
        let bytes = std::fs::read(&path).unwrap();
        let pack = BlockPack { entry, head_sha256: pool_pack::digest(&bytes[..PackLayout::HEAD_LEN]) };
        let pin = PoolGenerationLease::pin(pool.clone()).unwrap().unwrap();
        let reader = crate::store::detach_pack(&pin, pack, &NeverCancel).unwrap();
        drop(pin);
        assert!(matches!(pool.retire_app(request(), key(1)), PublishOutcome::Committed(_)));
        assert!(matches!(pool.retire_previous(request()), PublishOutcome::Committed(Some(_))));
        let policy = GcPolicy { sweep: true, measure_dead: false };
        assert!(matches!(pool.run_gc_and_compact(request(), &policy, None), PublishOutcome::Committed(_)));
        assert!(!path.exists());
        for _ in 0..2 {
            let bytes = reader.record(&row.locator, row.object_id, RecordKind::Fn, &NeverCancel).unwrap();
            assert_eq!(Record::decode(&bytes).unwrap(), Record::Fn(batch.functions[0].record));
        }
        drop(reader);
        drop(pool);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

impl<B: PoolBackend> PoolPublisher<B> {
    /// Regenerate only a matching observed image. Transfer both staged
    /// claims to the ordinary publisher before the source-fenced compare.
    pub fn pool_repack_startup_cohort(&self, request: PublishRequest<'_>, seal: &relax_pool_wire::recipe::AppSeal,
        root: &std::path::Path) -> PublishOutcome<Option<Publication>> {
        self.write(request, |tx, w| {
            if request.source.seal != seal.source_seal { return Err(PoolOpError::SourceMoved); }
            pool_pack::publish_rebased(tx, w, |inc| {
                let Some(inc) = inc else { return Ok(None) };
                if !matches!(inc.root, pool_pack::Root::Pages(_)) { return Ok(None); }
                let mut stage = self.backend.begin_stage()?;
                let next = pool_gc::pool_repack_startup_cohort(&*self.backend, &inc.lease.lease, &mut stage,
                    seal, root, inc.selector, inc.catalog()?, w.ids, w.cancel)?;
                if next.is_some() { tx.claimed.set(Some(stage)); }
                Ok(next)
            })
        }, Ok)
    }
}
