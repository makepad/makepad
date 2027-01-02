//! The writer of Relax's global function pool (relax_pool_wire): content-addressed deduplication
//! of function and data records, the frame and pack builder, and the copy-on-write merge of one
//! index generation into the next (plans/global-fn-cache-and-realtime-linker.md).
//!
//! A merge never edits a published file. It decodes the incumbent root into an [`IndexModel`],
//! elects every binding of each changed app with `index::select_candidate` and that app's own
//! proof, writes only the winning records no row holds yet (one physical copy per `object_id` and
//! `data_id`; a record already present keeps its locator), encodes the next root and stages the
//! new packs and the root under fresh identities ([`stage_plan`]). Only the caller's publisher
//! moves the selector: [`publish_rebased`] re-reads, rebases and re-elects after a lost compare
//! (never replaying a stale root), and an `Unknown` outcome freezes this process's mutation and
//! collection ([`MutationGate`]) and hands back the holds on both closures ([`UnknownHold`]).
//!
//! A desktop store keeps a catalog and a page per app instead of one root file (pool_index.rs):
//! there a merge reads and writes the pages of the apps it changes, and the catalog
//! ([`plan_merge`]). An offline installation can also keep verified sibling locators across apps.
//!
//! One row per (family, certificate): when a batch object would replace the incumbent row that
//! another app selects, that app's own election over the two must take it, else the batch object
//! is refused and its electors re-elect without it ([`MergeReport::refused`]).
//!
//! Frames: a record that fits the frame goal never straddles a frame, so its [`FrameLocator`]
//! names one frame. A record over the goal gets frames of its own; one over [`MAX_FRAME_RAW_LEN`]
//! spans consecutive frames, and its locator names the first frame with the record's whole length
//! ([`record_spans`]). Frame and pack sizes are packing goals, never caps on a record.

use super::pool_index::{encode_app_page, is_paged, CatalogModel, MergePage, PageModel};
use super::pool_live::{merge_live, LiveChange};
use relax_pool_wire::frame::{DictRef, EncodedFunction, FrameSpans, PackBuilder, PackDirectory, PackLayout, PackSection, PackTables, Sha256, MAX_DICT_LEN, MAX_FRAME_RAW_LEN};
use relax_pool_wire::lines::PackLines;
use relax_pool_wire::page::{index_schema, BlockPack, Catalog, PageKind};
use relax_pool_wire::index::{encode_index, select_candidate, AppEntry, Binding, DataEntry, DataKind, FunctionEntry, Identity, Index, LiveKind, LiveRow,
    PackEntry, Page, Section, Selection};
use relax_pool_wire::recipe::{AppKey, AppRecipe, AppSeal, Ordinals};
use relax_pool_wire::record::{BodyFeatureStamp, DataKind as StorageKind, DataRecord, FnRecord, Record, RecordKind, StampedFnRecord, TargetArch};
use relax_pool_wire::{checked_range, to_usize, Cancel, Digest32, FileHeader, FileId16, FrameLocator, GenTuple, LoweringMode, NeverCancel, PoolError, PoolFeatureFlags,
    PoolFile, PoolFileKind, PoolLease, PoolPublisher, PoolReader, PoolStager, PublishOutcome, SelectorV2, SourceFence, StageOutcome, WireError, WireReader,
    WireWriter};
use crate::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use std::borrow::Cow;
use std::cmp::Ordering as Order;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// SHA-256 by the processor's own instructions where it has them, in the form the pool codecs take.
#[derive(Clone, Copy, Debug, Default)]
pub struct WireSha;

struct StreamSha(makepad_core_util::sha256::Sha256);

impl relax_pool_wire::frame::Sha256Hasher for StreamSha {
    fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    fn finalize(self: Box<Self>) -> Digest32 {
        Digest32(self.0.finalize())
    }
}

impl Sha256 for WireSha {
    fn sha256(&self, bytes: &[u8]) -> Digest32 {
        Digest32(makepad_core_util::sha256::sha256(bytes))
    }
    fn hasher(&self) -> Option<Box<dyn relax_pool_wire::frame::Sha256Hasher>> {
        Some(Box::new(StreamSha(makepad_core_util::sha256::Sha256::new())))
    }
}

/// SHA-256 of `bytes` ([`WireSha`]).
pub fn digest(bytes: &[u8]) -> Digest32 {
    WireSha.sha256(bytes)
}

/// One producer/receiver definition of the epoch. Hash only the used bits
/// and their common and target epochs. CoreAbi always participates.
pub fn body_feature_stamp(arch: TargetArch, used: u64) -> Result<BodyFeatureStamp, WireError> {
    use crate::cache_epoch::IrFeature;
    const _: () = assert!(IrFeature::CoreAbi.bit() == BodyFeatureStamp::CORE_ABI);
    let ir_feature_mask = used | IrFeature::CoreAbi.bit();
    // Epochs are constants of this binary. Most functions use the same few
    // masks, both when stamped and when their proof is checked.
    crate::memo_local! {
        static STAMPS: [std::cell::Cell<Option<(TargetArch, BodyFeatureStamp)>>; 32];
    }
    STAMPS.try_with(|stamps| {
        let index = (ir_feature_mask.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 59) as usize;
        let cell = &stamps[index];
        if let Some((target, stamp)) = cell.get() {
            if target == arch && stamp.ir_feature_mask == ir_feature_mask { return Ok(stamp); }
        }
        let stamp = feature_stamp(arch, ir_feature_mask)?;
        cell.set(Some((arch, stamp)));
        Ok(stamp)
    }).unwrap_or_else(|_| feature_stamp(arch, ir_feature_mask))
}

fn feature_stamp(arch: TargetArch, ir_feature_mask: u64) -> Result<BodyFeatureStamp, WireError> {
    use crate::cache_epoch::{IrFeature, FEATURE_EPOCHS_AARCH64, FEATURE_EPOCHS_COMMON, FEATURE_EPOCHS_X86_64};
    let target = match arch { TargetArch::Aarch64 => FEATURE_EPOCHS_AARCH64, TargetArch::X86_64 => FEATURE_EPOCHS_X86_64 };
    if IrFeature::names(ir_feature_mask).count() != ir_feature_mask.count_ones() as usize {
        return Err(invalid("unknown body feature"));
    }
    let epoch = |i: usize| (u32::from(FEATURE_EPOCHS_COMMON[i]) << 16) | u32::from(target[i]);
    let mut sha = makepad_core_util::sha256::Sha256::new();
    sha.update(b"relax-body-epochs-v1\0");
    sha.update(&(arch as u16).to_le_bytes());
    sha.update(&ir_feature_mask.to_le_bytes());
    let mut bits = ir_feature_mask;
    while bits != 0 {
        sha.update(&epoch(bits.trailing_zeros() as usize).to_le_bytes());
        bits &= bits - 1;
    }
    Ok(BodyFeatureStamp { ir_feature_mask, feature_epoch: Digest32(sha.finalize()), core_abi: epoch(IrFeature::CoreAbi as usize) })
}

fn invalid(field: &'static str) -> WireError {
    WireError::Invalid { field }
}

/// Why a pool write or collection stopped. Every variant leaves the selected generation whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolOpError {
    /// Bytes were refused: a record, an index or a pack that does not check.
    Wire(WireError),
    /// The store refused an operation.
    Pool(PoolError),
    /// A publish of this process ended Unknown: no mutation or collection until a remount reads
    /// and verifies the selection.
    Frozen,
    /// Every attempt lost the compare-and-publish to another writer.
    Contended { attempts: u32 },
    /// The sources moved since the batch was certified: its proofs are stale, so no retry helps.
    SourceMoved,
    /// Two definitions under one identity differ.
    Conflict { what: &'static str, id: Digest32 },
    /// A function record whose `object_id` is not its content digest: deduplicating it by
    /// identity could run other code.
    ForgedObject { id: Digest32 },
    /// The change names an app the incumbent does not hold.
    NoApp { key: AppKey },
    /// A data record whose storage kind no index row kind names without losing it.
    DataKind { kind: StorageKind, static_item: bool },
}

impl From<WireError> for PoolOpError {
    fn from(e: WireError) -> Self {
        PoolOpError::Wire(e)
    }
}

impl From<PoolError> for PoolOpError {
    fn from(e: PoolError) -> Self {
        PoolOpError::Pool(e)
    }
}

impl fmt::Display for PoolOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolOpError::Wire(e) => write!(f, "pool bytes refused: {e}"),
            PoolOpError::Pool(e) => write!(f, "{e}"),
            PoolOpError::Frozen => write!(f, "pool frozen after an unknown publish: remount first"),
            PoolOpError::Contended { attempts } => write!(f, "lost the selector to other writers {attempts} times"),
            PoolOpError::SourceMoved => write!(f, "sources moved since the batch was certified"),
            PoolOpError::Conflict { what, id } => write!(f, "conflicting {what} for {id:?}"),
            PoolOpError::ForgedObject { id } => write!(f, "object {id:?} is not its content digest"),
            PoolOpError::NoApp { key } => write!(f, "no app {:?}", key.app_id_digest),
            PoolOpError::DataKind { kind, static_item } => write!(f, "no index row kind for {kind:?} data (static item: {static_item})"),
        }
    }
}

// ------------------------------------------------------------ identities and goals

/// Fresh pool file identities: 128 bits of SHA-256 over a per-source seed and a counter. A root
/// only names files its own stage wrote: an identity a stage finds taken or already present is
/// never reused, the stage asks for another ([`stage_plan`]).
#[derive(Debug)]
pub struct FileIds {
    seed: [u8; 32],
    next: AtomicU64,
}

impl FileIds {
    pub fn new() -> FileIds {
        let mut seed = Vec::with_capacity(32);
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        for v in [crate::pack::nonce(), crate::pack::nonce(), u64::from(std::process::id()), t] {
            seed.extend_from_slice(&v.to_le_bytes());
        }
        FileIds { seed: digest(&seed).0, next: AtomicU64::new(0) }
    }

    /// A reproducible source (tests): the same seed gives the same identities.
    pub fn seeded(seed: u64) -> FileIds {
        FileIds { seed: digest(&seed.to_le_bytes()).0, next: AtomicU64::new(0) }
    }

    pub fn next(&self) -> FileId16 {
        loop {
            let mut input = [0u8; 40];
            input[..32].copy_from_slice(&self.seed);
            input[32..].copy_from_slice(&self.next.fetch_add(1, Ordering::Relaxed).to_le_bytes());
            let mut id = [0u8; 16];
            id.copy_from_slice(&digest(&input).0[..16]);
            if id != [0; 16] {
                return FileId16(id);
            }
        }
    }
}

impl Default for FileIds {
    fn default() -> Self {
        FileIds::new()
    }
}

/// Release images are built ahead on a host, where the smallest frames are worth their time. A
/// device that packs one again does so while its app runs, and compresses fast.
const OFFLINE: bool = !cfg!(feature = "makepados");

/// How new packs are cut. Both sizes are packing goals: a record is never refused or split for
/// them (a record over the frame goal gets frames of its own, one over the pack goal a pack).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackGoals {
    /// Decoded bytes a frame aims for: [`PackGoals::FRAME_RAW`] for what is read as a whole.
    pub frame_raw: u64,
    /// Decoded bytes a pack aims for before the next record starts a new one: 4-16 MiB.
    pub pack_raw: u64,
    /// A prefix dictionary every frame of a new pack compresses against.
    pub dict: Option<Vec<u8>>,
}

impl PackGoals {
    pub const FRAME_RAW: u64 = 128 << 10;
    pub const PACK_RAW: u64 = 8 << 20;

    pub(super) fn batch_bytes(workers: usize) -> u64 {
        Self::PACK_RAW.saturating_mul(workers as u64)
    }

    /// For the packs of an app's store, which a run reads a build at a time: frames a tenth of
    /// the usual time to decode.
    pub fn store() -> PackGoals { PackGoals { frame_raw: 16 << 10, ..PackGoals::default() } }

    /// For a release image's cold packs. At this frame size a pack dictionary saves less than
    /// its own bytes.
    pub fn release() -> PackGoals { PackGoals { frame_raw: 64 << 10, ..PackGoals::default() } }

    fn builder<'d>(&self) -> Result<PackBuilder<'d>, WireError> {
        let builder = PackBuilder::new(MAX_FRAME_RAW_LEN)?;
        Ok(if OFFLINE && *self == Self::release() { builder.optimal() } else { builder })
    }

    fn check(&self) -> Result<(), WireError> {
        if self.frame_raw == 0 || self.frame_raw > MAX_FRAME_RAW_LEN || self.pack_raw == 0 {
            return Err(invalid("pack goals"));
        }
        if self.dict.as_ref().is_some_and(|d| d.is_empty() || d.len() as u64 > MAX_DICT_LEN) {
            return Err(invalid("dictionary length"));
        }
        Ok(())
    }

    /// The dictionary's identity: its digest's first 16 bytes, so one id names one content.
    pub fn dict_id(&self) -> Option<FileId16> {
        self.dict.as_ref().map(|d| {
            let mut id = [0u8; 16];
            id.copy_from_slice(&digest(d).0[..16]);
            if id == [0; 16] {
                id[0] = 1;
            }
            FileId16(id)
        })
    }
}

impl Default for PackGoals {
    fn default() -> Self {
        PackGoals { frame_raw: PackGoals::FRAME_RAW, pack_raw: PackGoals::PACK_RAW, dict: None }
    }
}

// ------------------------------------------------------------ data kinds

/// The index row kind of a data record of storage `kind`. Static items and thread-locals are roles
/// over several storage kinds (initialized or zero-filled); which one is in the record
/// (`DataRecord::kind`), so a reader takes the storage from there, never from the row.
/// Static items of vtable or thread-local storage are refused.
pub fn index_data_kind(kind: StorageKind, static_item: bool) -> Result<DataKind, PoolOpError> {
    Ok(match (kind, static_item) {
        (StorageKind::Rodata, false) => DataKind::Immutable,
        (StorageKind::Vtable, false) => DataKind::Vtable,
        (StorageKind::Data, false) => DataKind::Mutable,
        (StorageKind::Bss, false) => DataKind::Bss,
        (StorageKind::Tls | StorageKind::TlsBss, false) => DataKind::Tls,
        (StorageKind::Rodata | StorageKind::Data | StorageKind::Bss, true) => DataKind::Static,
        (StorageKind::Vtable | StorageKind::Tls | StorageKind::TlsBss, true) => return Err(PoolOpError::DataKind { kind, static_item }),
    })
}

/// The storage kind a row kind names ([`index_data_kind`]'s inverse); None for the `Static` and
/// `Tls` roles, whose storage only the record holds.
pub fn storage_kind(kind: DataKind) -> Option<StorageKind> {
    match kind {
        DataKind::Immutable => Some(StorageKind::Rodata),
        DataKind::Vtable => Some(StorageKind::Vtable),
        DataKind::Mutable => Some(StorageKind::Data),
        DataKind::Bss => Some(StorageKind::Bss),
        DataKind::Tls | DataKind::Static => None,
    }
}

// ------------------------------------------------------------ packs

/// A function record offered to a merge. For schema 2 the body carries the
/// stamped object ID and its certificate supplies the authenticated stamp.
#[derive(Clone, Copy, Debug)]
pub struct FnCandidate<'r> {
    pub record: FnRecord<'r>,
    pub dep_summary_digest: Digest32,
}

/// A data record offered to a merge; `static_item` makes its row a `Static`.
#[derive(Clone, Copy, Debug)]
pub struct DataCandidate<'r> {
    pub record: DataRecord<'r>,
    pub static_item: bool,
}

/// Both function schemas share the pack directory's function kind.
#[derive(Clone, Copy)]
pub enum PackRecord<'r> {
    Plain(Record<'r>),
    Stamped(StampedFnRecord<'r>),
}

impl<'r> PackRecord<'r> {
    /// The record as its function's row selects it, with the line table a pack keeps apart from it.
    pub fn with_lines(self, lines: &'r [u8]) -> Self {
        let add = |body: FnRecord<'r>| FnRecord { diag: body.diag.with_lines(lines), ..body };
        match self {
            Self::Plain(Record::Fn(body)) => Self::Plain(Record::Fn(add(body))),
            Self::Stamped(r) => Self::Stamped(StampedFnRecord { body: add(r.body), ..r }),
            data => data,
        }
    }

    fn body(&self) -> Option<&FnRecord<'r>> {
        match self {
            Self::Plain(Record::Fn(body)) | Self::Stamped(StampedFnRecord { body, .. }) => Some(body),
            Self::Plain(Record::Data(_)) => None,
        }
    }
}

/// By the record that holds their code: the functions without one of their own, with their line tables.
pub(super) type LineSharers = HashMap<Digest32, Vec<(Digest32, Vec<u8>)>>;

impl<'r> From<Record<'r>> for PackRecord<'r> {
    fn from(record: Record<'r>) -> Self { Self::Plain(record) }
}

impl<'r> From<StampedFnRecord<'r>> for PackRecord<'r> {
    fn from(record: StampedFnRecord<'r>) -> Self { Self::Stamped(record) }
}

fn check_record(bytes: &[u8], id: Digest32, hot: bool) -> Result<RecordKind, WireError> {
    let decoded = if hot { Record::decode_hot(bytes) } else { Record::decode(bytes) };
    match decoded {
        Ok(record) if record.id() == id => Ok(record.kind()),
        Ok(_) => Err(invalid("record identity")),
        Err(WireError::BadVersion { found }) if found == u32::from(StampedFnRecord::SCHEMA) => {
            let record = StampedFnRecord::decode_verified_parts(bytes, id, super::pool_cert::sha)?;
            if !hot { let _ = record.body.diag_entries()?; }
            Ok(RecordKind::Fn)
        }
        Err(e) => Err(e),
    }
}

/// One new pack: its index row (identity, length, digest of the whole file) and its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPack {
    pub entry: PackEntry,
    pub bytes: Vec<u8>,
    pub records: u64,
    /// The decoded record stream's length.
    pub raw_len: u64,
}

impl NewPack {
    /// Only a producer with the original pack can add this proof to a page.
    pub fn block_entry(&self) -> Result<BlockPack, WireError> {
        if digest(&self.bytes) != self.entry.sha256 { return Err(invalid("pack sha256")); }
        self.built_head()
    }

    /// Only for the untouched output of pack_rows, which just hashed the file.
    pub(super) fn built_head(&self) -> Result<BlockPack, WireError> {
        let head = self.bytes.get(..PackLayout::HEAD_LEN).ok_or(invalid("short pack"))?;
        if self.entry.file_len != self.bytes.len() as u64 { return Err(invalid("pack length")); }
        Ok(BlockPack { entry: self.entry, head_sha256: digest(head) })
    }
}

/// Open on a worker once, then share immutably. A cold read only looks up
/// the id and reads the frames intersecting that exact record.
pub struct DetachedPack {
    file: PoolFile,
    read: super::pool_live::ReadFile,
    directory: PackDirectory,
    layout: PackLayout,
}

/// The frames a reader decoded last, newest first. A frame holds many records, and a
/// reader that asks for them in pack order decodes each frame once.
#[derive(Default)]
pub(super) struct Frames(Vec<(FileId16, u64, Vec<u8>)>);

impl Frames {
    const KEPT: usize = 8;

    fn get(&mut self, pack: FileId16, frame: u64, decode: impl FnOnce() -> Result<Vec<u8>, PoolOpError>) -> Result<&[u8], PoolOpError> {
        match self.0.iter().position(|f| (f.0, f.1) == (pack, frame)) {
            Some(i) => self.0[..=i].rotate_right(1),
            None => {
                let raw = decode()?;
                self.0.truncate(Self::KEPT - 1);
                self.0.insert(0, (pack, frame, raw));
            }
        }
        Ok(&self.0[0].2)
    }
}

impl DetachedPack {
    pub fn open(pack: BlockPack, read: super::pool_live::ReadFile, cancel: &dyn Cancel) -> Result<Self, PoolOpError> {
        let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
        super::pool_io::check_cancel(cancel)?;
        let mut head = [0; PackLayout::HEAD_LEN];
        read(file, 0, &mut head)?;
        if digest(&head) != pack.head_sha256 { return Err(invalid("pack head sha256").into()); }
        let layout = PackLayout::parse(&head, pack.entry.file_len)?;
        let (start, end) = layout.tables_range();
        let bytes = read_whole(end - start, cancel, &mut |off, out| read(file, start + off, out))?;
        let directory = PackDirectory::open(&layout, bytes, &WireSha)?;
        Ok(Self { file, read, directory, layout })
    }

    pub(crate) fn directory(&self) -> &PackDirectory { &self.directory }

    /// Its line tables, which only fault reports and tools read.
    pub(crate) fn lines(&self, cancel: &dyn Cancel) -> Result<relax_pool_wire::lines::PackLines, PoolOpError> {
        let row = self.layout.row(PackSection::Lines);
        let bytes = read_whole(row.stored_len, cancel, &mut |off, out| (self.read)(self.file, row.offset + off, out))?;
        Ok(self.layout.lines(&bytes, &WireSha)?)
    }

    /// Checks the pack, frames and record extent. The caller must still
    /// authenticate the selected record: a function's with decode_as, for it may be stored
    /// under the identity of another one that shares it.
    pub(super) fn bytes(&self, loc: &FrameLocator, id: Digest32, kind: RecordKind, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
        Ok(self.bytes_from(loc, id, kind, cancel, &mut Frames::default())?.into_owned())
    }

    /// `bytes`, with the frames this reader still holds.
    pub(super) fn bytes_from<'a>(&self, loc: &FrameLocator, id: Digest32, kind: RecordKind, cancel: &dyn Cancel,
        frames: &'a mut Frames) -> Result<std::borrow::Cow<'a, [u8]>, PoolOpError> {
        super::pool_io::check_cancel(cancel)?;
        if self.file.id != loc.pack_id { return Err(invalid("locator pack").into()); }
        let mut spans = if kind == RecordKind::Fn { self.directory.function_spans(id, loc)? } else { self.directory.record_spans(id, kind, loc)? };
        let first = spans.next().ok_or(invalid("empty record"))?;
        if first.raw_len == loc.raw_len { return Ok(std::borrow::Cow::Borrowed(self.span(&first, frames, cancel)?)); }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(to_usize(loc.raw_len, "record length")?).map_err(|_| PoolError::NoSpace)?;
        for span in std::iter::once(first).chain(spans) { bytes.extend_from_slice(self.span(&span, frames, cancel)?); }
        if bytes.len() as u64 != loc.raw_len { return Err(invalid("short record").into()); }
        Ok(std::borrow::Cow::Owned(bytes))
    }

    fn span<'a>(&self, span: &FrameLocator, frames: &'a mut Frames, cancel: &dyn Cancel) -> Result<&'a [u8], PoolOpError> {
        let tables = self.directory.tables();
        let f = tables.check_locator(span)?;
        let raw = frames.get(self.file.id, span.frame_id, || {
            let stored = read_whole(f.stored_len, cancel, &mut |off, out| (self.read)(self.file, f.stored_off + off, out))?;
            let mut raw = vec![0; to_usize(f.raw_len, "raw frame")?];
            tables.decode_frame(span.frame_id, &stored, &WireSha, &mut raw)?;
            Ok(raw)
        })?;
        let end = span.raw_end(f.raw_len)?;
        Ok(&raw[to_usize(span.raw_offset, "frame start")?..to_usize(end, "frame end")?])
    }

    pub fn record(&self, loc: &FrameLocator, id: Digest32, kind: RecordKind, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
        let bytes = self.bytes(loc, id, kind, cancel)?;
        if check_record(&bytes, id, true)? != kind { return Err(invalid("record identity").into()); }
        Ok(bytes)
    }

    /// The caller checks the feature epoch against its target before admission.
    pub fn stamped(&self, loc: &FrameLocator, id: Digest32, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
        let bytes = self.bytes(loc, id, RecordKind::Fn, cancel)?;
        StampedFnRecord::decode_verified_parts(&bytes, id, super::pool_cert::sha)?;
        Ok(bytes)
    }
}

/// Packs `records`, in order, into new packs under fresh identities. A frame takes records up to
/// the frame goal without splitting one that fits (a record at or over the goal gets frames of
/// its own: one, or several of [`MAX_FRAME_RAW_LEN`]); a pack takes records up to the pack goal.
/// Returns the packs and each record's locator. Records must be unique by identity.
pub fn build_packs<'r>(records: &[impl Copy + Into<PackRecord<'r>> + Sync], goals: &PackGoals, ids: &FileIds) -> Result<(Vec<NewPack>, HashMap<Digest32, FrameLocator>), PoolOpError> {
    build_shared_packs(records, &LineSharers::new(), goals, ids)
}

/// Packs, and where they hold each record.
pub(super) type BuiltPacks = (Vec<NewPack>, HashMap<Digest32, FrameLocator>);

/// A TargetPool still owns editable buffers until submission. Keep one flat
/// copy of the authenticated bytes through the first installation plan.
pub(super) struct PreparedData {
    packs: BuiltPacks,
    records: Vec<(Digest32, usize, bool)>,
    bytes: Vec<u8>,
}

impl PreparedData {
    pub fn new(data: &[(Vec<u8>, bool)], checked: &[super::pool_data::CheckedData<'_>], digests: Vec<(Digest32, Digest32)>,
        placed: &super::pool_stream::Placements, goals: &PackGoals) -> Result<Self, PoolOpError> {
        if checked.len() != data.len() || digests.len() != data.len() { return Err(invalid("prepared initializers").into()); }
        let mut fresh = Vec::with_capacity(data.len().saturating_sub(placed.data.len()));
        let mut records = Vec::with_capacity(data.len());
        let mut end = 0;
        for (((raw, item), checked), (id, digest)) in data.iter().zip(checked).zip(digests) {
            let (record, _) = checked.parts();
            if record.data_id != id { return Err(invalid("prepared initializer").into()); }
            if !placed.data.contains_key(&id) { fresh.push(Record::Data(*record)); }
            end += raw.len();
            records.push((digest, end, *item));
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(end).map_err(|_| PoolError::NoSpace)?;
        let packs = crate::pool::scope(|scope| {
            let bytes = &mut bytes;
            let copied = scope.spawn(move || for (raw, _) in data { bytes.extend_from_slice(raw); });
            let packs = build_packs(&fresh, goals, &FileIds::new())?;
            copied.join().map_err(|_| invalid("initializer worker"))?;
            Ok::<_, PoolOpError>(packs)
        })?;
        Ok(Self { packs, records, bytes })
    }

    /// Compare the canonical fields in place. A storage ID alone cannot
    /// establish that an initializer still has the content we hashed.
    fn checked_digest(&self, i: usize, c: &DataCandidate<'_>) -> Result<Digest32, WireError> {
        struct Compare<'a>(&'a [u8]);
        impl WireWriter for Compare<'_> {
            fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
                self.0 = self.0.strip_prefix(bytes).ok_or(invalid("prepared initializer"))?;
                Ok(())
            }
        }
        let (digest, end, item) = self.records[i];
        let start = if i == 0 { 0 } else { self.records[i - 1].1 };
        let mut expected = Compare(&self.bytes[start..end]);
        c.record.encode(&mut expected)?;
        if !expected.0.is_empty() || item != c.static_item { return Err(invalid("prepared initializer")); }
        Ok(digest)
    }
}

/// The candidates of encoded initializers, in their order.
pub(super) fn decode_data(rows: &[(Vec<u8>, bool)]) -> Result<Vec<DataCandidate<'_>>, WireError> {
    map_data(rows, |_, (bytes, item)| Ok(DataCandidate { record: DataRecord::decode(bytes)?, static_item: *item }))
}

pub(super) fn map_data<'a, T: Sync, R: Send, E: From<WireError> + Send>(rows: &'a [T], f: impl Fn(usize, &'a T) -> Result<R, E> + Sync) -> Result<Vec<R>, E> {
    let per = rows.len().div_ceil(pack_workers()).max(1024);
    let mut parts = map_parts(rows, per, |first, part| part.iter().enumerate().map(|(i, row)| f(first + i, row)).collect::<Result<Vec<_>, E>>())?.into_iter();
    let mut out = parts.next().unwrap_or_default();
    out.reserve_exact(rows.len() - out.len());
    for part in parts { out.extend(part); }
    Ok(out)
}

/// `f` of a slice of `rows` for each worker, in their order.
pub(super) fn map_chunks<'a, T: Sync, R: Send, E: From<WireError> + Send>(rows: &'a [T], f: impl Fn(&'a [T]) -> Result<R, E> + Sync) -> Result<Vec<R>, E> {
    map_parts(rows, rows.len().div_ceil(pack_workers()).max(1024), |_, part| f(part))
}

fn map_parts<'a, T: Sync, R: Send, E: From<WireError> + Send>(rows: &'a [T], per: usize, f: impl Fn(usize, &'a [T]) -> Result<R, E> + Sync) -> Result<Vec<R>, E> {
    if rows.len() <= per { return Ok(vec![f(0, rows)?]); }
    crate::pool::scope(|scope| {
        let f = &f;
        let jobs: Vec<_> = rows[per..].chunks(per).enumerate().map(|(i, part)| scope.spawn(move || f((i + 1) * per, part))).collect();
        let mut out = Vec::with_capacity(jobs.len() + 1);
        out.push(f(0, &rows[..per])?);
        for job in jobs { out.push(job.join().map_err(|_| invalid("initializer worker"))??); }
        Ok(out)
    })
}

/// [`build_packs`] of records that serve `sharers` too.
pub(super) fn build_shared_packs<'r>(records: &[impl Copy + Into<PackRecord<'r>> + Sync], sharers: &LineSharers, goals: &PackGoals, ids: &FileIds)
    -> Result<(Vec<NewPack>, HashMap<Digest32, FrameLocator>), PoolOpError> {
    pack_in_order(records, |&r| Ok(r.into()), sharers, goals, ids, pack_workers())
}

