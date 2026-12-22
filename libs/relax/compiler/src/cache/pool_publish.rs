//! One writer per mounted pool. Only the maintenance worker takes the writer lock.
//! Readers keep the backend's generation lease, independently of both that lock and
//! the front cache's Store mappings. External writers still arbitrate by selector CAS.
#![forbid(unsafe_code)]

mod release;
use release::Prior;

use super::pool_desktop::{DesktopPool, DesktopStage, IndexSpan};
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
use relax_pool_wire::record::{Record, StampedFnRecord};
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

/// Storage capabilities used by the coordinator. Only a transaction implementing
/// the wire publisher can translate the extra RAM source clock to the backend.
pub trait PoolBackend: PoolReader + PoolStager + CollectBackend {
    fn compare(&self, expected: Option<&SelectorV2>, source: &SourceFence, overlay_gen: u64, candidate: &SelectorV2) -> Result<Commit, PoolError>;

    fn layout(&self) -> Option<&PoolLayout> { None }

    fn collect(&self, gate: &MutationGate, policy: &GcPolicy, cancel: &dyn Cancel) -> Result<GcReport, PoolOpError> where Self: Sized {
        pool_gc::collect(self, gate, policy, cancel)
    }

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
// generation or a front mapping. Multiple users share the same open handle.
#[derive(Default)]
struct FilePins(Mutex<HashMap<PoolFile, Weak<File>>>);

impl FilePins {
    fn open(&self, layout: &PoolLayout, file: PoolFile) -> Result<Arc<File>, PoolError> {
        let handle = Arc::new(File::open(layout.file(file)).map_err(pool_error)?);
        let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = files.get(&file).and_then(Weak::upgrade) { return Ok(old) }
        files.insert(file, Arc::downgrade(&handle));
        Ok(handle)
    }

    fn unlinked(&self, layout: &PoolLayout) -> Result<u64, PoolError> {
        let held = {
            let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
            files.retain(|_, f| f.strong_count() != 0);
            files.clone()
        };
        let mut bytes = 0;
        for (file, weak) in held {
            let Some(handle) = weak.upgrade() else { continue };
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
    pub(super) arena: super::pool_symbols::SymArena,
    slots: Vec<CheckedSlot>,
    dictionary: Option<FastDictionary>,
    pub(super) global: Option<Digest32>,
    pub(super) placed: Option<Arc<super::pool_stream::Placements>>,
}

impl CheckedSymbols {
    pub(super) fn is_install(&self) -> bool { !self.arena.is_empty() }

    pub(crate) fn packed_count(&self) -> usize { self.placed.as_ref().map_or(0, |p| p.bodies.len()) }

    pub(super) fn bind(&mut self, slots: Vec<CheckedSlot>, projected: bool) {
        if projected { self.dictionary = Some(FastDictionary::default()); }
        if self.is_install() { self.slots = slots; }
    }
}

/// Compress before allocating FastBindings. The compressed dictionary's
/// actual size, not the sum of all expanded identities, determines capacity.
#[derive(Default)]
struct FastDictionary {
    ordinals: Vec<u32>,
    bytes: Vec<u8>,
}

impl FastDictionary {
    fn encode(&mut self, arena: &super::pool_symbols::SymArena, global: Option<Digest32>) -> Result<(), WireError> {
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
            data.insert(relax_pool_wire::record::DataRecord::decode_hot(bytes)?.data_id);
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
        super::pool_io::sync_dir(backend.layout().root()).map_err(|e| e.to_string())?;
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
}

impl<B: PoolBackend> PoolReader for Transaction<'_, B> {
    type Lease = GenerationLeaseGuard<B>;

    fn pin_generation(&self) -> Result<Option<Self::Lease>, PoolError> { self.pool.pin_generation() }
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
            writer: Mutex::new(None), pins: Arc::default() }
    }

    pub fn is_frozen(&self) -> bool { self.gate.is_frozen() }

    /// Keep a file from this lease open beyond the lifetime of the generation.
    pub fn pin_file(&self, lease: &GenerationLeaseGuard<B>, file: PoolFile) -> Result<Arc<File>, PoolError> {
        if !Arc::ptr_eq(&lease.backend, &self.backend) { return Err(PoolError::NotFound) }
        let layout = self.backend.layout().ok_or(PoolError::Io)?;
        self.pins.open(layout, file)
    }