/// [`build_packs`] of encoded functions. A baseline O3 body that an earlier one matches in
/// everything but its identity and line table is not stored again ([`share_records`]): its locator
/// names that one's record.
pub(super) fn pack_stream(records: &[EncodedFunction<'_>], goals: &PackGoals, ids: &FileIds)
    -> Result<(Vec<NewPack>, HashMap<Digest32, FrameLocator>), PoolOpError> {
    let mut first = FxHashMap::default();
    let mut sharers = LineSharers::new();
    let mut owners = HashMap::new();
    let mut own = Vec::with_capacity(records.len());
    for r in records {
        let body = &r.record().body;
        if body.verdict.rank.is_baseline_o3() {
            // Defer hashing the first body until another has the same code.
            // From then on the digest table holds the group's first owners.
            match first.entry(code_hash(body)) {
                std::collections::hash_map::Entry::Vacant(e) => { e.insert(Some(r)); }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    if let Some(prev) = e.get_mut().take() {
                        owners.insert(prev.body_digest(super::pool_cert::sha)?, prev.record().body.object_id);
                    }
                    let owner = *owners.entry(r.body_digest(super::pool_cert::sha)?).or_insert(body.object_id);
                    // Packing itself reports the same record twice.
                    if owner != body.object_id {
                        sharers.entry(owner).or_default().push((body.object_id, body.diag.lines().to_vec()));
                        continue;
                    }
                }
            }
        }
        own.push(r);
    }
    let (packs, mut placed) = pack_rows(&own, |&r| Ok(PackRow::Encoded(r)), &sharers, goals, ids, pack_workers())?;
    for (owner, rows) in &sharers {
        let at = *placed.get(owner).ok_or(invalid("shared record"))?;
        for (id, _) in rows {
            if placed.insert(*id, at).is_some() { return Err(PoolOpError::Conflict { what: "packed record", id: *id }); }
        }
    }
    Ok((packs, placed))
}

const STARTUP_FRAME: usize = 64 << 10;

type StartupFetch<'a> = dyn FnMut(u32) -> Result<(Digest32, Vec<u8>), PoolError> + 'a;

/// Pack 0 keeps complete records together whenever they fit. An oversized
/// record occupies its own run of frames. Seal the directory as we compress.
fn startup_frames(count: u32, fetch: &mut StartupFetch<'_>, cancel: &dyn Cancel,
    mut record: impl FnMut(u32, Digest32, u64, usize, usize) -> Result<(), PoolError>,
    mut frame: impl FnMut(relax_pool_wire::frame::FrameDirEntry, &[u8]) -> Result<(), PoolError>)
    -> Result<(), PoolError> {
    use relax_pool_wire::{frame::{FrameDirEntry, Lz4Optimal, lz4_encode}, SectionEncoding};
    let mut raw = Vec::with_capacity(STARTUP_FRAME);
    let mut optimal = OFFLINE.then(Lz4Optimal::default);
    let mut compressed = Vec::new();
    let mut flush = |frame_id: u64, raw: &[u8]| {
        compressed.clear();
        match &mut optimal {
            Some(encoder) => encoder.encode(raw, &[], &mut compressed)?,
            None => lz4_encode(raw, &[], &mut compressed)?,
        };
        let (stored, encoding) = if compressed.len() < raw.len() {
            (&compressed[..], SectionEncoding::Lz4Block)
        } else { (raw, SectionEncoding::Raw) };
        frame(FrameDirEntry { frame_id, encoding, stored_off: 0, stored_len: stored.len() as u64,
            raw_len: raw.len() as u64, sha256: digest(stored), dict_id: None }, stored)
    };
    let mut next = 0u64;
    for i in 0..count {
        super::pool_io::check_cancel(cancel)?;
        let (id, bytes) = fetch(i)?;
        if !raw.is_empty() && bytes.len() > STARTUP_FRAME - raw.len() {
            flush(next, &raw)?;
            next += 1;
            raw.clear();
        }
        record(i, id, next, raw.len(), bytes.len())?;
        if bytes.len() >= STARTUP_FRAME {
            for chunk in bytes.chunks(STARTUP_FRAME) {
                flush(next, chunk)?;
                next += 1;
            }
        } else {
            raw.extend_from_slice(&bytes);
        }
        cancel.progress();
    }
    if !raw.is_empty() { flush(next, &raw)?; }
    Ok(())
}

struct StartupPack {
    prefix: Vec<u8>,
    locations: Vec<FrameLocator>,
    file_len: u64,
}

/// Keep only the frame and record directories while measuring a staged
/// pack. An offline install can retain the compressed frames in its plan.
fn startup_pack(pack_id: FileId16, count: u32, fetch: &mut StartupFetch<'_>, cancel: &dyn Cancel, mut retain: Option<&mut Vec<u8>>)
    -> Result<StartupPack, PoolError> {
    use relax_pool_wire::{SectionDirRow, SectionEncoding, MAGIC_PACK,
        frame::{FrameDirEntry, RecordEntry, PACK_KIND, PACK_SCHEMA, PACK_FLAGS}};
    if count == 0 { return Err(invalid("empty startup pack").into()); }
    let mut frames = Vec::new();
    let mut records = Vec::new();
    let mut locations = Vec::new();
    records.try_reserve_exact(count as usize).map_err(|_| PoolError::NoSpace)?;
    locations.try_reserve_exact(count as usize).map_err(|_| PoolError::NoSpace)?;
    let mut data = makepad_core_util::sha256::Sha256::new();
    let (mut stream_off, mut stored) = (0u64, 0u64);
    startup_frames(count, fetch, cancel, |_, id, frame_id, off, len| {
        locations.push(FrameLocator { pack_id, frame_id, raw_offset: off as u64, raw_len: len as u64 });
        records.push(RecordEntry { id, kind: RecordKind::Fn, stream_off, len: len as u64 });
        stream_off = stream_off.checked_add(len as u64).ok_or(invalid("startup stream length"))?;
        Ok(())
    }, |row, bytes| {
        frames.push(row);
        stored = stored.checked_add(row.stored_len).ok_or(invalid("startup frame length"))?;
        data.update(bytes);
        if let Some(out) = &mut retain { out.put(bytes)?; }
        Ok(())
    })?;
    let mut order: Vec<_> = (0..count).collect();
    order.sort_unstable_by_key(|&i| records[i as usize].id);
    let n = frames.len() as u64;
    // Its functions' canonical records have the line tables.
    let lengths = [n * FrameDirEntry::LEN as u64, 0, u64::from(count) * RecordEntry::LEN as u64, u64::from(count) * 4, stored, 0];
    let counts = [n, 0, u64::from(count), u64::from(count), n, 0];
    let file_len = lengths.iter().try_fold(PackLayout::HEAD_LEN as u64, |at, len| at.checked_add(*len))
        .ok_or(invalid("startup pack length"))?;
    let mut prefix = Vec::new();
    prefix.try_reserve_exact(to_usize(file_len - stored, "startup directory")?).map_err(|_| PoolError::NoSpace)?;
    prefix.resize(PackLayout::HEAD_LEN, 0);
    let mut off = file_len - stored;
    for mut row in frames {
        row.stored_off = off;
        off = row.stored_end()?;
        row.encode(&mut prefix)?;
    }
    for row in records { row.encode(&mut prefix)?; }
    for i in order { prefix.put_u32(i)?; }
    let (head, tables) = prefix.split_at_mut(PackLayout::HEAD_LEN);
    let mut writer = relax_pool_wire::SliceWriter::new(head);
    FileHeader { magic: MAGIC_PACK, schema: PACK_SCHEMA, kind: PACK_KIND, flags: PACK_FLAGS, file_len,
        dir_off: FileHeader::LEN as u64, dir_count: PackSection::ALL.len() as u64 }.encode(&mut writer)?;
    let data_hash = Digest32(data.finalize());
    let (mut at, mut offset) = (0, PackLayout::HEAD_LEN as u64);
    for (i, section) in PackSection::ALL.into_iter().enumerate() {
        let len = lengths[i];
        let sha256 = match section {
            PackSection::FrameData => data_hash,
            PackSection::Lines => digest(&[]),
            _ => {
                let end = at + len as usize;
                let hash = digest(&tables[at..end]);
                at = end;
                hash
            }
        };
        SectionDirRow { section: section as u16, encoding: SectionEncoding::Raw as u16, flags: 0, offset,
            stored_len: len, raw_len: len, count: counts[i], sha256 }.encode(&mut writer)?;
        offset += len;
    }
    writer.finish()?;
    PackTables::parse(&PackLayout::parse(head, file_len)?, tables, &WireSha)?;
    Ok(StartupPack { prefix, locations, file_len })
}

#[cfg(test)]
pub(crate) fn generic_startup_size(id: FileId16, count: u32, fetch: &mut StartupFetch<'_>) -> u64 {
    startup_pack(id, count, fetch, &relax_pool_wire::NeverCancel, None).unwrap().file_len
}

/// Sealed bodies are generated from the verified cold winners. Keep only
/// the compressed stream while closing its authenticated directory.
pub(super) fn stage_sealed_pack<B: super::pool_publish::PoolBackend>(backend: &B, stage: &mut B::Stage,
    pack_id: FileId16, count: u32, fetch: &mut StartupFetch<'_>, cancel: &dyn Cancel)
    -> Result<(BlockPack, Vec<FrameLocator>), PoolOpError> {
    let mut stored = Vec::new();
    let StartupPack { prefix, locations, file_len } = startup_pack(pack_id, count, fetch, cancel, Some(&mut stored))?;
    let head_sha256 = digest(&prefix[..PackLayout::HEAD_LEN]);
    let mut sha = makepad_core_util::sha256::Sha256::new();
    sha.update(&prefix);
    for chunk in stored.chunks(STARTUP_FRAME) {
        super::pool_io::check_cancel(cancel)?;
        sha.update(chunk);
    }
    let file = PoolFile { kind: PoolFileKind::Pack, id: pack_id };
    let written = backend.stage_page_stream(stage, file, file_len, &mut |out| {
        out.write(&prefix)?;
        for chunk in stored.chunks(STARTUP_FRAME) {
            super::pool_io::check_cancel(cancel)?;
            out.write(chunk)?;
        }
        Ok(())
    }, cancel)?;
    if written != StageOutcome::Written { return Err(PoolError::Exists.into()); }
    let entry = PackEntry { pack_id, file_len, sha256: Digest32(sha.finalize()), pack_flags: PackEntry::STARTUP };
    Ok((BlockPack { entry, head_sha256 }, locations))
}

pub(super) fn pack_workers() -> usize {
    crate::cache::image_workers().min(makepad_cpu_budget::cores() as usize).max(1)
}

/// Each page table has a total wire order. Divide large permutations at
/// their median so workers can sort disjoint ranges without a merge copy.
pub(super) fn sort_rows<T: Send>(rows: &mut [T], workers: usize, cmp: impl Fn(&T, &T) -> Order + Copy + Send) {
    if workers < 2 || std::mem::size_of_val(rows) <= relax_pool_wire::fast::BLOCK_SIZE {
        rows.sort_unstable_by(cmp);
        return;
    }
    let mid = rows.len() / 2;
    let (left, _, right) = rows.select_nth_unstable_by(mid, cmp);
    crate::pool::scope(|scope| {
        scope.spawn(move || sort_rows(left, workers / 2, cmp));
        sort_rows(right, workers - workers / 2, cmp);
    });
}

/// Claim names and locators in input order. Workers borrow the same immutable
/// records by key for validation, encoding and compression. No second table of
/// projected records or locators is needed.
fn pack_in_order<'r, T: Sync>(order: &[T], lookup: impl Fn(&T) -> Result<PackRecord<'r>, PoolOpError> + Sync, sharers: &LineSharers,
    goals: &PackGoals, ids: &FileIds, workers: usize)
    -> Result<(Vec<NewPack>, HashMap<Digest32, FrameLocator>), PoolOpError> {
    pack_rows(order, |key| lookup(key).map(PackRow::Encode), sharers, goals, ids, workers)
}

enum PackRow<'r> {
    Encode(PackRecord<'r>),
    Encoded(&'r EncodedFunction<'r>),
}

impl PackRow<'_> {
    fn id(&self) -> Digest32 {
        match self {
            Self::Encode(PackRecord::Plain(r)) => r.id(),
            Self::Encode(PackRecord::Stamped(r)) => r.body.object_id,
            Self::Encoded(r) => r.record().body.object_id,
        }
    }

    /// The length the pack's stream holds of it.
    fn stored_len(&self) -> Result<u64, WireError> {
        match self {
            Self::Encode(PackRecord::Plain(Record::Fn(r))) => r.without_lines().encoded_len(),
            Self::Encode(PackRecord::Plain(r)) => r.encoded_len(),
            Self::Encode(PackRecord::Stamped(r)) => r.without_lines().encoded_len(),
            Self::Encoded(r) => r.stored_len(),
        }
    }

    fn body(&self) -> Option<&FnRecord<'_>> {
        match self {
            Self::Encode(r) => r.body(),
            Self::Encoded(r) => Some(&r.record().body),
        }
    }
}

fn pack_rows<'r, T: Sync>(order: &[T], lookup: impl Fn(&T) -> Result<PackRow<'r>, PoolOpError> + Sync, sharers: &LineSharers,
    goals: &PackGoals, ids: &FileIds, workers: usize)
    -> Result<(Vec<NewPack>, HashMap<Digest32, FrameLocator>), PoolOpError> {
    goals.check()?;
    let dict = goals.dict_id();
    let mut packs = Vec::new();
    let mut placed = HashMap::with_capacity(order.len());
    // At most a normal pack's scratch per worker. Larger packing goals
    // reduce the width, and a record over the goal runs by itself.
    let budget = PackGoals::batch_bytes(workers);
    let width = (budget / goals.pack_raw).clamp(1, workers as u64) as usize;
    let mut batch = Vec::new();
    let mut rest = order;
    // The rows are measured in slices. Only their places follow one another.
    let mut measured = map_data(order, |_, key| {
        let record = lookup(key)?;
        Ok::<_, PoolOpError>((record.id(), record.stored_len()?))
    })?.into_iter().peekable();
    while !rest.is_empty() {
        while !rest.is_empty() && batch.len() < width {
            let mut id = None;
            let (mut frame, mut frame_fill, mut pack_fill, mut n) = (0u64, 0u64, 0u64, 0usize);
            while let Some(&(object, len)) = measured.peek() {
                if (n != 0 || !batch.is_empty()) && pack_fill.saturating_add(len) > goals.pack_raw { break; }
                let pack_id = *id.get_or_insert_with(|| ids.next());
                if frame_fill > 0 && frame_fill.saturating_add(len) > goals.frame_raw {
                    frame += 1;
                    frame_fill = 0;
                }
                if placed.insert(object, FrameLocator { pack_id, frame_id: frame, raw_offset: frame_fill, raw_len: len }).is_some() {
                    return Err(PoolOpError::Conflict { what: "packed record", id: object });
                }
                if len >= goals.frame_raw {
                    frame += len.div_ceil(MAX_FRAME_RAW_LEN);
                    frame_fill = 0;
                } else {
                    frame_fill += len;
                }
                pack_fill = pack_fill.saturating_add(len);
                n += 1;
                measured.next();
            }
            let Some(pack_id) = id else { break };
            batch.push((pack_id, &rest[..n], pack_fill));
            rest = &rest[n..];
            if pack_fill > goals.pack_raw { break; }
        }
        let build = |(pack_id, keys, raw_len): (FileId16, &[T], u64)| -> Result<NewPack, PoolOpError> {
            let mut b = goals.builder()?;
            b.reserve(to_usize(raw_len, "pack stream")?, keys.len())?;
            if let (Some(id), Some(bytes)) = (dict, goals.dict.as_deref()) {
                b.add_dict(DictRef { dict_id: id, bytes })?;
            }
            let (mut frame, mut frame_fill) = (0u64, 0u64);
            for key in keys {
                let record = lookup(key)?;
                let id = record.id();
                let loc = placed.get(&id).ok_or(invalid("packed record identity"))?;
                if loc.raw_offset == 0 {
                    b.cut(dict)?;
                    frame += frame_fill.div_ceil(MAX_FRAME_RAW_LEN);
                    frame_fill = 0;
                }
                let row = match &record {
                    PackRow::Encode(PackRecord::Plain(r)) => b.push(r)?,
                    PackRow::Encode(PackRecord::Stamped(r)) => b.push_stamped(r)?,
                    PackRow::Encoded(r) => b.push_encoded(r)?,
                };
                let actual = FrameLocator { pack_id, frame_id: frame, raw_offset: frame_fill, raw_len: row.len };
                if *loc != actual { return Err(invalid("packed record location").into()); }
                if let (Some(rows), Some(body)) = (sharers.get(&id), record.body()) {
                    for (id, lines) in rows { b.share_lines(body, *id, lines)?; }
                }
                frame_fill += row.len;
            }
            let bytes = b.finish(&WireSha)?;
            let entry = PackEntry { pack_id, file_len: bytes.len() as u64, sha256: digest(&bytes), pack_flags: 0 };
            Ok(NewPack { entry, bytes, records: keys.len() as u64, raw_len })
        };
        if batch.len() == 1 {
            packs.push(build(batch[0])?);
        } else {
            crate::pool::scope(|scope| {
                let jobs: Vec<_> = batch[1..].iter().map(|&job| scope.spawn(move || build(job))).collect();
                packs.push(build(batch[0])?);
                for job in jobs {
                    packs.push(job.join().map_err(|_| invalid("pack worker"))??);
                }
                Ok::<_, PoolOpError>(())
            })?;
        }
        batch.clear();
    }
    Ok((packs, placed))
}

/// The stream spans of the record `loc` names in a pack with `tables`: one frame for a record
/// within one, consecutive frames for one longer than a frame (its locator names the first frame
/// and the whole length).
pub fn record_spans<'a>(tables: &PackTables<'a>, loc: &FrameLocator) -> Result<FrameSpans<'a>, WireError> {
    let frame = tables.frame(loc.frame_id).ok_or(WireError::OutOfBounds { field: "locator frame" })?;
    if loc.raw_offset >= frame.raw_len {
        return Err(WireError::OutOfBounds { field: "locator span" });
    }
    let mut start = 0u64;
    for f in tables.frames().take(to_usize(loc.frame_id, "locator frame")?) {
        start = start.checked_add(f.raw_len).ok_or(WireError::Overflow { field: "locator span" })?;
    }
    tables.locate(loc.pack_id, start.checked_add(loc.raw_offset).ok_or(WireError::Overflow { field: "locator span" })?, loc.raw_len)
}

/// A whole pack, checked against its index row and decoded: what a compactor copies from.
pub struct PackStream<'f> {
    pub tables: PackTables<'f>,
    stream: Vec<u8>,
    /// Each frame's start in the stream.
    starts: Vec<u64>,
    lines: PackLines,
}

impl<'f> PackStream<'f> {
    /// `file`, the pack `entry` names: its length and whole-file digest, then its tables and the
    /// digest and exact decode of every frame.
    pub fn open(file: &'f [u8], entry: &PackEntry) -> Result<PackStream<'f>, WireError> {
        let (mut pack, layout) = Self::prepare(file, entry, None)?;
        let row = layout.row(PackSection::Lines);
        pack.lines = layout.lines(&file[to_usize(row.offset, "line section")?..to_usize(row.stored_end()?, "line section")?], &WireSha)?;
        for f in pack.tables.frames() {
            let at = pack.starts[f.frame_id as usize] as usize;
            let stored = &file[to_usize(f.stored_off, "frame range")?..to_usize(f.stored_end()?, "frame range")?];
            pack.tables.decode_frame(f.frame_id, stored, &WireSha, &mut pack.stream[at..at + f.raw_len as usize])?;
        }
        Ok(pack)
    }

    fn prepare(file: &'f [u8], entry: &PackEntry, expected_head: Option<Digest32>) -> Result<(Self, PackLayout), WireError> {
        if file.len() as u64 != entry.file_len { return Err(invalid("pack length")); }
        let head = file.get(..PackLayout::HEAD_LEN).ok_or(WireError::Truncated { at: 0, need: PackLayout::HEAD_LEN })?;
        match expected_head {
            Some(expected) if digest(head) != expected => return Err(invalid("pack head sha256")),
            None if digest(file) != entry.sha256 => return Err(invalid("pack sha256")),
            _ => {}
        }
        let layout = PackLayout::parse(head, file.len() as u64)?;
        let (start, end) = layout.tables_range();
        let tables = PackTables::parse(&layout, &file[to_usize(start, "pack tables")?..to_usize(end, "pack tables")?], &WireSha)?;
        let mut stream = Vec::new();
        let len = to_usize(tables.raw_len(), "pack raw length")?;
        stream.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: 0 })?;
        stream.resize(len, 0);
        let mut starts = Vec::with_capacity(tables.frame_count() as usize);
        let mut at = 0;
        for f in tables.frames() {
            starts.push(at);
            at += f.raw_len;
        }
        Ok((Self { tables, stream, starts, lines: PackLines::default() }, layout))
    }

    /// Slabs use no line tables. An authenticated head covers the tables, which in turn
    /// authenticate every frame. Give each frame its final, disjoint range, even for a
    /// record that spans several frames of one large pack.
    pub(super) fn open_code_only(files: &[(&'f [u8], PackEntry, Option<Digest32>)], workers: usize) -> Result<Vec<Self>, WireError> {
        let mut packs = super::pool_index::parallel(files.len(), workers, |i| {
            let (bytes, entry, head) = files[i];
            Self::prepare(bytes, &entry, head).map(|p| p.0)
        }).into_iter().collect::<Result<Vec<_>, _>>()?;
        let mut frames = Vec::new();
        for (pack, &(file, _, _)) in packs.iter_mut().zip(files) {
            let mut rest = pack.stream.as_mut_slice();
            for f in pack.tables.frames() {
                let (out, tail) = rest.split_at_mut(f.raw_len as usize);
                rest = tail;
                let stored = &file[to_usize(f.stored_off, "frame range")?..to_usize(f.stored_end()?, "frame range")?];
                frames.push((&pack.tables, f.frame_id, stored, out));
            }
        }
        let per = frames.len().div_ceil(workers.max(1)).max(1);
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = frames.chunks_mut(per).map(|part| scope.spawn(move || {
                for (tables, id, stored, out) in part { tables.decode_frame(*id, stored, &WireSha, out)?; }
                Ok::<_, WireError>(())
            })).collect();
            for job in jobs { job.join().unwrap_or_else(|e| std::panic::resume_unwind(e))?; }
            Ok::<_, WireError>(())
        })?;
        Ok(packs)
    }

    /// The record `f` selects: its own, or one it shares under another function's identity,
    /// returned with the identity of `f`.
    pub(super) fn function(&self, f: &FunctionEntry) -> Result<PackRecord<'_>, WireError> {
        let bytes = self.bytes(&f.locator)?;
        match StampedFnRecord::decode_as(bytes, f.object_id, f.fn_code_key, f.cert_digest, super::pool_cert::sha) {
            Err(WireError::BadVersion { .. }) => {
                check_record(bytes, f.object_id, false)?;
                Record::decode(bytes).map(PackRecord::Plain)
            }
            done => {
                let record = done?;
                let _ = record.body.diag_entries()?;
                Ok(PackRecord::Stamped(record))
            }
        }
    }

    pub(super) fn data(&self, d: &DataEntry) -> Result<DataRecord<'_>, WireError> {
        let record = DataRecord::decode(self.bytes(&d.locator)?)?;
        if record.data_id != d.data_id { return Err(invalid("record identity")); }
        Ok(record)
    }

    /// The line table of the function `id`, whose record, its own or a shared one, `loc` names;
    /// empty if it has none.
    pub(super) fn lines(&self, loc: &FrameLocator, id: &Digest32) -> Result<Vec<u8>, WireError> {
        let bytes = self.bytes(loc)?;
        let body = match StampedFnRecord::decode_hot(bytes) {
            Err(WireError::BadVersion { .. }) => FnRecord::decode_hot(bytes)?,
            r => r?.body,
        };
        let at = self.starts[to_usize(loc.frame_id, "locator frame")?] + loc.raw_offset;
        let (mut lo, mut hi) = (0, self.tables.record_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.tables.record(mid).ok_or(invalid("record table"))?.stream_off < at { lo = mid + 1; } else { hi = mid; }
        }
        self.lines.function(lo, id, body.target_arch, body.text_len)?.encode(body.target_arch, body.text_len)
    }

    /// The record `loc` names, checked as [`Self::record`] does, with a function's line table back in it.
    pub(super) fn whole(&self, loc: &FrameLocator, id: Digest32) -> Result<Vec<u8>, WireError> {
        let bytes = self.record(loc, id)?;
        let record = super::pool_gc::decode_record(bytes)?;
        let lines = if record.body().is_some() { self.lines(loc, &id)? } else { Vec::new() };
        if lines.is_empty() { return Ok(bytes.to_vec()); }
        Self::with_lines(record, &lines, bytes.len())
    }

    /// The record of `f`, as [`Self::whole`]. One it shares comes back as its own.
    pub(super) fn whole_function(&self, f: &FunctionEntry) -> Result<Vec<u8>, WireError> {
        Self::with_lines(self.function(f)?, &self.lines(&f.locator, &f.object_id)?, to_usize(f.locator.raw_len, "record length")?)
    }

    fn with_lines(record: PackRecord<'_>, lines: &[u8], len: usize) -> Result<Vec<u8>, WireError> {
        let mut out = Vec::with_capacity(len + lines.len() + 16);
        match record.with_lines(lines) {
            PackRecord::Plain(r) => r.encode(&mut out)?,
            PackRecord::Stamped(r) => r.encode(&mut out)?,
        }
        Ok(out)
    }

    /// The bytes of the record `loc` names, checked to decode as the record `id`.
    pub fn record(&self, loc: &FrameLocator, id: Digest32) -> Result<&[u8], WireError> {
        let bytes = self.bytes(loc)?;
        check_record(bytes, id, false)?;
        Ok(bytes)
    }

    fn bytes(&self, loc: &FrameLocator) -> Result<&[u8], WireError> {
        let frame = self.tables.frame(loc.frame_id).ok_or(WireError::OutOfBounds { field: "locator frame" })?;
        let start = *self.starts.get(to_usize(loc.frame_id, "locator frame")?).ok_or(WireError::OutOfBounds { field: "locator frame" })?;
        if loc.raw_offset >= frame.raw_len {
            return Err(WireError::OutOfBounds { field: "locator span" });
        }
        let off = start.checked_add(loc.raw_offset).ok_or(WireError::Overflow { field: "locator span" })?;
        let end = checked_range(off, loc.raw_len, self.stream.len() as u64, "locator span")?;
        Ok(&self.stream[off as usize..end as usize])
    }
}

// ------------------------------------------------------------ the index model

/// An app's launch recipe, data named by identity (the encoded index turns them into its global
/// data ordinals, so a changed data table never shifts another app's recipe).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeSpec {
    pub seal: AppSeal,
    pub entry: u64,
    pub main: u64,
    pub lang_item: Option<u64>,
    pub startup: Vec<u64>,
    pub cold: Vec<u64>,
    pub ctors: Vec<u64>,
    pub order: Vec<u64>,
    pub data: Vec<Digest32>,
    pub statics: Vec<Digest32>,
    pub vtables: Vec<Digest32>,
}

impl RecipeSpec {
    /// The slots launch starts from, in order: entry, main, the lang item, startup, constructors.
    pub fn startup_slots(&self) -> impl Iterator<Item = u64> + '_ {
        [self.entry, self.main].into_iter().chain(self.lang_item).chain(self.startup.iter().copied()).chain(self.ctors.iter().copied())
    }

    /// The data launch needs: statics, vtables, then the other data.
    pub fn data_ids(&self) -> impl Iterator<Item = Digest32> + '_ {
        self.statics.iter().chain(&self.vtables).chain(&self.data).copied()
    }

    fn check(&self, slots: u64) -> Result<(), WireError> {
        let all = self.startup_slots().chain(self.cold.iter().copied()).chain(self.order.iter().copied());
        for slot in all {
            if slot >= slots {
                return Err(invalid("recipe slot"));
            }
        }
        Ok(())
    }
}

/// The slot check and the ordinary index both need the digest of each
/// expanded identity. Keep it with the immutable bytes it authenticates.
pub struct BindingBlock {
    bytes: Vec<u8>,
    rows: Vec<(std::ops::Range<usize>, Digest32)>,
}

impl BindingBlock {
    pub(super) fn new(bytes: Vec<u8>, ends: impl Iterator<Item = usize>) -> Arc<Self> {
        let mut start = 0;
        let rows = ends.map(|end| {
            let span = start..end;
            start = end;
            let symbol = digest(&bytes[span.clone()]);
            (span, symbol)
        }).collect();
        Arc::new(Self { bytes, rows })
    }
}

/// Proposals and their elected model share the exact same bytes.
#[derive(Clone)]
pub enum BindingBytes {
    Shared(Arc<[u8]>),
    /// A range in a worker's immutable block of identities and names.
    Block(Arc<BindingBlock>, usize),
    Mapped(Arc<crate::pack::Bytes>, std::ops::Range<usize>),
}

impl std::ops::Deref for BindingBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Block(block, row) => &block.bytes[block.rows[*row].0.clone()],
            Self::Mapped(file, range) => &file[range.clone()],
        }
    }
}

impl From<Vec<u8>> for BindingBytes {
    fn from(bytes: Vec<u8>) -> Self { Self::Shared(bytes.into()) }
}

impl PartialEq for BindingBytes {
    fn eq(&self, other: &Self) -> bool { **self == **other }
}

impl Eq for BindingBytes {}

impl std::fmt::Debug for BindingBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { std::fmt::Debug::fmt(&**self, f) }
}

impl BindingBytes {
    pub(super) fn symbol(&self) -> Digest32 {
        match self {
            Self::Block(block, row) => block.rows[*row].1,
            _ => digest(self),
        }
    }

    pub(super) fn end_row(&self) {
        if let Self::Mapped(file, range) = self {
            if range.end == file.len() { file.release_wave(); }
        }
    }
}

/// A binding an app change declares: the slot's canonical identity, family and lowering mode.
/// The merge elects its winner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingSpec {
    /// The proposal stays alive across retries. Its selected model shares these bytes.
    pub identity: BindingBytes,
    pub fn_code_key: Digest32,
    pub mode: LoweringMode,
}

impl BindingSpec {
    /// Move only complete records to each mapping. An individual identity
    /// larger than a pack goal always gets a mapping of its own.
    pub(super) fn spill(mut rows: &mut [Self], dir: &std::path::Path) -> std::io::Result<()> {
        let mut scratch = crate::pack::Scratch::default();
        while !rows.is_empty() {
            let mut size = 0;
            let mut count = 0;
            for row in rows.iter() {
                let next = size + row.identity.len() as u64;
                if count != 0 && next > PackGoals::PACK_RAW { break; }
                size = next;
                count += 1;
            }
            let (wave, rest) = rows.split_at_mut(count);
            let file = Arc::new(scratch.append(dir, |out| {
                for row in wave.iter() { out.write_all(&row.identity)?; }
                Ok(())
            })?);
            let mut start = 0;
            for row in wave {
                let end = start + row.identity.len();
                row.identity = BindingBytes::Mapped(file.clone(), start..end);
                start = end;
            }
            rows = rest;
        }
        Ok(())
    }
}

pub(super) fn binding_identity(index: &Index<'_>, b: &Binding) -> Result<BindingBytes, WireError> {
    // identity checks the range and its encoding. Copy that exact slice once.
    index.identity(b)?;
    let off = b.identity_off as usize;
    Ok(BindingBytes::Shared(Arc::from(&index.bytes(Section::Identities)[off..off + b.identity_len as usize])))
}

/// One slot of an app: its encoded identity and symbol (the identity's digest), and its winner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingModel {
    pub identity: BindingBytes,
    pub symbol: Digest32,
    pub fn_code_key: Digest32,
    pub mode: LoweringMode,
    /// None: an explicit compile-only slot.
    pub selected: Option<Selection>,
}

impl BindingModel {
    pub fn new(identity: impl Into<BindingBytes>, fn_code_key: Digest32, mode: LoweringMode, selected: Option<Selection>) -> Result<BindingModel, WireError> {
        let identity = identity.into();
        Identity::decode(&identity)?;
        Ok(BindingModel { symbol: identity.symbol(), identity, fn_code_key, mode, selected })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppModel {
    pub recipe: RecipeSpec,
    /// In slot order: an app's slots never move.
    pub bindings: Vec<BindingModel>,
}

/// One generation's index, owned: what a merge or a compaction edits before encoding the next
/// root. Tables are keyed as the index sorts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexModel {
    pub packs: BTreeMap<FileId16, PackEntry>,
    pub functions: BTreeMap<(Digest32, Digest32), FunctionEntry>,
    pub data: BTreeMap<Digest32, DataEntry>,
    pub apps: BTreeMap<AppKey, AppModel>,
    /// The function rows whose record is stored under another function's identity, by object id:
    /// their locators name that one ([`share_records`]). Release images only: a desktop row
    /// shares without saying so here.
    pub shared: BTreeSet<Digest32>,
    /// a store page's rows, by key and record
    pub live: BTreeMap<(u128, Digest32), LiveModel>,
}

/// A live row, what it needs named by key: the key of an object or a ledger is made from its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveModel {
    pub kind: LiveKind,
    pub tier: u8,
    pub age: u8,
    pub needs: Vec<u128>,
}

/// Compression of the immutable input column can start before placement.
/// The order and exact slices must still agree with the resulting model.
pub(super) struct IdentityTable<'a, W> {
    pub source: &'a [BindingSpec],
    pub projected: bool,
    pub writer: crate::pool::ScopedJoinHandle<'a, Result<W, WireError>>,
}

/// Table references are offsets in the decoded index, even for compressed pages.
pub(super) trait TableWriter: WireWriter {
    fn raw_len(&self) -> usize;
}

impl TableWriter for Vec<u8> {
    fn raw_len(&self) -> usize { self.len() }
}

/// An install replaces every slot. Keep its old recipe for data reclamation
/// and its winners for comparison, without owning the discarded identities.
#[derive(Default)]
struct MergeBase {
    model: IndexModel,
    image_locations: HashMap<Digest32, FrameLocator>,
    /// Those of `image_locations` that share another function's record.
    image_shared: HashSet<Digest32>,
    before: BTreeMap<AppKey, HashMap<Digest32, Option<Selection>>>,
    initializers: FxHashMap<Digest32, Digest32>,
    private: FxHashSet<Digest32>,
    /// Rows of retired certificates, dropped before election.
    rows_retired: u64,
}

// A storage id names a place. Its authenticated DATA binding names the bytes at that place.
fn note_initializer(digests: &mut FxHashMap<Digest32, Digest32>, row: Identity<'_>) -> Result<(), WireError> {
    let value = Digest32(WireReader::new(row.payload).array()?);
    if digests.insert(row.namespace, value).is_some_and(|old| old != value) {
        return Err(invalid("conflicting initializer digests"));
    }
    Ok(())
}

impl MergeBase {
    fn decode(index: &Index<'_>, changes: &[AppChange], retiring: bool) -> Result<Self, WireError> {
        let mut first = BTreeMap::new();
        for change in changes { first.entry(change.key()).or_insert(change); }
        let mut base = Self::default();
        let mut retired = HashSet::new();
        let m = &mut base.model;
        for i in 0..index.count(Section::Packs) {
            let p = index.pack(i)?;
            m.packs.insert(p.pack_id, p);
        }
        for i in 0..index.count(Section::Functions) {
            let f = index.function(i)?;
            m.functions.insert((f.fn_code_key, f.cert_digest), f);
        }
        // (the rows are in order, which a whole collection is made from much faster)
        m.data = (0..index.count(Section::Data)).map(|i| index.data(i).map(|d| (d.data_id, d))).collect::<Result<_, _>>()?;
        for row in index.bytes(Section::Apps).chunks_exact(AppEntry::LEN) {
            let app = AppEntry::decode(&mut WireReader::new(row))?;
            let r = index.recipe(&app)?;
            let ids = |o: Ordinals<'_>| o.iter().map(|n| index.data(n).map(|d| d.data_id)).collect::<Result<Vec<_>, _>>();
            let recipe = RecipeSpec {
                seal: r.seal,
                entry: r.entry,
                main: r.main,
                lang_item: r.lang_item,
                startup: r.startup.iter().collect(),
                cold: r.cold.iter().collect(),
                ctors: r.ctors.iter().collect(),
                order: r.order.iter().collect(),
                data: ids(r.data)?,
                statics: ids(r.statics)?,
                vtables: ids(r.vtables)?,
            };
            checked_range(app.first_binding, app.binding_count, index.count(Section::Bindings), "app slots")?;
            let count = to_usize(app.binding_count, "app slots")?;
            let replacing = matches!(first.get(&app.key), Some(AppChange::Install { .. } | AppChange::Retire { .. }));
            if replacing { base.private.extend(recipe.data_ids()); }
            let mut bindings = Vec::with_capacity(if replacing { 0 } else { count });
            let mut prior = replacing.then(|| HashMap::with_capacity(count));
            for slot in 0..app.binding_count {
                let b = index.binding(&app, slot)?;
                if replacing || ((retiring || !first.is_empty()) && b.fn_code_key.is_zero()) {
                    // A replacement discards identities but checks their ranges and encoding.
                    let row = index.identity(&b)?;
                    if row.tag == crate::jit::pool_link::dictionary::DATA {
                        note_initializer(&mut base.initializers, row)?;
                    } else if retiring && row.tag == crate::jit::pool_link::dictionary::CERT
                        && super::pool_cert::CertRecord::open(row.payload, &row.namespace).map_err(|_| invalid("incumbent certificate"))?.retired() {
                        retired.insert(row.namespace);
                    }
                }
                if let Some(slots) = &mut prior {
                    slots.insert(b.symbol, b.selected);
                } else {
                    let identity = binding_identity(index, &b)?;
                    bindings.push(BindingModel { identity, symbol: b.symbol, fn_code_key: b.fn_code_key, mode: b.mode, selected: b.selected });
                }
            }
            if let Some(slots) = prior { base.before.insert(app.key, slots); }
            m.apps.insert(app.key, AppModel { recipe, bindings });
        }
        m.live = (0..index.count(Section::Live)).map(|i| {
            let row = index.live(i)?;
            let needs = index.live_refs(&row)?.map(|n| Ok(index.live(n)?.key)).collect::<Result<Vec<_>, WireError>>()?;
            Ok(((row.key, index.data(row.record.into())?.data_id), LiveModel { kind: row.kind, tier: row.tier, age: row.age, needs }))
        }).collect::<Result<_, WireError>>()?;
        // A later install cannot hide an earlier upgrade of the same app.
        if !base.private.is_empty() {
            for (key, app) in &m.apps {
                if !base.before.contains_key(key) {
                    for id in app.recipe.data_ids() { base.private.remove(&id); }
                }
            }
            for (_, id) in m.live.keys() { base.private.remove(id); }
        }
        base.retire(&retired);
        Ok(base)
    }

    /// Void every selection of a `retired` certificate and drop its rows,
    /// so no app elects them again.
    fn retire(&mut self, retired: &HashSet<Digest32>) {
        if retired.is_empty() { return; }
        let rows = self.model.functions.len();
        self.model.functions.retain(|(_, cert), _| !retired.contains(cert));
        self.rows_retired = (rows - self.model.functions.len()) as u64;
        let void = |s: &mut Option<Selection>| if s.is_some_and(|s| retired.contains(&s.cert_digest)) { *s = None };
        for b in self.model.apps.values_mut().flat_map(|a| &mut a.bindings) { void(&mut b.selected); }
        for s in self.before.values_mut().flat_map(|slots| slots.values_mut()) { void(s); }
    }

    // Older generic producers supplied no DATA dictionary. Read each overlapping pack once
    // under the planner's lease, including packs already made for another page of this batch.
    fn legacy_initializers<B: PoolReader>(&mut self, data: &[DataCandidate<'_>], inc: Option<&Incumbent<'_, B>>,
        added: &[NewPack], cancel: &dyn Cancel) -> Result<(), PoolOpError> {
        let mut missing = BTreeMap::new();
        for c in data {
            let id = &c.record.data_id;
            if self.initializers.contains_key(id) { continue; }
            if let Some(row) = self.model.data.get(id) {
                missing.entry(row.locator.pack_id).or_insert_with(Vec::new).push(row);
            }
        }
        for (id, rows) in missing {
            let entry = self.model.packs.get(&id).ok_or(invalid("initializer pack"))?;
            let loaded;
            let bytes = if let Some(pack) = added.iter().find(|p| p.entry.pack_id == id) { &pack.bytes }
            else {
                let i = inc.ok_or(invalid("initializer without a base"))?;
                let file = PoolFile { kind: PoolFileKind::Pack, id };
                loaded = read_whole(entry.file_len, cancel, &mut |off, out| i.backend.read_at(i.lease, file, off, out))?;
                &loaded
            };
            let pack = PackStream::open(bytes, entry)?;
            for row in rows {
                let record = DataRecord::decode(pack.record(&row.locator, row.data_id)?)?;
                self.initializers.insert(row.data_id, record.digest(&WireSha)?);
            }
        }
        Ok(())
    }
}

impl IndexModel {
    pub fn decode(index: &Index<'_>) -> Result<IndexModel, WireError> {
        Ok(MergeBase::decode(index, &[], false)?.model)
    }

    /// The one-file root of generation `generation`: one page per non-empty section.
    pub fn encode(&self, generation: u64) -> Result<Vec<u8>, WireError> {
        let sections = self.tables()?;
        let pages: Vec<Page<'_>> = sections.iter().filter(|(_, b)| !b.is_empty()).map(|(section, bytes)| Page { section: *section, bytes: bytes.as_slice() }).collect();
        let mut out: Vec<u8> = Vec::new();
        encode_index(generation, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut out, &NeverCancel)?;
        Ok(out)
    }

    /// The encoded tables in section order: identities stored once per symbol, recipes' data
    /// turned into this table's ordinals.
    pub(super) fn tables(&self) -> Result<[(Section, Vec<u8>); 10], WireError> {
        self.write_tables(None, |_, need| {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
            Ok(bytes)
        })
    }

    /// Open a sink for each section with its byte count when known. All
    /// writers use the same ordinal assignment, checks and canonical rows.
    pub(super) fn write_tables<W: TableWriter + Send>(&self, mut prepared: Option<IdentityTable<'_, W>>,
        open: impl Fn(Section, usize) -> Result<W, WireError>) -> Result<[(Section, W); 10], WireError> {
        if prepared.is_some() && self.apps.len() != 1 { return Err(invalid("identity column owners")); }
        let table = |section, rows: usize, width: usize|
            open(section, rows.checked_mul(width).ok_or(WireError::Overflow { field: "index table" })?);
        let mut packs = table(Section::Packs, self.packs.len(), PackEntry::LEN)?;
        for p in self.packs.values() {
            p.encode(&mut packs)?;
        }
        let projected = prepared.as_ref().is_some_and(|p| p.projected);
        let mut functions = table(Section::Functions, if projected { 0 } else { self.functions.len() }, FunctionEntry::LEN)?;
        if !projected {
            for f in self.functions.values() { f.encode(&mut functions)?; }
        }
        let mut data = table(Section::Data, self.data.len(), DataEntry::LEN)?;
        for d in self.data.values() {
            d.encode(&mut data)?;
        }
        let ordinal: FxHashMap<&Digest32, u64> = self.data.keys().enumerate().map(|(i, id)| (id, i as u64)).collect();
        let ordinals = |ids: &[Digest32]| ids.iter().map(|id| ordinal.get(id).copied().ok_or(invalid("recipe data"))).collect::<Result<Vec<u64>, _>>();
        let count = self.apps.values().try_fold(0usize, |n, a| n.checked_add(a.bindings.len()))
            .ok_or(WireError::Overflow { field: "index table" })?;
        let mut bindings = table(Section::Bindings, if projected { 0 } else { count }, Binding::LEN)?;
        let mut symbols = table(Section::Symbols, count, 8)?;
        let mut apps = table(Section::Apps, self.apps.len(), AppEntry::LEN)?;
        let mut recipes = open(Section::Recipes, 0)?;
        // A desktop page has one app. Its symbols are unique, so the exact size is
        // known and no cross-app identity dictionary is needed.
        let size = if self.apps.len() == 1 && prepared.is_none() {
            self.apps.values().flat_map(|app| &app.bindings).try_fold(0usize, |n, b| n.checked_add(b.identity.len()))
                .ok_or(WireError::Overflow { field: "identity table" })?
        } else { 0 };
        let column = if projected { Section::FastMetadata } else { Section::Identities };
        let mut identities = open(column, size)?;
        let mut stored = (self.apps.len() > 1).then(HashMap::new);
        let mut first = 0u64;
        for (key, app) in &self.apps {
            let n = app.bindings.len() as u64;
            app.recipe.check(n)?;
            if app.recipe.seal.key != *key {
                return Err(invalid("recipe key"));
            }
            let r = &app.recipe;
            let (d, s, v) = (ordinals(&r.data)?, ordinals(&r.statics)?, ordinals(&r.vtables)?);
            let recipe = AppRecipe {
                seal: r.seal,
                entry: r.entry,
                main: r.main,
                lang_item: r.lang_item,
                startup: Ordinals::new(&r.startup),
                cold: Ordinals::new(&r.cold),
                data: Ordinals::new(&d),
                statics: Ordinals::new(&s),
                vtables: Ordinals::new(&v),
                ctors: Ordinals::new(&r.ctors),
                order: Ordinals::new(&r.order),
            };
            let recipe_off = recipes.raw_len() as u64;
            recipe.encode(&mut recipes)?;
            AppEntry { key: *key, first_binding: first, binding_count: n, recipe_off, recipe_len: recipes.raw_len() as u64 - recipe_off }.encode(&mut apps)?;
            let write_symbols = |symbols: &mut W| -> Result<(), WireError> {
                // Keep the high bytes beside the ordinal. Only a prefix tie
                // needs to chase a random binding in the much larger table.
                let mut slots: Vec<_> = app.bindings.iter().enumerate().map(|(i, b)|
                    (u64::from_be_bytes(b.symbol.0[..8].try_into().unwrap()), i)).collect();
                let symbol = |i: usize| &app.bindings[i].symbol;
                sort_rows(&mut slots, pack_workers(), |&(a, i), &(b, j)| a.cmp(&b).then_with(|| symbol(i).cmp(symbol(j))));
                if slots.windows(2).any(|w| w[0].0 == w[1].0 && symbol(w[0].1) == symbol(w[1].1)) {
                    return Err(invalid("duplicate app symbol"));
                }
                for (_, i) in slots { symbols.put_u64(i as u64)?; }
                Ok(())
            };
            // A single app has one copy of each identity in slot order.
            // Its offsets need only the lengths, so identity compression
            // can overlap the permutation and the fixed-width binding rows.
            let mut write_bindings = |mut out: Option<&mut W>| -> Result<_, WireError> {
                let mut end = out.as_ref().map_or(0, |w| w.raw_len() as u64);
                for b in &app.bindings {
                    let (identity_off, identity_len) = if let Some(pair) = stored.as_ref().and_then(|s| s.get(&b.symbol)) {
                        *pair
                    } else {
                        let pair = (end, b.identity.len() as u64);
                        end = end.checked_add(pair.1).ok_or(WireError::Overflow { field: "identity table" })?;
                        if let Some(w) = out.as_mut() { w.put(&b.identity)?; }
                        if let Some(stored) = &mut stored { stored.insert(b.symbol, pair); }
                        pair
                    };
                    Binding { symbol: b.symbol, identity_off, identity_len, fn_code_key: b.fn_code_key, mode: b.mode, selected: b.selected }.encode(&mut bindings)?;
                    if out.is_some() { b.identity.end_row(); }
                }
                Ok(end)
            };
            if prepared.is_some() || size >= PackGoals::PACK_RAW as usize {
                crate::pool::scope(|scope| {
                    let permutation = scope.spawn(|| write_symbols(&mut symbols));
                    let offsets = (!projected).then(|| scope.spawn(|| write_bindings(None)));
                    if let Some(column) = prepared.take() {
                        if column.source.len() != app.bindings.len() || column.source.iter().zip(&app.bindings)
                            .any(|(a, b)| !std::ptr::eq(&*a.identity, &*b.identity)) {
                            return Err(invalid("changed identity column"));
                        }
                        identities = column.writer.join().map_err(|_| invalid("identity compression worker"))??;
                    } else {
                        for b in &app.bindings {
                            identities.put(&b.identity)?;
                            b.identity.end_row();
                        }
                    }
                    permutation.join().map_err(|_| invalid("symbol index worker"))??;
                    if let Some(offsets) = offsets {
                        let len = offsets.join().map_err(|_| invalid("binding index worker"))??;
                        if identities.raw_len() as u64 != len { return Err(invalid("identity column length")); }
                    }
                    Ok::<_, WireError>(())
                })?;
            } else {
                write_symbols(&mut symbols)?;
                write_bindings(Some(&mut identities))?;
            }
            first += n;
        }
        let mut live = table(Section::Live, self.live.len(), LiveRow::LEN)?;
        let mut live_refs = open(Section::LiveRefs, 0)?;
        let needed: FxHashMap<u128, u32> = self.live.iter().zip(0..).filter(|((_, r), _)| r.kind != LiveKind::Code).map(|(((key, _), _), i)| (*key, i)).collect();
        for ((key, record), row) in &self.live {
            let number = |n: usize| u32::try_from(n).map_err(|_| WireError::Overflow { field: "live rows" });
            let record = ordinal.get(record).ok_or(invalid("live record"))?;
            LiveRow { key: *key, record: number(*record as usize)?, kind: row.kind, tier: row.tier, age: row.age, first_ref: number(live_refs.raw_len() / 4)?,
                ref_count: number(row.needs.len())? }.encode(&mut live)?;
            for need in &row.needs { live_refs.put_u32(*needed.get(need).ok_or(invalid("live reference"))?)?; }
        }
        Ok([(Section::Packs, packs), (Section::Functions, functions), (Section::Data, data), (Section::Bindings, bindings),
            (Section::Symbols, symbols), (column, identities), (Section::Apps, apps), (Section::Recipes, recipes),
            (Section::Live, live), (Section::LiveRefs, live_refs)])
    }

    /// Drops function rows no binding selects and packs no row locates into; the rows dropped.
    pub fn prune(&mut self) -> u64 {
        let selected: HashSet<_> = self.apps.values().flat_map(|a| &a.bindings)
            .filter_map(|b| b.selected.as_ref().map(|s| (&b.fn_code_key, &s.cert_digest))).collect();
        let before = self.functions.len();
        self.functions.retain(|(family, cert), _| selected.contains(&(family, cert)));
        if !self.shared.is_empty() {
            let kept: HashSet<_> = self.functions.values().map(|f| f.object_id).collect();
            self.shared.retain(|id| kept.contains(id));
        }
        if !self.live.is_empty() {
            let named: FxHashSet<Digest32> = self.live.keys().map(|(_, record)| *record).collect();
            self.data.retain(|id, _| named.contains(id));
        }
        let used: HashSet<FileId16> = self.functions.values().flat_map(|f| [Some(f.locator.pack_id), f.cert_locator.map(|c| c.pack_id)]).flatten()
            .chain(self.data.values().map(|d| d.locator.pack_id)).collect();
        self.packs.retain(|id, _| used.contains(id));
        (before - self.functions.len()) as u64
    }

    fn rename_pack(&mut self, old: FileId16, new: FileId16) {
        if let Some(mut e) = self.packs.remove(&old) {
            e.pack_id = new;
            self.packs.insert(new, e);
        }
        let fix = |l: &mut FrameLocator| {
            if l.pack_id == old {
                l.pack_id = new;
            }
        };
        for f in self.functions.values_mut() {
            fix(&mut f.locator);
            if let Some(c) = &mut f.cert_locator {
                fix(c);
            }
        }
        for d in self.data.values_mut() {
            fix(&mut d.locator);
        }
    }

    /// The record identities each pack holds live rows for.
    pub fn live_by_pack(&self) -> HashMap<FileId16, HashSet<Digest32>> {
        let mut live: HashMap<FileId16, HashSet<Digest32>> = HashMap::new();
        for f in self.functions.values() {
            live.entry(f.locator.pack_id).or_default().insert(f.object_id);
        }
        for d in self.data.values() {
            live.entry(d.locator.pack_id).or_default().insert(d.data_id);
        }
        live
    }
}

/// The identities of the `wanted` records in locality order: the startup objects several apps
/// share (most apps first, then first use), each app's own startup cohort in launch order, then
/// each app's remaining winners in recipe order, then the rest by identity. An app's startup
/// is its startup slots' winners, then its recipe's data.
pub fn locality_order(apps: &BTreeMap<AppKey, AppModel>, wanted: &HashSet<Digest32>) -> Vec<Digest32> {
    let winner = |app: &AppModel, slot: u64| app.bindings.get(usize::try_from(slot).ok()?)?.selected.map(|s| s.object_id);
    let mut order = Vec::with_capacity(wanted.len());
    let mut left: HashSet<_> = wanted.iter().collect();
    let mut uses = HashMap::new();
    for (at, app) in apps.values().enumerate() {
        for id in app.recipe.startup_slots().filter_map(|s| winner(app, s)).chain(app.recipe.data_ids()) {
            if left.remove(&id) {
                order.push(id);
                if apps.len() > 1 { uses.insert(id, (1usize, at)); }
            } else if let Some((count, last)) = uses.get_mut(&id) {
                if *last != at {
                    *last = at;
                    *count += 1;
                }
            }
        }
    }
    if !uses.is_empty() { order.sort_by_key(|id| std::cmp::Reverse(uses[id].0)); }
    for app in apps.values() {
        order.extend(app.recipe.order.iter().filter_map(|&s| winner(app, s)).filter(|id| left.remove(id)));
    }
    let tail = order.len();
    order.extend(left.into_iter().copied());
    order[tail..].sort_unstable();
    order
}

// ------------------------------------------------------------ the merge

/// A change to the retained apps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppChange {
    /// Installs the app, or replaces the one under its key: its recipe and every binding, each
    /// elected afresh (the incumbent's rows of each family are candidates too).
    Install { recipe: RecipeSpec, bindings: Vec<BindingSpec> },
    /// Re-elects the bindings of an app the incumbent holds, its rows and the batch's candidates.
    Upgrade { key: AppKey },
    /// An O3 or observed-startup change. Ordinals in this proposal name
    /// its own dictionary, which may have diverged from the selected one.
    UpgradeExact { source: SourceFence, recipe: RecipeSpec, bindings: Vec<BindingSpec> },
    /// Drops the app: its bindings stop holding their objects (they turn dead in their packs).
    Retire { key: AppKey },
}

// A later snapshot may know more vtable makers. The dictionary key stays
// fixed even though its authenticated payload (and thus the row digest) changes.
fn merge_vtable(old: &[u8], new: &[u8], record: &DataRecord<'_>) -> Result<Vec<u8>, PoolOpError> {
    use super::pool_data::{DataMeta, Owner};
    use crate::jit::pool_link::dictionary;
    let digest = record.digest(&WireSha)?;
    let read = |bytes: &[u8]| {
        let row = Identity::decode(bytes)?;
        if row.tag != dictionary::DATA || row.namespace != record.data_id || row.payload.get(..32) != Some(&digest.0) {
            return Err(invalid("upgrade data digest"));
        }
        DataMeta::decode(&row.payload[32..], record)
    };
    let (mut a, mut b) = (read(old)?, read(new)?);
    let mut makers = std::mem::take(&mut a.vtable.as_mut().ok_or(invalid("upgrade vtable"))?.makers);
    makers.append(&mut b.vtable.as_mut().ok_or(invalid("upgrade vtable"))?.makers);
    if a.owner == Owner::MadeVtable || b.owner == Owner::MadeVtable {
        a.owner = Owner::MadeVtable;
        b.owner = Owner::MadeVtable;
    }
    if a != b { return Err(PoolOpError::Conflict { what: "vtable metadata", id: record.data_id }); }
    makers.sort_unstable();
    makers.dedup();
    a.vtable.as_mut().unwrap().makers = makers;
    let mut payload = digest.0.to_vec();
    a.encode(&mut payload)?;
    let mut bytes = Vec::new();
    Identity { namespace: record.data_id, tag: dictionary::DATA, payload: &payload }.encode(&mut bytes)?;
    Ok(bytes)
}