    fn write<'a, T>(&'a self, request: PublishRequest<'a>,
        plan: impl FnOnce(&Transaction<'a, B>, &Writer<'_>) -> Result<Option<Published<Transaction<'a, B>>>, PoolOpError>,
        finish: impl FnOnce(Option<Publication>) -> Result<T, PoolOpError>) -> PublishOutcome<T> {
        let mut holds = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = Transaction { pool: self, request, bytes: Cell::new(0), claimed: Cell::new(None),
            recorded: Cell::new(None) };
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
        self.write(request, |tx, w| {
            let committed = pool_pack::publish_rebased(tx, w, |inc| {
                // A rebase must retain the structural identities that occur
                // only in proofs, outside the binding column.
                if let Some(previous) = tx.recorded.take() { checked.arena = previous.checked.arena; }
                if offline { crate::pack::release_scratch(); }
                let expanded;
                let mut column = None;
                let mut proposal = batch;
                let plan = if let Some(packs) = &placed {
                    checked.placed = Some(packs.clone());
                    let projection = if compact { Some(Projection::new(bindings, slots, packs)?) } else { None };
                    if let (Some(projection), Some(dictionary)) = (projection, checked.dictionary.as_mut()) {
                        // Only the executable ordinals participate in election.
                        // The immutable metadata never needs a BindingModel.
                        let arena = &checked.arena;
                        let refs = &checked.slots;
                        let (plan, tables) = crate::pool::scope(|scope| {
                            let dict = scope.spawn(|| dictionary.encode(arena, global));
                            let index = scope.spawn(|| projection.index(arena, refs, packs, recipe));
                            let election = projection.batch(batch, recipe, projection.names.to_vec());
                            let plan = pool_pack::plan_install(inc, &election, packs, true, &desktop_goals(), w.ids, w.cancel)?;
                            dict.join().map_err(|_| invalid("dictionary worker"))??;
                            Ok::<_, PoolOpError>((plan, index.join().map_err(|_| invalid("symbol worker"))??))
                        })?;
                        column = Some((projection, tables));
                        plan
                    } else {
                        // A lost compare discarded the prepared dictionary.
                        // Recreate the complete ordinary proposal only here.
                        if let Some(projection) = projection {
                            expanded = projection.expand(batch, recipe, &checked.arena)?;
                            proposal = &expanded;
                        }
                        pool_pack::plan_install(inc, proposal, packs, false, &desktop_goals(), w.ids, w.cancel)?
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
                if crate::pack::release_scratch() != 0 { crate::memstat::release_unused_heap_pages(); }
                checked.global = global;
                checked.prewarmed = prewarmed;
                let plan = self.fast_pages(tx, inc, plan, w, proposal, dispatch_abi, None, std::mem::take(&mut checked), column)?;
                if offline { tx.require_fast_page()?; }
                // An offline compiler has no live file watch. Recheck the
                // checkout after staging, before advancing the selector.
                if !source_current() { return Err(PoolOpError::SourceMoved); }
                Ok(Some(plan))
            })?;
            *retained = tx.recorded.take();
            Ok(committed)
        }, required)
    }

    fn fast_pages(&self, tx: &Transaction<'_, B>, inc: Option<&pool_pack::Incumbent<'_, Transaction<'_, B>>>,
        plan: pool_pack::Plan, w: &Writer<'_>, batch: &MergeBatch<'_>, dispatch_abi: Digest32, prior: Option<Prior>,
        checked: CheckedSymbols, column: Option<(Projection<'_>, ProjectedTables)>)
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
                let records = functions.iter().map(|f| stream.function(f)).collect::<Result<Vec<_>, _>>()?;
                let (packs, mut locations) = pool_pack::build_packs(&records, &PackGoals::release(), w.ids)?;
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
            Some(Prior::Image(image, symbols, baked)) => {
                for &p in &image.packs {
                    if page.model.packs.get(&p.entry.pack_id) == Some(&p.entry) { proofs.insert(p.entry.pack_id, p); }
                }
                (None, Some(release::Base { image, map: &map, symbols, baked }))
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
            for slot in 0..base.image.head.total_syms() {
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
        let raw = app.bindings.iter().map(|b| b.identity.len() as u64).sum::<u64>()
            + (app.bindings.len() * (relax_pool_wire::index::Binding::LEN + 8)) as u64
            + (model.functions.len() * relax_pool_wire::index::FunctionEntry::LEN) as u64;
        let parallel = !release && crate::jit::o3_baseline::available_ram().is_some_and(|n| n >= raw.saturating_mul(2));
        let id = w.ids.next();
        let begin = std::time::Instant::now();
        let mut stage = tx.begin_stage()?;
        let pack_count = next.packs.len();
        let projection = column.as_ref().map(|(projection, _)| *projection);
        let mut column = column.map(|(_, tables)| tables);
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
            if !parallel { staging_room(raw)?; }
            let base = checked.placed.as_ref().and_then(|_| self.backend.layout()).and_then(|layout| {
                next.catalog.pages(key, relax_pool_wire::page::PageKind::Image)
                    .find(|p| !next.catalog.bases.contains_key(&p.file))
                    .and_then(|page| super::pool_delta::Base::open(layout, page.entry(key)))
            });
            let mut sink = PageSink { tx, startup: None, stage: &mut stage, early: checked.placed.is_some() && base.is_none(), base, catalog: &next.catalog,
                key, ids: w.ids, cancel: w.cancel, packs: (pack_count, packs) };
            fast_image(model, release.then_some(batch), shapes, dispatch_abi, prior, inherited, checked, projection, &proofs, page.written.unwrap_or(generation), id, w.cancel,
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

    /// Dropping the advertised fallback is a separate policy decision from compaction.
    pub fn retire_previous(&self, request: PublishRequest<'_>) -> PublishOutcome<Option<Publication>> {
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
                            symbols.arena = super::pool_source::decode_arena(page.fast_bindings()?.externs.0, lookup.external)?;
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
                let plan = self.fast_pages(tx, Some(inc), plan, w, &batch, image.abi, Some(page), symbols, None)?;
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
    if crate::jit::o3_baseline::available_ram().is_some_and(|n| bytes <= n) { return Ok(()); }
    // A previous stage can have dropped its buffers into the allocator's
    // warm lists. Give their pages back before refusing the next stage.
    crate::memstat::release_unused_heap_pages();
    let available = crate::jit::o3_baseline::available_ram().unwrap_or(0);
    if bytes <= available { return Ok(()); }
    eprintln!("relax pool: publication needs {bytes} bytes, {available} available above the host reserve");
    Err(PoolError::NoSpace)
}

use relax_pool_wire::WireWriter;

type ColdTables = Vec<(Section, usize, Vec<u8>)>;

const IDENTITY_HEAD: usize = Digest32::LEN + 2 + 8;

/// The streamed proposal binds each family to its name row. The receiver
/// reconstructs the executable identities before these three columns.
#[derive(Clone, Copy)]
struct Projection<'a> {
    names: &'a [BindingSpec],
    proofs: &'a [BindingSpec],
    rest: &'a [BindingSpec],
}

struct ProjectedTables {
    metadata: ColdTable,
    hashes: Vec<Digest32>,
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
    fn index(self, arena: &super::pool_symbols::SymArena, slots: &[CheckedSlot], packs: &super::pool_stream::Placements,
        recipe: &pool_pack::RecipeSpec) -> Result<ProjectedTables, WireError> {
        let count = self.count();
        let workers = crate::cache::image_workers().max(1);
        let mut hashes = vec![Digest32::ZERO; count];
        let (functions, others) = hashes.split_at_mut(slots.len());
        let size = crate::pool::scope(|scope| {
            let mut jobs = Vec::new();
            let per = slots.len().div_ceil(workers).max(1);
            for (dst, part) in functions.chunks_mut(per).zip(slots.chunks(per)) {
                jobs.push(scope.spawn(move || {
                    let mut scratch = Vec::new();
                    let mut encoded = Vec::new();
                    let mut size = 0usize;
                    for (dst, slot) in dst.iter_mut().zip(part) {
                        let r = slot.reference;
                        encoded.clear();
                        arena.identity(arena.krate(r), r, &mut scratch).encode(&mut encoded)?;
                        size = size.checked_add(encoded.len()).ok_or(invalid("identity bytes"))?;
                        *dst = pool_pack::digest(&encoded);
                    }
                    Ok::<_, WireError>(size)
                }));
            }
            let mut tail = others;
            for rows in [self.names, self.proofs, self.rest] {
                let (out, next) = tail.split_at_mut(rows.len());
                tail = next;
                for (dst, part) in out.chunks_mut(per).zip(rows.chunks(per)) {
                    jobs.push(scope.spawn(move || {
                        let mut size = 0usize;
                        for (dst, row) in dst.iter_mut().zip(part) {
                            *dst = row.identity.symbol();
                            size = size.checked_add(row.identity.len()).ok_or(invalid("identity bytes"))?;
                            row.identity.end_row();
                        }
                        Ok::<_, WireError>(size)
                    }));
                }
            }
            jobs.into_iter().try_fold(0usize, |n, job| {
                n.checked_add(job.join().map_err(|_| invalid("identity worker"))??).ok_or(invalid("identity bytes"))
            })
        })?;
        let metadata = ColdTable::metadata(self, size, packs, recipe)?;
        Ok(ProjectedTables { metadata, hashes })
    }
}

impl ProjectedTables {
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
            } else if id.tag == Identity::SYMBOL && !matches!(PoolSymDesc::decode(id.payload)?, PoolSymDesc::Thunk(s) if s == id.namespace) {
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
fn cold_tables(model: &IndexModel, column: Option<ProjectedTables>) -> Result<ColdTables, WireError> {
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
        AppEntry { key, first_binding: 0, binding_count: column.hashes.len() as u64, recipe_off: 0,
            recipe_len: recipes.raw_len as u64 }.encode(&mut apps)?;
        finish(Section::Packs, packs)?;
        finish(Section::Data, data)?;
        finish(Section::Symbols, ProjectedTables::symbols(column.hashes)?)?;
        finish(Section::FastMetadata, column.metadata)?;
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

    /// Seal an app's interactive closure into the startup pack, so a fresh
    /// install links it before its first frame: every function `owned`
    /// names, then their direct callees, in walk order. Statically cold
    /// bodies and the names `cold` matches stay on demand. A body that would
    /// take the pack's code past `budget` bytes stays cold too. Import any
    /// observed cohort first: measured order leads.
    pub fn promote_app_closure(&mut self, owned: impl Fn(&str) -> bool, cold: impl Fn(&str) -> bool, budget: u64)
        -> Result<AppClosure, String> {
        use super::{pool_capture::sym_desc_id, pool_data::PoolSymDesc};
        struct Body { sym: Digest32, bytes: u64, slot: u64, calls: Vec<Digest32> }
        let names: FxHashMap<_, _> = self.startup_names()?.into_iter().map(|(name, sym)| (sym, name)).collect();
        let ordinal = self.binding_ordinals()?;
        // A call names its target; an address-taken use names the target's thunk.
        let mut by_target = FxHashMap::default();
        let mut by_slot = FxHashMap::default();
        let mut bodies = Vec::with_capacity(self.functions.len());
        for f in &self.functions {
            let Some(slot) = ordinal(&f.sym) else { continue };
            let index = match by_slot.get(&slot) {
                Some(&(_, index)) => index,
                None => {
                    let body = StampedFnRecord::decode_hot(&f.bytes).map_err(|e| e.to_string())?.body;
                    let bytes = (body.code.len() + body.unwind.len()) as u64;
                    let promotable = body.verdict.rank >= relax_pool_wire::TierRank::O3Baseline
                        && !names.get(&f.sym).is_some_and(|name| cold(name));
                    let index = promotable.then_some(bodies.len());
                    if promotable { bodies.push(Body { sym: f.sym, bytes, slot, calls: body.syms.iter().collect() }); }
                    by_slot.insert(slot, (bytes, index));
                    index
                }
            };
            if let Some(index) = index {
                by_target.insert(f.sym, index);
                by_target.insert(sym_desc_id(&PoolSymDesc::Thunk(f.sym)).map_err(|e| e.to_string())?, index);
            }
        }
        let mut taken: FxHashSet<_> = self.recipe.startup_slots().collect();
        let startup_bytes: u64 = taken.iter().filter_map(|n| by_slot.get(n)).map(|&(bytes, _)| bytes).sum();
        let roots: Vec<_> = (0..bodies.len()).filter(|&i| names.get(&bodies[i].sym).is_some_and(|name| owned(name))).collect();
        let callees: Vec<_> = roots.iter().flat_map(|&i| bodies[i].calls.iter().filter_map(|c| by_target.get(c).copied())).collect();
        let mut closure = AppClosure { startup_bytes, bytes: startup_bytes, ..Default::default() };
        let mut promoted = Vec::new();
        for (i, root) in roots.iter().map(|&i| (i, true)).chain(callees.into_iter().map(|i| (i, false))) {
            let body = &bodies[i];
            if taken.contains(&body.slot) { continue; }
            if closure.bytes + body.bytes > budget {
                closure.over_budget += 1;
                continue;
            }
            taken.insert(body.slot);
            closure.bytes += body.bytes;
            promoted.push(body.sym);
            if root { closure.roots += 1 } else { closure.callees += 1 }
        }
        drop((names, ordinal));
        self.set_startup_cohort(&promoted)?;
        closure.slots = self.recipe.startup_slots().collect::<FxHashSet<_>>().len();
        Ok(closure)
    }
}

/// What `promote_app_closure` sealed into the startup pack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppClosure {
    /// The app's own functions it added, and their direct callees.
    pub roots: usize,
    pub callees: usize,
    /// Code and unwind bytes of the pack's functions before and after.
    pub startup_bytes: u64,
    pub bytes: u64,
    /// The pack's slots after.
    pub slots: usize,
    /// Candidates the byte budget left on demand.
    pub over_budget: usize,
}

fn fast_image<B: PoolBackend>(model: &IndexModel, release: Option<&MergeBatch<'_>>, shapes: FxHashMap<Digest32, BodyShape>, dispatch_abi: Digest32,
    prior: Option<MappedAppPage>, inherited: Option<release::Base<'_>>, checked: CheckedSymbols, projection: Option<Projection<'_>>,
    proofs: &BTreeMap<FileId16, relax_pool_wire::page::BlockPack>, written: u64, file: FileId16, cancel: &dyn Cancel,
    sink: &mut PageSink<'_, '_, B>, ready: impl FnOnce() -> Result<ColdTables, WireError>)
    -> Result<(super::pool_index::PageModel, CheckedSymbols), PoolOpError> {
    use crate::jit::pool_link::dictionary;
    use super::{pool_cert, pool_data::PoolSymDesc as Desc, pool_index, pool_symbols::Node};
    use relax_pool_wire::{fast::{FastBindingRow, FastColdRow, FastDataItem, FastExterns, FastStartupFn, FastTag, FastTarget},
        index::Identity, WireWriter};
    let (_, app) = pool_index::only_app(model)?;
    let recipe = &app.recipe;
    let facts = super::pool_runtime::AppFactEnv::new(&recipe.seal, dispatch_abi).map_err(|_| invalid("fast image environment"))?;
    let count = |n: usize| u32::try_from(n).map_err(|_| invalid("fast table length"));
    let small = |n: u64| u32::try_from(n).map_err(|_| invalid("fast table offset"));
    let t = std::time::Instant::now();
    let ms = || t.elapsed().as_secs_f64() * 1e3;
    let CheckedSymbols { mut arena, slots: mut checked, placed, mut dictionary, global, prewarmed, .. } = checked;
    let positions = dictionary.as_mut().map(|d| std::mem::take(&mut d.ordinals));
    if placed.as_ref().is_some_and(|p| p.seal != Some(recipe.seal)) { return Err(invalid("changed placement seal").into()); }
    let retained = checked.len();
    let installing = prior.is_none() && (retained != 0 || placed.is_some());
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
    let mut certs = FxHashMap::with_capacity_and_hasher(model.functions.len(), Default::default());
    let mut labels = FxHashMap::with_capacity_and_hasher(if projection.is_some() { 0 } else { reserve }, Default::default());
    // The recipe visits initializers by storage class. Associate proofs
    // with the ordered table in one walk before that permutation.
    let mut metadata: FxHashMap<_, _> = model.data.iter().map(|(&key, data)| (key, (Some(data), None))).collect();
    // A sparse upgrade can append target slots after their descriptors.
    // Retain just the lookup needed at emission, never decoded strings.
    enum Route { External(FastTag), Thunk(Digest32), Tier(Digest32, u16) }
    let mut symbols = Vec::with_capacity(rest.len().saturating_sub(model.data.len()));
    let mut static_ids = recipe.statics.clone();
    if let Some(base) = &inherited {
        let added: FxHashSet<_> = recipe.statics.iter().copied().collect();
        static_ids.extend(base.image.boot.statics.iter().filter(|id| !added.contains(*id)).copied());
    }
    let statics: FxHashSet<_> = static_ids.iter().copied().collect();
    let mut paths = FxHashSet::default();
    let mut tls = super::pool_data::TlsBindings::default();
    let mut defs = FxHashSet::default();
    let mut files = FxHashSet::default();
    let elected = app.bindings.iter().map(|b| (&b.identity, Some(b)));
    for (bytes, binding) in elected.chain(rest.iter().map(|b| (&b.identity, None))) {
        check_cancel(cancel)?;
        let identity = Identity::decode(bytes)?;
        if projection.is_some() && binding.is_none() &&
            (identity.tag < dictionary::CERT || matches!(identity.tag, dictionary::NAME | dictionary::CERT)) {
            return Err(invalid("packed dictionary order").into());
        }
        let (key, bytes) = (identity.namespace, identity.payload);
        if key.is_zero() { return Err(invalid("fast namespace").into()); }
        if identity.tag < dictionary::CERT || projection.is_some() && binding.is_some() {
            let b = binding.ok_or(invalid("missing slot election"))?;
            let slot = count(rows.len())?;
            let r = if let Some(old) = checked.get(slot as usize) {
                if projection.is_some() {
                    if old.symbol != b.symbol || identity.tag != dictionary::NAME || key != arena.sym(old.reference) {
                        return Err(invalid("moved packed name").into());
                    }
                } else if old.symbol != b.symbol { return Err(invalid("moved upgrade binding").into()); }
                old.reference
            } else {
                let r = arena.intern_identity(&identity).map_err(|_| invalid("fast structural identity"))?;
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
            if binding.is_some_and(|b| !b.fn_code_key.is_zero() || b.selected.is_some()) { return Err(invalid("executable fast metadata").into()); }
            let duplicate = match identity.tag {
                dictionary::CERT => certs.insert(key, bytes).is_some(),
                dictionary::NAME => labels.insert(key, std::str::from_utf8(bytes).map_err(|_| invalid("fast name"))?).is_some(),
                dictionary::DATA => metadata.entry(key).or_default().1.replace(bytes).is_some(),
                dictionary::SYMBOL | dictionary::DEF | dictionary::FILE => {
                    // A sparse upgrade can add storage with an app-scoped key.
                    // One declaration must still bind to exactly one address.
                    if identity.tag == dictionary::DEF && statics.contains(&key) && !paths.insert(bytes) {
                        return Err(invalid("duplicate static definition").into());
                    }
                    let route = if identity.tag != dictionary::SYMBOL { None } else {
                        let desc = Desc::decode(bytes)?;
                        Some(match desc {
                            Desc::Thunk(s) if s == key => { ordinals.push(None); continue; }
                            Desc::Thunk(s) => Route::Thunk(s),
                            Desc::TierRec { slot, field } => Route::Tier(slot, field as u16),
                            Desc::ThreadLocal(t) => {
                                tls.insert(key, &t)?;
                                if !defs.insert(t.def) { return Err(invalid("duplicate TLS definition").into()); }
                                Route::External(FastTag::Tls)
                            }
                            Desc::Foreign(ref i) | Desc::Missing(ref i) => {
                                if !defs.insert(i.def) { return Err(invalid("duplicate import definition").into()); }
                                Route::External(if matches!(desc, Desc::Foreign(_)) { FastTag::Foreign } else { FastTag::Missing })
                            }
                            Desc::Site { file, .. } => { files.insert(file); Route::External(FastTag::Site) }
                            Desc::Data(_) => Route::External(FastTag::RoData),
                            Desc::Static(_) | Desc::Rw(_) => Route::External(FastTag::RwData),
                            Desc::StaticAddr(_) => Route::External(FastTag::StaticAddr),
                            Desc::Made(_) => Route::External(FastTag::Made),
                            Desc::Rt { .. } => Route::External(FastTag::Rt),
                            Desc::Note(_) => Route::External(FastTag::Note),
                            Desc::Provided { .. } => Route::External(FastTag::Provided),
                            Desc::Sandbox { .. } => return Err(invalid("sandbox desktop binding").into()),
                        })
                    };
                    symbols.push((identity.tag, key, bytes, route));
                    false
                }
                _ => return Err(invalid("fast metadata").into()),
            };
            if duplicate { return Err(invalid("duplicate fast metadata").into()); }
            ordinals.push(None);
        }
    }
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
                if matches!(arena.node(r), Node::Alias { .. }) { include(count(i)?, true)?; }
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
        if let Node::Alias { target, .. } = arena.node(r) {
            let to = physical(*target).ok_or(invalid("missing physical slot"))?;
            if matches!(arena.node(*target), Node::Alias { .. }) || arena.mode(*target) != b.mode || rows[to as usize].1.fn_code_key != b.fn_code_key {
                return Err(invalid("fast alias").into());
            }
            row.alias_target = to;
        } else if !arena.node(r).has_code() {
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
                // Validate the header in completion order while copying.
                // Taking the span here must not fault in every mapping.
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
        use relax_pool_wire::{image::{self, ColdDigest, ColdMeta, ImageInput, LaunchHead, ProfileGen, Slot}, proofs::{encode_sealed_proofs, ProofCert}, TierRank};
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
            let mut flags = rows[i].1.mode as u8 | (u8::from(arena.node(rows[i].0).fn_ptr_arg()) << 2);
            if r.raw_len != 0 {
                let v = r.verdict()?;
                m.verdict = ColdMeta::pack_verdict(&v, r.code_align)?;
                match v.rank {
                    _ if shared => {}
                    TierRank::InternalBase | TierRank::O2 => {}
                    TierRank::O1 => launch.mapped_o1 += 1,
                    TierRank::O3Baseline => launch.mapped_o3_baseline += 1,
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
        let (proof_bytes, spans) = encode_sealed_proofs(&certs, startup_count, &stamps, launch.sealed_inputs, &resolve, &WireSha)?;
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
                if let Some(&i) = rows.get(id) {
                    if vtables[i].1 != *name { return Err(invalid("changed vtable name").into()); }
                    sites.append(&mut vtables[i].2);
                    sites.sort_unstable();
                    sites.dedup();
                    vtables[i].2 = sites;
                } else {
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
            profile_gens: &gens, startup: &startup, slots: &cold, descriptors: &targets, desc_pool: &payload,
            import_count: count(imported.len())?, data, plan: &plan, dict: &dict, proofs: &proof_bytes, names: &names }.encode_with_options(optional, &WireSha)?;
        let mut page = pool_index::PageModel { kind: relax_pool_wire::page::PageKind::Image, seal: pool_index::seal_id(&recipe.seal)?,
            written, file, file_len: bytes.len() as u64, head_sha256: pool_pack::digest(&bytes[..image::HEAD_LEN]),
            packs: pack_order.iter().map(|p| p.pack_id).collect() };
        sink.base = None;
        sink.finish(recipe.seal.key, &mut page, &[&bytes], None)?;
        // Release installs elect the full function directory. The receipt
        // must count each winner only once.
        return Ok((page, CheckedSymbols { arena, slots: checked, placed: None, dictionary: None, global, prewarmed, baked: Default::default() }));
    }
    let mut names = String::with_capacity(match projection {
        Some(p) => p.names.iter().map(|b| b.identity.len() - IDENTITY_HEAD).sum(),
        None => labels.values().map(|s| s.len()).sum(),
    });
    use relax_pool_wire::fast::{FastBindings, BLOCK_SIZE};
    // Self thunks were omitted above. Every other symbol gets one row
    // and the external offsets are relative to the end of this table.
    let entries = rows.len() + symbols.iter().filter(|(_, _, _, route)| route.is_some()).count();
    let binding_count = count(entries)?;
    let lookup_len = FastBindings::index_len(binding_count)?;
    let mut bindings = Vec::with_capacity(entries);
    let mut cold_bytes = vec![0; rows.len() * FastColdRow::LEN];
    let mut aliases = Vec::new();
    let mut proof_spans = Vec::with_capacity(placed.as_ref().map_or(model.functions.len(), |p| p.bodies.len()));
    let mut proof_len = 0usize;
    let (mut index, data_plan, ro_len, rw_len) = crate::pool::scope(|scope| {
        let project = &project;
        let jobs: Vec<_> = checked.chunks_mut(per).enumerate().map(|(k, part)| scope.spawn(move || {
            let mut rows = Vec::with_capacity(part.len());
            let mut labels = String::new();
            let mut spans = Vec::with_capacity(part.len());
            let mut len = 0usize;
            for (i, checked) in part.iter_mut().enumerate() {
                let (mut row, name, proof, completion) = project(k * per + i, checked)?;
                row.name_off = labels.len() as u64;
                labels.push_str(name);
                if !proof.is_empty() {
                    row.proof_off = len as u64;
                    len = len.checked_add(proof.len()).ok_or(invalid("certificate length"))?;
                    spans.push((completion, proof));
                }
                rows.push(row);
            }
            Ok::<_, PoolOpError>((rows, labels, spans, len))
        })).collect();
        let dict = match dictionary {
            Some(d) => d.bytes,
            None => {
                let mut bytes = Vec::new();
                arena.append_desktop_dict(&mut bytes, workers, global, None)?;
                bytes
            }
        };
        let descriptors = symbols.iter().map(|(_, _, bytes, _)| 38 + bytes.len()).sum::<usize>();
        let data = metadata.values().filter_map(|(_, bytes)| *bytes).map(|bytes| 49 + bytes.len()).sum::<usize>();
        let proofs = match projection {
            Some(p) => p.proofs.iter().map(|b| b.identity.len().saturating_sub(IDENTITY_HEAD)).sum::<usize>(),
            None => certs.values().map(|bytes| bytes.len()).sum(),
        };
        let streams = (recipe.startup.len() + recipe.order.len()) * 4 + 12;
        let format = relax_pool_wire::fast::FAST_FORMAT;
        let size = lookup_len + format.len() + 8 + dict.len() + streams + descriptors + data + proofs;
        let mut index = Vec::new();
        index.try_reserve_exact(size).map_err(|_| PoolError::NoSpace)?;
        index.resize(lookup_len, 0);
        index.put(format)?;
        index.put_u64(dict.len() as u64)?;
        index.put(&dict)?;
        drop(dict);
        for stream in [&recipe.startup, &recipe.order] {
            index.put_u32(count(stream.len())?)?;
            for &n in stream { index.put_u32(slot(n)?)?; }
        }
        // The independent descriptors can fill their final offsets while
        // workers check the winners and collect cold proof spans.
        index.put_u32(count(symbols.len())?)?;
        for (tag, key, bytes, route) in symbols {
            index.put_u16(tag)?;
            index.put(&key.0)?;
            let len = count(bytes.len())?;
            index.put_u32(len)?;
            let off = (index.len() - lookup_len) as u64;
            index.extend_from_slice(bytes);
            let (tag, a, aux) = match route {
                None => continue,
                Some(Route::External(tag)) => (tag, len, 0),
                Some(Route::Thunk(s)) => (FastTag::Slot, arena.lookup(&s).and_then(physical).ok_or(invalid("unbound thunk"))?, 0),
                Some(Route::Tier(s, field)) => (FastTag::TierRec, arena.lookup(&s).and_then(physical).ok_or(invalid("unbound tier record"))?, field),
            };
            bindings.push(FastBindingRow { sym: key, target: FastTarget { tag, flags: 0, aux, a, b: off } });
        }
        // Each worker knows its relative offsets. Assign absolute ranges
        // in slot order and encode the cold rows directly into the page.
        let mut encoders = Vec::with_capacity(jobs.len());
        for ((k, job), out) in jobs.into_iter().enumerate().zip(cold_bytes.chunks_mut(per * FastColdRow::LEN)) {
            check_cancel(cancel)?;
            let (part, labels, spans, len) = job.join().map_err(|_| invalid("fast projection worker"))??;
            let name_at = names.len() as u64;
            let proof_at = proof_len as u64;
            encoders.push(scope.spawn(move || {
                let mut writer = relax_pool_wire::SliceWriter::new(out);
                let mut bindings = Vec::with_capacity(part.len());
                let mut aliases = Vec::new();
                for (i, mut row) in part.into_iter().enumerate() {
                    let id = count(k * per + i)?;
                    row.name_off += name_at;
                    if row.proof_len != 0 { row.proof_off += proof_at; }
                    bindings.push(FastBindingRow { sym: row.sym, target: FastTarget { tag: FastTag::Slot, flags: 0, aux: 0, a: id, b: 0 } });
                    if row.alias_target != u32::MAX { aliases.push(row.alias_target); }
                    row.encode(&mut writer)?;
                }
                writer.finish()?;
                Ok::<_, WireError>((bindings, aliases))
            }));
            names.push_str(&labels);
            proof_len = proof_len.checked_add(len).ok_or(invalid("certificate length"))?;
            proof_spans.extend(spans);
        }
        // Data placement and slot encoding write disjoint sections.
        let mut data_plan = Vec::with_capacity(model.data.len());
        let (mut ro_len, mut rw_len) = (0u64, 0u64);
        for key in recipe.data_ids() {
            check_cancel(cancel)?;
            let (d, payload) = metadata.get(&key).copied().unwrap_or_default();
            let d = d.ok_or(invalid("fast data identity"))?;
            let payload = payload.ok_or(invalid("missing fast data proof"))?;
            let static_def_off = (index.len() - lookup_len) as u64;
            index.put(&key.0)?;
            index.put_u64(d.size)?;
            index.put_u64(d.align)?;
            index.put_u8(d.kind as u8)?;
            index.extend_from_slice(payload);
            let (is_ro, flags) = match d.kind {
                DataKind::Immutable => (true, 0),
                DataKind::Vtable => (true, FastDataItem::VTABLE),
                DataKind::Bss => (false, FastDataItem::BSS),
                DataKind::Static => (false, FastDataItem::STATIC),
                DataKind::Mutable | DataKind::Tls => (false, FastDataItem::PRIVATE),
            };
            let cursor = if is_ro { &mut ro_len } else { &mut rw_len };
            let start = cursor.checked_next_multiple_of(d.align).ok_or(invalid("fast data alignment"))?;
            *cursor = start.checked_add(d.size).ok_or(invalid("fast data length"))?;
            data_plan.push(FastDataItem { ro_off: if is_ro { start } else { 0 }, rw_off: if is_ro { 0 } else { start },
                tls_off: 0, flags, pack_idx: *packs.get(&d.locator.pack_id).ok_or(invalid("missing data pack"))?,
                frame_id: small(d.locator.frame_id)?, raw_off: small(d.locator.raw_offset)?, raw_len: d.locator.raw_len,
                static_def_off, static_def_len: small((index.len() - lookup_len) as u64 - static_def_off)? });
        }
        drop(metadata);
        data_plan.sort_unstable_by_key(|r| (r.pack_idx, r.frame_id, r.raw_off));
        for job in encoders {
            let (slots, targets) = job.join().map_err(|_| invalid("cold row worker"))??;
            bindings.extend(slots);
            aliases.extend(targets);
        }
        Ok::<_, PoolOpError>((index, data_plan, ro_len, rw_len))
    })?;
    let total_syms = count(rows.len())?;
    let observed = recipe.startup.iter().copied().map(slot).collect::<Result<Vec<_>, _>>()?;
    // All reads of the prior layout are complete. Unpin the old mapping
    // before faulting in the replacement.
    drop((rows, ordinals, shapes, certs, labels, prior));
    let mut stamps = Vec::new();
    for stamp in checked.iter().filter_map(|s| s.features) {
        if !stamps.contains(&stamp) { stamps.push(stamp); }
    }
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
        if packed.is_some_and(|p| proof_spans.len() != p.bodies.len()) {
            return Err(invalid("incomplete packed projection").into());
        }
        (CheckedSymbols { arena, global, placed: packed.cloned(), ..Default::default() }, Some(checked))
    } else { (CheckedSymbols { arena, slots: checked, placed: None, dictionary: None, global, prewarmed, baked: Default::default() }, None) };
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
        FastLaunch::encode(header, launch, &cold_bytes, names.as_bytes(), &WireSha, &mut launch_bytes)?;
        Ok::<_, PoolOpError>((launch_bytes, startup_bytes, data_bytes))
    };
    // The launch block, the cold sections and the binding order are
    // independent. Start their hashes while copying the proof column.
    crate::pool::scope(|scope| {
        let launch = scope.spawn(launch_sections);
        let cold_digest = scope.spawn(|| pool_pack::digest(&cold_bytes));
        let name_digest = scope.spawn(|| pool_pack::digest(names.as_bytes()));
        let order = scope.spawn(move || {
            pool_pack::sort_rows(&mut bindings, workers, |a, b| a.sym.cmp(&b.sym));
            bindings
        });
        // The eager plan ends before the cold proofs. A descriptor must
        // never resolve into the proof tail, even while encoding the page.
        let external_len = index.len() - lookup_len;
        if let (Some(projection), Some(packs)) = (projection, &checked.placed) {
            // Cold rows and deltas keep slot order, but the spill files are
            // in completion order. Scatter each wave into its final range
            // before releasing its mapping.
            let mut offsets = vec![usize::MAX; packs.bodies.len()];
            let mut off = index.len();
            for (at, proof) in proof_spans {
                let at = at.ok_or(invalid("proof family"))?;
                if std::mem::replace(&mut offsets[at], off) != usize::MAX { return Err(invalid("duplicate proof").into()); }
                off += proof.len();
            }
            if off != index.len() + proof_len { return Err(invalid("packed proof length").into()); }
            index.resize(off, 0);
            for ((b, (_, packed)), offset) in projection.proofs.iter().zip(&packs.bodies).zip(offsets) {
                let proof = Identity::decode(&b.identity)?;
                if proof.tag != dictionary::CERT || proof.namespace != packed.entry.cert_digest || offset == usize::MAX {
                    return Err(invalid("moved packed proof").into());
                }
                index[offset..offset + proof.payload.len()].copy_from_slice(proof.payload);
                b.identity.end_row();
            }
        } else {
            for (_, proof) in proof_spans { index.extend_from_slice(proof); }
        }
        let mapped = external_len + proof_len;
        let bindings = order.join().map_err(|_| invalid("binding order worker"))?;
        let (buckets, externs) = index.split_at_mut(lookup_len);
        let externs = FastExterns(&externs[..external_len]);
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
        let binding_digest = scope.spawn(|| pool_pack::digest(&index));
        if let Some(retired) = retired {
            // Every projected proof and label now belongs to the page.
            crate::pack::release_scratch();
            crate::zone_alloc::compiler_hand_back_idle();
            scope.spawn(move || {
                drop(retired);
                crate::memstat::release_unused_heap_pages();
            });
        }
        let mut hashes = Vec::new();
        hashes.put(relax_pool_wire::fast::FAST_FORMAT)?;
        hashes.put_u64(external_len as u64)?;
        for bytes in [&index[..lookup_len], &index[lookup_len..lookup_len + external_len]] {
            let blocks = bytes.len().div_ceil(BLOCK_SIZE);
            let per = blocks.div_ceil(workers).max(1);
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
            check_cancel(cancel)?;
            for digest in digests { hashes.put(&digest.0)?; }
        }
        let plan = ms();

        let (launch_bytes, startup_bytes, data_bytes) = launch.join().map_err(|_| invalid("launch hash worker"))??;
        let mut stored = Vec::new();
        frame::lz4_encode(&hashes, &[], &mut stored)?;
        let projected = ms();
        let mut sections = Vec::new();
        for (section, bytes) in [(Section::FastLaunch, launch_bytes.as_slice()), (Section::FastStartupFns, &startup_bytes),
            (Section::FastDataPlan, &data_bytes), (Section::FastBindings, &index), (Section::FastColdIndex, &cold_bytes),
            (Section::FastNames, names.as_bytes())] {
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
        let layout = page::page_layout(&sections)?;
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
                wanted.entry(f.locator.pack_id).or_insert_with(Vec::new).push((f.locator, f.object_id));
            }
            for d in model.data.values() {
                wanted.entry(d.locator.pack_id).or_default().push((d.locator, d.data_id));
            }
            let mut records = Vec::new();
            for p in model.packs.values() {
                let rows = wanted.remove(&p.pack_id).ok_or(invalid("unused import pack"))?;
                let bytes = reader.entry(2, p.pack_id, p.file_len, p.sha256)?;
                let stream = PackStream::open(&bytes, p)?;
                for (loc, id) in rows {
                    check_cancel(w.cancel)?;
                    records.push((loc, stream.record(&loc, id)?.to_vec()));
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
                    let file = OpenPage::read(self, &lease, &page, cancel)?;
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

    /// A fresh install's Pack 0 takes the app's own functions and their
    /// direct callees: never a cold, two-hop or over-budget body.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    #[test]
    fn an_app_closure_seals_owned_functions_and_their_direct_callees() {
        isolated_test!(an_app_closure_seals_owned_functions_and_their_direct_callees);
        use crate::codegen_id::{self, TargetKeyOverride};
        use crate::jit::cache_target::MakepadOsTarget;
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-app-closure-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(never)] fn deep(x: u8) -> u8 { x ^ 3 }
            #[inline(never)] fn leaf(x: u8) -> u8 { deep(x) ^ 42 }
            #[cold] #[inline(never)] fn rare(x: u8) -> u8 { x ^ 9 }
            #[inline(never)] fn panel(x: u8) -> u8 { if x == 200 { rare(x) } else { leaf(x) } }
            pub fn main() { let _v = panel(12); }"#);
        let keys = TargetKeyOverride::for_prewarm(&graph.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut pool = target.prepare_target_pool(&mut graph, dir.join("rows"), target.test_seal(), &Default::default(), &[]).unwrap();
        drop(graph);
        let slots: Vec<_> = {
            let names = pool.startup_names().unwrap();
            let ordinal = pool.binding_ordinals().unwrap();
            ["panel", "leaf", "deep", "rare"].map(|end| ordinal(&names.iter().find(|(name, _)| name.ends_with(end)).unwrap().1).unwrap()).into()
        };
        let owned = |name: &str| name.ends_with("panel");
        let none = |_: &str| false;
        // No room past the startup pack: both candidates stay on demand.
        let full = pool.promote_app_closure(owned, none, 0).unwrap();
        assert_eq!((full.roots, full.callees, full.over_budget), (0, 0, 2));
        assert_eq!(full.bytes, full.startup_bytes);
        // A cold name stays out even with room for it.
        let roots = pool.promote_app_closure(owned, |name| name.ends_with("leaf"), u64::MAX).unwrap();
        assert_eq!((roots.roots, roots.callees, roots.over_budget), (1, 0, 0));
        assert!(roots.bytes > roots.startup_bytes);
        let callees = pool.promote_app_closure(owned, none, u64::MAX).unwrap();
        assert_eq!((callees.roots, callees.callees, callees.startup_bytes, callees.slots), (0, 1, roots.bytes, roots.slots + 1));
        let [panel, leaf, deep, rare] = slots[..] else { unreachable!() };
        assert!(pool.recipe.startup.ends_with(&[panel, leaf]));
        assert!(pool.recipe.cold.contains(&deep) && pool.recipe.cold.contains(&rare), "two hops and #[cold] stay on demand");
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
        let mut pool = target.prepare_target_pool(&mut graph, dir.join("rows"), seal, &Default::default(), &[]).unwrap();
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
            CheckedSymbols { arena, ..Default::default() }, &mut None, || true);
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