impl AppModel {
    /// Keep every incumbent slot stable. Translate a proposal by canonical
    /// symbol, including slots independently appended at the same ordinal.
    fn upgrade(&mut self, source: SourceFence, recipe: &RecipeSpec, bindings: &[BindingSpec], data: &[DataCandidate<'_>]) -> Result<(), PoolOpError> {
        use crate::jit::pool_link::dictionary;
        if self.recipe.seal != recipe.seal || source.seal.is_zero() || source.seal != recipe.seal.source_seal {
            return Err(PoolOpError::SourceMoved);
        }
        recipe.check(bindings.len() as u64)?;
        let mut slots: HashMap<_, _> = self.bindings.iter().enumerate().map(|(i, b)| (b.symbol, i)).collect();
        let mut metadata = HashMap::new();
        for (i, b) in self.bindings.iter().enumerate().filter(|(_, b)| b.fn_code_key.is_zero()) {
            let row = Identity::decode(&b.identity)?;
            if metadata.insert((row.tag, row.namespace), i).is_some() { return Err(invalid("duplicate dictionary entry").into()); }
        }
        let vtables: HashMap<_, _> = data.iter().filter(|d| d.record.kind == StorageKind::Vtable)
            .map(|d| (d.record.data_id, &d.record)).collect();
        let mut seen = HashSet::new();
        let mut remap = Vec::with_capacity(bindings.len());
        for b in bindings {
            let symbol = digest(&b.identity);
            if !seen.insert(symbol) { return Err(invalid("duplicate upgrade symbol").into()); }
            let slot = if let Some(&slot) = slots.get(&symbol) {
                let old = &self.bindings[slot];
                if old.identity != b.identity || old.fn_code_key != b.fn_code_key || old.mode != b.mode {
                    return Err(PoolOpError::Conflict { what: "upgrade binding", id: symbol });
                }
                slot
            } else {
                if b.fn_code_key.is_zero() {
                    let row = Identity::decode(&b.identity)?;
                    if let Some(&slot) = metadata.get(&(row.tag, row.namespace)) {
                        let old = &mut self.bindings[slot];
                        if row.tag != dictionary::DATA || old.mode != b.mode || old.selected.is_some() {
                            return Err(PoolOpError::Conflict { what: "dictionary metadata", id: row.namespace });
                        }
                        let r = vtables.get(&row.namespace).ok_or(invalid("changed data metadata"))?;
                        let identity = merge_vtable(&old.identity, &b.identity, r)?;
                        slots.remove(&old.symbol);
                        *old = BindingModel::new(identity, b.fn_code_key, b.mode, None)?;
                        slots.insert(old.symbol, slot);
                        remap.push(slot as u64);
                        continue;
                    }
                }
                let slot = self.bindings.len();
                self.bindings.push(BindingModel::new(b.identity.clone(), b.fn_code_key, b.mode, None)?);
                slots.insert(symbol, slot);
                slot
            };
            remap.push(slot as u64);
        }
        let slot = |i: u64| remap[i as usize]; // recipe.check bounded every input ordinal
        let old = &mut self.recipe;
        if (old.entry, old.main, old.lang_item) != (slot(recipe.entry), slot(recipe.main), recipe.lang_item.map(slot))
            || !old.ctors.iter().copied().eq(recipe.ctors.iter().copied().map(slot)) {
            return Err(invalid("upgrade launch roots").into());
        }
        // A complete observation replaces the previous window. A writer
        // missing concurrently added slots can only contribute observations.
        let complete = self.bindings.iter().all(|b| b.fn_code_key.is_zero() || seen.contains(&b.symbol));
        for (dst, src) in [(&mut old.startup, &recipe.startup), (&mut old.order, &recipe.order), (&mut old.cold, &recipe.cold)] {
            if complete { dst.clear(); }
            let mut have: HashSet<_> = dst.iter().copied().collect();
            dst.extend(src.iter().copied().map(slot).filter(|s| have.insert(*s)));
        }
        let required: HashSet<_> = old.startup_slots().collect();
        old.cold.retain(|s| !required.contains(s));
        // Data stays keyed by digest until tables() assigns global ordinals.
        let mut roles = HashMap::new();
        for (role, (dst, src)) in [(&mut old.data, &recipe.data), (&mut old.statics, &recipe.statics), (&mut old.vtables, &recipe.vtables)].into_iter().enumerate() {
            for &id in dst.iter() {
                if roles.insert(id, role).is_some() { return Err(invalid("duplicate upgrade data role").into()); }
            }
            for &id in src {
                match roles.insert(id, role) {
                    None => dst.push(id),
                    Some(other) if other != role => return Err(PoolOpError::Conflict { what: "upgrade data role", id }),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// One merge's input: new or upgraded records and the app changes that elect them.
#[derive(Clone, Debug, Default)]
pub struct MergeBatch<'r> {
    pub functions: Vec<FnCandidate<'r>>,
    pub data: Vec<DataCandidate<'r>>,
    pub apps: Vec<AppChange>,
}

#[derive(Default)]
struct BatchProofs {
    stamps: HashMap<Digest32, (TargetArch, BodyFeatureStamp, Digest32)>,
    initializers: FxHashMap<Digest32, Digest32>,
}

impl MergeBatch<'_> {
    /// The launch dictionary is also the source of the stamp for candidates
    /// supplied through the original FnRecord-only producer interface.
    fn proofs(&self) -> Result<BatchProofs, WireError> {
        let mut proofs = BatchProofs::default();
        for change in &self.apps {
            let (AppChange::Install { bindings, .. } | AppChange::UpgradeExact { bindings, .. }) = change else { continue };
            for binding in bindings {
                if !binding.fn_code_key.is_zero() { continue; }
                let id = Identity::decode(&binding.identity)?;
                if id.tag == crate::jit::pool_link::dictionary::CERT {
                    let cert = super::pool_cert::CertRecord::open(id.payload, &id.namespace).map_err(|_| invalid("certificate"))?;
                    if let Some((arch, stamp)) = cert.features() {
                        proofs.stamps.insert(id.namespace, (arch, stamp, cert.summary_digest()));
                    }
                } else if id.tag == crate::jit::pool_link::dictionary::DATA {
                    note_initializer(&mut proofs.initializers, id)?;
                }
                binding.identity.end_row();
            }
        }
        Ok(proofs)
    }
}

/// What one merge (or compaction) did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    /// Records written into new packs, their decoded bytes, and the packs.
    pub records_written: u64,
    pub bytes_written: u64,
    pub packs_written: u64,
    /// Batch records the incumbent already held (each kept its locator, nothing written).
    pub records_reused: u64,
    pub apps_installed: u64,
    pub apps_upgraded: u64,
    pub apps_retired: u64,
    /// Bindings of changed apps whose winner differs from the incumbent's, and those left
    /// compile-only (no proved candidate).
    pub winners_changed: u64,
    pub compile_only: u64,
    /// Bindings of unchanged apps moved to an object that replaced their row, each proved and
    /// elected by that app's own rule.
    pub repointed: Vec<(AppKey, Digest32)>,
    /// Batch objects refused: they would replace a row another binding keeps.
    pub refused: Vec<Digest32>,
    /// Incumbent function rows no binding selects any more, including the retired ones.
    pub rows_dropped: u64,
    /// Incumbent function rows whose certificates retired: a body feature epoch moved.
    pub rows_retired: u64,
    /// Packs a compaction replaced.
    pub packs_retired: u64,
}

/// The next generation, planned and not yet staged.
#[derive(Clone, Debug)]
pub struct MergePlan {
    /// The selector the plan was built from (None: a cold store).
    pub base: Option<SelectorV2>,
    pub model: IndexModel,
    pub packs: Vec<NewPack>,
    /// Whether the next selector advertises the base's current generation as its previous one
    /// (false retires it: its closure is then kept only by leases).
    pub advertise_previous: bool,
    pub report: MergeReport,
}

/// An app's proof that a candidate row serves it: certificate, reads, imports and closure for
/// that app's seal. It sees a new candidate before its placement, so it never reads the locator.
pub type Prove<'p> = dyn FnMut(&AppSeal, &FunctionEntry) -> Result<bool, WireError> + 'p;

/// Plans the generation after `base` (None: a cold store) with `batch` applied. Pure: no I/O.
pub fn merge_generation(base: Option<(&SelectorV2, &Index<'_>)>, batch: &MergeBatch<'_>, prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds)
    -> Result<MergePlan, PoolOpError> {
    merge_retiring(base, false, batch, prove, goals, ids)
}

/// `merge_generation` that first checks, when `retiring`, every certificate of the base against this
/// host's body feature epochs. A certificate sealed before an epoch moved proves nowhere again, so
/// its selections are no incumbents: an upgrade replaces them with what its batch proves or leaves
/// their slots to compile. Every other incumbent keeps the monotonic upgrade guard.
pub fn merge_retiring(base: Option<(&SelectorV2, &Index<'_>)>, retiring: bool, batch: &MergeBatch<'_>,
    prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds) -> Result<MergePlan, PoolOpError> {
    let prior = match base {
        Some((_, index)) => MergeBase::decode(index, &batch.apps, retiring)?,
        None => MergeBase::default(),
    };
    merge_whole(base.map(|(s, _)| *s), prior, batch, prove, goals, ids, &mut |_, _| Ok(true))
}

fn merge_whole(base: Option<SelectorV2>, prior: MergeBase, batch: &MergeBatch<'_>, prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds,
    lines: &mut SameLines<'_>) -> Result<MergePlan, PoolOpError> {
    let (model, packs, report) = merge_model(prior, batch, &batch.proofs()?, prove, goals, ids, lines, None)?;
    Ok(MergePlan { base, model, packs, advertise_previous: true, report })
}

type Fresh<'a, 'r> = HashMap<Digest32, (&'a FnRecord<'r>, Option<&'a BodyFeatureStamp>)>;

/// How far an install looks for a record that already holds a new one's body. Only the rows of a
/// release image can name a record stored under another identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
    None,
    /// Among the install's own new records.
    Install,
    /// And in the packs of the other release images of the store, all of which it reads.
    Store,
}

/// Whether the record at a place has the line table of this new build of it. An edit that only
/// moves a function leaves its identity as it was, but not its lines.
type SameLines<'a> = dyn FnMut(&FnRecord<'_>, &FrameLocator) -> Result<bool, PoolOpError> + 'a;

/// The line tables of an incumbent's packs, each read when first asked for. A body in none of
/// `packs`, the incumbent's, was packed for this very batch, and one without lines has none to compare.
fn stored_lines<'a, B: PoolReader>(inc: Option<&'a Incumbent<'a, B>>, packs: HashSet<FileId16>, cancel: &'a dyn Cancel) -> impl FnMut(&FnRecord<'_>, &FrameLocator) -> Result<bool, PoolOpError> + 'a {
    let mut open = HashMap::new();
    move |body, loc| {
        let Some(inc) = inc.filter(|_| packs.contains(&loc.pack_id) && !body.diag.lines().is_empty()) else { return Ok(true) };
        let (directory, lines) = match open.entry(loc.pack_id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let file = PoolFile { kind: PoolFileKind::Pack, id: loc.pack_id };
                let read = |range: std::ops::Range<u64>| read_whole(range.end - range.start, cancel,
                    &mut |at, out| inc.backend.read_at(inc.lease, file, range.start + at, out));
                let head = read(0..PackLayout::HEAD_LEN as u64)?;
                let layout = PackLayout::parse(&head, FileHeader::decode(&mut WireReader::new(&head))?.file_len)?;
                let (start, end) = layout.tables_range();
                let directory = PackDirectory::open(&layout, read(start..end)?, &WireSha)?;
                let row = layout.row(PackSection::Lines);
                // Damaged tables match no body, so an install stores them again.
                e.insert((directory, layout.lines(&read(row.offset..row.stored_end()?)?, &WireSha).unwrap_or_default()))
            }
        };
        let stored = lines.function(directory.ordinal(loc)?, &body.object_id, body.target_arch, body.text_len)?;
        Ok(stored.encode(body.target_arch, body.text_len)? == body.diag.lines())
    }
}

/// A stored record by its body's digest, its place and its line table's digest.
type StoredTwin = (Digest32, PackEntry, FrameLocator, Digest32);
/// The stored records whose code has one of the given hashes.
type StoredTwins<'a> = dyn FnMut(&FxHashSet<u64>) -> Result<FxHashMap<u64, Vec<StoredTwin>>, PoolOpError> + 'a;

/// The new records that need no bytes of their own.
#[derive(Default)]
struct Sharers {
    /// By the new record each matches.
    new: HashMap<Digest32, Digest32>,
    /// By the place of the stored one.
    stored: HashMap<Digest32, (PackEntry, FrameLocator)>,
}

/// Only bodies of equal code are worth a digest of the whole record.
fn code_hash(r: &FnRecord<'_>) -> u64 {
    use std::hash::Hasher;
    let mut h = crate::fxhash::FxHasher::default();
    h.write(r.code);
    h.finish()
}

/// Takes out of `order` each new record that a stored one or an earlier new one matches in
/// everything but its identity and line table. Each function keeps its own row, certificate, slot,
/// lines and linked code; only the stored bytes are shared, and a reader authenticates them under
/// the row's own identity. A stored pack takes no further table, so its record serves a function
/// whose lines are the same. A startup function keeps its own record, and
/// so does a body below baseline O3, which a promotion would replace alone.
fn share_records(order: &mut Vec<Digest32>, model: &IndexModel, fresh: &Fresh<'_, '_>, stored: &mut StoredTwins<'_>)
    -> Result<Sharers, PoolOpError> {
    let mut hot = HashSet::new();
    for app in model.apps.values() {
        for slot in app.recipe.startup_slots() {
            hot.extend(app.bindings.get(to_usize(slot, "startup slot")?).and_then(|b| b.selected).map(|s| s.object_id));
        }
    }
    let final_body = |r: &FnRecord<'_>| r.verdict.rank.is_baseline_o3();
    let mut by_code: FxHashMap<u64, Vec<(Digest32, StampedFnRecord<'_>)>> = FxHashMap::default();
    for id in order.iter() {
        let Some(&(body, Some(&stamp))) = fresh.get(id) else { continue };
        if final_body(body) { by_code.entry(code_hash(body)).or_default().push((*id, StampedFnRecord { body: *body, stamp })); }
    }
    let stored = stored(&by_code.keys().copied().collect())?;
    let mut sharers = Sharers::default();
    let mut owners = HashMap::new();
    for (code, records) in &by_code {
        let twins = stored.get(code).map_or(&[][..], |t| t);
        if records.len() < 2 && twins.is_empty() { continue; }
        owners.clear();
        for (id, record) in records {
            let body = record.body_digest(&WireSha)?;
            if !hot.contains(id) {
                let lines = digest(record.body.diag.lines());
                if let Some(&(_, pack, at, _)) = twins.iter().find(|t| t.0 == body && t.3 == lines) {
                    sharers.stored.insert(*id, (pack, at));
                    continue;
                }
                if let Some(&owner) = owners.get(&body) {
                    sharers.new.insert(*id, owner);
                    continue;
                }
            }
            owners.entry(body).or_insert(*id);
        }
    }
    order.retain(|id| !sharers.new.contains_key(id) && !sharers.stored.contains_key(id));
    Ok(sharers)
}

/// The twins of `codes` in the cold packs of every release image but those of `key`.
fn stored_twins<B: PoolReader>(inc: &Incumbent<'_, B>, catalog: &CatalogModel, key: &AppKey, codes: &FxHashSet<u64>, cancel: &dyn Cancel)
    -> Result<FxHashMap<u64, Vec<StoredTwin>>, PoolOpError> {
    let mut packs = BTreeSet::new();
    for other in catalog.apps.keys().filter(|k| *k != key && k.target_triple_digest == key.target_triple_digest
        && k.profile_digest == key.profile_digest) {
        packs.extend(catalog.pages(*other, PageKind::Image).flat_map(|p| p.packs.iter().copied()));
    }
    let packs = packs.iter().map(|id| catalog.packs.get(id).copied().ok_or(invalid("image catalog packs"))).collect::<Result<Vec<_>, _>>()?;
    let packs: Vec<_> = packs.into_iter().filter(|p| p.pack_flags == 0).collect();
    let mut twins: FxHashMap<u64, Vec<StoredTwin>> = FxHashMap::default();
    for batch in packs.chunks(pack_workers()) {
        let files = batch.iter().map(|p| {
            let file = PoolFile { kind: PoolFileKind::Pack, id: p.pack_id };
            Ok((*p, read_whole(p.file_len, cancel, &mut |at, out| inc.backend.read_at(inc.lease, file, at, out))?))
        }).collect::<Result<Vec<_>, PoolOpError>>()?;
        let found = crate::pool::scope(|scope| {
            let jobs: Vec<_> = files.iter().map(|(p, bytes)| scope.spawn(move || pack_twins(p, bytes, codes))).collect();
            jobs.into_iter().map(|j| j.join().map_err(|_| invalid("twin worker"))?).collect::<Result<Vec<_>, WireError>>()
        })?;
        for (code, twin) in found.into_iter().flatten() { twins.entry(code).or_default().push(twin); }
    }
    Ok(twins)
}

/// The records of one pack, as `file`, whose code has one of the hashes `codes`.
fn pack_twins(entry: &PackEntry, file: &[u8], codes: &FxHashSet<u64>) -> Result<Vec<(u64, StoredTwin)>, WireError> {
    let pack = match PackStream::open(file, entry) {
        // A pack of another layout has nothing to share.
        Err(WireError::BadVersion { .. }) => return Ok(Vec::new()),
        pack => pack?,
    };
    let mut found = Vec::new();
    for r in pack.tables.records().filter(|r| r.kind == RecordKind::Fn) {
        let frame = pack.starts.partition_point(|&s| s <= r.stream_off) - 1;
        let at = FrameLocator { pack_id: entry.pack_id, frame_id: frame as u64, raw_offset: r.stream_off - pack.starts[frame], raw_len: r.len };
        let bytes = pack.bytes(&at)?;
        let Ok(record) = StampedFnRecord::decode_hot(bytes) else { continue };
        if !record.body.verdict.rank.is_baseline_o3() { continue; }
        let code = code_hash(&record.body);
        if codes.contains(&code) {
            found.push((code, (StampedFnRecord::stored_body_digest(bytes, super::pool_cert::sha)?, *entry, at, digest(&pack.lines(&at, &r.id)?))));
        }
    }
    Ok(found)
}

/// `base` with `batch` applied, the packs of what it adds, and what that did.
/// With `share`, a new record alike another but for its identity is not stored again ([`share_records`]).
fn merge_model(base: MergeBase, batch: &MergeBatch<'_>, proofs: &BatchProofs, prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds,
    lines: &mut SameLines<'_>, share: Option<&mut StoredTwins<'_>>)
    -> Result<(IndexModel, Vec<NewPack>, MergeReport), PoolOpError> {
    goals.check()?;
    let mut report = MergeReport::default();
    let MergeBase { mut model, mut before, image_locations, image_shared, initializers, private, rows_retired } = base;
    for key in batch.apps.iter().map(AppChange::key) {
        if let Some(app) = model.apps.get(&key) {
            before.entry(key).or_insert_with(|| app.bindings.iter().map(|b| (b.symbol, b.selected)).collect());
        }
    }

    // every row a binding may select: the incumbent's, then the batch's new objects
    let mut rows: HashMap<Digest32, FunctionEntry> = HashMap::with_capacity(model.functions.len().max(batch.functions.len()));
    rows.extend(model.functions.values().map(|f| (f.object_id, *f)));
    let mut reused = HashSet::new();
    let mut projections = HashMap::new();
    // Keep references through election. Only a selected object needs a PackRecord.
    let mut fresh = HashMap::with_capacity(batch.functions.len());
    for c in &batch.functions {
        let mut r = c.record;
        let stamp = if let Some((arch, stamp, summary)) = proofs.stamps.get(&r.cert_digest) {
            if *arch != r.target_arch || *stamp != body_feature_stamp(*arch, stamp.ir_feature_mask)? || *summary != c.dep_summary_digest {
                return Err(invalid("stamped candidate proof").into());
            }
            let id = StampedFnRecord { body: r, stamp: *stamp }.digest(&WireSha)?;
            if id != r.object_id {
                // CapturedFn::record offers a schema-1 projection. Preserve
                // that identity only for the producer's proof callback.
                if r.digest(&WireSha)? != r.object_id { return Err(PoolOpError::ForgedObject { id: r.object_id }); }
                projections.insert(id, r.object_id);
                r.object_id = id;
            }
            Some(stamp)
        } else {
            if r.digest(&WireSha)? != r.object_id { return Err(PoolOpError::ForgedObject { id: r.object_id }); }
            None
        };
        if let Some(old) = rows.get(&r.object_id) {
            if old.dep_summary_digest != c.dep_summary_digest {
                return Err(PoolOpError::Conflict { what: "function dependency summary", id: r.object_id });
            }
            if fresh.contains_key(&r.object_id) || reused.contains(&r.object_id) { continue; }
            if lines(&r, &old.locator)? {
                reused.insert(r.object_id);
                continue;
            }
        }
        // A baked image contributes only placement. The capture supplies
        // the verified body, stamp and certificate for this exact digest.
        let kept = match image_locations.get(&r.object_id) {
            Some(&loc) if lines(&r, &loc)? => Some(loc),
            _ => None,
        };
        let locator = if let Some(loc) = kept {
            reused.insert(r.object_id);
            if image_shared.contains(&r.object_id) { model.shared.insert(r.object_id); }
            loc
        } else {
            fresh.insert(r.object_id, (&c.record, stamp));
            model.shared.remove(&r.object_id);
            FrameLocator::default()
        };
        rows.insert(r.object_id, FunctionEntry {
            fn_code_key: r.fn_code_key, cert_digest: r.cert_digest, object_id: r.object_id, verdict: r.verdict,
            locator, cert_locator: None, dep_summary_digest: c.dep_summary_digest,
        });
    }
    drop((image_locations, image_shared));
    let mut prove = |seal: &AppSeal, row: &FunctionEntry| match projections.get(&row.object_id) {
        Some(&object_id) => prove(seal, &FunctionEntry { object_id, ..*row }),
        None => prove(seal, row),
    };
    let mut new_data: BTreeMap<Digest32, (DataEntry, &DataRecord<'_>)> = BTreeMap::new();
    for c in &batch.data {
        let r = &c.record;
        let id = r.data_id;
        let entry = DataEntry { data_id: r.data_id, locator: FrameLocator::default(), size: r.size, align: u64::from(r.align), kind: index_data_kind(r.kind, c.static_item)? };
        if let Some((prev, prev_record)) = new_data.get(&id) {
            if *prev != entry || *prev_record != r {
                return Err(PoolOpError::Conflict { what: "data record", id });
            }
            continue;
        }
        let digest = r.digest(&WireSha)?;
        if proofs.initializers.get(&id).is_some_and(|&wanted| wanted != digest) {
            return Err(PoolOpError::Conflict { what: "initializer digest", id });
        }
        if let Some(old) = model.data.get(&id) {
            let layout = (old.size, old.align, old.kind) == (entry.size, entry.align, entry.kind);
            if layout && initializers.get(&id) == Some(&digest) {
                reused.insert(id);
                continue;
            }
            if reused.contains(&id) { return Err(PoolOpError::Conflict { what: "data record", id }); }
            if !private.contains(&id) {
                return Err(PoolOpError::Conflict { what: if layout { "initializer digest" } else { "data row" }, id });
            }
            // Only superseded recipes named this place. Its old pack stays immutable for
            // readers of that generation. The replacement gets its own fresh locator.
            model.data.remove(&id);
        }
        new_data.insert(id, (entry, r));
    }
    drop((initializers, private));
    report.records_reused = reused.len() as u64;
    drop(reused);

    let mut changed = BTreeSet::new();
    let mut exact = BTreeSet::new();
    let mut replaced: HashSet<Digest32> = HashSet::new();
    for change in &batch.apps {
        match change {
            AppChange::Install { recipe, bindings } => {
                if let Some(old) = model.apps.remove(&recipe.seal.key) {
                    replaced.extend(old.recipe.data_ids());
                }
                let mut slots = Vec::with_capacity(bindings.len());
                for b in bindings {
                    slots.push(BindingModel::new(b.identity.clone(), b.fn_code_key, b.mode, None)?);
                    b.identity.end_row();
                }
                recipe.check(slots.len() as u64)?;
                model.apps.insert(recipe.seal.key, AppModel { recipe: recipe.clone(), bindings: slots });
                changed.insert(recipe.seal.key);
                report.apps_installed += 1;
            }
            AppChange::Upgrade { key } => {
                if !model.apps.contains_key(key) {
                    return Err(PoolOpError::NoApp { key: *key });
                }
                changed.insert(*key);
                report.apps_upgraded += 1;
            }
            AppChange::UpgradeExact { source, recipe, bindings } => {
                let key = recipe.seal.key;
                let app = model.apps.get_mut(&key).ok_or(PoolOpError::NoApp { key })?;
                app.upgrade(*source, recipe, bindings, &batch.data)?;
                exact.insert(key);
                changed.insert(key);
                report.apps_upgraded += 1;
            }
            AppChange::Retire { key } => {
                replaced.extend(model.apps.remove(key).ok_or(PoolOpError::NoApp { key: *key })?.recipe.data_ids());
                changed.remove(key);
                report.apps_retired += 1;
            }
        }
    }

    // what only a replaced entry named has no user left
    for id in model.apps.values().flat_map(|a| a.recipe.data_ids()).chain(batch.data.iter().map(|c| c.record.data_id)) { replaced.remove(&id); }
    for (_, id) in model.live.keys() { replaced.remove(id); }
    model.data.retain(|id, _| !replaced.contains(id));
    drop(replaced);

    let mut by_family: HashMap<&Digest32, Vec<&FunctionEntry>> = HashMap::with_capacity(rows.len());
    for f in rows.values() {
        by_family.entry(&f.fn_code_key).or_insert_with(|| Vec::with_capacity(1)).push(f);
    }
    for objects in by_family.values_mut() {
        objects.sort_unstable_by_key(|row| row.object_id);
    }
    // elect, then settle every (family, certificate) more than one object claims, until stable;
    // each unsettled round refuses at least one batch object, so this ends
    let mut refused: BTreeSet<Digest32> = BTreeSet::new();
    let repoint = loop {
        for key in &changed {
            let Some(app) = model.apps.get_mut(key) else { continue };
            let seal = app.recipe.seal;
            for b in &mut app.bindings {
                let candidates = by_family.get(&b.fn_code_key).into_iter().flatten().copied().filter(|f| !refused.contains(&f.object_id));
                b.selected = select_candidate(b.fn_code_key, b.mode, candidates, |c| prove(&seal, c), &NeverCancel)?.map(FunctionEntry::selection);
            }
        }
        // Most rows have a single claimant. Sort borrowed keys once, keeping the
        // same (family, certificate, object) order for conflicting elections.
        let mut claims: Vec<_> = model.apps.values().flat_map(|a| &a.bindings)
            .filter_map(|b| b.selected.as_ref().map(|s| (&b.fn_code_key, &s.cert_digest, &s.object_id))).collect();
        claims.sort_unstable();
        claims.dedup();
        let mut settled = true;
        let mut repoint = Vec::new();
        for group in claims.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
            if group.len() < 2 {
                continue;
            }
            let row_key = (*group[0].0, *group[0].1);
            let objects = group.iter().map(|o| o.2);
            let best = *objects.clone().filter_map(|o| rows.get(o))
                .max_by(|a, b| a.verdict.preference(&b.verdict).unwrap_or(Order::Equal).then(b.object_id.cmp(&a.object_id)))
                .ok_or(invalid("row claim"))?;
            // every binding on another object of this row must take `best` by its own election
            let mut takes = true;
            'apps: for app in model.apps.values() {
                for b in &app.bindings {
                    let Some(s) = b.selected else { continue };
                    if (b.fn_code_key, s.cert_digest) != row_key || s.object_id == best.object_id {
                        continue;
                    }
                    let own = rows.get(&s.object_id).ok_or(invalid("row claim"))?;
                    let seal = app.recipe.seal;
                    if select_candidate(row_key.0, b.mode, [own, &best], |c| prove(&seal, c), &NeverCancel)?.map(|p| p.object_id) != Some(best.object_id) {
                        takes = false;
                        break 'apps;
                    }
                }
            }
            if takes {
                repoint.push((row_key, best));
            } else {
                let keep = objects.clone().copied().find(|o| !fresh.contains_key(o)).unwrap_or(best.object_id);
                for &o in objects {
                    if o != keep && fresh.contains_key(&o) && refused.insert(o) {
                        report.refused.push(o);
                    }
                }
                settled = false;
            }
        }
        if settled {
            break repoint;
        }
    };
    drop((by_family, refused));
    for (row_key, best) in repoint {
        for (key, app) in model.apps.iter_mut() {
            for b in &mut app.bindings {
                if b.selected.is_some_and(|s| (b.fn_code_key, s.cert_digest) == row_key && s.object_id != best.object_id) {
                    b.selected = Some(best.selection());
                    if !changed.contains(key) {
                        report.repointed.push((*key, b.symbol));
                    }
                }
            }
        }
    }
    for key in exact {
        let app = model.apps.get(&key).ok_or(PoolOpError::NoApp { key })?;
        for slot in app.recipe.startup_slots() {
            if app.bindings.get(to_usize(slot, "upgrade slot")?).and_then(|b| b.selected).is_none() {
                return Err(invalid("unproved upgrade root").into());
            }
        }
        let prior = before.get(&key);
        for binding in &app.bindings {
            let Some(Some(old)) = prior.and_then(|m| m.get(&binding.symbol)) else { continue };
            let chosen = binding.selected.ok_or(invalid("unproved upgrade slot"))?;
            let old = rows.get(&old.object_id).ok_or(invalid("upgrade incumbent"))?;
            let chosen = rows.get(&chosen.object_id).ok_or(invalid("upgrade candidate"))?;
            if old.verdict.better_than(&chosen.verdict) {
                return Err(invalid("upgrade downgrade").into());
            }
        }
        for (ids, kind) in [(&app.recipe.statics, DataKind::Static), (&app.recipe.vtables, DataKind::Vtable)] {
            for id in ids {
                let entry = model.data.get(id).or_else(|| new_data.get(id).map(|p| &p.0));
                if entry.is_none_or(|d| d.kind != kind) { return Err(invalid("upgrade data kind").into()); }
            }
        }
    }
    for key in &changed {
        let prior = before.get(key);
        for b in model.apps.get(key).map_or(&[][..], |a| &a.bindings) {
            report.compile_only += u64::from(b.selected.is_none());
            report.winners_changed += u64::from(prior.and_then(|m| m.get(&b.symbol)) != Some(&b.selected));
        }
    }
    drop(before);

    // the next table is exactly the rows bindings select; write only selected objects no row holds
    let mut functions = BTreeMap::new();
    for b in model.apps.values().flat_map(|a| &a.bindings) {
        if let Some(s) = b.selected {
            let row = rows.get(&s.object_id).ok_or(invalid("binding winner"))?;
            functions.insert((row.fn_code_key, row.cert_digest), *row);
        }
    }
    drop(rows);
    report.rows_retired = rows_retired;
    report.rows_dropped = rows_retired + model.functions.values().filter(|f| functions.get(&(f.fn_code_key, f.cert_digest)).map(|g| g.object_id) != Some(f.object_id)).count() as u64;
    model.functions = functions;
    let wanted: HashSet<Digest32> = model.functions.values().map(|f| f.object_id).filter(|o| fresh.contains_key(o)).chain(new_data.keys().copied()).collect();
    // Even sealed projections retain every canonical winner for later elections.
    drop(projections);
    let mut order = locality_order(&model.apps, &wanted);
    drop(wanted);
    let shared = match share {
        Some(stored) => share_records(&mut order, &model, &fresh, stored)?,
        None => Sharers::default(),
    };
    let mut sharers = LineSharers::new();
    for (id, owner) in &shared.new {
        sharers.entry(*owner).or_default().push((*id, fresh[id].0.diag.lines().to_vec()));
    }
    let (packs, placed) = pack_in_order(&order, |id| {
        if let Some(&(record, stamp)) = fresh.get(id) {
            let body = FnRecord { object_id: *id, ..*record };
            Ok(match stamp {
                Some(&stamp) => PackRecord::Stamped(StampedFnRecord { body, stamp }),
                None => PackRecord::Plain(Record::Fn(body)),
            })
        } else {
            let &(_, r) = new_data.get(id).ok_or(invalid("placed record"))?;
            Ok(PackRecord::Plain(Record::Data(*r)))
        }
    }, &sharers, goals, ids, pack_workers())?;
    drop((order, sharers));
    for f in model.functions.values_mut() {
        if fresh.contains_key(&f.object_id) {
            f.locator = match shared.stored.get(&f.object_id) {
                Some(&(pack, at)) => {
                    model.packs.insert(pack.pack_id, pack);
                    at
                }
                None => *placed.get(shared.new.get(&f.object_id).unwrap_or(&f.object_id)).ok_or(invalid("placed record"))?,
            };
        }
    }
    drop(fresh);
    model.shared.extend(shared.new.into_keys().chain(shared.stored.into_keys()));
    for (id, (mut entry, _)) in new_data {
        entry.locator = *placed.get(&id).ok_or(invalid("placed record"))?;
        model.data.insert(id, entry);
    }
    drop(placed);
    for p in &packs {
        model.packs.insert(p.entry.pack_id, p.entry);
        report.records_written += p.records;
        report.bytes_written += p.raw_len;
    }
    report.packs_written = packs.len() as u64;
    model.prune();
    Ok((model, packs, report))
}

// ------------------------------------------------------------ the merge of a paged store

/// A page a plan writes: its one app's tables, and the page it was made from.
#[derive(Clone, Debug)]
pub struct PageEdit {
    pub model: IndexModel,
    /// a store page: its app and the digest its row names it by (an image has both in its recipe)
    pub store: Option<(AppKey, Digest32)>,
    pub replaces: Option<FileId16>,
    /// The generation that wrote the page whose place it takes; None: it becomes its app's newest.
    pub written: Option<u64>,
}

/// The next generation of a paged store: the base's catalog without what the plan drops, and the
/// pages it writes. Every other page stays as it is, unread.
#[derive(Clone, Debug)]
pub struct PagedPlan {
    pub base: Option<SelectorV2>,
    pub catalog: CatalogModel,
    pub pages: Vec<PageEdit>,
    pub packs: Vec<NewPack>,
    pub advertise_previous: bool,
    pub report: MergeReport,
}

/// The next generation, planned and not yet staged, in the form its store keeps.
#[derive(Clone, Debug)]
pub enum Plan {
    Whole(MergePlan),
    Pages(PagedPlan),
}

impl From<MergePlan> for Plan {
    fn from(p: MergePlan) -> Self { Plan::Whole(p) }
}

impl From<PagedPlan> for Plan {
    fn from(p: PagedPlan) -> Self { Plan::Pages(p) }
}

impl Plan {
    pub fn base(&self) -> Option<SelectorV2> {
        match self { Plan::Whole(p) => p.base, Plan::Pages(p) => p.base }
    }

    /// An app the plan writes.
    pub fn app(&self, key: &AppKey) -> Option<&AppModel> {
        match self { Plan::Whole(p) => p.model.apps.get(key), Plan::Pages(p) => p.pages.iter().find_map(|e| e.model.apps.get(key)) }
    }
}

impl MergeReport {
    fn add(&mut self, r: MergeReport) {
        self.records_written += r.records_written;
        self.bytes_written += r.bytes_written;
        self.packs_written += r.packs_written;
        self.records_reused += r.records_reused;
        self.apps_installed += r.apps_installed;
        self.apps_upgraded += r.apps_upgraded;
        self.apps_retired += r.apps_retired;
        self.winners_changed += r.winners_changed;
        self.compile_only += r.compile_only;
        self.repointed.extend(r.repointed);
        self.refused.extend(r.refused);
        self.rows_dropped += r.rows_dropped;
        self.rows_retired += r.rows_retired;
        self.packs_retired += r.packs_retired;
    }
}

impl AppChange {
    fn key(&self) -> AppKey {
        match self {
            AppChange::Install { recipe, .. } | AppChange::UpgradeExact { recipe, .. } => recipe.seal.key,
            AppChange::Upgrade { key } | AppChange::Retire { key } => *key,
        }
    }
}

/// `merge_generation` for a paged store: each app `batch` changes is merged into its own page.
/// An install starts from the app's newest page, so what that stored already keeps its
/// place, and takes nothing else of it: the data of a page is what its publisher named.
fn merge_pages<B: PoolReader>(inc: Option<&Incumbent<'_, B>>, mut catalog: CatalogModel, batch: &MergeBatch<'_>,
    prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds, share: Share, cancel: &dyn Cancel) -> Result<PagedPlan, PoolOpError> {
    // Each app elects from the full batch, including records offered by another app.
    let proofs = batch.proofs()?;
    let mut changes: BTreeMap<AppKey, Vec<&AppChange>> = BTreeMap::new();
    for change in &batch.apps { changes.entry(change.key()).or_default().push(change); }
    let mut report = MergeReport::default();
    let mut pages: Vec<PageEdit> = Vec::new();
    let mut packs = Vec::new();
    // what another app of the batch names is not this one's
    let mut named: HashMap<Digest32, BTreeSet<AppKey>> = HashMap::new();
    if changes.len() > 1 {
        for change in &batch.apps {
            if let AppChange::Install { recipe, .. } | AppChange::UpgradeExact { recipe, .. } = change {
                for id in recipe.data_ids() { named.entry(id).or_default().insert(recipe.seal.key); }
            }
        }
    }
    let one = changes.len() == 1;
    for (key, changes) in changes {
        let retired = changes.iter().rposition(|c| matches!(c, AppChange::Retire { .. }));
        if retired.is_some() {
            let known = catalog.apps.remove(&key).is_some();
            if !known && !matches!(changes[0], AppChange::Install { .. }) { return Err(PoolOpError::NoApp { key }); }
            report.apps_retired += 1;
        }
        let changes = &changes[retired.map_or(0, |i| i + 1)..];
        let Some(first) = changes.first() else { continue };
        let own = if one && retired.is_none() { Cow::Borrowed(batch) } else {
            Cow::Owned(MergeBatch { functions: batch.functions.clone(), apps: changes.iter().map(|&c| c.clone()).collect(), data: batch.data.iter()
                .filter(|c| named.get(&c.record.data_id).is_none_or(|apps| apps.contains(&key))).copied().collect() })
        };
        let has: Vec<&PageModel> = catalog.pages(key, PageKind::Image).collect();
        let (page, installs) = match first {
            AppChange::Upgrade { .. } | AppChange::UpgradeExact { .. } => (Some(*has.first().ok_or(PoolOpError::NoApp { key })?), false),
            AppChange::Install { .. } | AppChange::Retire { .. } => (has.first().copied(), true),
        };
        let mut prior = if let Some(p) = page {
            let read = match inc.ok_or(invalid("page without a base"))?.read_page(key, p, cancel) {
                // A page of an older layout has nothing an install can reuse.
                Err(PoolOpError::Wire(WireError::BadVersion { .. })) if installs => None,
                read => Some(read?),
            };
            match read {
                None => MergeBase::default(),
                Some(MergePage::Tables(t)) => MergeBase::decode(&t.index()?, &own.apps, false)?,
                Some(MergePage::Image { packs, locations, shared }) => {
                    if !installs { return Err(invalid("release image requires installation").into()); }
                    if packs.iter().zip(&p.packs).any(|(pack, id)| catalog.packs.get(id) != Some(pack)) {
                        return Err(invalid("image catalog packs").into());
                    }
                    let mut base = MergeBase { image_locations: locations, image_shared: shared, ..Default::default() };
                    base.model.packs.extend(packs.into_iter().map(|pack| (pack.pack_id, pack)));
                    base
                }
            }
        } else { MergeBase::default() };
        let model = &mut prior.model;
        let mut keep: HashSet<Digest32> = own.data.iter().map(|c| c.record.data_id).collect();
        for change in &own.apps {
            if let AppChange::Install { recipe, .. } | AppChange::UpgradeExact { recipe, .. } = change { keep.extend(recipe.data_ids()); }
        }
        if !installs { keep.extend(model.data.keys()); }
        // what an app before it placed has its place
        for other in &pages {
            model.packs.extend(other.model.packs.iter().map(|(id, p)| (*id, *p)));
            model.shared.extend(&other.model.shared);
            for (k, f) in &other.model.functions { model.functions.entry(*k).or_insert(*f); }
            for (id, d) in &other.model.data { model.data.entry(*id).or_insert(*d); }
        }
        model.data.retain(|id, _| keep.contains(id));
        drop(keep);
        let replaces = page.filter(|_| !installs).map(|p| p.file);
        prior.legacy_initializers(&own.data, inc, &packs, cancel)?;
        let mut stored = |codes: &FxHashSet<u64>| match inc {
            Some(inc) if share == Share::Store => stored_twins(inc, &catalog, &key, codes, cancel),
            _ => Ok(FxHashMap::default()),
        };
        let share: Option<&mut StoredTwins<'_>> = if installs && share != Share::None { Some(&mut stored) } else { None };
        let (model, new, did) = merge_model(prior, &own, &proofs, prove, goals, ids, &mut stored_lines(inc, catalog.packs.keys().copied().collect(), cancel), share)?;
        report.add(did);
        packs.extend(new);
        pages.push(PageEdit { model, store: None, replaces, written: None });
    }
    Ok(PagedPlan { base: inc.map(|i| i.selector), catalog, pages, packs, advertise_previous: true, report })
}

// ------------------------------------------------------------ staging and publication

/// A plan staged: its packs and root written under fresh identities, and the selector that
/// publishes them.
#[derive(Clone, Debug)]
pub struct StagedPlan {
    pub candidate: SelectorV2,
    pub files: Vec<PoolFile>,
    pub report: MergeReport,
}

/// Fresh 128-bit identities collide only when their source is broken: this many tries is that.
const ID_TRIES: usize = 16;

/// Stages `bytes` as a `kind` file under `*id`, or under a fresh identity while the one tried is
/// taken, present already or in `taken`: a published root only names files its own stage wrote,
/// never one a stage found there (a collector may be sweeping that one).
fn stage_fresh<S: PoolStager>(backend: &S, stage: &mut S::Stage, kind: PoolFileKind, id: &mut FileId16, bytes: &[u8], taken: &[FileId16], ids: &FileIds,
    cancel: &dyn Cancel) -> Result<PoolFile, PoolOpError> {
    for _ in 0..ID_TRIES {
        if !taken.contains(id) {
            let file = PoolFile { kind, id: *id };
            match backend.stage_immutable(stage, file, bytes, cancel) {
                Ok(StageOutcome::Written) => return Ok(file),
                Ok(StageOutcome::Present) | Err(PoolError::Exists) => {}
                Err(e) => return Err(e.into()),
            }
        }
        *id = ids.next();
    }
    Err(PoolError::Exists.into())
}

/// Stages `plan` into `stage`: its packs, the pages it writes, then its root at the generation
/// after its base.
pub fn stage_plan<S: PoolStager>(backend: &S, stage: &mut S::Stage, plan: Plan, ids: &FileIds, cancel: &dyn Cancel) -> Result<StagedPlan, PoolOpError> {
    let base = plan.base();
    let generation = match base {
        Some(s) => s.current.generation.checked_add(1).ok_or(WireError::Overflow { field: "generation" })?,
        None => 1,
    };
    let mut files = Vec::new();
    // a pack the plan names already is never a fresh identity, even when its file is missing
    let mut stage_packs = |packs: &[NewPack], models: &mut [&mut IndexModel], known: &[FileId16], files: &mut Vec<PoolFile>| {
        let named: Vec<FileId16> = models.iter().flat_map(|m| m.packs.keys()).chain(known)
            .filter(|id| !packs.iter().any(|p| p.entry.pack_id == **id)).copied().collect();
        for pack in packs {
            let mut id = pack.entry.pack_id;
            files.push(stage_fresh(backend, stage, PoolFileKind::Pack, &mut id, &pack.bytes, &named, ids, cancel)?);
            if id != pack.entry.pack_id {
                for model in models.iter_mut() { model.rename_pack(pack.entry.pack_id, id); }
            }
        }
        Ok::<(), PoolOpError>(())
    };
    let (root, advertise_previous, report) = match plan {
        Plan::Whole(MergePlan { mut model, packs, advertise_previous, report, .. }) => {
            stage_packs(&packs, &mut [&mut model], &[], &mut files)?;
            (model.encode(generation)?, advertise_previous, report)
        }
        Plan::Pages(PagedPlan { mut catalog, mut pages, packs, advertise_previous, report, .. }) => {
            let known: Vec<FileId16> = catalog.packs.keys().copied().collect();
            stage_packs(&packs, &mut pages.iter_mut().map(|e| &mut e.model).collect::<Vec<_>>(), &known, &mut files)?;
            let taken: Vec<FileId16> = catalog.apps.values().flatten().map(|p| p.file).collect();
            for PageEdit { model, store, replaces, written } in pages {
                let mut id = ids.next();
                // (the page's bytes do not name its file)
                let (key, bytes, mut page) = encode_app_page(&model, store, written.unwrap_or(generation), id)?;
                files.push(stage_fresh(backend, stage, PoolFileKind::Index, &mut id, &bytes, &taken, ids, cancel)?);
                page.file = id;
                catalog.add(key, page, replaces, &model.packs);
            }
            catalog.prune();
            (catalog.encode(generation)?, advertise_previous, report)
        }
    };
    let taken: Vec<FileId16> = base.iter().flat_map(|s| [Some(s.current), s.previous]).flatten().map(|t| t.index_id).collect();
    let mut id = ids.next();
    files.push(stage_fresh(backend, stage, PoolFileKind::Index, &mut id, &root, &taken, ids, cancel)?);
    let tuple = GenTuple { generation, index_id: id, root_len: root.len() as u64, root_sha256: digest(&root) };
    let candidate = match base {
        None => SelectorV2::new(tuple, None)?,
        Some(s) if advertise_previous => s.advance(tuple)?,
        Some(s) => {
            let c = SelectorV2::new(tuple, None)?;
            SelectorV2::validate_advance(Some(&s), &c)?;
            c
        }
    };
    Ok(StagedPlan { candidate, files, report })
}

/// This process's authority to mutate and collect one pool. A publish that ends Unknown freezes
/// it: nothing writes or collects through it again. A remount that reads and verifies the
/// selection starts a fresh gate.
#[derive(Debug, Default)]
pub struct MutationGate {
    frozen: AtomicBool,
}

impl MutationGate {
    pub fn new() -> MutationGate {
        MutationGate::default()
    }

    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::Release);
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<(), PoolOpError> {
        if self.is_frozen() {
            return Err(PoolOpError::Frozen);
        }
        Ok(())
    }
}

/// What every pool write carries: the gate, the identity source, the source fence (a merge's: the
/// fixed fence its batch was certified against; maintenance's: the current one), the attempts a
/// lost compare may take, and the cancel flag.
pub struct Writer<'a> {
    pub gate: &'a MutationGate,
    pub ids: &'a FileIds,
    pub fence: &'a dyn Fn() -> SourceFence,
    pub attempts: u32,
    pub cancel: &'a dyn Cancel,
}

/// The holds an Unknown publish hands back: the lease on the generation the candidate was built
/// from (the old closure) and the stage holding the candidate's files (the new closure). Keep both
/// until a remount reads and verifies which selector is durable.
pub struct UnknownHold<B: PoolReader + PoolStager> {
    pub lease: Option<B::Lease>,
    pub stage: B::Stage,
    pub expected: Option<SelectorV2>,
    pub candidate: SelectorV2,
}

pub enum Published<B: PoolReader + PoolStager> {
    Committed { selector: SelectorV2, report: MergeReport, attempts: u32 },
    Unknown(UnknownHold<B>),
}

impl<B: PoolReader + PoolStager> Published<B> {
    pub fn committed(&self) -> Option<(SelectorV2, &MergeReport)> {
        match self {
            Published::Committed { selector, report, .. } => Some((*selector, report)),
            Published::Unknown(_) => None,
        }
    }
}

/// The generation a planner rebases on, pinned by `lease`.
pub struct Incumbent<'a, B: PoolReader> {
    pub backend: &'a B,
    pub lease: &'a B::Lease,
    pub selector: SelectorV2,
    pub root: Root<'a>,
}

/// An incumbent's root, in the form its store keeps.
pub enum Root<'a> {
    Whole(Index<'a>),
    Pages(Catalog<'a>),
    /// A paged store's root of the schema before pages.
    Old,
}

impl<'a, B: PoolReader> Incumbent<'a, B> {
    /// The one-file index; an error for a paged store.
    pub fn whole(&self) -> Result<&Index<'a>, WireError> {
        match &self.root { Root::Whole(index) => Ok(index), _ => Err(invalid("paged root")) }
    }

    /// The catalog of a paged store: empty over a root of the old schema, whose generation then is
    /// no fallback either.
    pub fn catalog(&self) -> Result<CatalogModel, WireError> {
        match &self.root { Root::Pages(c) => CatalogModel::decode(c), Root::Old => Ok(CatalogModel::default()), Root::Whole(_) => Err(invalid("one-file root")) }
    }

    fn read_page(&self, key: AppKey, page: &PageModel, cancel: &dyn Cancel) -> Result<MergePage, PoolOpError> {
        MergePage::read(self.backend, self.lease, &page.entry(key), cancel)
    }

    pub fn page(&self, key: AppKey, page: &PageModel, cancel: &dyn Cancel) -> Result<IndexModel, PoolOpError> {
        match self.read_page(key, page, cancel)? {
            MergePage::Tables(t) => Ok(IndexModel::decode(&t.index()?)?),
            // Only the startup cohort repacker can rewrite baked images.
            // Leave them and their pack references untouched in the catalog.
            MergePage::Image { .. } => Ok(IndexModel::default()),
        }
    }
}

/// `batch` merged into the generation `inc` (None: a cold store), in the form `backend` keeps.
pub fn plan_merge<B: PoolReader + PoolStager>(backend: &B, inc: Option<&Incumbent<'_, B>>, batch: &MergeBatch<'_>, prove: &mut Prove<'_>,
    goals: &PackGoals, ids: &FileIds, share: Share, cancel: &dyn Cancel) -> Result<Plan, PoolOpError> {
    if !backend.paged_index() {
        let Some(i) = inc else { return Ok(merge_generation(None, batch, prove, goals, ids)?.into()); };
        let mut prior = MergeBase::decode(i.whole()?, &batch.apps, false)?;
        prior.legacy_initializers(&batch.data, inc, &[], cancel)?;
        let mut lines = stored_lines(Some(i), prior.model.packs.keys().copied().collect(), cancel);
        return Ok(merge_whole(Some(i.selector), prior, batch, prove, goals, ids, &mut lines)?.into());
    }
    Ok(plan_pages(inc, batch, prove, goals, ids, share, cancel)?.into())
}

/// The next generation of a paged store: `batch` merged into the images of its apps.
fn plan_pages<B: PoolReader>(inc: Option<&Incumbent<'_, B>>, batch: &MergeBatch<'_>, prove: &mut Prove<'_>, goals: &PackGoals, ids: &FileIds, share: Share, cancel: &dyn Cancel)
    -> Result<PagedPlan, PoolOpError> {
    let catalog = inc.map(Incumbent::catalog).transpose()?.unwrap_or_default();
    let mut plan = merge_pages(inc, catalog, batch, prove, goals, ids, share, cancel)?;
    plan.advertise_previous = !inc.is_some_and(|i| matches!(i.root, Root::Old));
    Ok(plan)
}

/// A complete offline installation has exactly one already checked body
/// per physical family. Its new packs are claimed and its adopted packs
/// are generation-pinned. No displaced app-private row can win here.
pub(super) fn plan_install<B: PoolReader>(inc: Option<&Incumbent<'_, B>>, batch: &MergeBatch<'_>,
    placed: &super::pool_stream::Placements, mut built: Option<PreparedData>, projected: bool, goals: &PackGoals, ids: &FileIds, cancel: &dyn Cancel) -> Result<Plan, PoolOpError> {
    let [AppChange::Install { recipe, bindings }] = batch.apps.as_slice() else { return Err(invalid("streamed install").into()) };
    if !batch.functions.is_empty() || placed.bodies.is_empty() || placed.seal != Some(recipe.seal) {
        return Err(invalid("incomplete pack stream").into());
    }
    let start = std::time::Instant::now();
    let key = recipe.seal.key;
    let mut catalog = inc.map(Incumbent::catalog).transpose()?.unwrap_or_default();
    placed.base.retire(&mut catalog, key, super::pool_index::seal_id(&recipe.seal)?);
    let mut model = IndexModel::default();
    let mut report = placed.report.clone();
    let mut keep = |id| {
        if model.packs.contains_key(&id) { return Ok(()); }
        let entry = placed.heads.get(&id).ok_or(invalid("missing staged pack"))?.entry;
        if entry.pack_id != id || catalog.packs.get(&id).is_some_and(|p| *p != entry) {
            return Err(invalid("conflicting staged pack"));
        }
        model.packs.insert(id, entry);
        Ok(())
    };
    // Metadata rows (including all projected proofs) share the same wire
    // table as executable slots. Validate and hash it in ordinal slices.
    use std::sync::atomic::{AtomicBool, Ordering};
    let per = bindings.len().div_ceil(pack_workers()).max(1);
    // Aliases can select a body from different slices. Mark each selected
    // family at its dense completion index, checking coverage after join.
    let used: Vec<_> = (0..placed.bodies.len()).map(|_| AtomicBool::new(false)).collect();
    let select = |part: &[BindingSpec], capacity: usize| -> Result<_, PoolOpError> {
        let mut slots = Vec::with_capacity(capacity);
        for b in part {
            let selected = if b.fn_code_key.is_zero() { None } else {
                let (i, body) = placed.function(&b.fn_code_key).ok_or(invalid("unplaced body"))?;
                let f = &body.entry;
                if !f.eligible(b.fn_code_key, b.mode) || !super::pool_stream::baseline_tier(f.verdict) {
                    return Err(invalid("ineligible staged body").into());
                }
                used[i].store(true, Ordering::Relaxed);
                Some(f.selection())
            };
            slots.push(BindingModel::new(b.identity.clone(), b.fn_code_key, b.mode, selected)?);
        }
        Ok(slots)
    };
    // Data never depends on the slot election. Build its remaining
    // packs in parallel and join the two sets of referenced files.
    super::pool_io::check_cancel(cancel)?;
    let (slots, (functions, functions_ms), (packs, files, data_ms)) = crate::pool::scope(|scope| {
        let data = scope.spawn(|| {
            let (packs, locations) = match &mut built {
                Some(p) if p.records.len() != batch.data.len() => return Err(invalid("prepared initializers").into()),
                Some(p) => std::mem::take(&mut p.packs),
                None => {
                    let fresh: Vec<_> = batch.data.iter().map(|c| c.record).filter(|d| !placed.data.contains_key(&d.data_id)).map(Record::Data).collect();
                    build_packs(&fresh, goals, ids)?
                }
            };
            let rows = map_data(&batch.data, |i, c| {
                let d = &c.record;
                let id = d.data_id;
                let mut row = DataEntry { data_id: id, locator: FrameLocator::default(), size: d.size,
                    align: u64::from(d.align), kind: index_data_kind(d.kind, c.static_item)? };
                let prepared = built.as_ref().map(|p| p.checked_digest(i, c)).transpose()?;
                let Some(&(old, digest)) = placed.data.get(&id) else {
                    row.locator = *locations.get(&id).ok_or(invalid("missing packed data"))?;
                    return Ok((row, false));
                };
                row.locator = old.locator;
                let actual = match prepared { Some(actual) => actual, None => d.digest(&WireSha)? };
                if old != row || actual != digest { return Err(PoolOpError::Conflict { what: "adopted initializer", id }); }
                Ok((row, true))
            })?;
            let mut files = FxHashSet::default();
            let mut reused = 0;
            for (row, _) in rows.iter().filter(|(_, adopted)| *adopted) {
                files.insert(row.locator.pack_id);
                reused += 1;
            }
            report.records_reused += reused;
            if rows.len() as u64 - reused != locations.len() as u64 { return Err(invalid("unknown packed data").into()); }
            // Most installations arrive already sorted by initializer id.
            model.data = rows.into_iter().map(|(row, _)| (row.data_id, row)).collect();
            if model.data.len() != batch.data.len() { return Err(invalid("duplicate staged data").into()); }
            let named: Vec<_> = recipe.data_ids().collect();
            map_data(&named, |_, id| if model.data.contains_key(id) { Ok(()) } else { Err(invalid("missing staged initializer")) })?;
            Ok::<_, PoolOpError>((packs, files, start.elapsed().as_millis()))
        });
        let functions = scope.spawn(|| {
            let files = map_chunks(&placed.bodies, |part| {
                Ok::<_, WireError>(part.iter().map(|(_, body)| body.entry.locator.pack_id).collect::<FxHashSet<_>>())
            })?;
            for id in files.into_iter().flatten() { keep(id)?; }
            // A projected page carries its function directory in FastColdIndex.
            // Only a retry using the ordinary columns needs the ordered map.
            let mut winners = Vec::with_capacity(if projected { 0 } else { placed.bodies.len() });
            for (_, body) in placed.bodies.iter().filter(|_| !projected) {
                let f = &body.entry;
                let prefix = u64::from_be_bytes(f.fn_code_key.0[..8].try_into().unwrap());
                winners.push((prefix, f));
            }
            sort_rows(&mut winners, pack_workers(), |a, b| a.0.cmp(&b.0).then_with(|| a.1.fn_code_key.cmp(&b.1.fn_code_key)));
            let functions: BTreeMap<_, _> = winners.into_iter().map(|(_, f)| ((f.fn_code_key, f.cert_digest), *f)).collect();
            Ok::<_, PoolOpError>((functions, start.elapsed().as_millis()))
        });
        // Keep the first slice in its final allocation. The others hash
        // their own rows while the two record tables are being built.
        let select = &select;
        let mut parts = bindings.chunks(per);
        let first = parts.next().unwrap_or_default();
        let jobs: Vec<_> = parts.map(|part| scope.spawn(move || select(part, part.len()))).collect();
        let mut slots = select(first, bindings.len())?;
        for job in jobs {
            super::pool_io::check_cancel(cancel)?;
            slots.extend(job.join().map_err(|_| invalid("binding digest worker"))??);
        }
        Ok::<_, PoolOpError>((slots, functions.join().map_err(|_| invalid("winner worker"))??,
            data.join().map_err(|_| invalid("initializer worker"))??))
    })?;
    if (!projected && functions.len() != placed.bodies.len()) || used.into_iter().any(|b| !b.into_inner()) {
        return Err(invalid("unbound packed function").into());
    }
    recipe.check(slots.len() as u64)?;
    for id in files { keep(id)?; }
    model.functions = functions;
    for p in &packs {
        if model.packs.insert(p.entry.pack_id, p.entry).is_some() { return Err(PoolError::Exists.into()); }
        report.packs_written += 1;
        report.records_written += p.records;
        report.bytes_written += p.entry.file_len;
    }
    report.apps_installed = 1;
    report.winners_changed = placed.bodies.len() as u64;
    model.apps.insert(key, AppModel { recipe: recipe.clone(), bindings: slots });
    if crate::run::VERBOSE.load(Ordering::Relaxed) {
        eprintln!("relax pool: placement ms {} (functions {functions_ms}, data {data_ms})", start.elapsed().as_millis());
    }
    let page = PageEdit { model, store: None, replaces: None, written: None };
    Ok(PagedPlan { base: inc.map(|i| i.selector), catalog, pages: vec![page], packs, report,
        advertise_previous: !inc.is_some_and(|i| matches!(i.root, Root::Old)) }.into())
}

/// The next generation of a paged store: `change` merged into its app's store.
pub fn plan_live<B: PoolReader>(inc: Option<&Incumbent<'_, B>>, change: &LiveChange<'_>, goals: &PackGoals, ids: &FileIds, cancel: &dyn Cancel)
    -> Result<PagedPlan, PoolOpError> {
    let mut plan = plan_pages(inc, &MergeBatch::default(), &mut |_, _| Ok(false), goals, ids, Share::None, cancel)?;
    let page = plan.catalog.pages(change.key, PageKind::Store).find(|p| p.seal == change.env).cloned();
    // (a damaged store starts again)
    let model = match page.as_ref().zip(inc).map(|(p, inc)| inc.page(change.key, p, cancel)).transpose() {
        Ok(model) => model.unwrap_or_default(),
        Err(PoolOpError::Wire(_) | PoolOpError::Pool(PoolError::NotFound)) => IndexModel::default(),
        Err(e) => return Err(e),
    };
    let mut read = |pack: &PackEntry| {
        let (inc, file) = (inc?, PoolFile { kind: PoolFileKind::Pack, id: pack.pack_id });
        read_whole(pack.file_len, cancel, &mut |off, out| inc.backend.read_at(inc.lease, file, off, out)).ok()
    };
    let others = plan.catalog.apps.values().flatten().filter(|p| page.as_ref().is_none_or(|own| own.file != p.file));
    let shared = others.flat_map(|p| p.packs.iter().copied()).collect();
    let (model, packs, did) = merge_live(model, change, &plan.catalog.packs, &shared, goals, ids, &mut read)?;
    plan.report.add(did);
    plan.packs.extend(packs);
    plan.pages.push(PageEdit { model, store: Some((change.key, change.env)), replaces: page.map(|p| p.file), written: None });
    Ok(plan)
}

const READ_CHUNK: usize = 1 << 20;

/// The whole of `file` (`len` bytes) read through `read`, a chunk at a time, polling `cancel`.
pub fn read_whole(len: u64, cancel: &dyn Cancel, read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), PoolError>) -> Result<Vec<u8>, PoolOpError> {
    let mut out = Vec::new();
    out.try_reserve_exact(to_usize(len, "file length")?).map_err(|_| PoolError::NoSpace)?;
    out.resize(len as usize, 0);
    for (k, chunk) in out.chunks_mut(READ_CHUNK).enumerate() {
        if cancel.cancelled() {
            return Err(PoolError::Cancelled.into());
        }
        read((k * READ_CHUNK) as u64, chunk)?;
    }
    Ok(out)
}

/// The root `tuple` names, read through `lease`.
pub fn read_root<B: PoolReader>(backend: &B, lease: &B::Lease, tuple: GenTuple, cancel: &dyn Cancel) -> Result<Vec<u8>, PoolOpError> {
    let file = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
    if backend.file_len(lease, file)? != tuple.root_len {
        return Err(invalid("root length").into());
    }
    read_whole(tuple.root_len, cancel, &mut |off, out| backend.read_at(lease, file, off, out))
}

/// Pins the current generation, lets `plan` build the next from it, stages and publishes that.
/// A lost compare re-pins and re-plans from the generation now selected (never replaying a stale
/// root), up to `w.attempts` times. An Unknown outcome freezes the gate and returns the holds.
/// Ok(None): the planner had nothing to do.
pub fn publish_rebased<B, P, N>(backend: &B, w: &Writer<'_>, mut plan: P) -> Result<Option<Published<B>>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
    P: FnMut(Option<&Incumbent<'_, B>>) -> Result<Option<N>, PoolOpError>,
    N: Into<Plan>,
{
    publish_fenced(backend, w, |inc, _| plan(inc))
}

fn publish_fenced<B, P, N>(backend: &B, w: &Writer<'_>, mut plan: P) -> Result<Option<Published<B>>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
    P: FnMut(Option<&Incumbent<'_, B>>, SourceFence) -> Result<Option<N>, PoolOpError>,
    N: Into<Plan>,
{
    let attempts = w.attempts.max(1);
    let source = (w.fence)();
    for attempt in 1..=attempts {
        w.gate.check()?;
        if attempt > 1 && (w.fence)() != source { return Err(PoolOpError::SourceMoved); }
        let lease = backend.pin_generation()?;
        let root;
        let incumbent = match &lease {
            Some(l) => {
                let selector = *l.selector();
                root = read_root(backend, l, selector.current, w.cancel)?;
                let root = match (backend.paged_index(), is_paged(&root)) {
                    (true, true) => Root::Pages(Catalog::decode(&root, selector.current, &WireSha)?),
                    (true, false) if index_schema(&root) == Some(1) => Root::Old,
                    _ => Root::Whole(Index::decode_with(&root, selector.current, &WireSha, w.cancel)?),
                };
                Some(Incumbent { backend, lease: l, selector, root })
            }
            None => None,
        };
        let expected = incumbent.as_ref().map(|i| i.selector);
        let Some(next) = plan(incumbent.as_ref(), source)?.map(Into::into) else { return Ok(None) };
        if next.base() != expected {
            return Err(invalid("plan base").into());
        }
        let mut stage = backend.begin_stage()?;
        let staged = stage_plan(backend, &mut stage, next, w.ids, w.cancel)?;
        w.gate.check()?;
        if (w.fence)() != source { return Err(PoolOpError::SourceMoved); }
        match backend.compare_publish(expected.as_ref(), &source, &staged.candidate)? {
            PublishOutcome::Committed { generation } if generation == staged.candidate.current.generation =>
                return Ok(Some(Published::Committed { selector: staged.candidate, report: staged.report, attempts: attempt })),
            PublishOutcome::Unchanged { observed } => {
                if observed == expected || (w.fence)() != source {
                    return Err(PoolOpError::SourceMoved);
                }
                // another writer moved the selector: the stage's files are orphans for collection
            }
            PublishOutcome::Unknown | PublishOutcome::Committed { .. } => {
                w.gate.freeze();
                return Ok(Some(Published::Unknown(UnknownHold { lease, stage, expected, candidate: staged.candidate })));
            }
        }
    }
    Err(PoolOpError::Contended { attempts })
}

/// Merges `batch` into the current generation and publishes the result ([`plan_merge`],
/// [`publish_rebased`]); each attempt re-elects against the generation it read.
pub fn publish_merge<B>(backend: &B, w: &Writer<'_>, batch: &MergeBatch<'_>, prove: &mut Prove<'_>, goals: &PackGoals) -> Result<Published<B>, PoolOpError>
where
    B: PoolReader + PoolStager + PoolPublisher,
{
    let mut seals = BTreeMap::new();
    publish_fenced(backend, w, |inc, fence| {
        for change in &batch.apps {
            if let AppChange::UpgradeExact { source, .. } = change {
                if *source != fence { return Err(PoolOpError::SourceMoved); }
            }
        }
        let next = plan_merge(backend, inc, batch, &mut *prove, goals, w.ids, Share::None, w.cancel)?;
        for change in &batch.apps {
            let key = change.key();
            let Some(app) = next.app(&key) else { continue };
            let seal = app.recipe.seal;
            // Legacy unfenced batches can contain several independent apps.
            // Never refresh even their ABI or source proof on a lost compare.
            if (fence != SourceFence::default() && fence.seal != seal.source_seal)
                || *seals.entry(key).or_insert(seal) != seal {
                return Err(PoolOpError::SourceMoved);
            }
        }
        Ok(Some(next))
    })?.ok_or(invalid("empty merge").into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cache::pool_index::OpenPage;
    use relax_pool_wire::record::{DiagTail, Table};
    use relax_pool_wire::{TierRank, TierVerdict};
    use std::sync::{Arc, Mutex, MutexGuard};

    pub(crate) fn d(n: u32) -> Digest32 {
        let mut x = [0x5a; 32];
        x[..4].copy_from_slice(&n.to_le_bytes());
        Digest32(x)
    }

    pub(crate) fn family(f: u32) -> Digest32 {
        d(10_000 + f)
    }

    /// A certificate every app accepts.
    pub(crate) fn shared_cert(f: u32, tier: u32) -> Digest32 {
        d(20_000 + f * 8 + tier)
    }

    /// A certificate only app `app` accepts.
    pub(crate) fn app_cert(app: u32, f: u32, tier: u32) -> Digest32 {
        d(100_000 + app * 10_000 + f * 8 + tier)
    }

    /// The fixture's proof: shared certificates serve every app, an app certificate its own app.
    pub(crate) fn prove_fixture(seal: &AppSeal, f: &FunctionEntry) -> Result<bool, WireError> {
        let mut n = [0u8; 4];
        n.copy_from_slice(&f.cert_digest.0[..4]);
        let n = u32::from_le_bytes(n);
        Ok(n < 100_000 || seal.key == key((n - 100_000) / 10_000))
    }

    pub(crate) fn verdict(rank: TierRank) -> TierVerdict {
        let pgo = rank == TierRank::O3Pgo;
        TierVerdict { rank, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: !pgo, capped: false, profile_present: pgo,
            profile_gen: u64::from(pgo) }
    }

    pub(crate) fn code(seed: u32, len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 11 ^ seed.wrapping_mul(40_503)) as u8).collect()
    }

    /// A function record whose object id is its content digest.
    pub(crate) fn fn_record(code: &[u8], fn_code_key: Digest32, cert_digest: Digest32, verdict: TierVerdict) -> FnRecord<'_> {
        let mut r = FnRecord {
            object_id: d(1), fn_code_key, cert_digest, verdict, target_arch: TargetArch::X86_64, abi_flags: 0, code_align: 16, frame_size: 0, entry_off: 0,
            text_len: code.len() as u64, code, syms: Table::new(&[]), relocs: Table::new(&[]), unwind: &[], part: None, diag: DiagTail::EMPTY,
        };
        r.object_id = r.digest(&WireSha).unwrap();
        r
    }

    pub(crate) fn data_record(data_id: Digest32, kind: StorageKind, init: &[u8]) -> DataRecord<'_> {
        let zero = kind.zero_filled();
        DataRecord { data_id, kind, align: 1, size: if zero { 64 } else { init.len() as u64 }, init: if zero { &[] } else { init }, syms: Table::new(&[]),
            relocs: Table::new(&[]), diag: DiagTail::EMPTY }
    }

    pub(crate) fn identity(f: u32) -> Vec<u8> {
        let mut v = Vec::new();
        Identity { namespace: d(7), tag: 1, payload: &f.to_le_bytes() }.encode(&mut v).unwrap();
        v
    }

    pub(crate) fn key(app: u32) -> AppKey {
        AppKey { app_id_digest: d(1000 + app), target_triple_digest: d(2000), profile_digest: d(2001) }
    }

    pub(crate) fn seal(app: u32) -> AppSeal {
        AppSeal { key: key(app), source_seal: d(3000 + app), std_digest: d(3100), abi: d(3101), codegen_id: d(3102), host_provided_abi: d(3103),
            feature_flags: 0, profile_flags: 0, build_env_digest: d(3104) }
    }

    /// App `app` over families `fns` (slot = position): slots below `startup` launch it (slot 0
    /// entry and main), the rest are cold; `data` its launch data.
    pub(crate) fn install(app: u32, fns: &[u32], startup: usize, data: &[Digest32]) -> AppChange {
        let n = fns.len() as u64;
        let recipe = RecipeSpec {
            seal: seal(app), entry: 0, main: 0, lang_item: None, startup: (1..startup as u64).collect(), cold: (startup as u64..n).collect(), ctors: vec![],
            order: (0..n).collect(), data: data.to_vec(), statics: vec![], vtables: vec![],
        };
        AppChange::Install { recipe, bindings: fns.iter().map(|&f| BindingSpec { identity: identity(f).into(), fn_code_key: family(f), mode: LoweringMode::Normal }).collect() }
    }

    /// Owned bodies a batch's records borrow: (family, certificate, rank, code).
    #[derive(Default)]
    pub(crate) struct Bodies(pub Vec<(u32, Digest32, TierRank, Vec<u8>)>);

    impl Bodies {
        pub fn add(&mut self, f: u32, cert: Digest32, rank: TierRank, len: usize) {
            self.0.push((f, cert, rank, code(f * 31 + rank as u32 * 7 + cert.0[2] as u32, len)));
        }

        pub fn candidates(&self) -> Vec<FnCandidate<'_>> {
            self.0.iter().map(|(f, cert, rank, code)| FnCandidate { record: fn_record(code, family(*f), *cert, verdict(*rank)), dep_summary_digest: d(40_000 + f) })
                .collect()
        }
    }

    pub(crate) fn no_cancel() -> &'static NeverCancel {
        &NeverCancel
    }

    pub(crate) fn writer<'a>(gate: &'a MutationGate, ids: &'a FileIds, fence: &'a dyn Fn() -> SourceFence) -> Writer<'a> {
        Writer { gate, ids, fence, attempts: 4, cancel: no_cancel() }
    }

    pub(crate) fn small_goals() -> PackGoals {
        PackGoals { frame_raw: 4096, pack_raw: 64 << 10, dict: None }
    }

    #[test]
    fn prepared_initializers_bind_fresh_and_adopted_contents() {
        use crate::cache::pool_data::{CheckedData, DataMeta, Owner, Provenance};
        let rows = [1, 2].map(|n| {
            let mut bytes = Vec::new();
            data_record(d(n), StorageKind::Data, &[41]).encode(&mut bytes).unwrap();
            (bytes, true)
        });
        let (checked, digests): (Vec<_>, Vec<_>) = rows.iter().enumerate().map(|(i, (bytes, _))| {
            let data_id = d(i as u32 + 1);
            let meta = DataMeta { data_id, owner: Owner::Static, name: None, layout: d(3),
                provenance: Provenance::Bytes, initialized: vec![0..1], vtable: None };
            let (record, digest) = CheckedData::for_publication(bytes, meta).unwrap();
            (record, (data_id, digest))
        }).unzip();
        let mut placed = crate::cache::pool_stream::Placements::default();
        let adopted = DataEntry { data_id: d(2), locator: FrameLocator::default(), size: 1, align: 1, kind: DataKind::Static };
        placed.data.insert(adopted.data_id, (adopted, digests[1].1));
        let prepared = PreparedData::new(&rows, &checked, digests, &placed, &small_goals()).unwrap();
        assert_eq!(prepared.packs.1.len(), 1);
        assert!(prepared.packs.1.contains_key(&d(1)));
        for (i, c) in decode_data(&rows).unwrap().into_iter().enumerate() {
            assert_eq!(prepared.checked_digest(i, &c), c.record.digest(&WireSha));
            let changed = DataCandidate { record: DataRecord { init: &[42], ..c.record }, ..c };
            assert_eq!(prepared.checked_digest(i, &changed), Err(invalid("prepared initializer")));
            assert!(prepared.checked_digest(i, &DataCandidate { static_item: false, ..c }).is_err());
            assert!(prepared.checked_digest(1 - i, &c).is_err());
        }
    }

    pub(crate) fn committed<B: PoolReader + PoolStager>(p: Published<B>) -> (SelectorV2, MergeReport) {
        match p {
            Published::Committed { selector, report, .. } => (selector, report),
            Published::Unknown(_) => panic!("publish ended unknown"),
        }
    }

    /// What the generation `tuple` names holds: its one index, or each app's newest page.
    pub(crate) fn read_model<B: PoolReader>(pool: &B, lease: &B::Lease, tuple: GenTuple) -> IndexModel {
        let root = read_root(pool, lease, tuple, &NeverCancel).unwrap();
        if !is_paged(&root) { return IndexModel::decode(&Index::decode(&root, tuple, &NeverCancel).unwrap()).unwrap(); }
        let catalog = CatalogModel::decode(&Catalog::decode(&root, tuple, &WireSha).unwrap()).unwrap();
        let mut all = IndexModel::default();
        for (key, page) in catalog.apps.iter().map(|(key, pages)| (*key, &pages[0])) {
            let page = OpenPage::read(pool, lease, &page.entry(key), &NeverCancel).unwrap();
            let index = page.index().unwrap();
            index.check(&WireSha, &NeverCancel).unwrap();
            let one = IndexModel::decode(&index).unwrap();
            all.packs.extend(one.packs);
            all.functions.extend(one.functions);
            all.data.extend(one.data);
            all.apps.extend(one.apps);
        }
        all
    }

    /// The selected generation, its closure checked whole: every pack it lists present with its
    /// length and digest, every row's record decoding through its locator to its identity.
    pub(crate) fn check_closure<B: PoolReader>(pool: &B) -> (SelectorV2, IndexModel) {
        let lease = pool.pin_generation().unwrap().expect("a selected generation");
        let s = *lease.selector();
        let model = read_model(pool, &lease, s.current);
        for (id, entry) in &model.packs {
            let file = PoolFile { kind: PoolFileKind::Pack, id: *id };
            let bytes = read_whole(entry.file_len, &NeverCancel, &mut |off, out| pool.read_at(&lease, file, off, out)).unwrap();
            let pack = PackStream::open(&bytes, entry).unwrap();
            for f in model.functions.values().filter(|f| f.locator.pack_id == *id) {
                let bytes = pack.record(&f.locator, f.object_id).unwrap();
                assert_eq!(check_record(bytes, f.object_id, false), Ok(RecordKind::Fn));
            }
            for row in model.data.values().filter(|r| r.locator.pack_id == *id) {
                let Record::Data(r) = Record::decode(pack.record(&row.locator, row.data_id).unwrap()).unwrap() else { panic!("a data row names a function") };
                assert_eq!(index_data_kind(r.kind, row.kind == DataKind::Static), Ok(row.kind));
            }
        }
        (s, model)
    }

    // ------------------------------------------------------------ the faulting fake backend

    #[derive(Clone, Debug)]
    pub(crate) enum MemFile {
        Bytes(Arc<Vec<u8>>),
        /// A logical file of this many bytes and no content (an accounting fixture).
        Sparse(u64),
    }

    impl MemFile {
        pub fn len(&self) -> u64 {
            match self {
                MemFile::Bytes(b) => b.len() as u64,
                MemFile::Sparse(n) => *n,
            }
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct MemState {
        pub selector: Option<SelectorV2>,
        pub files: HashMap<PoolFile, MemFile>,
        pub leases: BTreeMap<u64, SelectorV2>,
        pub stages: BTreeMap<u64, Vec<PoolFile>>,
        pub next: u64,
        /// Mutating steps taken (a stage, a publish, a sweep removal) since the cut was set, and
        /// the cut: the step that fails, before or after doing its work.
        pub steps: u32,
        pub cut: Option<(u32, bool)>,
        /// The kind of the last step taken.
        pub last: Step,
        /// A publish ended Unknown: this mount writes nothing more.
        pub uncertain: bool,
        /// The next publish ends Unknown, the selector swapped (Some(true)) or not.
        pub unknown: Option<bool>,
        pub source: u64,
        /// The store keeps a catalog and a page per app.
        pub paged: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) enum Step {
        #[default]
        None,
        Stage,
        Publish,
        Sweep,
    }

    impl MemState {
        /// Takes the next mutating step: Err before doing it, Ok(true) when it fails after.
        pub fn step(&mut self, kind: Step) -> Result<bool, PoolError> {
            self.steps += 1;
            self.last = kind;
            match self.cut {
                Some((n, false)) if n == self.steps => Err(PoolError::Io),
                Some((n, true)) => Ok(n == self.steps),
                _ => Ok(false),
            }
        }
    }

    /// An in-memory pool with the desktop's semantics (claims first, create-exclusive files, one
    /// compare-and-publish, Unknown after the swap freezing the mount) and a cut at any step.
    #[derive(Clone, Default)]
    pub(crate) struct MemPool {
        pub state: Arc<Mutex<MemState>>,
    }

    pub(crate) struct MemLease {
        state: Arc<Mutex<MemState>>,
        id: u64,
        selector: SelectorV2,
    }

    impl PoolLease for MemLease {
        fn selector(&self) -> &SelectorV2 {
            &self.selector
        }
    }

    impl Drop for MemLease {
        fn drop(&mut self) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).leases.remove(&self.id);
        }
    }

    pub(crate) struct MemStage {
        state: Arc<Mutex<MemState>>,
        id: u64,
    }

    impl Drop for MemStage {
        fn drop(&mut self) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).stages.remove(&self.id);
        }
    }

    impl MemPool {
        pub fn lock(&self) -> MutexGuard<'_, MemState> {
            self.state.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub fn cut(&self, at: Option<(u32, bool)>) {
            let mut st = self.lock();
            st.cut = at;
            st.steps = 0;
        }

        /// A reopen after reading and verifying the selection: writes again.
        pub fn remount(&self) {
            self.lock().uncertain = false;
        }

        pub fn has(&self, file: PoolFile) -> bool {
            self.lock().files.contains_key(&file)
        }
    }

    impl PoolReader for MemPool {
        type Lease = MemLease;

        fn pin_generation(&self) -> Result<Option<MemLease>, PoolError> {
            let mut st = self.lock();
            let Some(selector) = st.selector else { return Ok(None) };
            let id = st.next;
            st.next += 1;
            st.leases.insert(id, selector);
            Ok(Some(MemLease { state: self.state.clone(), id, selector }))
        }

        fn file_len(&self, _: &MemLease, file: PoolFile) -> Result<u64, PoolError> {
            self.lock().files.get(&file).map(MemFile::len).ok_or(PoolError::NotFound)
        }

        fn read_at(&self, _: &MemLease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError> {
            match self.lock().files.get(&file) {
                Some(MemFile::Bytes(b)) => {
                    let end = checked_range(offset, out.len() as u64, b.len() as u64, "pool read")?;
                    out.copy_from_slice(&b[offset as usize..end as usize]);
                    Ok(())
                }
                Some(MemFile::Sparse(_)) => Err(PoolError::Io),
                None => Err(PoolError::NotFound),
            }
        }
    }

    impl PoolStager for MemPool {
        type Stage = MemStage;

        fn paged_index(&self) -> bool { self.lock().paged }

        fn begin_stage(&self) -> Result<MemStage, PoolError> {
            let mut st = self.lock();
            if st.uncertain {
                return Err(PoolError::ReadOnly);
            }
            let id = st.next;
            st.next += 1;
            st.stages.insert(id, Vec::new());
            Ok(MemStage { state: self.state.clone(), id })
        }

        fn stage_immutable(&self, stage: &mut MemStage, file: PoolFile, bytes: &[u8], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError> {
            let mut st = self.lock();
            if st.uncertain {
                return Err(PoolError::ReadOnly);
            }
            if cancel.cancelled() {
                return Err(PoolError::Cancelled);
            }
            st.stages.get_mut(&stage.id).ok_or(PoolError::Io)?.push(file);
            let unclaim = |st: &mut MemState| {
                if let Some(c) = st.stages.get_mut(&stage.id) {
                    c.pop();
                }
            };
            match st.files.get(&file) {
                Some(MemFile::Bytes(b)) if b.as_slice() == bytes => return Ok(StageOutcome::Present),
                Some(_) => {
                    unclaim(&mut st);
                    return Err(PoolError::Exists);
                }
                None => {}
            }
            let after = match st.step(Step::Stage) {
                Ok(after) => after,
                Err(e) => {
                    unclaim(&mut st);
                    return Err(e);
                }
            };
            st.files.insert(file, MemFile::Bytes(Arc::new(bytes.to_vec())));
            if after {
                // as on disk: an error drops the claim, the linked file stays whole
                unclaim(&mut st);
                return Err(PoolError::Io);
            }
            Ok(StageOutcome::Written)
        }
    }

    impl PoolPublisher for MemPool {
        fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError> {
            let mut st = self.lock();
            if st.uncertain {
                return Err(PoolError::ReadOnly);
            }
            let observed = st.selector;
            if observed.as_ref() == Some(candidate) || observed.as_ref() != expected || source.sequence != st.source {
                return Ok(PublishOutcome::Unchanged { observed });
            }
            SelectorV2::validate_advance(observed.as_ref(), candidate)?;
            let root = PoolFile { kind: PoolFileKind::Index, id: candidate.current.index_id };
            if st.files.get(&root).ok_or(PoolError::NotFound)?.len() != candidate.current.root_len {
                return Err(invalid("selected root length").into());
            }
            let after = st.step(Step::Publish)?;
            let swapped = st.unknown.take();
            if swapped != Some(false) {
                st.selector = Some(*candidate);
            }
            if after || swapped.is_some() {
                st.uncertain = true;
                return Ok(PublishOutcome::Unknown);
            }
            Ok(PublishOutcome::Committed { generation: candidate.current.generation })
        }
    }

    /// Every record identity of every pack file in `pool`, with the packs holding it.
    fn physical_copies(pool: &MemPool) -> HashMap<Digest32, u32> {
        let st = pool.lock();
        let mut copies = HashMap::new();
        for (file, bytes) in &st.files {
            let (PoolFileKind::Pack, MemFile::Bytes(b)) = (file.kind, bytes) else { continue };
            let (_, tables) = relax_pool_wire::frame::check_pack(b, &WireSha).unwrap();
            for r in tables.records() {
                *copies.entry(r.id).or_insert(0) += 1;
            }
        }
        copies
    }

    fn ranks(model: &IndexModel, app: u32) -> Vec<TierRank> {
        model.apps[&key(app)].bindings.iter().map(|b| model.functions[&(b.fn_code_key, b.selected.unwrap().cert_digest)].verdict.rank).collect()
    }

    #[test]
    fn pack_shared_launch_then_recipe_order_then_unlisted_data() {
        let mut bodies = Bodies::default();
        for f in 0..7 { bodies.add(f, shared_cert(f, 3), TierRank::O3Baseline, 128); }
        let mut first = install(1, &[0, 1, 2, 3, 4, 7], 2, &[d(8)]);
        let AppChange::Install { recipe, .. } = &mut first else { unreachable!() };
        recipe.order = vec![4, 5, 0, 3, 1, 2]; // slot 5 is compile-only
        let batch = MergeBatch {
            functions: bodies.candidates(),
            data: [11, 9, 10, 8].map(|n| DataCandidate { record: data_record(d(n), StorageKind::Rodata, &[1]), static_item: false }).to_vec(),
            apps: vec![first, install(2, &[1, 5, 4, 6], 2, &[d(9)])],
        };
        let goals = PackGoals { frame_raw: 512, pack_raw: 1024, dict: None };
        let plan = merge_generation(None, &batch, &mut prove_fixture, &goals, &FileIds::seeded(10)).unwrap();
        let f = |i: usize| Record::Fn(batch.functions[i].record);
        let data = |i: usize| Record::Data(batch.data[i].record);
        let expected = [f(1), f(0), data(3), f(5), data(1), f(4), f(3), f(2), f(6), data(2), data(0)];
        assert_eq!(plan.packs, build_packs(&expected, &goals, &FileIds::seeded(10)).unwrap().0);
        assert_eq!((plan.report.records_written, plan.report.compile_only), (11, 1));
    }

    #[test]
    fn index_shares_identities_across_apps_and_refuses_duplicate_slots() {
        let batch = MergeBatch { apps: vec![install(1, &[2, 0], 1, &[]), install(2, &[0, 1], 1, &[])], ..MergeBatch::default() };
        let mut model = merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let AppChange::Install { bindings, .. } = &batch.apps[0] else { unreachable!() };
        assert!(std::ptr::eq(&*bindings[0].identity, &*model.apps[&key(1)].bindings[0].identity));
        let identities = |model: &IndexModel| model.tables().unwrap().into_iter().find(|(s, _)| *s == Section::Identities).unwrap().1;
        assert_eq!(identities(&model), [identity(2), identity(0), identity(1)].concat());
        model.apps.remove(&key(2));
        assert_eq!(identities(&model), [identity(2), identity(0)].concat());
        let prefilled = |model: &IndexModel| crate::pool::scope(|scope| {
            let writer = scope.spawn(|| Ok(bindings.iter().flat_map(|b| b.identity.iter().copied()).collect::<Vec<_>>()));
            model.write_tables(Some(IdentityTable { source: bindings, projected: false, writer }), |_, _| Ok(Vec::new()))
        });
        assert_eq!(prefilled(&model).unwrap(), model.tables().unwrap());
        model.apps.get_mut(&key(1)).unwrap().bindings.swap(0, 1);
        assert_eq!(prefilled(&model).unwrap_err(), invalid("changed identity column"));
        model.apps.get_mut(&key(1)).unwrap().bindings.swap(0, 1);
        let bindings = &mut model.apps.get_mut(&key(1)).unwrap().bindings;
        bindings[1] = bindings[0].clone();
        assert_eq!(model.tables().unwrap_err(), invalid("duplicate app symbol"));
    }

    #[test]
    fn immutable_block_checks_and_parallel_index_offsets_match_wire_identities() {
        let changes = MergeBatch { apps: vec![install(1, &[1, 2], 1, &[])], ..MergeBatch::default() };
        let mut model = merge_generation(None, &changes, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let mut both = identity(1);
        let first = both.len();
        Identity { namespace: d(2), tag: 1, payload: &vec![7; PackGoals::PACK_RAW as usize] }.encode(&mut both).unwrap();
        let end = both.len();
        let block = BindingBlock::new(both, [first, end].into_iter());
        let rows = &mut model.apps.get_mut(&key(1)).unwrap().bindings;
        for (i, row) in rows.iter_mut().enumerate() {
            *row = BindingModel::new(BindingBytes::Block(block.clone(), i), row.fn_code_key, row.mode, None).unwrap();
            assert_eq!(row.symbol, digest(&row.identity));
        }
        let tables = model.tables().unwrap();
        let get = |tag| tables.iter().find(|(t, _)| *t == tag).unwrap().1.as_slice();
        assert_eq!(get(Section::Identities), block.bytes.as_slice());
        let mut reader = relax_pool_wire::WireReader::new(get(Section::Bindings));
        for (i, (off, len)) in [(0, first), (first, end - first)].into_iter().enumerate() {
            let b = Binding::decode(&mut reader).unwrap();
            assert_eq!((b.identity_off, b.identity_len, b.symbol), (off as u64, len as u64, block.rows[i].1));
        }
        reader.finish().unwrap();
    }

    #[test]
    fn feature_stamps_follow_the_used_target_epochs_and_always_include_core() {
        use crate::cache_epoch::IrFeature;
        let x64 = TargetArch::X86_64;
        let mask = IrFeature::Atomics.bit();
        let stamp = body_feature_stamp(x64, mask).unwrap();
        assert_eq!(stamp.ir_feature_mask, mask | IrFeature::CoreAbi.bit());
        assert_eq!(stamp, body_feature_stamp(x64, stamp.ir_feature_mask).unwrap());
        assert_ne!(stamp.feature_epoch, body_feature_stamp(TargetArch::Aarch64, mask).unwrap().feature_epoch);
        assert_ne!(stamp.feature_epoch, body_feature_stamp(x64, 0).unwrap().feature_epoch);
        assert!(body_feature_stamp(x64, 1 << 63).is_err());
        let host = if cfg!(target_arch = "aarch64") { TargetArch::Aarch64 } else { x64 };
        let mut current = body_feature_stamp(host, mask).unwrap();
        assert!(super::super::pool_runtime::host_features_current(host, current));
        current.feature_epoch.0[0] ^= 1;
        assert!(!super::super::pool_runtime::host_features_current(host, current));
        let body = fn_record(&[1; 16], family(1), shared_cert(1, 1), verdict(TierRank::O1));
        let mut stamped = StampedFnRecord { body, stamp };
        stamped.body.object_id = stamped.digest(&WireSha).unwrap();
        let mut builder = PackBuilder::new(64).unwrap();
        let row = builder.push_stamped(&stamped).unwrap();
        let bytes = builder.finish(&WireSha).unwrap();
        let entry = PackEntry { pack_id: FileId16([1; 16]), file_len: bytes.len() as u64, sha256: digest(&bytes), pack_flags: 0 };
        let pack = BlockPack { entry, head_sha256: digest(&bytes[..PackLayout::HEAD_LEN]) };
        let reader = DetachedPack::open(pack, Box::new(move |_, off, out| {
            out.copy_from_slice(&bytes[off as usize..][..out.len()]);
            Ok(())
        }), &NeverCancel).unwrap();
        let loc = FrameLocator { pack_id: entry.pack_id, frame_id: 0, raw_offset: 0, raw_len: row.len };
        let bytes = reader.stamped(&loc, row.id, &NeverCancel).unwrap();
        let back = StampedFnRecord::decode_hot(&bytes).unwrap();
        assert_eq!(back, stamped);
        back.validate_for(x64, 0, stamp.core_abi, |arch, used| Some(body_feature_stamp(arch, used).ok()?.feature_epoch)).unwrap();
    }

    #[test]
    fn locality_order_preserves_unobserved_prelink_order_after_startup_data() {
        let app = |n, ids: &[u32]| {
            let AppChange::Install { mut recipe, bindings } = install(n, ids, 1, &[d(90 + n)]) else { unreachable!() };
            assert!(recipe.startup.is_empty());
            recipe.order.swap(1, 2);
            let bindings = bindings.into_iter().zip(ids).map(|(b, &id)| {
                let selected = Selection { cert_digest: shared_cert(id, 3), object_id: d(id) };
                BindingModel::new(b.identity, b.fn_code_key, b.mode, Some(selected)).unwrap()
            }).collect();
            (key(n), AppModel { recipe, bindings })
        };
        let apps = BTreeMap::from([app(1, &[8, 6, 9, 4]), app(2, &[8, 3, 9])]);
        // Both apps need 8 and 9. Only new records are packed, with unreferenced ids last.
        let wanted = HashSet::from([1, 2, 3, 6, 8, 9, 91, 92].map(d));
        assert_eq!(locality_order(&apps, &wanted), [8, 91, 92, 9, 6, 3, 1, 2].map(d));
        assert_eq!(locality_order(&apps, &HashSet::from([d(6), d(9)])), [d(9), d(6)]);
        assert_eq!(locality_order(&apps, &HashSet::from([d(4)])), [d(4)]);
    }

    /// Two apps sharing 80% of their functions hold one physical copy of each; upgrading the
    /// first O1 -> O3 -> O3+PGO under certificates only it accepts leaves the second's bindings
    /// byte-identical; a writer that loses the compare rebases on the winner and both updates
    /// land; one that always loses gives up honestly after its attempts.
    #[test]
    fn pool_pack_dedup_upgrades_and_rebased_publish() {
        let pool = MemPool::default();
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(1));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let goals = small_goals();
        let a: Vec<u32> = (0..10).collect();
        let b: Vec<u32> = (0..8).chain(10..12).collect();
        let mut o1 = Bodies::default();
        for f in 0..12 {
            o1.add(f, shared_cert(f, 1), TierRank::O1, 600 + 40 * f as usize);
        }
        let (data, images) = ([d(50_000), d(50_001)], [vec![1u8; 48], vec![2u8; 96]]);
        let data_records = [DataCandidate { record: data_record(data[0], StorageKind::Rodata, &images[0]), static_item: false },
            DataCandidate { record: data_record(data[1], StorageKind::Data, &images[1]), static_item: false }];
        let o1c = o1.candidates();
        let pick = |fs: &[u32]| -> Vec<FnCandidate<'_>> { o1c.iter().filter(|c| fs.iter().any(|f| family(*f) == c.record.fn_code_key)).copied().collect() };
        let batch_a = MergeBatch { functions: pick(&a), data: vec![data_records[0]], apps: vec![install(1, &a, 4, &[data[0]])] };
        let (g1, r1) = committed(publish_merge(&pool, &w, &batch_a, &mut prove_fixture, &goals).unwrap());
        assert_eq!((g1.current.generation, r1.records_written, r1.records_reused, r1.compile_only), (1, 11, 0, 0));
        let batch_b = MergeBatch { functions: pick(&b), data: data_records.to_vec(), apps: vec![install(2, &b, 4, &data)] };
        let (g2, r2) = committed(publish_merge(&pool, &w, &batch_b, &mut prove_fixture, &goals).unwrap());
        assert_eq!((g2.previous, r2.records_written, r2.records_reused), (Some(g1.current), 3, 9), "shared bodies and data were written again");
        let copies = physical_copies(&pool);
        assert_eq!(copies.len(), 14);
        assert!(copies.values().all(|&n| n == 1), "a record has two physical copies");
        let (_, m2) = check_closure(&pool);
        let app_b = m2.apps[&key(2)].clone();
        assert_eq!(m2.functions.len(), 12);
        for (rank, tier) in [(TierRank::O3Baseline, 3), (TierRank::O3Pgo, 4)] {
            let mut up = Bodies::default();
            for &f in &a {
                up.add(f, app_cert(1, f, tier), rank, 500 + 30 * f as usize);
            }
            let batch = MergeBatch { functions: up.candidates(), data: vec![], apps: vec![AppChange::Upgrade { key: key(1) }] };
            let (_, r) = committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).unwrap());
            assert_eq!((r.records_written, r.winners_changed, r.repointed.len(), r.refused.len()), (10, 10, 0, 0));
            let (_, m) = check_closure(&pool);
            assert_eq!(ranks(&m, 1), vec![rank; 10]);
            assert_eq!(m.apps[&key(2)], app_b, "upgrading app 1 touched app 2");
            assert_eq!(ranks(&m, 2), vec![TierRank::O1; 10]);
        }
        let (_, m) = check_closure(&pool);
        // app 1's own O1 rows (families 8, 9) and its O3 rows went; app 2's shared O1 rows stay
        assert_eq!(m.functions.len(), 20);
        assert!(!m.functions.contains_key(&(family(8), shared_cert(8, 1))) && m.functions.contains_key(&(family(7), shared_cert(7, 1))));

        // a writer installing app 3 loses its first compare to one upgrading app 2, rebases and lands
        let mut up2 = Bodies::default();
        for &f in &b {
            up2.add(f, app_cert(2, f, 3), TierRank::O3Baseline, 450 + 20 * f as usize);
        }
        let batch_up2 = MergeBatch { functions: up2.candidates(), data: vec![], apps: vec![AppChange::Upgrade { key: key(2) }] };
        let mut c = Bodies::default();
        for f in 20..23 {
            c.add(f, shared_cert(f, 1), TierRank::O2, 700);
        }
        let batch_c = MergeBatch { functions: c.candidates(), data: vec![], apps: vec![install(3, &[20, 21, 22], 2, &[])] };
        let mut calls = 0;
        let published = publish_rebased(&pool, &w, |inc| {
            calls += 1;
            if calls == 1 {
                committed(publish_merge(&pool, &w, &batch_up2, &mut prove_fixture, &goals).unwrap());
            }
            merge_generation(inc.map(|i| (&i.selector, i.whole().unwrap())), &batch_c, &mut prove_fixture, &goals, &ids).map(Some)
        }).unwrap().unwrap();
        let Published::Committed { attempts, selector, .. } = published else { panic!("unknown") };
        assert_eq!((attempts, calls), (2, 2));
        let (s, m) = check_closure(&pool);
        assert_eq!(s, selector);
        assert_eq!(ranks(&m, 1), vec![TierRank::O3Pgo; 10]);
        assert_eq!(ranks(&m, 2), vec![TierRank::O3Baseline; 10], "the rebased writer lost the other's upgrade");
        assert_eq!(ranks(&m, 3), vec![TierRank::O2; 3]);

        // a writer that always loses stops after its attempts, honestly
        let w3 = Writer { attempts: 3, ..writer(&gate, &ids, &fence) };
        let mut n = 0u32;
        let lost = publish_rebased(&pool, &w3, |inc| {
            n += 1;
            let other = MergeBatch { functions: vec![], data: vec![], apps: vec![install(100 + n, &[20], 1, &[])] };
            committed(publish_merge(&pool, &w, &other, &mut prove_fixture, &goals).unwrap());
            merge_generation(inc.map(|i| (&i.selector, i.whole().unwrap())), &batch_c, &mut prove_fixture, &goals, &ids).map(Some)
        });
        assert_eq!(lost.err(), Some(PoolOpError::Contended { attempts: 3 }));
        assert!(!gate.is_frozen());
    }

    #[test]
    fn pool_pack_relinks_stamped_winners_and_replaces_startup_observations() {
        isolated_test!(pool_pack_relinks_stamped_winners_and_replaces_startup_observations);
        use crate::cache::{pool_cert::CertBuilder, pool_runtime::AppFactEnv, pool_symbols::{DefBytes, Node, SymArena}};
        use crate::jit::pool_link::{self, dictionary, PoolHost, PoolLinkRequest};
        let pool = MemPool::default();
        pool.lock().paged = true;
        let (gate, ids, goals) = (MutationGate::new(), FileIds::seeded(912), small_goals());
        let AppChange::Install { mut recipe, mut bindings } = install(1, &[0, 1], 2, &[]) else { unreachable!() };
        let seal = recipe.seal;
        let source = SourceFence { sequence: 0, seal: seal.source_seal };
        let fence = || source;
        let w = writer(&gate, &ids, &fence);
        let facts = AppFactEnv::new(&seal, seal.abi).unwrap();
        let (arch, code) = if cfg!(target_arch = "aarch64") {
            (TargetArch::Aarch64, 0xd65f03c0u32.to_le_bytes())
        } else {
            (TargetArch::X86_64, [0xc3, 0x90, 0x90, 0x90])
        };
        let unwind: Vec<u8> = relax_backend::rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes).collect();
        let mut arena = SymArena::new();
        let mut functions = Vec::new();
        let mut stamped = None;
        for n in 0..2 {
            let slot = arena.intern(d(1), Node::Instance { def: DefBytes(vec![n as u8 + 1].into()), args: vec![] }).unwrap();
            let mut identity = Vec::new();
            arena.identity(d(1), slot, &mut Vec::new()).encode(&mut identity).unwrap();
            bindings[n].identity = identity.into();
            let mut cert = CertBuilder::new().seal(Some(facts.environment)).unwrap();
            let stamp = (n == 0).then(|| cert.stamp(arch, 0).unwrap());
            let mut record = fn_record(&code, family(n as u32), cert.digest(), verdict(TierRank::O1));
            record.target_arch = arch;
            record.unwind = &unwind;
            record.object_id = record.digest(&WireSha).unwrap();
            if let Some(stamp) = stamp {
                let mut r = StampedFnRecord { body: record, stamp };
                r.body.object_id = r.digest(&WireSha).unwrap();
                stamped = Some(r);
            }
            functions.push(FnCandidate { record, dep_summary_digest: cert.summary_digest() });
            bindings.push(BindingSpec { identity: dictionary::row(dictionary::CERT, cert.digest(), &cert.encode()).unwrap().into(),
                fn_code_key: Digest32::ZERO, mode: LoweringMode::Normal });
        }
        let stamped = stamped.unwrap();
        let app = AppChange::Install { recipe: recipe.clone(), bindings: bindings.clone() };
        let mut batch = MergeBatch { functions, apps: vec![app], data: vec![] };
        // The producer offers the v1 projection, but the selected and packed ID
        // must be the same as if it supplied the v2 body directly.
        let projected = batch.functions[0].record.object_id;
        assert_ne!(projected, stamped.body.object_id);
        committed(publish_merge(&pool, &w, &batch, &mut |_, f| Ok(f.fn_code_key != family(0) || f.object_id == projected), &goals).unwrap());
        let (_, initial) = check_closure(&pool);
        assert_eq!(initial.apps[&seal.key].bindings[0].selected.unwrap().object_id, stamped.body.object_id);
        assert_eq!(initial.apps[&seal.key].bindings[1].selected.unwrap().object_id, batch.functions[1].record.object_id);
        recipe.startup = vec![0];
        recipe.cold = vec![1];
        recipe.order = vec![1, 0];
        batch.apps = vec![AppChange::UpgradeExact { source, recipe: recipe.clone(), bindings }];
        batch.functions[0].record = stamped.body;
        let (_, report) = committed(publish_merge(&pool, &w, &batch, &mut |_, _| Ok(true), &goals).unwrap());
        assert_eq!((report.records_reused, report.records_written), (2, 0));
        let (_, model) = check_closure(&pool);
        assert_eq!(model.apps[&seal.key].recipe, recipe);
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let mut linked = pool_link::link(&pool, &PoolLinkRequest { session: &Arc::new(session), seal, source,
            current: Arc::new(std::sync::RwLock::new(source)), dispatch_abi: d(3), routes_allocator: false, host: &PoolHost::default(),
            facts: &facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None }).unwrap();
        linked.unit.retired = true;
        let bridge = linked.unit.hydrate.pool_bridge().unwrap();
        assert_eq!(bridge.installed(linked.main).unwrap().object.entry().unwrap().object_id, stamped.body.object_id);
        batch.functions[0].record.object_id = d(77);
        assert_eq!(publish_merge(&pool, &w, &batch, &mut |_, _| Ok(true), &goals).err(), Some(PoolOpError::ForgedObject { id: d(77) }));
    }

    #[test]
    fn exact_upgrades_heal_retired_incumbents_and_never_downgrade_proved_ones() {
        use crate::cache::{pool_cert::{self, tests::retire, Cert, CertBuilder, Fact, ReadKind, Subject}, pool_runtime::AppFactEnv};
        use crate::jit::pool_link::dictionary;
        use TierRank::{O1, O3Baseline};
        let AppChange::Install { recipe, bindings } = install(1, &[1, 2, 3], 1, &[]) else { unreachable!() };
        let facts = AppFactEnv::new(&recipe.seal, recipe.seal.abi).unwrap();
        let cert = |n: u32| {
            let mut b = CertBuilder::new();
            b.read(ReadKind::Layout, Subject::Key(d(n)), Digest32::ZERO, Fact::legacy(n.into()));
            let mut cert = b.seal(Some(facts.environment)).unwrap();
            cert.stamp(TargetArch::X86_64, 0).unwrap();
            cert
        };
        // O3 baseline winners of families 1 (the root), 2 and 3. A feature epoch has since retired 1 and 3.
        let old = [retire(&cert(1)), cert(2), retire(&cert(3))];
        let fresh = [cert(11), cert(12)];
        let codes: Vec<_> = (0..5).map(|n| code(n, 48)).collect();
        let candidate = |f: u32, cert: &Cert, rank, code| FnCandidate {
            record: fn_record(code, family(f), cert.digest(), verdict(rank)), dep_summary_digest: cert.summary_digest() };
        let install_batch = MergeBatch { apps: vec![AppChange::Install { recipe: recipe.clone(), bindings: bindings.clone() }], data: vec![],
            functions: (1..).zip(&old).map(|(f, c)| candidate(f, c, O3Baseline, &codes[f as usize - 1][..])).collect() };
        let mut model = merge_generation(None, &install_batch, &mut |_, _| Ok(true), &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let app = model.apps.get_mut(&key(1)).unwrap();
        for c in &old {
            let row = dictionary::row(dictionary::CERT, c.digest(), &c.encode()).unwrap();
            app.bindings.push(BindingModel::new(row, Digest32::ZERO, LoweringMode::Normal, None).unwrap());
        }
        let bytes = model.encode(1).unwrap();
        let tuple = GenTuple { generation: 1, index_id: FileId16([1; 16]), root_len: bytes.len() as u64, root_sha256: digest(&bytes) };
        let index = Index::decode_with(&bytes, tuple, &WireSha, &NeverCancel).unwrap();
        let selector = SelectorV2::new(tuple, None).unwrap();
        // The next launch compiled fresh O1 bodies of families 1 and 2 only.
        let source = SourceFence { sequence: 1, seal: recipe.seal.source_seal };
        let upgrade = MergeBatch { apps: vec![AppChange::UpgradeExact { source, recipe, bindings }], data: vec![],
            functions: (1..).zip(&fresh).map(|(f, c)| candidate(f, c, O1, &codes[f as usize + 2][..])).collect() };
        let merge = |retiring, batch: &MergeBatch<'_>, prove: &mut Prove<'_>|
            merge_retiring(Some((&selector, &index)), retiring, batch, prove, &small_goals(), &FileIds::seeded(100));
        let ranks = |plan: &MergePlan| plan.model.apps[&key(1)].bindings.iter().filter(|b| !b.fn_code_key.is_zero())
            .map(|b| b.selected.map(|s| plan.model.functions[&(b.fn_code_key, s.cert_digest)].verdict.rank)).collect::<Vec<_>>();
        // A receiver elects by the same certificate check.
        let certs: HashMap<_, _> = old.iter().chain(&fresh).map(|c| (c.digest(), c)).collect();
        let elect = |plan: &MergePlan, f| {
            let rows: Vec<_> = plan.model.functions.values().copied().collect();
            pool_cert::elect(&family(f), LoweringMode::Normal, &d(9), &rows, &mut |row| certs.get(&row.cert_digest).copied(), &facts)
                .unwrap().map(|row| (row.verdict.rank, row.cert_digest))
        };
        // Unchecked, the publisher elects the retired winners again and every launch misses them.
        let again = merge(false, &upgrade, &mut |_, _| Ok(true)).unwrap();
        assert_eq!(ranks(&again), [Some(O3Baseline); 3]);
        assert_eq!((elect(&again, 1), elect(&again, 3)), (None, None));
        // Retired winners are no incumbents: the root heals to its fresh body, family 3 compiles
        // again, and family 2 keeps its proved O3 baseline body over the fresh O1 one.
        let healed = merge(true, &upgrade, &mut |_, _| Ok(true)).unwrap();
        assert_eq!(ranks(&healed), [Some(O1), Some(O3Baseline), None]);
        // (a retired selection is no incumbent: only the root's winner changed)
        assert_eq!((healed.report.rows_retired, healed.report.rows_dropped, healed.report.winners_changed), (2, 2, 1));
        assert!(healed.model.functions.values().all(|f| !certs[&f.cert_digest].retired()));
        assert_eq!(elect(&healed, 1), Some((O1, fresh[0].digest())));
        assert_eq!(elect(&healed, 2), Some((O3Baseline, old[1].digest())));
        assert_eq!(elect(&healed, 3), None);
        // The upgrade guard still holds every incumbent that proves: a prover that refuses family
        // 2's O3 baseline body cannot downgrade it to O1.
        let downgrade = merge(true, &upgrade, &mut |_, f| Ok(f.cert_digest != old[1].digest()));
        assert_eq!(downgrade.err(), Some(PoolOpError::Wire(WireError::Invalid { field: "upgrade downgrade" })));
        // Nor does a launch root go unproved when nothing replaces its retired body.
        let rootless = MergeBatch { functions: upgrade.functions[1..].to_vec(), ..upgrade.clone() };
        let refused = merge(true, &rootless, &mut |_, _| Ok(true));
        assert_eq!(refused.err(), Some(PoolOpError::Wire(WireError::Invalid { field: "unproved upgrade root" })));
    }

    #[test]
    fn pool_vtable_upgrades_merge_makers_without_duplicate_dictionary_rows() {
        use crate::cache::pool_data::{DataMeta, Owner, Provenance, Vtable};
        use crate::jit::pool_link::dictionary;
        let record = DataRecord { align: 8, ..data_record(d(30), StorageKind::Vtable, &[0; 24]) };
        let row = |maker, owner, layout| {
            let meta = DataMeta { data_id: record.data_id, owner, name: Some("table".into()), layout,
                provenance: Provenance::Words, initialized: vec![0..24],
                vtable: Some(Vtable { concrete: d(1), dyn_type: d(2), made: d(3), makers: vec![maker] }) };
            let mut payload = record.digest(&WireSha).unwrap().0.to_vec();
            meta.encode(&mut payload).unwrap();
            BindingSpec { identity: dictionary::row(dictionary::DATA, record.data_id, &payload).unwrap().into(),
                fn_code_key: Digest32::ZERO, mode: LoweringMode::Normal }
        };
        let AppChange::Install { mut recipe, mut bindings } = install(1, &[1], 1, &[]) else { unreachable!() };
        recipe.vtables.push(record.data_id);
        bindings.push(row(d(4), Owner::MadeVtable, d(6)));
        let mut app = AppModel { recipe: recipe.clone(), bindings: bindings.iter()
            .map(|b| BindingModel::new(b.identity.clone(), b.fn_code_key, b.mode, None).unwrap()).collect() };
        let source = SourceFence { sequence: 1, seal: recipe.seal.source_seal };
        let data = [DataCandidate { record, static_item: false }];
        bindings[1] = row(d(5), Owner::Named, d(6));
        app.upgrade(source, &recipe, &bindings, &data).unwrap();
        assert_eq!(app.bindings.len(), 2);
        let id = Identity::decode(&app.bindings[1].identity).unwrap();
        let meta = DataMeta::decode(&id.payload[32..], &record).unwrap();
        assert_eq!(meta.owner, Owner::MadeVtable);
        let mut expected = [d(4), d(5)];
        expected.sort_unstable();
        assert_eq!(meta.vtable.unwrap().makers, expected);
        bindings[1] = row(d(5), Owner::Named, d(7));
        assert!(app.upgrade(source, &recipe, &bindings, &data).is_err());
    }

    #[test]
    fn replacement_checks_identities_without_materializing_old_slots() {
        let batch = MergeBatch { apps: vec![install(1, &[0, 1], 1, &[])], ..MergeBatch::default() };
        let mut model = merge_generation(None, &batch, &mut prove_fixture, &small_goals(), &FileIds::seeded(10)).unwrap().model;
        let open = |model: &IndexModel| {
            let (key, bytes, page) = encode_app_page(model, None, 1, FileId16([1; 16])).unwrap();
            OpenPage::open(bytes, &page.entry(key), &NeverCancel).unwrap()
        };
        let page = open(&model);
        let index = page.index().unwrap();
        let prior = MergeBase::decode(&index, &batch.apps, false).unwrap();
        assert!(prior.model.apps[&key(1)].bindings.is_empty());
        assert_eq!(prior.before[&key(1)].len(), 2);
        assert_eq!(prior.before[&key(1)][&digest(&identity(1))], None);
        assert_eq!(IndexModel::decode(&index).unwrap(), model);

        // Even a freshly sealed page can contain a malformed identity.
        model.apps.get_mut(&key(1)).unwrap().bindings[1].identity = vec![0].into();
        let page = open(&model);
        let index = page.index().unwrap();
        assert_eq!(MergeBase::decode(&index, &batch.apps, false).err(), Some(IndexModel::decode(&index).unwrap_err()));
    }

    #[test]
    fn reinstall_changes_only_private_initializers_and_preserves_leased_packs() {
        use crate::cache::pool_data::{DataMeta, Owner, Provenance};
        use crate::jit::pool_link::dictionary;
        for (paged, authenticated) in [(false, true), (true, true), (false, false), (true, false)] {
            let pool = MemPool::default();
            pool.lock().paged = paged;
            let (gate, ids, goals) = (MutationGate::new(), FileIds::seeded(912), small_goals());
            let fence = SourceFence::default;
            let w = writer(&gate, &ids, &fence);
            let id = d(12);
            let initial = data_record(id, StorageKind::Rodata, &[9; 8]);
            let changed = data_record(id, StorageKind::Rodata, &[7; 8]);
            let resized = DataRecord { align: 16, ..data_record(id, StorageKind::Rodata, &[5; 32]) };
            let publish = |apps: &[u32], record: DataRecord<'_>| {
                let apps = apps.iter().map(|&n| {
                    let mut change = install(n, &[0], 1, &[id]);
                    let AppChange::Install { bindings, .. } = &mut change else { unreachable!() };
                    if authenticated {
                        let mut payload = record.digest(&WireSha).unwrap().0.to_vec();
                        DataMeta { data_id: id, owner: Owner::Content, layout: d(record.align), name: None,
                            provenance: Provenance::Bytes, initialized: vec![0..record.size], vtable: None }.encode(&mut payload).unwrap();
                        bindings.push(BindingSpec { identity: dictionary::row(dictionary::DATA, id, &payload).unwrap().into(),
                            fn_code_key: Digest32::ZERO, mode: LoweringMode::Normal });
                    }
                    change
                }).collect();
                let batch = MergeBatch { apps, data: vec![DataCandidate { record, static_item: false }], functions: vec![] };
                publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals)
            };
            let read = |lease: &MemLease, app| {
                let tuple = lease.selector().current;
                let model = if paged {
                    let root = read_root(&pool, lease, tuple, &NeverCancel).unwrap();
                    let catalog = CatalogModel::decode(&Catalog::decode(&root, tuple, &WireSha).unwrap()).unwrap();
                    let page = OpenPage::read(&pool, lease, &catalog.apps[&key(app)][0].entry(key(app)), &NeverCancel).unwrap();
                    IndexModel::decode(&page.index().unwrap()).unwrap()
                } else { read_model(&pool, lease, tuple) };
                assert_eq!(model.apps[&key(app)].recipe.data, [id]);
                let row = model.data[&id];
                let file = PoolFile { kind: PoolFileKind::Pack, id: row.locator.pack_id };
                let MemFile::Bytes(bytes) = pool.lock().files[&file].clone() else { unreachable!() };
                let pack = PackStream::open(&bytes, &model.packs[&file.id]).unwrap();
                (row, DataRecord::decode(pack.record(&row.locator, id).unwrap()).unwrap().init.to_vec())
            };
            let lease = || pool.pin_generation().unwrap().unwrap();
            assert_eq!(committed(publish(&[1, 2], initial).unwrap()).1.records_written, 1);
            let old = lease();
            let first = read(&old, 1);
            assert_eq!(first, read(&old, 2));
            if !paged {
                // A whole index has a single row shared by both apps. The second app still needs it.
                for (record, what) in [(changed, "initializer digest"), (resized, "data row")] {
                    assert_eq!(publish(&[1], record).err(), Some(PoolOpError::Conflict { what, id }));
                    assert_eq!(lease().selector(), old.selector());
                }
                let retire = MergeBatch { apps: vec![AppChange::Retire { key: key(2) }], ..MergeBatch::default() };
                committed(publish_merge(&pool, &w, &retire, &mut prove_fixture, &goals).unwrap());
            }
            for record in [changed, resized] {
                let (_, report) = committed(publish(&[1], record).unwrap());
                assert_eq!((report.records_written, report.records_reused), (1, 0));
                let (row, bytes) = read(&lease(), 1);
                assert_eq!((row.size, row.align, bytes.as_slice()), (record.size, u64::from(record.align), record.init));
                assert_ne!(row.locator, first.0.locator);
                let (_, report) = committed(publish(&[1], record).unwrap());
                assert_eq!((report.records_written, report.records_reused), (0, 1));
                assert_eq!(read(&lease(), 1).0, row);
                assert_eq!(read(&old, 1), first);
                if paged { assert_eq!(read(&lease(), 2), first); }
            }
        }
    }

    #[test]
    fn reinstall_preserves_winner_history_and_reclaims_old_data() {
        for paged in [false, true] {
            let pool = MemPool::default();
            pool.lock().paged = paged;
            let (gate, ids, goals) = (MutationGate::new(), FileIds::seeded(912), small_goals());
            let fence = SourceFence::default;
            let w = writer(&gate, &ids, &fence);
            let mut bodies = Bodies::default();
            bodies.add(0, shared_cert(0, 3), TierRank::O3Baseline, 200);
            let first = MergeBatch {
                functions: bodies.candidates(),
                data: vec![DataCandidate { record: data_record(d(12), StorageKind::Rodata, &[9; 8]), static_item: false }],
                apps: vec![install(1, &[0, 1], 1, &[d(12)])],
            };
            let (old, _) = committed(publish_merge(&pool, &w, &first, &mut prove_fixture, &goals).unwrap());
            // Both the O3 winner and the explicit compile-only slot survive.
            let again = MergeBatch { apps: vec![install(1, &[0, 1], 1, &[])], ..MergeBatch::default() };
            let (new, report) = committed(publish_merge(&pool, &w, &again, &mut prove_fixture, &goals).unwrap());
            assert_eq!(new.previous, Some(old.current));
            assert_eq!((report.winners_changed, report.compile_only, report.records_written), (0, 1, 0));
            let (_, model) = check_closure(&pool);
            assert!(model.data.is_empty());
            assert_eq!(model.apps[&key(1)].bindings[0].selected.unwrap().object_id, first.functions[0].record.object_id);
        }
    }

    #[test]
    fn exact_upgrades_merge_concurrent_slots_and_observations_by_symbol() {
        for paged in [false, true] {
            let pool = MemPool::default();
            pool.lock().paged = paged;
            pool.lock().source = 7;
            let source = SourceFence { sequence: 7, seal: seal(1).source_seal };
            let (gate, ids, goals) = (MutationGate::new(), FileIds::seeded(901), small_goals());
            let fence = || source;
            let w = writer(&gate, &ids, &fence);
            let mut initial = Bodies::default();
            for f in [0, 1] { initial.add(f, shared_cert(f, 1), TierRank::O1, 200); }
            let batch = MergeBatch { functions: initial.candidates(), data: vec![], apps: vec![install(1, &[0, 1], 1, &[])] };
            committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).unwrap());

            // Both add a different slot 2. One writer also reordered its
            // original slots. Its startup observation must follow the symbol.
            let exact = |fns: &[u32], entry, startup: Vec<u64>, cold, id| {
                let AppChange::Install { mut recipe, bindings } = install(1, fns, 1, &[id]) else { unreachable!() };
                recipe.entry = entry;
                recipe.main = entry;
                recipe.startup = startup;
                recipe.cold = cold;
                AppChange::UpgradeExact { source, recipe, bindings }
            };
            let mut other = Bodies::default();
            other.add(2, shared_cert(2, 1), TierRank::O1, 200);
            other.add(0, shared_cert(0, 3), TierRank::O3Baseline, 200);
            let mut mine = Bodies::default();
            mine.add(3, shared_cert(3, 3), TierRank::O3Baseline, 200);
            let data = |id| DataCandidate { record: data_record(id, StorageKind::Rodata, &[9; 8]), static_item: false };
            let first = MergeBatch { functions: other.candidates(), data: vec![data(d(12))],
                apps: vec![exact(&[0, 1, 2], 0, vec![1], vec![2], d(12))] };
            let second = MergeBatch { functions: mine.candidates(), data: vec![data(d(11))],
                apps: vec![exact(&[1, 0, 3], 1, vec![2], vec![0], d(11))] };
            let mut raced = false;
            let result = publish_merge(&pool, &w, &second, &mut |s, row| {
                if !raced {
                    raced = true;
                    committed(publish_merge(&pool, &w, &first, &mut prove_fixture, &goals).unwrap());
                }
                prove_fixture(s, row)
            }, &goals).unwrap();
            assert!(matches!(result, Published::Committed { attempts: 2, .. }));
            let (selector, model) = check_closure(&pool);
            let app = &model.apps[&key(1)];
            assert_eq!(app.bindings.iter().map(|b| b.symbol).collect::<Vec<_>>(), [0, 1, 2, 3].map(|i| digest(&identity(i))));
            assert_eq!(app.recipe.startup, [1, 3]);
            assert_eq!(app.recipe.cold, [2]);
            assert_eq!(app.recipe.order, [0, 1, 2, 3]);
            assert_eq!(app.recipe.data, [d(12), d(11)]);
            assert_eq!(ranks(&model, 1), [TierRank::O3Baseline, TierRank::O1, TierRank::O1, TierRank::O3Baseline]);
            let mut bad = second.clone();
            let AppChange::UpgradeExact { recipe, .. } = &mut bad.apps[0] else { unreachable!() };
            recipe.seal.abi = d(99);
            assert_eq!(publish_merge(&pool, &w, &bad, &mut prove_fixture, &goals).err(), Some(PoolOpError::SourceMoved));
            let mut bad = second.clone();
            let AppChange::UpgradeExact { bindings, .. } = &mut bad.apps[0] else { unreachable!() };
            bindings[0].fn_code_key = family(9);
            assert!(matches!(publish_merge(&pool, &w, &bad, &mut prove_fixture, &goals), Err(PoolOpError::Conflict { .. })));
            // A later install must not hide an earlier upgrade's conflict with an incumbent slot.
            bad.apps.push(install(1, &[0, 1], 1, &[]));
            assert!(matches!(publish_merge(&pool, &w, &bad, &mut prove_fixture, &goals), Err(PoolOpError::Conflict { what: "upgrade binding", .. })));
            assert!(publish_merge(&pool, &w, &second, &mut |_, _| Ok(false), &goals).is_err());
            let wrong = || SourceFence { seal: d(90), ..source };
            let legacy = MergeBatch { apps: vec![AppChange::Upgrade { key: key(1) }], ..MergeBatch::default() };
            assert_eq!(publish_merge(&pool, &writer(&gate, &ids, &wrong), &legacy, &mut prove_fixture, &goals).err(), Some(PoolOpError::SourceMoved));
            let moved = std::cell::Cell::new(false);
            let clock = || if moved.get() { wrong() } else { source };
            let result = publish_merge(&pool, &writer(&gate, &ids, &clock), &second, &mut |s, row| {
                moved.set(true);
                prove_fixture(s, row)
            }, &goals);
            assert_eq!(result.err(), Some(PoolOpError::SourceMoved));
            pool.lock().source += 1;
            let refreshed = || SourceFence { sequence: 8, ..source };
            let stale = writer(&gate, &ids, &refreshed);
            assert_eq!(publish_merge(&pool, &stale, &second, &mut prove_fixture, &goals).err(), Some(PoolOpError::SourceMoved));
            assert_eq!(publish_merge(&pool, &w, &second, &mut prove_fixture, &goals).err(), Some(PoolOpError::SourceMoved));
            assert_eq!(pool.lock().selector, Some(selector));
        }
    }

    #[test]
    fn slab_packs_authenticate_the_head_and_every_frame() {
        let data = [1; 2000];
        let records = [Record::Data(data_record(d(72), StorageKind::Rodata, &data)),
            Record::Data(data_record(d(73), StorageKind::Rodata, &data))];
        let goals = PackGoals { frame_raw: 1024, ..small_goals() };
        let (packs, _) = build_packs(&records, &goals, &FileIds::seeded(83)).unwrap();
        let pack = &packs[0];
        let proof = pack.block_entry().unwrap();
        let files = [(pack.bytes.as_slice(), pack.entry, Some(proof.head_sha256)), (&pack.bytes, pack.entry, None)];
        let streams = PackStream::open_code_only(&files, 4).unwrap();
        let whole = PackStream::open(&pack.bytes, &pack.entry).unwrap();
        assert!(whole.tables.frame_count() > 1);
        for stream in streams { assert_eq!(stream.stream, whole.stream); }
        let fails = |bytes: &[u8], head| PackStream::open_code_only(&[(bytes, pack.entry, head)], 2).is_err();
        assert!(fails(&pack.bytes, Some(d(11))));
        assert!(fails(&pack.bytes[1..], Some(proof.head_sha256)));
        let mut bad = pack.bytes.clone();
        bad[PackLayout::HEAD_LEN] ^= 1;
        assert!(fails(&bad, Some(proof.head_sha256)));
        for f in whole.tables.frames() {
            let mut bad = pack.bytes.clone();
            bad[f.stored_off as usize] ^= 1;
            assert!(fails(&bad, Some(proof.head_sha256)));
            assert!(fails(&bad, None));
        }
    }

    #[test]
    fn detached_records_read_only_the_requested_frame_and_reject_damage() {
        let bytes = code(30, 2000);
        let f = fn_record(&bytes, family(1), shared_cert(1, 1), verdict(TierRank::O1));
        let data = data_record(d(72), StorageKind::Rodata, &[8; 2000]);
        let records = [Record::Data(data), Record::Fn(f)];
        let goals = PackGoals { frame_raw: 1024, ..small_goals() };
        let (mut packs, locs) = build_packs(&records, &goals, &FileIds::seeded(83)).unwrap();
        let pack = packs.pop().unwrap();
        let entry = pack.block_entry().unwrap();
        let stream = PackStream::open(&pack.bytes, &pack.entry).unwrap();
        let reads = Arc::new(Mutex::new(Vec::new()));
        let open = |bytes: Vec<u8>| {
            let reads = reads.clone();
            DetachedPack::open(entry, Box::new(move |file, off, out| {
                assert_eq!(file.id, entry.entry.pack_id);
                reads.lock().unwrap().push((off, out.len() as u64));
                out.copy_from_slice(&bytes[off as usize..][..out.len()]);
                Ok(())
            }), &NeverCancel)
        };
        let reader = open(pack.bytes.clone()).unwrap();
        for r in records.iter().cycle().take(4) {
            let loc = locs[&r.id()];
            let frame = stream.tables.frame(loc.frame_id).unwrap();
            reads.lock().unwrap().clear();
            let raw = reader.record(&loc, r.id(), r.kind(), &NeverCancel).unwrap();
            assert_eq!(Record::decode(&raw), Ok(*r));
            assert_eq!(*reads.lock().unwrap(), [(frame.stored_off, frame.stored_len)]);
        }
        let mut corrupt = pack.bytes.clone();
        corrupt[PackLayout::HEAD_LEN - 1] ^= 1;
        assert!(open(corrupt).is_err());
        let mut corrupt = pack.bytes.clone();
        corrupt[stream.tables.frame(0).unwrap().stored_off as usize] ^= 1;
        let reader = open(corrupt).unwrap();
        assert!(reader.record(&locs[&data.data_id], data.data_id, RecordKind::Data, &NeverCancel).is_err());
        assert!(reader.record(&locs[&f.object_id], f.object_id, RecordKind::Fn, &NeverCancel).is_ok());
    }

    /// One row per (family, certificate): a batch object that would replace a row another app
    /// selects is refused when that app's own election keeps its object, and replaces it (the
    /// other app re-pointed, reported) when it takes the new one. Forged objects, conflicting
    /// duplicates and kinds without a lossless row kind are refused before anything is staged.
    #[test]
    fn pool_pack_row_collision_is_proved_or_refused() {
        let fence = SourceFence::default;
        let goals = small_goals();
        let mut base = Bodies::default();
        base.add(0, shared_cert(0, 1), TierRank::O1, 800);
        base.add(1, shared_cert(1, 1), TierRank::O1, 800);
        let mut o2 = Bodies::default();
        o2.add(0, shared_cert(0, 1), TierRank::O2, 900);
        let o2_id = o2.candidates()[0].record.object_id;
        for accept in [false, true] {
            let pool = MemPool::default();
            let (gate, ids) = (MutationGate::new(), FileIds::seeded(2));
            let w = writer(&gate, &ids, &fence);
            let apps = MergeBatch { functions: base.candidates(), data: vec![], apps: vec![install(1, &[0, 1], 2, &[]), install(3, &[0, 1], 2, &[])] };
            committed(publish_merge(&pool, &w, &apps, &mut prove_fixture, &goals).unwrap());
            let (_, before) = check_closure(&pool);
            let mut prove = |s: &AppSeal, f: &FunctionEntry| Ok::<bool, WireError>(accept || s.key != key(3) || f.object_id != o2_id);
            let up = MergeBatch { functions: o2.candidates(), data: vec![], apps: vec![AppChange::Upgrade { key: key(1) }] };
            let (_, r) = committed(publish_merge(&pool, &w, &up, &mut prove, &goals).unwrap());
            let (_, m) = check_closure(&pool);
            assert_eq!(m.functions.len(), 2, "two rows under one key");
            let row = m.functions[&(family(0), shared_cert(0, 1))];
            if accept {
                assert_eq!((r.refused.len(), r.repointed.len(), r.records_written), (0, 1, 1));
                assert_eq!(r.repointed[0], (key(3), m.apps[&key(3)].bindings[0].symbol));
                assert_eq!(row.object_id, o2_id);
                assert_eq!(ranks(&m, 3), vec![TierRank::O2, TierRank::O1]);
            } else {
                assert_eq!((r.refused.as_slice(), r.repointed.len(), r.records_written), (&[o2_id][..], 0, 0));
                assert_eq!(m.apps, before.apps, "a refused object moved a binding");
                assert_eq!(ranks(&m, 1), vec![TierRank::O1, TierRank::O1]);
            }
        }
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(3));
        let w = writer(&gate, &ids, &fence);
        let pool = MemPool::default();
        let mut forged = base.candidates();
        forged[0].record.object_id = d(77);
        let batch = MergeBatch { functions: forged, data: vec![], apps: vec![install(1, &[0, 1], 2, &[])] };
        assert_eq!(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).err(), Some(PoolOpError::ForgedObject { id: d(77) }));
        let (x, y) = (vec![1u8; 16], vec![2u8; 16]);
        let batch = MergeBatch { functions: vec![], apps: vec![], data: vec![
            DataCandidate { record: data_record(d(60_000), StorageKind::Rodata, &x), static_item: false },
            DataCandidate { record: data_record(d(60_000), StorageKind::Rodata, &y), static_item: false },
        ] };
        assert_eq!(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).err(), Some(PoolOpError::Conflict { what: "data record", id: d(60_000) }));
        let batch = MergeBatch { functions: vec![], apps: vec![], data: vec![DataCandidate { record: data_record(d(60_001), StorageKind::TlsBss, &[]), static_item: true }] };
        assert_eq!(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).err(),
            Some(PoolOpError::DataKind { kind: StorageKind::TlsBss, static_item: true }));
        assert_eq!(publish_merge(&pool, &w, &MergeBatch { apps: vec![AppChange::Upgrade { key: key(9) }], ..MergeBatch::default() }, &mut prove_fixture, &goals).err(),
            Some(PoolOpError::NoApp { key: key(9) }));
        let st = pool.lock();
        assert!(st.files.is_empty() && st.selector.is_none(), "a refused batch staged or published");
        drop(st);
        // the row kind mapping: explicit, and refusing what it cannot name
        use StorageKind as S;
        for s in [S::Rodata, S::Vtable, S::Data, S::Bss] {
            assert_eq!(storage_kind(index_data_kind(s, false).unwrap()), Some(s));
        }
        for s in [S::Tls, S::TlsBss] {
            assert_eq!(index_data_kind(s, false), Ok(DataKind::Tls));
        }
        assert_eq!(storage_kind(DataKind::Tls), None);
        for s in [S::Rodata, S::Data, S::Bss] {
            assert_eq!(index_data_kind(s, true), Ok(DataKind::Static));
        }
        for (s, st) in [(S::TlsBss, true), (S::Vtable, true), (S::Tls, true)] {
            assert_eq!(index_data_kind(s, st), Err(PoolOpError::DataKind { kind: s, static_item: st }));
        }
        assert_eq!(storage_kind(DataKind::Static), None);
    }

    /// A thread-local's storage kind survives the merge and the pack: the row says `Tls` for both,
    /// and the record tells a zero-filled one from an initialized one.
    #[test]
    fn pool_pack_keeps_zero_filled_thread_locals() {
        use crate::cache::pool_data::{DataGraph, DataMeta, KeyShape, Owner, PoolSymDesc, Provenance, Tls, TlsForm};
        let (gate, ids) = (MutationGate::new(), FileIds::seeded(6));
        let fence = SourceFence::default;
        let w = writer(&gate, &ids, &fence);
        let pool = MemPool::default();
        let mut bodies = Bodies::default();
        bodies.add(0, shared_cert(0, 1), TierRank::O1, 64);
        let (full, zero) = (d(70_000), d(70_001));
        let batch = MergeBatch { functions: bodies.candidates(), apps: vec![install(1, &[0], 1, &[full, zero])], data: vec![
            DataCandidate { record: data_record(full, StorageKind::Tls, &[7; 64]), static_item: false },
            DataCandidate { record: data_record(zero, StorageKind::TlsBss, &[]), static_item: false },
        ] };
        committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &small_goals()).unwrap());
        let (_, model) = check_closure(&pool);
        let files = pool.lock().files.clone();
        for (id, kind, first_use) in [(full, StorageKind::Tls, Some(64)), (zero, StorageKind::TlsBss, None)] {
            let row = model.data[&id];
            assert_eq!(row.kind, DataKind::Tls);
            let MemFile::Bytes(bytes) = &files[&PoolFile { kind: PoolFileKind::Pack, id: row.locator.pack_id }] else { unreachable!() };
            let pack = PackStream::open(bytes, &model.packs[&row.locator.pack_id]).unwrap();
            let r = DataRecord::decode(pack.record(&row.locator, id).unwrap()).unwrap();
            assert_eq!((r.kind, r.size), (kind, 64));
            let meta = DataMeta { data_id: id, owner: Owner::ThreadLocal, layout: d(3), name: None, provenance: Provenance::Bytes,
                initialized: vec![0..64], vtable: None };
            let tls = |first_use| PoolSymDesc::ThreadLocal(Tls { def: d(4), order: 0, initializer: id, size: 64, align: 1, first_use,
                form: TlsForm::Block, key: KeyShape::X64Disp, slow: d(5) });
            DataGraph::new([(r, meta.clone())], [(d(6), tls(first_use))]).unwrap();
            let wrong = if first_use.is_some() { None } else { Some(64) };
            assert!(DataGraph::new([(r, meta)], [(d(6), tls(wrong))]).is_err(), "a thread-local lost its first-use image");
        }
    }

    /// Functions of equal baseline O3 bodies keep one stored record. Each reads it back as its own,
    /// with its own line table, and no other identity passes.
    #[test]
    fn streamed_twins_share_one_record_and_keep_their_identities_and_lines() {
        use relax_pool_wire::{lines::FunctionLines, v3::{LineRow, Lines}};
        let stamp = body_feature_stamp(TargetArch::X86_64, 0).unwrap();
        let line_table = |file: &'static str| {
            let row = LineRow { pc: 0, site: 0, file: 0, line: 7, column: 8 };
            FunctionLines { strings: vec![file.into()], lines: Lines { sites: Vec::new(), rows: vec![row] } }.encode(TargetArch::X86_64, 512).unwrap()
        };
        use relax_pool_wire::record::{DiagEntry, DiagKind};
        let tail = [DiagEntry { kind: DiagKind::Note, bytes: b"kept" }];
        let tables = [line_table("a.rs"), line_table("b.rs"), Vec::new()];
        let codes = [[1u8; 512], [2; 512]];
        // Two O3 bodies in three functions each, and one O1 body in three.
        let records: Vec<_> = (0..9u32).map(|i| {
            let rank = if i < 6 { TierRank::O3Baseline } else { TierRank::O1 };
            let mut r = StampedFnRecord { body: fn_record(&codes[(i % 2) as usize], family(i), shared_cert(i, 1), verdict(rank)), stamp };
            if i % 2 == 1 { r.body.diag = DiagTail::new(&tail); }
            r.body.diag = r.body.diag.with_lines(&tables[(i % 3) as usize]);
            r.body.object_id = r.digest(&WireSha).unwrap();
            r
        }).collect();
        let bytes: Vec<_> = records.iter().map(|r| { let mut out = Vec::new(); r.encode(&mut out).unwrap(); out }).collect();
        let encoded: Vec<_> = bytes.iter().map(|b| EncodedFunction::decode(b).unwrap()).collect();
        let (packs, placed) = pack_stream(&encoded, &PackGoals::store(), &FileIds::seeded(72)).unwrap();
        let [pack] = &packs[..] else { panic!("{} packs", packs.len()) };
        assert_eq!((pack.records, placed.len()), (5, 9));
        let at = |i: usize| placed[&records[i].body.object_id];
        for i in 0..6 { assert_eq!(at(i), at(i % 2)); }
        assert_ne!(at(6), at(8));
        let stream = PackStream::open(&pack.bytes, &pack.entry).unwrap();
        let file = pack.bytes.clone();
        let reader = DetachedPack::open(pack.block_entry().unwrap(), Box::new(move |_, off, out| {
            out.copy_from_slice(&file[off as usize..][..out.len()]);
            Ok(())
        }), &NeverCancel).unwrap();
        for (i, r) in records.iter().enumerate() {
            let body = &r.body;
            let entry = FunctionEntry { fn_code_key: body.fn_code_key, cert_digest: body.cert_digest, object_id: body.object_id, locator: at(i),
                dep_summary_digest: d(1), cert_locator: None, verdict: body.verdict };
            assert_eq!(encoded[i].body_digest(super::super::pool_cert::sha).unwrap(), r.body_digest(&WireSha).unwrap());
            assert_eq!(encoded[i].stored_len().unwrap(), r.without_lines().encoded_len().unwrap());
            assert_eq!(stream.whole_function(&entry).unwrap(), bytes[i], "function {i}");
            let raw = reader.bytes(&at(i), body.object_id, RecordKind::Fn, &NeverCancel).unwrap();
            let mut stored = Vec::new();
            records[if i < 6 { i % 2 } else { i }].without_lines().encode(&mut stored).unwrap();
            assert_eq!(raw, stored);
            let read = |id, family, cert| StampedFnRecord::decode_as(&raw, id, family, cert, super::super::pool_cert::sha);
            assert_eq!(read(body.object_id, body.fn_code_key, body.cert_digest).unwrap(), r.without_lines());
            let other = &records[(i + 2) % 9].body;
            assert!(read(other.object_id, body.fn_code_key, body.cert_digest).is_err());
            assert!(read(body.object_id, other.fn_code_key, body.cert_digest).is_err());
            assert!(read(body.object_id, body.fn_code_key, other.cert_digest).is_err());
        }
    }

    #[test]
    fn streamed_records_preserve_packs_and_validate_the_entire_wire_image() {
        use relax_pool_wire::record::{DiagEntry, DiagKind, RecordHeader};
        let tail = [DiagEntry { kind: DiagKind::Name, bytes: b"example" }];
        let stamp = body_feature_stamp(TargetArch::X86_64, 0).unwrap();
        let codes: Vec<_> = (0..12u8).map(|i| [i; 512]).collect();
        let records = codes.iter().zip(0..).map(|(code, i)| {
            let mut r = StampedFnRecord { body: fn_record(code, family(i), shared_cert(i, 1),
                verdict(TierRank::O3Baseline)), stamp };
            r.body.diag = DiagTail::new(&tail);
            r.body.object_id = r.digest(&WireSha).unwrap();
            r
        }).collect::<Vec<_>>();
        let mut bytes = records.iter().map(|record| {
            let mut out = Vec::new();
            record.encode(&mut out).unwrap();
            out
        }).collect::<Vec<_>>();
        let encoded = bytes.iter().map(|b| EncodedFunction::decode(b).unwrap()).collect::<Vec<_>>();
        let goals = PackGoals { frame_raw: 1800, pack_raw: 3200, dict: None };
        let expected = build_packs(&records, &goals, &FileIds::seeded(71)).unwrap();
        assert!(expected.0.len() > 1);
        assert_eq!(pack_stream(&encoded, &goals, &FileIds::seeded(71)).unwrap(), expected);
        assert!(matches!(pack_stream(&[encoded[0]; 2], &goals, &FileIds::seeded(71)),
            Err(PoolOpError::Conflict { what: "packed record", .. })));
        let bad = &mut bytes[0];
        *bad.last_mut().unwrap() ^= 1;
        assert!(StampedFnRecord::decode_hot(bad).is_ok());
        assert!(matches!(EncodedFunction::decode(bad), Err(WireError::BadChecksum { .. })));
        *bad.last_mut().unwrap() ^= 1;
        bad[RecordHeader::LEN..RecordHeader::LEN + 8].fill(0);
        assert!(matches!(EncodedFunction::decode(bad), Err(WireError::Invalid { field: "body feature stamp" })));
        assert!(EncodedFunction::decode(&bad[..bad.len() - 1]).is_err());
    }

    #[test]
    fn parallel_packs_preserve_bytes_locators_and_file_claims() {
        let small = [3; 32];
        let large = [5; 1024];
        let mut records: Vec<_> = (0..24).map(|i| {
            let bytes: &[u8] = if i == 11 { &large } else { &small };
            Record::Data(data_record(d(i), StorageKind::Rodata, bytes))
        }).collect();
        let len = records[0].encoded_len().unwrap();
        let goals = PackGoals { frame_raw: 2 * len, pack_raw: 3 * len, dict: Some(code(11, 64)) };
        let run = |width| {
            let ids = FileIds::seeded(7);
            let packed = pack_in_order(&records, |&r| Ok(r.into()), &LineSharers::new(), &goals, &ids, width).unwrap();
            (packed, ids.next())
        };
        let expected = run(1);
        assert_eq!(run(2), expected);
        assert_eq!(run(4), expected);
        let ((packs, placed), next) = expected;
        let ids = FileIds::seeded(7);
        assert_eq!(packs.iter().map(|p| p.records).collect::<Vec<_>>(), [3, 3, 3, 2, 1, 3, 3, 3, 3]);
        for p in &packs { assert_eq!(p.entry.pack_id, ids.next()); }
        assert_eq!(next, ids.next());
        assert_eq!(placed[&records[1].id()].raw_offset, len);
        assert_eq!(placed[&records[2].id()].frame_id, 1);
        assert_eq!(placed[&records[11].id()].pack_id, packs[4].entry.pack_id);
        records.push(records[0]);
        assert_eq!(pack_in_order(&records, |&r| Ok(r.into()), &LineSharers::new(), &goals, &ids, 4).unwrap_err(),
            PoolOpError::Conflict { what: "packed record", id: records[0].id() });
        // The second pack has valid lengths but fails inside its encoder.
        let Record::Data(bad) = &mut records[3] else { unreachable!() };
        bad.align = 3;
        assert_eq!(pack_in_order(&records[..6], |&r| Ok(r.into()), &LineSharers::new(), &goals, &ids, 2).unwrap_err(),
            PoolOpError::Wire(invalid("data align")));
    }

    #[test]
    fn startup_pack_is_a_native_stream_in_execution_order() {
        let stamp = body_feature_stamp(TargetArch::X86_64, 0).unwrap();
        let mut builder = PackBuilder::new(STARTUP_FRAME as u64).unwrap();
        if OFFLINE { builder = builder.optimal(); }
        let mut records = Vec::new();
        for (i, len) in [120, 512, STARTUP_FRAME + 17, 256].into_iter().enumerate() {
            let bytes = vec![i as u8; len];
            let body = fn_record(&bytes, family(i as u32), d(27), verdict(TierRank::O1));
            let mut r = StampedFnRecord { body, stamp };
            r.body.object_id = r.digest(&WireSha).unwrap();
            if i >= 2 { builder.cut(None).unwrap(); }
            builder.push_stamped(&r).unwrap();
            let mut encoded = Vec::new();
            r.encode(&mut encoded).unwrap();
            records.push((r.body.object_id, encoded));
        }
        let id = FileIds::seeded(10).next();
        let mut stored = Vec::new();
        let pack = startup_pack(id, 4, &mut |i| Ok(records[i as usize].clone()), &NeverCancel, Some(&mut stored)).unwrap();
        let bytes = [pack.prefix, stored].concat();
        assert_eq!(bytes, builder.finish(&WireSha).unwrap());
        let entry = PackEntry { pack_id: id, file_len: pack.file_len, sha256: digest(&bytes), pack_flags: 0 };
        let stream = PackStream::open(&bytes, &entry).unwrap();
        assert_eq!(stream.tables.frame_count(), 4);
        assert!(stream.tables.frames().all(|f| f.raw_len <= STARTUP_FRAME as u64));
        for (loc, (object, encoded)) in pack.locations.iter().zip(&records) {
            assert_eq!(stream.record(loc, *object).unwrap(), encoded.as_slice());
        }
        let backend = MemPool::default();
        let mut stage = backend.begin_stage().unwrap();
        let failed = stage_sealed_pack(&backend, &mut stage, id, 4, &mut |i| {
            if i == 1 { return Err(PoolError::Io); }
            Ok(records[i as usize].clone())
        }, &NeverCancel);
        assert!(matches!(failed, Err(PoolOpError::Pool(PoolError::Io))));
        assert!(backend.lock().files.is_empty());
        let (staged, locs) = stage_sealed_pack(&backend, &mut stage, id, 4, &mut |i| Ok(records[i as usize].clone()), &NeverCancel).unwrap();
        assert_eq!(staged.entry, PackEntry { pack_flags: PackEntry::STARTUP, ..entry });
        assert_eq!(locs, pack.locations);
        assert_eq!(staged.head_sha256, digest(&bytes[..PackLayout::HEAD_LEN]));
        records[1].1[0] ^= 1;
        assert!(StampedFnRecord::decode_verified_parts(&records[1].1, records[1].0, super::super::pool_cert::sha).is_err());
    }

    /// Records that fit the frame goal never straddle a frame; a record over the goal gets a frame
    /// of its own; one over 4 MiB spans frames, its locator naming the first; packs split at their
    /// goal; a dictionary is used; every record reads back byte-exact; identities are fresh.
    #[test]
    fn pool_pack_frames_dictionary_and_oversized_records() {
        let mut bodies = Bodies::default();
        for f in 0..40 {
            bodies.add(f, shared_cert(f, 1), TierRank::O1, 250 + (f as usize * 37) % 200);
        }
        bodies.add(40, shared_cert(40, 1), TierRank::O1, 3000);
        bodies.add(41, shared_cert(41, 1), TierRank::O1, 5000);
        bodies.add(42, shared_cert(42, 1), TierRank::O1, (4 << 20) + 1000);
        let candidates = bodies.candidates();
        let records: Vec<Record<'_>> = candidates.iter().map(|c| Record::Fn(c.record)).collect();
        let dict = code(5, 2048);
        for goals in [PackGoals { frame_raw: 2048, pack_raw: 16 << 10, dict: None }, PackGoals { frame_raw: 2048, pack_raw: 16 << 10, dict: Some(dict.clone()) }] {
            let (packs, placed) = build_packs(&records, &goals, &FileIds::seeded(4)).unwrap();
            assert_eq!(build_packs(&records, &goals, &FileIds::seeded(4)).unwrap().0, packs, "the builder is not deterministic");
            assert!(packs.len() >= 3 && packs.iter().filter(|p| p.records > 1).count() >= 2, "packs did not split at their goal");
            assert_eq!(packs.iter().map(|p| p.records).sum::<u64>(), records.len() as u64);
            for p in &packs {
                assert!(p.raw_len <= goals.pack_raw || p.records == 1, "a pack outgrew its goal with {} records", p.records);
                let stream = PackStream::open(&p.bytes, &p.entry).unwrap();
                if goals.dict.is_some() {
                    assert!(stream.tables.frames().any(|f| f.dict_id == goals.dict_id()), "no frame used the dictionary");
                }
            }
            for r in &records {
                let loc = placed[&r.id()];
                let len = r.encoded_len().unwrap();
                let p = packs.iter().find(|p| p.entry.pack_id == loc.pack_id).unwrap();
                let stream = PackStream::open(&p.bytes, &p.entry).unwrap();
                let mut want = Vec::new();
                r.encode(&mut want).unwrap();
                assert_eq!(stream.record(&loc, r.id()).unwrap(), &want[..]);
                let spans: Vec<FrameLocator> = record_spans(&stream.tables, &loc).unwrap().collect();
                let frame = stream.tables.frame(loc.frame_id).unwrap();
                match len {
                    l if l < goals.frame_raw => assert_eq!((spans.len(), stream.tables.check_locator(&loc).is_ok()), (1, true)),
                    l if l <= MAX_FRAME_RAW_LEN => assert_eq!((spans.len(), loc.raw_offset, frame.raw_len), (1, 0, l), "an oversized record shares its frame"),
                    _ => assert_eq!((spans.len(), loc.raw_offset, frame.raw_len), (2, 0, MAX_FRAME_RAW_LEN)),
                }
                assert_eq!(spans.iter().map(|s| s.raw_len).sum::<u64>(), len);
            }
        }
        let ids = FileIds::new();
        let mut seen = HashSet::new();
        assert!((0..10_000).all(|_| seen.insert(ids.next())), "an identity repeated");
        assert!(!seen.contains(&FileId16::ZERO));
        assert_eq!(FileIds::seeded(9).next(), FileIds::seeded(9).next());
        assert_ne!(FileIds::seeded(9).next(), FileIds::seeded(10).next());
        assert!(build_packs(&records, &PackGoals { frame_raw: 0, ..PackGoals::default() }, &ids).is_err());
        assert!(build_packs(&records, &PackGoals { dict: Some(vec![]), ..PackGoals::default() }, &ids).is_err());
    }

    /// A cut at every step of a merge on the fake backend (each stage and the publish, failing
    /// before or after its work): before the swap an error and the old generation; after it
    /// Unknown, a frozen gate, both closures whole, and the new one selected. Every outcome leaves
    /// a complete selected closure, a taken identity is never overwritten, and a retry converges.
    #[test]
    fn pool_pack_fake_backend_cut_at_every_step() {
        let fence = SourceFence::default;
        let goals = PackGoals { frame_raw: 1024, pack_raw: 4096, dict: None };
        let mut first = Bodies::default();
        for f in 0..4 {
            first.add(f, shared_cert(f, 1), TierRank::O1, 900);
        }
        let mut second = Bodies::default();
        for f in 4..10 {
            second.add(f, shared_cert(f, 1), TierRank::O1, 1500);
        }
        let mut done = false;
        for at in 1..20 {
            for after in [false, true] {
                let pool = MemPool::default();
                let ids = FileIds::seeded(5);
                let gate = MutationGate::new();
                let w = writer(&gate, &ids, &fence);
                let g1 = committed(publish_merge(&pool, &w, &MergeBatch { functions: first.candidates(), data: vec![], apps: vec![install(1, &[0, 1, 2, 3], 2, &[])] },
                    &mut prove_fixture, &goals).unwrap()).0;
                let batch = MergeBatch { functions: second.candidates(), data: vec![], apps: vec![install(2, &(4..10).collect::<Vec<_>>(), 3, &[])] };
                pool.cut(Some((at, after)));
                let r = publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals);
                let (steps, last) = {
                    let st = pool.lock();
                    (st.steps, st.last)
                };
                pool.cut(None);
                if at > steps {
                    assert!(matches!(r, Ok(Published::Committed { .. })), "no cut, no commit: {:?}", r.err());
                    done = true;
                    continue;
                }
                let publish_step = last == Step::Publish;
                match r {
                    Err(PoolOpError::Pool(PoolError::Io)) => {
                        assert!(!publish_step || !after, "cut {at}/{after}");
                        assert_eq!(pool.lock().selector, Some(g1), "a failed merge moved the selector");
                    }
                    Ok(Published::Unknown(hold)) => {
                        assert!(publish_step && after, "cut {at}/{after}");
                        assert!(gate.is_frozen());
                        assert_eq!(pool.lock().selector, Some(hold.candidate));
                        assert_eq!(hold.expected, Some(g1));
                        assert_eq!(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).err(), Some(PoolOpError::Frozen));
                        // both closures stay whole while the holds live
                        for tuple in [g1.current, hold.candidate.current] {
                            assert!(pool.has(PoolFile { kind: PoolFileKind::Index, id: tuple.index_id }));
                        }
                        drop(hold);
                        pool.remount();
                    }
                    other => panic!("cut {at}/{after}: {:?}", other.err()),
                }
                let (s, _) = check_closure(&pool);
                assert!(s == g1 || s.previous == Some(g1.current), "a mixed generation");
                let gate = MutationGate::new();
                let w = writer(&gate, &ids, &fence);
                committed(publish_merge(&pool, &w, &batch, &mut prove_fixture, &goals).unwrap());
                let (_, m) = check_closure(&pool);
                assert_eq!(m.apps.len(), 2);
            }
        }
        assert!(done, "no cut point past the last step was reached");
    }
}
