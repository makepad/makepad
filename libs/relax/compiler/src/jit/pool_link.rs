//! Link one pinned application without consulting source or compiler state.
//! The private Unit is the transaction boundary. Only its owner sees intermediate
//! dispatch writes. Bodies go into the Unit's own code window.
//!
//! A launch has three sets. Compulsory roots (entry, main, the lang item, every
//! constructor in order, host callbacks) must each install a body before the
//! domain is entered. The prepared namespace and storage closure (every dispatch
//! identity, alias, import, static, vtable, thread-local and site the app's
//! dictionary names) is placed whole, so a cold demand never meets an unprepared
//! callee or storage. Optional startup bodies are prelinked in the recipe's
//! order; any other prepared slot keeps its thunk for a direct cold demand.
use super::*;
use crate::cache::{pool_app::ReleaseArchive, pool_bind as bind, pool_cert as cert, pool_data as data, pool_index::{open_app, IndexBytes}, pool_pack as pack, pool_runtime};
use crate::cache::pool_identity::{CrateLogicalId, CrateRevId};
use crate::cache::pool_reloc::{Key, Local};
use crate::cache::pool_symbols::{DefBytes, Node, SharingTable, SymArena};
use crate::syms::{self, SymKind};
use bind::{Boot, Bridge, Links, Object, Storage};
use data::{CheckedData, DataGraph, DataMeta, DataReceiver, DomainRehomer, KeyShape, PoolSymDesc as Desc, TlsForm};
use pool_layout::{Bind, LayoutError};
use relax_backend::{asm::TargetArch, rir::{self, SlotTable, Sym}};
use relax_pool_wire::{
    Cancel, Digest32 as Id, FileId16, FrameLocator, LoweringMode, PoolError,
    PoolFile, PoolFileKind, PoolLease, PoolReader, RelocRole, SourceFence, WireError, WireReloc,
    frame::{PackLayout, PackTables}, image::FastDataMap, index::{self, FunctionEntry, Index, PackEntry, Section},
    recipe::AppSeal, record::{self, DataRecord, DiagKind, FnRecord, RecordKind, StampedFnRecord, SELF_SYM},
};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

/// Non-executable dictionary rows in the app's authenticated identity section.
/// These have no family or selection and never consume runtime slots. The
/// namespace is the key. Payloads reuse the owning modules' canonical encoders.
pub mod dictionary {
    /// Certificate digest -> Cert::encode.
    pub const CERT: u16 = relax_pool_wire::index::Identity::CERT;
    /// Local identity -> PoolSymDesc::encode.
    pub const SYMBOL: u16 = relax_pool_wire::index::Identity::SYMBOL;
    /// Data identity -> DataRecord::digest followed by DataMeta::encode.
    pub const DATA: u16 = relax_pool_wire::index::Identity::DATA;
    /// Definition identity -> DefBytes.
    pub const DEF: u16 = 0x8004;
    /// Structural function identity -> fault name (UTF-8).
    pub const NAME: u16 = relax_pool_wire::index::Identity::NAME;
    /// Source file identity (pool_runtime::pool_file_id) -> its path as diagnostics print it
    /// (UTF-8). A site whose file has no row prints an empty path.
    pub const FILE: u16 = 0x8006;
    /// The encoded identity of a row.
    pub fn row(tag: u16, key: relax_pool_wire::Digest32, payload: &[u8]) -> Result<Vec<u8>, String> {
        let identity = relax_pool_wire::index::Identity { namespace: key, tag, payload };
        let mut bytes = Vec::with_capacity(identity.encoded_len());
        identity.encode(&mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    }
}

pub(crate) use relax_pool_wire::fast::FAST_FORMAT;

/// Per-frame telemetry needs only this atomic, without a full observation snapshot.
pub fn direct_installs() -> u64 { jit_obs().direct_installs() }

/// Receiver declarations come from the host, never from addresses in the pack.
pub struct HostImport {
    pub name: String,
    pub binding: data::ImportLookup,
    pub diagnostic: Option<u64>,
}

/// What the receiver derives from the launch it sealed, in place of explicit maps.
pub(crate) struct Receiver {
    pool_abi: Id,
    host_provided_abi: Id,
    environment: Id,
    /// What names an import's declaration: the pool ABI in an embedded image,
    /// the app's environment in a desktop launch dictionary.
    import_abi: Id,
    /// the functions a launch may lack
    optional: HashSet<String>,
}

#[derive(Default)]
pub struct PoolHost {
    pub imports: HashMap<Id, HostImport>,
    pub provided: HashMap<Id, (String, u64)>,
    pub runtime_abi: HashMap<String, Id>,
    pub tls_slow_abi: Option<Id>,
    pub absolute_statics: HashSet<Id>,
    pub abi_flags: u32,
    /// Share within one run. Start a fresh host when TLS_NEXT is reset.
    pub returned_tls: relax_session::sync::Mutex<os::tls::TlsFreed>,
    pub(crate) receiver: Option<Receiver>,
}

impl PoolHost {
    /// The host of the launch `seal` describes: every name resolves as a compile in this process
    /// would resolve it, without loading a library, and only under the identity the producer's
    /// recorder gives it (cache::pool_runtime). A call to an absent function of `optional` panics
    /// with its name.
    pub fn for_receiver(seal: &AppSeal, pool_abi: Id, abi_flags: u32, optional: &[&str]) -> std::result::Result<Self, String> {
        let facts = pool_runtime::AppFactEnv::new(seal, pool_abi)?;
        Ok(Self {
            tls_slow_abi: Some(pool_runtime::pool_rt_abi(pool_abi, "tls_slow")), abi_flags,
            receiver: Some(Receiver { pool_abi, host_provided_abi: seal.host_provided_abi, environment: facts.environment,
                import_abi: pool_abi, optional: optional.iter().map(|n| n.to_string()).collect() }),
            ..Self::default()
        })
    }

    /// The host of a desktop launch, whose dictionary attests each import under its own seal.
    pub(crate) fn desktop(seal: &AppSeal, pool_abi: Id, abi_flags: u32) -> std::result::Result<Self, String> {
        let mut host = Self::for_receiver(seal, pool_abi, abi_flags, &[])?;
        if let Some(r) = &mut host.receiver { r.import_abi = r.environment; }
        Ok(host)
    }

    fn import(&self, i: &data::Import) -> Option<data::ImportLookup> {
        if let Some(h) = self.imports.get(&i.def) {
            let b = &h.binding;
            return (h.name == i.name).then(|| data::ImportLookup { kind: b.kind, abi: b.abi, address: b.address, policy: b.policy });
        }
        let r = self.receiver.as_ref()?;
        let function = i.kind == data::ImportKind::Function;
        let abi = pool_runtime::pool_import_abi(r.import_abi, i.def, &i.name, function);
        let address = super::snapshot_foreign_addr(&i.name);
        let optional = address.is_none() && function && r.optional.contains(&i.name);
        Some(data::ImportLookup { kind: i.kind, abi, address,
            policy: if optional { data::ImportPolicy::Optional } else { data::ImportPolicy::Required } })
    }

    /// Whether a launch can bind this import, before anything is placed.
    fn admits(&self, i: &data::Import) -> bool {
        self.import(i).is_some_and(|b| b.address.is_some() || self.imports.get(&i.def)
            .map_or(b.policy == data::ImportPolicy::Optional, |h| h.diagnostic.is_some()))
    }

    fn runtime(&self, entry: &str, abi: &Id) -> bool {
        self.runtime_abi.get(entry) == Some(abi)
            || self.receiver.as_ref().is_some_and(|r| *abi == pool_runtime::pool_rt_abi(r.pool_abi, entry))
    }

    fn provider(&self, binding: &Id, name: &str) -> Option<u64> {
        if let Some((n, address)) = self.provided.get(binding) { return (n == name).then_some(*address); }
        let r = self.receiver.as_ref()?;
        if *binding != pool_runtime::pool_provided_abi(r.host_provided_abi, name) { return None; }
        crate::provided::lookup_global_symbol(name)
    }
}

/// The embedding host supplies the exact seal and source fence it has checked,
/// including the target, imports, allocator route and immutable dispatch ABI.
pub struct PoolLinkRequest<'a> {
    pub session: &'a Arc<crate::Session>,
    pub seal: AppSeal,
    pub source: SourceFence,
    pub current: Arc<RwLock<SourceFence>>,
    pub dispatch_abi: Id,
    pub routes_allocator: bool,
    pub host: &'a PoolHost,
    pub facts: &'a dyn cert::FactEnv,
    /// Additional observed/early callback roots, by structural identity.
    pub callbacks: &'a [Id],
    pub workers: usize,
    pub cancel: &'a (dyn Cancel + Sync),
    /// The app's slabs, for a launch from its image to run instead of linking. They open beside it.
    pub slabs: Option<&'a slab_load::Offer>,
}

/// Runtime slots in domain entry order. The caller enters through the normal
/// domain ABI after success. Linking itself never runs a constructor.
pub struct PoolLinkOutcome {
    pub unit: Box<Unit>,
    pub entry: u32,
    pub ctors: Vec<u32>,
    pub main: u32,
    pub lang: Option<u32>,
    pub callbacks: Vec<u32>,
    /// Original observed order, including identities without a prepared slot.
    pub order: Vec<Id>,
    pub frames: usize,
    /// Mapped winners, independent of which bodies are installed at entry.
    pub mapped_o1: u64,
    pub mapped_o3_baseline: u64,
    pub mapped_o3_pgo: u64,
}

#[derive(Debug)]
pub enum PoolLinkError {
    Backend(String),
    Read(PoolError),
    Invalid(WireError),
    AppSealMismatch,
    MissingCompulsoryObject(Id),
    MissingImport(Id),
    CorruptFrame,
    Cancelled,
    SyncUnsupported,
    RelayoutRequired,
    DataOutOfRange,
    Unsupported(&'static str),
    Bridge(String),
    Publish(PoolPublishError),
    /// The slabs offered for an archive's app cannot run it. The archive may: `by_slabs`.
    Slabs(String),
}

impl std::fmt::Display for PoolLinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "pool link: {self:?}") }
}

impl std::error::Error for PoolLinkError {}

impl PoolLinkError {
    /// What a launch fails with that has places in the Unit for its image's slabs. Any step from
    /// there on works with what the slabs say, so all but these errors may be theirs.
    fn beside_slabs(self) -> Self {
        match self {
            e @ (Self::Cancelled | Self::AppSealMismatch | Self::MissingImport(_) | Self::Read(_) | Self::Slabs(_)) => e,
            Self::Backend(why) => Self::Slabs(why),
            e => Self::Slabs(format!("{e:?}")),
        }
    }
}

/// Launches from an archive or a pool, by the app's slabs where `request` offers them. An offer serves one
/// launch, so when the slabs fail that one, and nobody stopped it, a second links the image's code instead. The
/// first one's Unit is gone by then, with all it had. `failed` hears why.
pub fn by_slabs<T>(request: &PoolLinkRequest<'_>, launch: impl Fn() -> Result<T>, failed: impl FnOnce(&str)) -> Result<T> {
    match launch() {
        Err(Error::Slabs(_)) if request.cancel.cancelled() => Err(Error::Cancelled),
        Err(Error::Slabs(why)) => {
            failed(&why);
            launch()
        }
        done => done,
    }
}

use PoolLinkError as Error;
type Result<T> = std::result::Result<T, Error>;

impl From<WireError> for Error {
    fn from(e: WireError) -> Self {
        match e {
            WireError::Invalid { field: "cancelled" } => Self::Cancelled,
            _ => Self::Invalid(e),
        }
    }
}

impl From<PoolError> for Error {
    fn from(e: PoolError) -> Self {
        match e { PoolError::Cancelled => Self::Cancelled, _ => Self::Read(e) }
    }
}

impl From<pack::PoolOpError> for Error {
    fn from(e: pack::PoolOpError) -> Self {
        match e {
            pack::PoolOpError::Wire(e) => e.into(),
            pack::PoolOpError::Pool(e) => e.into(),
            _ => invalid("pool index").into(),
        }
    }
}

impl From<PoolPublishError> for Error {
    fn from(e: PoolPublishError) -> Self {
        match e {
            PoolPublishError::Cancelled | PoolPublishError::Layout(LayoutError::Cancelled) => Self::Cancelled,
            PoolPublishError::Unsupported(_) => Self::SyncUnsupported,
            PoolPublishError::Layout(LayoutError::RelayoutRequired { .. }) => Self::RelayoutRequired,
            PoolPublishError::Layout(LayoutError::DataOutOfRange { .. }) => Self::DataOutOfRange,
            _ => Self::Publish(e),
        }
    }
}

fn invalid(field: &'static str) -> WireError { WireError::Invalid { field } }

fn check(cancel: &dyn Cancel) -> Result<()> {
    if cancel.cancelled() { Err(Error::Cancelled) } else { Ok(()) }
}

/// Why an elected body is not this receiver's to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Its bytes are not the indexed object.
    Corrupt,
    /// Built for another target, CPU feature set or feature epoch: a miss, never an error.
    Stale,
}

/// An elected body, authenticated against its index row and checked against this receiver. A
/// stamped (schema 2) record names the feature epochs its code was built under, compared with
/// this receiver's own (pool_pack::body_feature_stamp); a schema 1 record names none.
pub(super) fn admit_body<'a>(bytes: &'a [u8], f: &FunctionEntry, abi_flags: u32) -> std::result::Result<FnRecord<'a>, Refusal> {
    use Refusal::*;
    let (r, stamp) = match StampedFnRecord::decode(bytes) {
        Ok(s) if s.digest(&pack::WireSha) == Ok(f.object_id) => (s.body, Some(s.stamp)),
        Err(WireError::BadVersion { found: 1 }) => match FnRecord::decode(bytes) {
            Ok(r) if r.digest(&pack::WireSha) == Ok(f.object_id) => (r, None),
            _ => return Err(Corrupt),
        },
        _ => return Err(Corrupt),
    };
    if r.object_id != f.object_id || r.fn_code_key != f.fn_code_key || r.cert_digest != f.cert_digest
        || r.verdict != f.verdict || r.entry_off != 0 { return Err(Corrupt); }
    if r.target_arch != ARCH || r.abi_flags & !abi_flags != 0 { return Err(Stale); }
    if let Some(stamp) = stamp {
        let core_abi = pack::body_feature_stamp(ARCH, 0).map_err(|_| Stale)?.core_abi;
        StampedFnRecord { body: r, stamp }.validate_for(ARCH, abi_flags & ARCH.abi_flags(), core_abi,
            |arch, used| pack::body_feature_stamp(arch, used).ok().map(|s| s.feature_epoch)).map_err(|_| Stale)?;
    }
    Ok(r)
}

/// The function part of a record of either schema, for a body `admit_body` passed.
pub(super) fn hot_body(bytes: &[u8]) -> std::result::Result<FnRecord<'_>, WireError> {
    match StampedFnRecord::decode_hot(bytes) {
        Ok(s) => Ok(s.body),
        Err(WireError::BadVersion { found: 1 }) => FnRecord::decode_hot(bytes),
        Err(e) => Err(e),
    }
}

pub(crate) fn body_bytes(r: &FnRecord<'_>) -> std::result::Result<Vec<u8>, WireError> {
    let mut code = Vec::with_capacity(r.code.len() + r.unwind.len() + r.part.map_or(0, |p| p.unwind.len() + 8));
    code.extend_from_slice(r.code);
    code.extend_from_slice(r.unwind);
    if let Some(p) = r.part {
        if p.unwind.len() % 4 != 0 || p.unwind.len() / 4 > 0xff_ffff { return Err(invalid("part unwind")); }
        code.extend_from_slice(p.unwind);
        for w in rir::part_trailer_words(p.offset as u32, p.unwind.len() / 4) {
            code.extend_from_slice(&w.to_le_bytes());
        }
    }
    Ok(code)
}

/// The display name a body's diagnostic tail gives it.
pub(super) fn diag_name(r: &FnRecord<'_>) -> Option<String> {
    let entry = r.diag_entries().ok()?.find(|e| e.kind == DiagKind::FnName)?;
    Some(relax_pool_wire::record::FnName::decode(entry.bytes).ok()?.0.to_string())
}

/// A slot's name when neither the dictionary nor its body names it.
pub(super) fn unnamed(sym: &Id) -> String { format!("pool {sym:?}") }

fn buffer(len: u64) -> Result<Vec<u8>> {
    let n = usize::try_from(len).map_err(|_| Error::RelayoutRequired)?;
    if n == 0 { return Ok(Vec::new()); }
    let layout = std::alloc::Layout::array::<u8>(n).map_err(|_| Error::RelayoutRequired)?;
    // SAFETY: n is nonzero and the checked layout is exactly Vec<u8>'s
    // allocation for n bytes. alloc_zeroed initializes them all and can
    // leave large untouched BSS templates on the system's shared zero page.
    unsafe {
        let p = std::alloc::alloc_zeroed(layout);
        if p.is_null() { return Err(Error::RelayoutRequired); }
        Ok(Vec::from_raw_parts(p, n, n))
    }
}

/// The same generation supplies both the startup batch and later cold reads.
/// Pack heads are bound by FastLaunch. The head authenticates the directory,
/// and each stored frame must match its directory checksum before decoding.
pub(super) struct FastPage {
    pub page: Arc<cert::ProofMap>,
    packs: Arc<HashMap<FileId16, LazyPack>>,
    prefetch: Option<std::thread::JoinHandle<Result<()>>>,
    frames: FrameCache,
    pub(super) image_makers: HashMap<u32, Vec<Id>>,
    /// The page file this run links from: its slot numbers mean the same
    /// only under the same seal, page file and head (`cohort`).
    pub identity: Id,
}

/// A schema-4 launch pins the generation without opening the cold pack
/// files. Older tables use map availability to select the fallback linker.
enum PackSource {
    Image(Arc<dyn Fn(FileId16) -> Result<Arc<dyn relax_pool_wire::MappedBytes>> + Send + Sync>),
    Mapped(Arc<dyn relax_pool_wire::MappedBytes>),
}

struct LazyPack {
    proof: relax_pool_wire::page::BlockPack,
    source: PackSource,
    open: OnceLock<MappedPack>,
    /// One reader opens the pack. A racing one waits instead of mapping it again,
    /// and a failed open is retried by the next read.
    opening: std::sync::Mutex<()>,
}

impl Drop for FastPage {
    fn drop(&mut self) {
        let _ = self.finish_prefetch();
    }
}

impl LazyPack {
    fn open(&self) -> Result<&MappedPack> {
        if let Some(pack) = self.open.get() { return Ok(pack); }
        let _opening = self.opening.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pack) = self.open.get() { return Ok(pack); }
        let map = match &self.source {
            PackSource::Image(map) => map(self.proof.entry.pack_id)?,
            PackSource::Mapped(map) => map.clone(),
        };
        let pack = MappedPack::open(&map, &self.proof)?;
        Ok(self.open.get_or_init(|| pack))
    }
}

pub(super) struct MappedPack {
    pub(super) map: Arc<dyn relax_pool_wire::MappedBytes>,
    pub(super) directory: relax_pool_wire::frame::PackDirectory,
    layout: PackLayout,
}

impl MappedPack {
    /// Its length, head digest and directory checksum must match the launch's
    /// proof before any frame of it is decoded.
    fn open(map: &Arc<dyn relax_pool_wire::MappedBytes>, proof: &relax_pool_wire::page::BlockPack) -> Result<Self> {
        use relax_pool_wire::frame::PackDirectory;
        let bytes = map.as_ref().as_ref();
        let head = bytes.get(..PackLayout::HEAD_LEN).ok_or(Error::CorruptFrame)?;
        if bytes.len() as u64 != proof.entry.file_len || pack::digest(head) != proof.head_sha256 {
            return Err(Error::CorruptFrame);
        }
        let layout = PackLayout::parse(head, proof.entry.file_len)?;
        let directory = PackDirectory::mapped(&layout, map.clone(), &pack::WireSha)?;
        jit_obs().inc_dir_reads(1);
        jit_obs().inc_mappings(1);
        Ok(Self { map: map.clone(), directory, layout })
    }

    /// Its line tables, which only fault reports and tools read.
    pub(super) fn lines(&self) -> std::result::Result<relax_pool_wire::lines::PackLines, WireError> {
        let row = self.layout.row(relax_pool_wire::frame::PackSection::Lines);
        let end = row.offset as usize + row.stored_len as usize;
        self.layout.lines(self.map.as_ref().as_ref().get(row.offset as usize..end).ok_or(invalid("line section"))?, &pack::WireSha)
    }

    fn decode(&self, n: u64) -> Result<Vec<u8>> {
        let tables = self.directory.tables();
        let f = tables.frame(n).ok_or(Error::CorruptFrame)?;
        let stored = self.map.as_ref().as_ref().get(f.stored_off as usize..f.stored_end()? as usize).ok_or(Error::CorruptFrame)?;
        let mut bytes = buffer(f.raw_len)?;
        tables.decode_frame(n, stored, &pack::WireSha, &mut bytes).map_err(|_| Error::CorruptFrame)?;
        jit_obs().inc_frame_reads(1);
        jit_obs().inc_decompressed_bytes(f.raw_len);
        Ok(bytes)
    }
}

/// The page's recently decoded frames, least recently used out first.
/// Neighbouring cold calls tend to share frames, across packs too. Bounded
/// by count and bytes. A contended lock skips the cache: no reader waits
/// for another's decode.
struct FrameCache {
    held: std::sync::Mutex<FrameLru>,
    hits: std::sync::atomic::AtomicU64,
}

struct FrameLru {
    tick: u64,
    cap: usize,
    bytes: usize,
    frames: Vec<((FileId16, u64), Arc<Vec<u8>>, u64)>,
}

impl FrameCache {
    const FRAMES: usize = 32;
    /// Keep a full window across screen changes on devices with slow storage.
    const SETTLED: usize = if cfg!(feature = "makepados") { Self::FRAMES } else { 4 };
    const BYTES: usize = if cfg!(feature = "makepados") { 2 << 20 } else { 8 << 20 };

    fn new() -> Self {
        let frames = Vec::with_capacity(Self::FRAMES + 1);
        Self { held: std::sync::Mutex::new(FrameLru { tick: 0, cap: Self::FRAMES, bytes: 0, frames }), hits: Default::default() }
    }

    fn get(&self, key: (FileId16, u64)) -> Option<Arc<Vec<u8>>> {
        let mut held = self.held.try_lock().ok()?;
        held.tick += 1;
        let tick = held.tick;
        let (_, frame, used) = held.frames.iter_mut().find(|(k, ..)| *k == key)?;
        *used = tick;
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(frame.clone())
    }

    fn put(&self, key: (FileId16, u64), frame: &Arc<Vec<u8>>) {
        // (one frame near the budget would push out all the others)
        if frame.len() > Self::BYTES / 4 { return; }
        let Ok(mut held) = self.held.try_lock() else { return };
        let held = &mut *held;
        if held.frames.iter().any(|(k, ..)| *k == key) { return; }
        held.tick += 1;
        held.bytes += frame.len();
        held.frames.push((key, frame.clone(), held.tick));
        while held.frames.len() > held.cap || held.bytes > Self::BYTES {
            let Some(old) = held.frames.iter().enumerate().min_by_key(|(_, (.., used))| *used).map(|(i, _)| i) else { break };
            let (_, frame, _) = held.frames.swap_remove(old);
            held.bytes -= frame.len();
        }
    }

    /// Return the frames outside the lock and report the hits so far.
    fn release(&self) -> u64 {
        let empty = Vec::with_capacity(Self::SETTLED + 1);
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut held.frames, empty);
        (held.cap, held.bytes) = (Self::SETTLED, 0);
        drop(held);
        drop(old);
        self.hits.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn held(&self) -> (usize, usize) {
        let held = self.held.lock().unwrap();
        (held.frames.len(), held.bytes)
    }
}

/// The common case is a range in a recently decoded frame. Hold the frame
/// across relocation even if a concurrent call evicts it from the cache.
pub(super) enum RecordBytes {
    Frame(Arc<Vec<u8>>, std::ops::Range<usize>),
    Owned(Vec<u8>),
}

impl std::ops::Deref for RecordBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Frame(frame, range) => &frame[range.clone()],
            Self::Owned(bytes) => bytes,
        }
    }
}

/// Only whole plan blocks between the heads and the end of the dictionary
/// can be deferred. Both shared boundary blocks belong to the launch.
fn dictionary_blocks(dict: &[u8], offset: usize) -> std::ops::Range<usize> {
    use relax_pool_wire::fast::BLOCK_SIZE;
    let first = &dict[..dict.len().min(BLOCK_SIZE.saturating_sub(offset))];
    let Some(heads) = SymArena::desktop_heads_len(first).filter(|&n| n <= dict.len()) else { return 0..0 };
    (offset + heads).div_ceil(BLOCK_SIZE)..(offset + dict.len()) / BLOCK_SIZE
}

impl cert::ProofMap {
    /// Every identity of the page's app, for a front.
    pub(crate) fn arena(&self) -> Result<SymArena> {
        if let Some(app) = self.image().and_then(|image| image.archive()) { return Ok(app.arena()?); }
        SymArena::decode_dict(self.checked_dictionary()?).map_err(|_| invalid("pool dictionary").into())
    }

    /// Full readers must authenticate the groups omitted by FastPage::open.
    pub(crate) fn checked_dictionary(&self) -> Result<&[u8]> {
        use relax_pool_wire::fast::{BindingBlocks, BLOCK_SIZE, verify_block};
        if let Some(image) = self.image() {
            self.check_startup_proofs()?;
            let dict = &image.columns()?.dict;
            return Ok(dict.range(0..dict.stored_len(), &pack::WireSha)?);
        }
        let parts = BindingBlocks::decode(&self.map.as_ref().as_ref()[self.index.clone()], self.count, self.tables()?.cold_hydration()?)?;
        let dict = self.dictionary();
        let range = dictionary_blocks(dict, self.dictionary.start - self.index.start - parts.index.len());
        let start = parts.index.len().div_ceil(BLOCK_SIZE) + range.start;
        for (block, hash) in parts.blocks().skip(start).take(range.len()) {
            verify_block(block, hash?, &pack::WireSha)?;
        }
        Ok(dict)
    }
}

impl FastPage {
    /// FastBindings starts with the lookup table and plan. Cold proofs
    /// follow them. The authenticated hydration section contains exactly
    /// the SHA-256 list for the first two spans. A certificate is checked
    /// against its own winner on demand.
    fn open<R>(pin: &pool_runtime::PoolGenerationLease<R>, seal: &AppSeal, inputs: Id, workers: usize,
        cancel: &(dyn Cancel + Sync))
        -> Result<Option<(Self, Id, usize)>>
    where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
        use crate::cache::pool_index::{MappedAppPage, seal_id};
        use relax_pool_wire::{fast::{BLOCK_SIZE, BindingBlocks, FastRows, verify_block}, WireReader};
        let _kept = crate::zone_alloc::kept();
        let wanted = seal_id(seal)?;
        let Some(entry) = pin.desktop_pages(seal.key.app_id_digest)?.into_iter()
            .find(|e| e.key == seal.key && e.seal == wanted) else { return Ok(None) };
        let identity = pool_demand::cohort::identity(&entry);
        let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
        if let Some(map) = pin.map_file(pin, file)? {
            if relax_pool_wire::image::is_image(map.as_ref().as_ref()) {
                let image = crate::cache::pool_index::MappedImage::open(&map, &entry)?;
                let launch = image.launch()?;
                if launch.head.seal != *seal || launch.head.sealed_inputs != inputs { return Err(Error::AppSealMismatch); }
                let root = launch.head.root_crate;
                let stamps = launch.feature_stamps.iter().collect::<std::result::Result<Vec<_>, _>>()?;
                for &(arch, stamp) in &stamps {
                    if arch != ARCH || !cert::features_current((arch, stamp)) {
                        return Err(Error::AppSealMismatch);
                    }
                }
                let mut packs = HashMap::with_capacity(image.packs.len());
                let mut ids = Vec::with_capacity(image.packs.len());
                let lease = pin.clone();
                let open = Arc::new(move |id| {
                    lease.map_file(&lease, PoolFile { kind: PoolFileKind::Pack, id })?.ok_or(Error::CorruptFrame)
                });
                for &proof in &image.packs {
                    check(cancel)?;
                    let id = proof.entry.pack_id;
                    let source = PackSource::Image(open.clone());
                    if packs.insert(id, LazyPack { proof, source, open: OnceLock::new(), opening: Default::default() }).is_some() {
                        return Err(invalid("duplicate image pack").into());
                    }
                    ids.push(id);
                }
                #[cfg(test)]
                assert_eq!(image.touched(), 0, "opening a page read a lazy section");
                let count = image.total_syms().checked_add(image.boot.symbol_count).ok_or(invalid("image symbol count"))?;
                image.linking_roots(true);
                let page = Arc::new(cert::ProofMap { page: cert::ProjectionPage::Image(image), inputs, map, index: 0..0, proofs: 0..0,
                    cold: 0..0, dictionary: 0..0, pack_ids: ids, stamps, count, direct_slots: OnceLock::new() });
                return Ok(Some((Self { page, packs: Arc::new(packs), prefetch: None, image_makers: HashMap::new(), frames: FrameCache::new(), identity }, root, 0)));
            }
        }
        let page = MappedAppPage::open(pin, &entry, cancel)?;
        if !page.fast_link() { return Ok(None); }
        let Some((map, tables)) = page.mapped_tables() else { return Ok(None) };
        let map = map.clone();
        let bytes = map.as_ref().as_ref();
        let Some(h) = tables.row(Section::ColdHydration) else { return Ok(None) };
        let row = tables.row(Section::FastBindings).ok_or(invalid("binding section"))?;
        let limit = row.raw_len.div_ceil(BLOCK_SIZE as u64) + 1;
        if h.raw_len < 16 || h.raw_len > 16 + limit * 32 { return Ok(None); }
        let hydration = page.cold_hydration()?;
        if !hydration.starts_with(FAST_FORMAT) { return Ok(None); }
        let launch = page.fast_launch()?;
        let stamps = launch.feature_stamps.iter().collect::<std::result::Result<Vec<_>, _>>()?;
        for &(arch, stamp) in &stamps {
            if arch != ARCH || pack::body_feature_stamp(ARCH, stamp.ir_feature_mask).ok() != Some(stamp) {
                return Ok(None);
            }
        }
        let count = launch.header.bindings;
        let start = usize::try_from(row.offset).map_err(|_| Error::RelayoutRequired)?;
        let end = usize::try_from(row.stored_end()?).map_err(|_| Error::RelayoutRequired)?;
        let tail = bytes.get(start..end).ok_or(invalid("binding section"))?;
        let parts = BindingBlocks::decode(tail, count, hydration)?;
        let (index, plan) = (parts.index, parts.plan);
        let first = index.len().div_ceil(BLOCK_SIZE);
        let (block, hash) = parts.blocks().nth(first).ok_or(invalid("missing binding plan"))?;
        verify_block(block, hash?, &pack::WireSha)?;
        let mut input = WireReader::new(plan);
        input.take(FAST_FORMAT.len())?;
        let len = usize::try_from(input.u64()?).map_err(|_| Error::RelayoutRequired)?;
        let begin = input.position();
        let deferred = dictionary_blocks(input.take(len)?, begin);
        let offset = input.position();
        let mut blocks: Vec<_> = parts.blocks().enumerate().filter_map(|(i, pair)| {
            (i < first || i > first && !deferred.contains(&(i - first))).then_some(pair)
        }).collect();
        // The cold rows are checked here, whole. The names stay unread: each of
        // their blocks is checked on its first read (ProofMap::name).
        let mut raw = |section, hashes: FastRows<'_, Id>, check: bool| -> Result<std::ops::Range<usize>> {
            let Some(row) = tables.row(section) else {
                if !hashes.is_empty() { return Err(invalid("missing slot blocks").into()); }
                return Ok(0..0);
            };
            let range = row.offset as usize..row.stored_end()? as usize;
            if row.raw_len != row.stored_len || hashes.len() != range.len().div_ceil(BLOCK_SIZE) {
                return Err(invalid("slot blocks").into());
            }
            if check { blocks.extend(bytes[range.clone()].chunks(BLOCK_SIZE).zip(hashes.iter())); }
            Ok(range)
        };
        let cold = raw(Section::FastColdIndex, launch.cold_hashes, true)?;
        raw(Section::FastNames, launch.name_hashes, false)?;
        if cold.is_empty() { return Err(invalid("empty fast slots").into()); }
        // The authenticated launch names every pack by its head. Mapping one
        // reads none of it: its head and directory are read and checked on its
        // first read (FastPage::pack), so a launch reads only the packs it links from.
        let pack_count = launch.pack_heads.len();
        let mut packs = HashMap::with_capacity(pack_count);
        let mut ids = Vec::with_capacity(pack_count);
        for i in 0..pack_count as u32 {
            check(cancel)?;
            let proof = page.fast_pack(i)?;
            let id = proof.entry.pack_id;
            let Some(map) = pin.map_file(pin, PoolFile { kind: PoolFileKind::Pack, id })? else { return Ok(None) };
            let source = PackSource::Mapped(map);
            if packs.insert(id, LazyPack { proof, source, open: OnceLock::new(), opening: Default::default() }).is_some() {
                return Err(invalid("duplicate fast pack").into());
            }
            ids.push(id);
        }
        // Each lane checks one contiguous run of blocks front to back. A mapped
        // file is read ahead along a few sequential streams (a MakepadOS pin
        // follows four): blocks dealt out one at a time to every worker would
        // restart each stream at its smallest window on every fault.
        const STREAMS: usize = 4;
        let lanes = workers.clamp(1, STREAMS).min(blocks.len()).max(1);
        parallel_map(&blocks, lanes, |_, &(block, hash)| {
            check(cancel)?;
            verify_block(block, hash?, &pack::WireSha)?;
            Ok(())
        })?;
        let dict_end = start + index.len() + offset;
        let dictionary = dict_end - len..dict_end;
        let proofs = start + index.len() + plan.len();
        let root = launch.header.root_crate;
        let page = Arc::new(cert::ProofMap { page: cert::ProjectionPage::Tables(page), inputs, map, index: start..proofs, proofs: proofs..end,
            cold, dictionary, pack_ids: ids, stamps, count, direct_slots: Default::default() });
        Ok(Some((Self { page, packs: Arc::new(packs), prefetch: None, image_makers: HashMap::new(), frames: FrameCache::new(), identity }, root, offset)))
    }

    /// The app of a release archive that `seal` names, its objects laid out for this receiver.
    fn open_archive(archive: &Arc<ReleaseArchive>, seal: &AppSeal, inputs: Id, workers: usize) -> Result<(Self, Id, usize)> {
        let image = crate::cache::pool_index::MappedImage::from_archive(archive, seal, inputs, workers)?.ok_or(Error::AppSealMismatch)?;
        let stamps = image.archive().ok_or(Error::CorruptFrame)?.stamps()?;
        if stamps.iter().any(|&stamp| stamp.0 != ARCH || !cert::features_current(stamp)) { return Err(Error::AppSealMismatch); }
        let root = image.launch()?.head.root_crate;
        let count = image.total_syms().checked_add(image.boot.symbol_count).ok_or(invalid("image symbol count"))?;
        let identity = pack::digest(&[&crate::cache::pool_index::seal_id(seal)?.0[..], &archive.root().0].concat());
        let page = Arc::new(cert::ProofMap { page: cert::ProjectionPage::Image(image), inputs, map: archive.map(), index: 0..0, proofs: 0..0,
            cold: 0..0, dictionary: 0..0, pack_ids: vec![archive_file(&archive.root())], stamps, count, direct_slots: OnceLock::new() });
        Ok((Self { page, packs: Arc::default(), prefetch: None, image_makers: HashMap::new(), frames: FrameCache::new(), identity }, root, 0))
    }

    /// One reader walks each section in consumption order. It owns only the pinned
    /// mappings, never the FastPage that joins it on an abandoned launch.
    fn start_prefetch(&mut self, workers: usize, cancel: Arc<AtomicBool>) -> Result<()> {
        let Some(image) = self.page.image().filter(|image| !image.startup.is_empty() && image.archive().is_none()) else { return Ok(()) };
        image.begin_prefetch(workers, cancel.clone());
        let read = move |page: &cert::ProofMap, packs: &HashMap<FileId16, LazyPack>, cancel: &AtomicBool| -> Result<()> {
            let _kept = crate::zone_alloc::kept();
            let image = page.image().ok_or(Error::CorruptFrame)?;
            check(cancel)?;
            image.prepare_data_map()?;
            check(cancel)?;
            image.startup_hash()?;
            check(cancel)?;
            // Older repacks can contain only optional bodies. Leave their
            // directory to startup_pack, after compulsory linking.
            if !image.has_startup_roots() { return Ok(()); }
            let pack = packs.get(&image.packs[0].entry.pack_id).ok_or(Error::CorruptFrame)?.open()?;
            if let Some(first) = pack.directory.tables().frame(0) {
                let head = pack.map.as_ref().as_ref().get(first.stored_off as usize..first.stored_end()? as usize)
                    .ok_or(Error::CorruptFrame)?;
                crate::cache::pool_index::MappedImage::prefault_range(head);
            }
            Ok(())
        };
        // Even a single decode worker can compute while the reader is in I/O.
        let (page, packs, stop) = (self.page.clone(), self.packs.clone(), cancel.clone());
        match crate::run_threads::spawn("pool-prefetch", move || read(&page, &packs, &stop)) {
            Ok(job) => self.prefetch = Some(job),
            Err(e) => {
                eprintln!("relax pool: reading startup sections inline ({e})");
                read(&self.page, &self.packs, &cancel)?;
            }
        }
        Ok(())
    }

    fn finish_prefetch(&mut self) -> Result<()> {
        if let Some(job) = self.prefetch.take() {
            job.join().map_err(|_| Error::Publish(PoolPublishError::Worker))??;
        }
        Ok(())
    }

    /// The pack `id`, opened and checked against the launch's proof on its first read.
    pub(super) fn pack(&self, id: &FileId16) -> Result<&MappedPack> {
        self.packs.get(id).ok_or(Error::CorruptFrame)?.open()
    }

    /// Opens the distinct packs of `ids` together, each on its own worker.
    pub(super) fn open_packs(&self, ids: impl IntoIterator<Item = FileId16>, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<()> {
        let mut ids: Vec<_> = ids.into_iter().filter(|id| self.packs.get(id).is_none_or(|p| p.open.get().is_none())).collect();
        ids.sort_unstable();
        ids.dedup();
        parallel_map(&ids, workers, |_, id| {
            check(cancel)?;
            self.pack(id).map(|_| ())
        })?;
        Ok(())
    }

    /// The frames a record reads, for a function its own record's or those of the one it shares.
    fn spans<'p>(p: &'p MappedPack, id: Id, loc: &FrameLocator, kind: RecordKind) -> Result<relax_pool_wire::frame::FrameSpans<'p>> {
        Ok(if kind == RecordKind::Fn { p.directory.function_spans(id, loc)? } else { p.directory.record_spans(id, kind, loc)? })
    }

    /// The last frame a record reads: a frame-sorted batch ends only past it.
    pub(super) fn last_frame(&self, id: Id, loc: &FrameLocator, kind: RecordKind) -> Result<u64> {
        let p = self.pack(&loc.pack_id)?;
        let last = Self::spans(p, id, loc, kind)?.last().ok_or(Error::CorruptFrame)?;
        Ok(last.frame_id)
    }

    /// Check the selected object independently of the containing frame.
    /// Even the deferred diagnostic tail participates in this digest.
    pub(super) fn body<'b>(&self, bytes: &'b [u8], f: &FunctionEntry, proof: &cert::Cert, abi: u32)
        -> std::result::Result<FnRecord<'b>, Refusal> {
        let Some((arch, stamp)) = proof.features() else { return admit_body(bytes, f, abi) };
        let s = StampedFnRecord::decode_as(bytes, f.object_id, f.fn_code_key, f.cert_digest, cert::sha).map_err(|_| Refusal::Corrupt)?;
        let r = s.body;
        if arch != ARCH || r.target_arch != ARCH || r.abi_flags & !(abi & ARCH.abi_flags()) != 0 { return Err(Refusal::Stale); }
        if stamp != s.stamp || !self.page.stamps.contains(&(arch, stamp)) { return Err(Refusal::Stale); }
        if r.verdict != f.verdict || r.entry_off != 0 { return Err(Refusal::Corrupt); }
        Ok(r)
    }

    fn frame(&self, pack: FileId16, p: &MappedPack, n: u64) -> Result<Arc<Vec<u8>>> {
        if let Some(hit) = self.frames.get((pack, n)) { return Ok(hit); }
        let bytes = Arc::new(p.decode(n)?);
        self.frames.put((pack, n), &bytes);
        Ok(bytes)
    }

    /// The startup image is taken: drop the decoded frames. The count of
    /// reads they saved is returned.
    pub(super) fn release_frames(&self) -> u64 { self.frames.release() }

    pub(super) fn record(&self, loc: FrameLocator, id: Id, kind: RecordKind, cancel: &dyn Cancel) -> Result<RecordBytes> {
        let p = self.pack(&loc.pack_id)?;
        let mut spans = Self::spans(p, id, &loc, kind)?;
        let first = spans.next().ok_or(Error::CorruptFrame)?;
        check(cancel)?;
        let frame = self.frame(loc.pack_id, p, first.frame_id)?;
        let start = first.raw_offset as usize;
        let end = first.raw_end(frame.len() as u64)? as usize;
        jit_obs().inc_pool_bytes(loc.raw_len);
        if first.raw_len == loc.raw_len { return Ok(RecordBytes::Frame(frame, start..end)); }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(loc.raw_len as usize).map_err(|_| Error::RelayoutRequired)?;
        bytes.extend_from_slice(&frame[start..end]);
        for span in spans {
            check(cancel)?;
            let raw = self.frame(loc.pack_id, p, span.frame_id)?;
            let end = span.raw_end(raw.len() as u64)?;
            bytes.extend_from_slice(&raw[span.raw_offset as usize..end as usize]);
        }
        if bytes.len() as u64 != loc.raw_len { return Err(Error::CorruptFrame); }
        Ok(RecordBytes::Owned(bytes))
    }

    pub(super) fn fetch(&self, records: &[Read], workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Fetch> {
        self.open_packs(records.iter().map(|r| r.1.pack_id), workers, cancel)?;
        let mut todo = Vec::new();
        let mut split = Vec::new();
        for &(id, loc, kind) in records {
            check(cancel)?;
            let p = self.pack(&loc.pack_id)?;
            let mut spans = Self::spans(p, id, &loc, kind)?;
            let first = spans.next().ok_or(Error::CorruptFrame)?;
            todo.push((loc.pack_id, first.frame_id));
            if first.raw_len != loc.raw_len {
                let mut parts = vec![first];
                for part in spans {
                    check(cancel)?;
                    todo.push((loc.pack_id, part.frame_id));
                    parts.push(part);
                }
                split.push((id, loc.raw_len, parts));
            }
        }
        todo.sort_unstable();
        todo.dedup();
        let mut fetch = Fetch::default();
        fetch.frames.reserve(todo.len());
        fetch.frames.extend(parallel_map(&todo, workers, |_, &(id, frame)| {
            check(cancel)?;
            Ok(((id, frame), self.frame(id, self.pack(&id)?, frame)?))
        })?);
        for (id, len, parts) in split {
            let mut bytes = Vec::with_capacity(len as usize);
            for part in parts {
                check(cancel)?;
                bytes.extend_from_slice(fetch.bytes(id, part)?);
            }
            if bytes.len() as u64 != len { return Err(Error::CorruptFrame); }
            fetch.joined.insert(id, bytes);
        }
        Ok(fetch)
    }
}

struct Pack {
    entry: PackEntry,
    bytes: OnceLock<Vec<u8>>,
}

struct DirectoryTables<'a> {
    tables: PackTables<'a>,
    starts: Vec<u64>,
}

type Read = (Id, FrameLocator, RecordKind);

/// Keep inflated frames across closure waves. A late dependency in an earlier
/// frame is free of further I/O. Only records crossing a frame need stitching.
#[derive(Default)]
pub(super) struct Fetch {
    sealed_roots: bool,
    frames: HashMap<(FileId16, u64), Arc<Vec<u8>>>,
    joined: HashMap<Id, Vec<u8>>,
}

impl Fetch {
    pub(super) fn bytes(&self, id: Id, loc: FrameLocator) -> Result<&[u8]> {
        if let Some(b) = self.joined.get(&id) { return Ok(b); }
        let b = &self.frames[&(loc.pack_id, loc.frame_id)];
        let end = loc.raw_end(b.len() as u64)?;
        Ok(&b[loc.raw_offset as usize..end as usize])
    }

    fn fetch<'a, R: PoolReader + Sync>(&mut self, reader: &R, lease: &R::Lease, packs: &'a HashMap<FileId16, Pack>,
        tables: &mut HashMap<FileId16, DirectoryTables<'a>>, records: &[Read], req: &PoolLinkRequest<'_>) -> Result<()>
    where R::Lease: Sync {
        let cancel = req.cancel;
        for &(_, loc, _) in records {
            if tables.contains_key(&loc.pack_id) { continue; }
            check(cancel)?;
            let file = PoolFile { kind: PoolFileKind::Pack, id: loc.pack_id };
            let pack = packs.get(&file.id).ok_or(Error::CorruptFrame)?;
            let len = pack.entry.file_len;
            if reader.file_len(lease, file)? != len { return Err(Error::CorruptFrame); }
            let mut head = [0; PackLayout::HEAD_LEN];
            reader.read_at(lease, file, 0, &mut head)?;
            let layout = PackLayout::parse(&head, len).map_err(|_| Error::CorruptFrame)?;
            let (start, end) = layout.tables_range();
            let mut bytes = buffer(end - start)?;
            reader.read_at(lease, file, start, &mut bytes)?;
            jit_obs().inc_dir_reads(1);
            let bytes = pack.bytes.get_or_init(|| bytes);
            let t = PackTables::parse(&layout, bytes, &pack::WireSha).map_err(|_| Error::CorruptFrame)?;
            let mut starts = Vec::new();
            let mut at = 0;
            for f in t.frames() { starts.push(at); at += f.raw_len; }
            tables.insert(file.id, DirectoryTables { tables: t, starts });
        }
        let mut todo = BTreeMap::new();
        let mut split = Vec::new();
        for &(id, loc, kind) in records {
            check(cancel)?;
            let DirectoryTables { tables: t, starts } = &tables[&loc.pack_id];
            let f = t.frame(loc.frame_id).ok_or(Error::CorruptFrame)?;
            let row = t.find(&id).ok_or(Error::CorruptFrame)?;
            if loc.raw_offset >= f.raw_len || starts[loc.frame_id as usize] + loc.raw_offset != row.stream_off
                || loc.raw_len != row.len || row.kind != kind { return Err(Error::CorruptFrame); }
            let mut need = |s: FrameLocator| -> Result<()> {
                if !self.frames.contains_key(&(s.pack_id, s.frame_id)) {
                    let frame = t.frame(s.frame_id).ok_or(Error::CorruptFrame)?;
                    todo.insert((s.pack_id, frame.stored_off), (s.pack_id, *t, frame));
                }
                Ok(())
            };
            if loc.raw_len <= f.raw_len - loc.raw_offset { need(loc)?; }
            else {
                let spans: Vec<_> = pack::record_spans(t, &loc)?.collect();
                for &s in &spans { need(s)?; }
                split.push((id, loc.raw_len, spans));
            }
        }
        let jobs: Vec<_> = todo.into_values().collect();
        let per = jobs.len().div_ceil(req.workers.max(1)).max(1);
        let decode = |range: std::ops::Range<usize>| -> Result<Vec<_>> {
            let _kept = crate::zone_alloc::kept();
            let mut out = Vec::with_capacity(range.len());
            for i in range {
                check(cancel)?;
                let (id, t, f) = jobs[i];
                let mut stored = buffer(f.stored_len)?;
                reader.read_at(lease, PoolFile { kind: PoolFileKind::Pack, id }, f.stored_off, &mut stored)?;
                let mut raw = buffer(f.raw_len)?;
                t.decode_frame(f.frame_id, &stored, &pack::WireSha, &mut raw).map_err(|_| Error::CorruptFrame)?;
                jit_obs().inc_frame_reads(1);
                jit_obs().inc_decompressed_bytes(f.raw_len);
                out.push(((id, f.frame_id), Arc::new(raw)));
            }
            Ok(out)
        };
        let n = jobs.len();
        crate::pool::scope(|scope| -> Result<()> {
            let decode = &decode;
            let workers: Vec<_> = (per..n).step_by(per).map(|i| scope.spawn(move || decode(i..(i + per).min(n)))).collect();
            self.frames.extend(decode(0..per.min(n))?);
            for w in workers { self.frames.extend(w.join().map_err(|_| Error::Publish(PoolPublishError::Worker))??); }
            Ok(())
        })?;
        for (id, len, spans) in split {
            let mut bytes = buffer(len)?;
            let mut at = 0;
            for s in spans {
                let part = self.bytes(id, s)?;
                bytes[at..at + part.len()].copy_from_slice(part);
                at += part.len();
            }
            if at != bytes.len() { return Err(Error::CorruptFrame); }
            self.joined.insert(id, bytes);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Directory<'a> {
    arena: SymArena,
    rows: Vec<bind::Binding>,
    positions: HashMap<Id, usize>,
    certs: HashMap<Id, cert::Cert>,
    symbols: BTreeMap<Id, Desc>,
    metadata: HashMap<Id, &'a [u8]>,
    defs: HashMap<Id, DefBytes>,
    names: HashMap<Id, String>,
    files: HashMap<Id, String>,
}

impl<'a> Directory<'a> {
    fn open(index: &Index<'a>, app: &index::AppEntry, cancel: &dyn Cancel) -> Result<(Self, Vec<Option<Id>>)> {
        let mut d = Self::default();
        let mut ordinals = Vec::new();
        for ordinal in 0..app.binding_count {
            check(cancel)?;
            let b = index.binding(app, ordinal)?;
            let identity = index.identity(&b)?;
            let (key, bytes) = (identity.namespace, identity.payload);
            if key.is_zero() { return Err(invalid("identity namespace").into()); }
            if identity.tag >= dictionary::CERT {
                if b.selected.is_some() || !b.fn_code_key.is_zero() { return Err(invalid("executable metadata").into()); }
                let duplicate = match identity.tag {
                    dictionary::CERT => {
                        let proof = cert::CertRecord::open(bytes, &key).map_err(|_| invalid("certificate"))?;
                        d.certs.insert(key, proof).is_some()
                    }
                    dictionary::SYMBOL => d.symbols.insert(key, Desc::decode(bytes)?).is_some(),
                    dictionary::DATA => d.metadata.insert(key, bytes).is_some(),
                    dictionary::DEF => d.defs.insert(key, DefBytes(bytes.into())).is_some(),
                    dictionary::NAME => {
                        let name = std::str::from_utf8(bytes).map_err(|_| invalid("fault name"))?;
                        d.names.insert(key, name.into()).is_some()
                    }
                    dictionary::FILE => {
                        let path = std::str::from_utf8(bytes).map_err(|_| invalid("file path"))?;
                        if path.is_empty() || path.contains('\0') { return Err(invalid("file path").into()); }
                        d.files.insert(key, path.into()).is_some()
                    }
                    _ => return Err(invalid("dictionary tag").into()),
                };
                if duplicate { return Err(invalid("duplicate dictionary entry").into()); }
                ordinals.push(None);
                continue;
            }
            let r = d.arena.intern_identity(&identity).map_err(|_| invalid("structural identity"))?;
            let sym = d.arena.sym(r);
            if d.arena.mode(r) != b.mode || d.positions.insert(sym, d.rows.len()).is_some() {
                return Err(invalid("conflicting binding").into());
            }
            let forward = match d.arena.node(r) {
                Node::Alias { target, .. } => Some(d.arena.sym(*target)),
                _ => None,
            };
            d.rows.push(bind::Binding { sym, family: b.fn_code_key, name: Default::default(), prepared: false, forward });
            ordinals.push(Some(sym));
        }
        Ok((d, ordinals))
    }

    fn elect(&self, index: &Index<'_>, row: &bind::Binding, req: &PoolLinkRequest<'_>) -> Result<Option<FunctionEntry>> {
        let family = row.family;
        let mode = self.arena.mode(self.arena.lookup(&row.sym).ok_or(invalid("function identity"))?);
        let n = index.count(Section::Functions);
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if index.function(mid)?.fn_code_key < family { lo = mid + 1; } else { hi = mid; }
        }
        let mut choices = Vec::new();
        for i in lo..n {
            let f = index.function(i)?;
            if f.fn_code_key != family { break; }
            choices.push(f);
        }
        let selected = index::select_candidate(family, mode, &choices, |f| {
            Ok(cert::admit(mode, &f.verdict).is_ok() && self.certs.get(&f.cert_digest).is_some_and(|p|
                p.summary_digest() == f.dep_summary_digest && p.validate(&row.sym, req.facts).is_hit()))
        }, req.cancel)?;
        Ok(selected.copied())
    }
}

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
enum Need {
    /// A compulsory root's or an optional startup body's code: a root without one fails the launch.
    Body(Id),
    /// A slot, without code, for a function something placed names: its first call demands it.
    Prepare(Id),
    Data(Id),
    Symbol(Id),
}

/// Cold demand uses the launch's local bindings, even for runtime entries and providers
/// that no startup body names. Check their host ABI before entry.
fn placed_upfront(desc: &Desc) -> bool {
    !matches!(desc, Desc::Sandbox { .. })
}

#[derive(Default)]
struct Closure {
    bodies: HashMap<Id, FunctionEntry>,
    data: BTreeMap<Id, (FrameLocator, DataMeta)>,
    made_by: HashMap<Id, Vec<Id>>,
    symbols: BTreeMap<Id, Desc>,
    /// The display names the installed bodies' diagnostic tails give.
    names: HashMap<Id, String>,
    /// Startup bodies refused as built for another target or feature epoch.
    stale: Vec<Id>,
    fetch: Fetch,
}

impl Closure {
    /// `roots`: the compulsory roots, whose Body needs must install. Every other Body need is an
    /// optional startup body. Each function a placed body, vtable, dictionary symbol or elected
    /// certificate names gets a prepared slot, transitively, without reading its code.
    fn load(index: &Index<'_>, dir: &mut Directory<'_>, roots: &HashSet<Id>, mut todo: Vec<Need>, req: &PoolLinkRequest<'_>,
        mut fetch: impl FnMut(&mut Fetch, &[Read]) -> Result<()>) -> Result<Self> {
        use Need::*;
        let mut out = Self { bodies: HashMap::new(), data: BTreeMap::new(), made_by: HashMap::new(),
            symbols: BTreeMap::new(), names: HashMap::new(), stale: Vec::new(), fetch: Fetch::default() };
        let mut seen = HashSet::new();
        let mut walked = HashSet::new();
        let mut objects = HashSet::new();
        for (&key, desc) in &dir.symbols {
            if placed_upfront(desc) { todo.push(Symbol(key)); }
        }
        while !todo.is_empty() {
            let mut reads = Vec::new();
            let mut functions = Vec::new();
            let mut data_rows = Vec::new();
            while let Some(need) = todo.pop() {
                check(req.cancel)?;
                if !seen.insert(need) { continue; }
                match need {
                    Body(sym) | Prepare(sym) => {
                        let body = matches!(need, Body(_));
                        let &i = dir.positions.get(&sym).ok_or(Error::MissingCompulsoryObject(sym))?;
                        dir.rows[i].prepared = true;
                        if let Some(target) = dir.rows[i].forward {
                            todo.push(if body { Body(target) } else { Prepare(target) });
                            continue;
                        }
                        if !body && walked.contains(&sym) { continue; }
                        let Some(f) = dir.elect(index, &dir.rows[i], req)? else {
                            if roots.contains(&sym) { return Err(Error::MissingCompulsoryObject(sym)); }
                            continue;
                        };
                        if walked.insert(sym) {
                            for read in dir.certs[&f.cert_digest].reads() {
                                if let cert::Subject::Code(s) = read.subject { todo.push(Prepare(s)); }
                            }
                        }
                        if !body { continue; }
                        if !objects.insert(f.object_id) { return Err(invalid("duplicate object ownership").into()); }
                        reads.push((f.object_id, f.locator, RecordKind::Fn));
                        functions.push((sym, f));
                        out.bodies.insert(sym, f);
                    }
                    Data(id) => {
                        let n = index.data_number(id).map_err(|_| Error::MissingCompulsoryObject(id))?;
                        let d = index.data(n)?;
                        if !objects.insert(id) { return Err(invalid("conflicting record identities").into()); }
                        reads.push((id, d.locator, RecordKind::Data));
                        data_rows.push(d);
                    }
                    Symbol(key) => {
                        let desc = match dir.symbols.remove(&key) {
                            Some(d) => d,
                            None if dir.positions.contains_key(&key) => Desc::Thunk(key),
                            None => return Err(Error::MissingCompulsoryObject(key)),
                        };
                        match &desc {
                            Desc::Thunk(id) | Desc::TierRec { slot: id, .. } => todo.push(Prepare(*id)),
                            Desc::Made(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Data(id) | Desc::Rw(id) => todo.push(Data(*id)),
                            Desc::ThreadLocal(t) => todo.push(Data(t.initializer)),
                            Desc::Foreign(i) | Desc::Missing(i) => {
                                if !req.host.admits(i) { return Err(Error::MissingImport(i.def)); }
                            }
                            _ => {}
                        }
                        out.symbols.insert(key, desc);
                    }
                }
            }
            if reads.is_empty() { break; }
            fetch(&mut out.fetch, &reads)?;
            for (sym, f) in functions {
                check(req.cancel)?;
                let r = match admit_body(out.fetch.bytes(f.object_id, f.locator)?, &f, req.host.abi_flags) {
                    Ok(r) => r,
                    Err(Refusal::Corrupt) => return Err(Error::CorruptFrame),
                    Err(Refusal::Stale) if roots.contains(&sym) => return Err(Error::MissingCompulsoryObject(sym)),
                    Err(Refusal::Stale) => {
                        out.bodies.remove(&sym);
                        out.stale.push(sym);
                        continue;
                    }
                };
                if let Some(name) = diag_name(&r) { out.names.insert(sym, name); }
                todo.extend(r.syms.iter().filter(|&s| s != SELF_SYM).map(Symbol));
            }
            for d in data_rows {
                check(req.cancel)?;
                let id = d.data_id;
                let r = DataRecord::decode(out.fetch.bytes(id, d.locator)?).map_err(|_| Error::CorruptFrame)?;
                let bytes = dir.metadata.get(&id).ok_or(Error::MissingCompulsoryObject(id))?;
                // Mutable identities name allocation sites, so authenticate the
                // image independently of the self-described pack frame table.
                if r.data_id != id || r.size != d.size || u64::from(r.align) != d.align
                    || bytes.get(..32) != Some(&r.digest(&pack::WireSha)?.0) { return Err(Error::CorruptFrame); }
                let meta = DataMeta::decode(&bytes[32..], &r)?;
                let kind = pack::index_data_kind(r.kind, meta.owner == data::Owner::Static).map_err(|_| invalid("storage class"))?;
                if kind != d.kind { return Err(invalid("data role").into()); }
                if let Some(v) = &meta.vtable {
                    todo.push(Symbol(v.made));
                    for &maker in &v.makers {
                        let &i = dir.positions.get(&maker).ok_or(Error::MissingCompulsoryObject(maker))?;
                        let body = dir.rows[i].forward.unwrap_or(maker);
                        out.made_by.entry(body).or_default().push(id);
                        todo.push(Prepare(maker));
                    }
                }
                todo.extend(r.syms.iter().filter(|&s| s != SELF_SYM).map(Symbol));
                out.data.insert(id, (d.locator, meta));
            }
        }
        Ok(out)
    }
}

#[cfg(target_arch = "aarch64")]
pub(super) const ARCH: record::TargetArch = record::TargetArch::Aarch64;
#[cfg(not(target_arch = "aarch64"))]
pub(super) const ARCH: record::TargetArch = record::TargetArch::X86_64;

/// The thread-local key form this process's code reads, and its value.
pub(crate) fn tls_key_of(u: &Unit) -> (KeyShape, Key) {
    let v = u.env.reloc_value(rir::Reloc::TlsKey);
    if x64::TLS_TWO_LOAD { return (KeyShape::TwoLoad, Key::Pooled(v)); }
    #[cfg(target_arch = "aarch64")]
    if x64::TLS_BYTE_OFFSET { (KeyShape::Arm64Signed, Key::Pooled(v)) }
    else { (KeyShape::Arm64Scaled, Key::Arm64ByteOffset(v)) }
    #[cfg(not(target_arch = "aarch64"))]
    { (KeyShape::X64Disp, Key::X64Disp(v as i32)) }
}

type BindingResult<T> = std::result::Result<T, WireError>;

/// Placed locals by identity. Identities are digests: the fast hash mixes
/// them as well as the default one, at a fraction of the cost per lookup.
pub(super) type Locals = crate::fxhash::HashMap<Id, Sym>;

/// Where a launch from slabs has the objects of its image.
struct SlabObjects {
    /// By data row.
    at: Vec<u64>,
    /// The rows that no slab has, and the offset of each in room of its own.
    rest: Vec<(u32, u64)>,
    /// The bytes of that room, constants and statics.
    extents: [u64; 2],
}

/// Makes the constants of a private Unit read-only.
fn protect_data(at: u64, len: u64) -> Result<()> {
    #[cfg(unix)]
    {
        unsafe extern "C" { fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32; }
        // SAFETY: whole, exclusively owned pages, which no thread writes any more.
        if unsafe { mprotect(at as *mut u8, len as usize, 1) } != 0 { return Err(Error::DataOutOfRange); }
    }
    #[cfg(not(unix))]
    let _ = (at, len);
    Ok(())
}

/// The layout of the block every thread has.
fn shared_tls(host: &PoolHost) -> os::tls::TlsArena<'_> {
    os::tls::TlsArena::new(&TLS_NEXT, &host.returned_tls, TLS_FIRST_FREE, TLS_CAP as u32).with_high_water(&TLS_USED)
}

struct Placement<'a, 'r> {
    u: &'a mut Unit,
    slots: &'a PreparedSlots,
    host: &'r PoolHost,
    tls: os::tls::TlsReservation<'r>,
    // The single-domain layout has one symbol per checked record. Vtable
    // slots are filled early so their made cells can bind before reserve.
    graph: &'a DataGraph<'a>,
    objects: Vec<Option<Sym>>,
    image_objects: HashMap<Id, Sym>,
    /// The slabs the launch may run, whose code has places for the statics and thread-locals.
    slab: Option<slab_load::Places<'a>>,
    bound: Locals,
    files: HashMap<Id, u32>,
    defs: &'a HashMap<Id, DefBytes>,
    /// source paths by file identity (dictionary::FILE)
    paths: &'a HashMap<Id, String>,
    /// the definitions with an ordinary static
    statics: HashSet<DefBytes>,
    storage: Storage,
}

impl Placement<'_, '_> {
    fn slot(&self, id: Id) -> BindingResult<u32> {
        self.slots.get(&id).ok_or(invalid("unprepared target"))
    }

    fn def(&self, id: Id) -> BindingResult<DefBytes> {
        self.defs.get(&id).cloned().ok_or(invalid("definition"))
    }

    fn object(&self, id: &Id) -> BindingResult<Sym> {
        if let Some(&symbol) = self.image_objects.get(id) { return Ok(symbol); }
        self.objects[self.graph.object_index(id)?].ok_or(invalid("unplaced initializer"))
    }

    fn alloc(&mut self, index: usize, r: &DataRecord<'_>, meta: &DataMeta, private: bool) -> BindingResult<u64> {
        let u = &self.u;
        let align = u64::from(r.align);
        let size = r.size.checked_add(1).ok_or(invalid("data extent"))?;
        if private && u.rw_next.load(Ordering::Relaxed).checked_next_multiple_of(align)
            .and_then(|at| at.checked_add(size)).is_none_or(|n| n > u.rw_end) { return Err(invalid("data window")); }
        let owned = matches!(meta.owner, data::Owner::Static | data::Owner::ThreadLocal);
        let placed = match &mut self.slab {
            Some(s) if owned || private => s.static_at(&r.data_id, size, align).map_err(invalid)?.map(|off| u.syms.dom0() + u64::from(off)),
            _ => None,
        };
        let (at, s) = if owned {
            let at = placed.unwrap_or_else(|| u.rw_data(size, align));
            let s = u.syms.snapshot_static(at, r.size, align);
            if meta.owner == data::Owner::Static {
                let def = self.def(r.data_id)?;
                self.statics.insert(def.clone());
                self.storage.statics.push(bind::Static { def, unbound: s.id, address: at, size: r.size, initial: None });
            }
            (at, s)
        } else if private {
            let s = match placed {
                Some(at) => u.rw_sym_in(at, r.size.max(1), align, None),
                None => u.rw_sym(r.size.max(1), align, None),
            };
            (u.syms.addr(s), s)
        } else {
            // Small literals and vtables share pages. Prefaulting each
            // separately costs a syscall per object on Linux.
            let at = code_mem::try_bump(&u.data_next, size, align, u.data_end).ok_or(invalid("data window"))?;
            if size >= os::mem::page_size() { os::mem::prefault(at, size as usize); }
            let s = u.syms.add_data(at, r.size, align, syms::DataKind::Relocs(Vec::new()), false);
            self.storage.ro_addrs.push(at);
            (at, s)
        };
        self.objects[index] = Some(s);
        Ok(at)
    }

    fn external(&mut self, desc: &Desc) -> BindingResult<Sym> {
        let u = &self.u;
        Ok(match desc {
            Desc::Thunk(s) => {
                let id = self.slot(*s)?;
                u.syms.intern(SymKind::Thunk(id), u.slots.callable(id))
            }
            Desc::Made(v) => u.syms.made_sym(self.object(v)?),
            Desc::TierRec { slot, field: data::TierField::Loop } => loop_counter_sym(u, self.slot(*slot)?),
            Desc::Site { file, pos, line, col, msg } => {
                let next = u32::try_from(self.files.len()).map_err(|_| invalid("site file"))?;
                let id = *self.files.entry(*file).or_insert(next);
                self.storage.site_files.insert(id, *file);
                u.site_syms_raw(id, self.paths.get(file).map_or("", String::as_str), *pos, *line, *col, msg)
            }
            Desc::Rt { entry, abi } if self.host.runtime(entry, abi) =>
                runtime_sym(self.u, entry).ok_or(invalid("runtime entry"))?,
            Desc::Provided { binding, name } => {
                let addr = self.host.provider(binding, name).ok_or(invalid("provider"))?;
                u.syms.intern(SymKind::Provided(name.clone()), addr)
            }
            _ => return Err(invalid("unsupported external binding")),
        })
    }

    fn image_object<'a>(&mut self, layout: &'a DomainRehomer, id: Id, private: Option<bool>) -> Result<(Sym, &'a data::Image)> {
        let (writable, obj) = layout.placed(0, id).ok_or(invalid("image data object"))?;
        if private.is_some_and(|p| p != writable) { return Err(invalid("image data slab").into()); }
        if let Some(&s) = self.image_objects.get(&id) { return Ok((s, obj)); }
        let align = u64::from(obj.align);
        // `place_read_only` registered what the image declares on the other slab.
        if !writable { return Err(invalid("undeclared image data").into()); }
        let s = self.u.syms.snapshot_static(obj.address, obj.size, align);
        self.image_objects.insert(id, s);
        Ok((s, obj))
    }

    /// Registers the image's vtables and the read-only objects `symbols` name, all at once and by
    /// address. In the order of their identities each of them would land in the middle of the
    /// address index and move its tail.
    fn place_read_only(&mut self, layout: &DomainRehomer, vtables: &[(Id, String, Vec<u32>)], symbols: &BTreeMap<Id, Desc>) -> Result<()> {
        if vtables.iter().any(|(_, name, _)| !name.starts_with(syms::VTABLE_NAME))
            || !vtables.is_empty() && RT_NOTES.load(Ordering::Acquire) { return Err(invalid("image vtable").into()); }
        let named = vtables.iter().map(|(id, name, _)| (*id, Some(name)));
        let plain = symbols.values().filter_map(|desc| match desc {
            Desc::Data(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Rw(id) => Some((*id, None)),
            _ => None,
        });
        let mut seen = HashSet::with_capacity(vtables.len());
        let mut objects = Vec::with_capacity(vtables.len());
        for (id, name) in named.chain(plain) {
            if !seen.insert(id) { continue; }
            let (writable, obj) = layout.placed(0, id).ok_or(invalid("image data object"))?;
            if !writable { objects.push((id, obj, name)); }
            else if name.is_some() { return Err(invalid("image data slab").into()); }
        }
        objects.sort_by_key(|(_, obj, _)| obj.address);
        let batch = objects.iter().map(|(_, obj, name)| (obj.address, obj.size, u64::from(obj.align), name.cloned())).collect();
        let placed = self.u.syms.add_data_batch(batch, |_, _| Vec::new());
        self.storage.ro_addrs.extend(objects.iter().map(|(_, obj, _)| obj.address));
        self.image_objects.extend(objects.iter().map(|&(id, ..)| id).zip(placed));
        Ok(())
    }

    /// Reads where the slabs have each object of the image, whose data rows are `rows`, once they can
    /// give every slot its body: the runtime's entries are in `bound` and every import has an address.
    fn slab_objects(&self, f: &mut slab_load::Files, head: &relax_pool_wire::image::DataHead, rows: &[FastDataMap]) -> std::result::Result<SlabObjects, String> {
        let u = &*self.u;
        f.bind(u, self.slots.len(), &|key| self.bound.get(key).map(|s| u.syms.value(*s)))?;
        if f.objects() != rows.len() { return Err("the launch has other data".into()); }
        let _kept = crate::zone_alloc::kept();
        let mut out = SlabObjects { at: Vec::with_capacity(rows.len()), rest: Vec::new(), extents: [0; 2] };
        let mut taken = slab_load::Taken::default();
        for (row, i) in rows.iter().zip(0..) {
            row.validate(head).map_err(|e| e.to_string())?;
            let at = f.object_at(u, i as usize, row, &mut taken)?;
            if at.is_none() {
                let end = &mut out.extents[row.slab as usize];
                let align = u64::from(row.align);
                if align == 0 || !align.is_power_of_two() { return Err("unmatched object has invalid align".into()); }
                let place = end.checked_next_multiple_of(align).ok_or("unmatched object extent overflow")?;
                let span = row.size.max(1).checked_add(1).ok_or("unmatched object size overflow")?;
                *end = place.checked_add(span).ok_or("unmatched object extent overflow")?;
                out.rest.push((i, place));
            }
            out.at.push(at.unwrap_or(0));
        }
        Ok(out)
    }

    /// Takes room for the image's data that no slab has, and writes all of it. The slabs have the
    /// constants, and hold the statics' initial images.
    fn place_slab_data(&mut self, f: &slab_load::Files, image: &crate::cache::pool_index::MappedImage, rows: &[FastDataMap], objects: &mut SlabObjects, imports: &[u64]) -> Result<()> {
        let u = &*self.u;
        let page = os::mem::page_size();
        let [ro_len, rw_len] = objects.extents;
        let extent = ro_len.checked_next_multiple_of(page).ok_or(Error::DataOutOfRange)?;
        let align = u64::from(image.data_head()?.align);
        let mut bases = [0; 2];
        if ro_len != 0 { bases[0] = code_mem::try_bump(&u.data_next, extent, align.max(page), u.data_end).ok_or(Error::DataOutOfRange)?; }
        if rw_len != 0 { bases[1] = code_mem::try_bump(&u.rw_next, rw_len, align, u.rw_end).ok_or(Error::DataOutOfRange)?; }
        for &(row, off) in &objects.rest {
            let r = &rows[row as usize];
            let limit = objects.extents[r.slab as usize];
            if off.checked_add(r.size).is_none_or(|end| end > limit) { return Err(Error::DataOutOfRange); }
            objects.at[row as usize] = bases[r.slab as usize].checked_add(off).ok_or(Error::DataOutOfRange)?;
        }
        f.fill_statics(u).map_err(Error::Backend)?;
        let rest: Vec<u32> = objects.rest.iter().map(|r| r.0).collect();
        image.fill_rows(&rest, |row| objects.at.get(row as usize).copied(), |slot| u.slots.callable(slot), imports, |row, bytes| {
            assert!(bytes.len() as u64 <= rows[row as usize].size, "unmatched object initializer exceeds row size");
            // SAFETY: `off + row.size <= extent` was verified above inside `try_bump`'s reservation.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), objects.at[row as usize] as *mut u8, bytes.len()) }
        })?;
        if ro_len != 0 { protect_data(bases[0], extent)?; }
        Ok(())
    }

    /// `slab`: the image's slabs, whose places in the Unit are taken. Its data is theirs.
    fn place_image(&mut self, page: &Arc<cert::ProofMap>, symbols: &BTreeMap<Id, Desc>, mut slab: Option<&mut slab_load::Files>, workers: usize,
        cancel: &dyn Cancel) -> Result<Locals> {
        let image = page.image().ok_or(invalid("image placement"))?;
        let boot = &image.boot;
        let mut slabs = data::DataSlabs::of(image)?;
        if (boot.symbol_count as usize).saturating_add(slabs.head.data_map_count as usize).saturating_add(self.u.syms.len()) > syms::SYM_CAP {
            return Err(Error::RelayoutRequired);
        }
        self.bound.reserve(symbols.len());
        self.storage.imports.reserve(boot.imports.len());
        self.storage.statics.reserve(boot.statics.len());
        self.statics.reserve(boot.statics.len());
        self.image_objects.reserve(boot.statics.len() + boot.vtables.len());
        for file in image.site_files() {
            // (slab code numbers its own first)
            if self.files.contains_key(&file) { continue; }
            let id = u32::try_from(self.files.len()).map_err(|_| invalid("image file count"))?;
            self.files.insert(file, id);
            self.storage.site_files.insert(id, file);
        }
        let mut imports = Vec::with_capacity(boot.imports.len());
        for &(key, _) in &boot.imports {
            check(cancel)?;
            let desc = symbols.get(&key).ok_or(invalid("image import"))?;
            let (Desc::Foreign(i) | Desc::Missing(i)) = desc else { return Err(invalid("image import type").into()); };
            if !self.host.admits(i) { return Err(Error::MissingImport(i.def)); }
            let Local::Symbol(addr) = data::resolve_external(self, key, desc)? else { return Err(Error::MissingImport(i.def)); };
            let kind = if matches!(desc, Desc::Missing(_)) { SymKind::Missing(i.name.clone()) }
                else { SymKind::Foreign(i.name.clone()) };
            let s = self.u.syms.intern(kind, addr);
            if self.u.syms.value(s) != addr { return Err(Error::MissingImport(i.def)); }
            let binding = bind::Import { name: i.name.clone(), sym_id: s.id, def: Some(self.def(i.def)?) };
            if self.storage.imports.insert(i.def, binding).is_some() { return Err(invalid("duplicate image import").into()); }
            self.bound.insert(key, s);
            imports.push(addr);
        }
        let page_size = os::mem::page_size();
        let mut from_slabs = None;
        if let Some(f) = slab.as_deref_mut() {
            for (&key, desc) in symbols {
                if !matches!(desc, Desc::Rt { .. } | Desc::Provided { .. }) { continue; }
                let s = self.external(desc)?;
                self.bound.insert(key, s);
            }
            let rows = image.data_rows(workers)?;
            from_slabs = Some((self.slab_objects(f, &slabs.head, rows).map_err(Error::Slabs)?, rows));
        }
        let (h, extent, ro, rw) = if from_slabs.is_some() { (slabs.head, 0, 0, 0) } else {
        let h = slabs.head;
        let align = u64::from(h.align);
        let extent = h.ro_len.checked_next_multiple_of(page_size).ok_or(Error::DataOutOfRange)?;
        if extent.max(h.rw_total_len) > isize::MAX as u64 { return Err(Error::DataOutOfRange); }
        let u = &*self.u;
        let ro = code_mem::try_bump(&u.data_next, extent.max(1), align.max(page_size), u.data_end).ok_or(Error::DataOutOfRange)?;
        let rw = code_mem::try_bump(&u.rw_next, h.rw_total_len.max(1), align, u.rw_end).ok_or(Error::DataOutOfRange)?;
        (h, extent, ro, rw)
        };
        if let (Some((objects, rows)), Some(f)) = (&mut from_slabs, slab.as_deref()) { self.place_slab_data(f, image, rows, objects, &imports)?; }
        let u = &*self.u;
        let table = &*u.slots;
        let placed = from_slabs.is_some();
        let mut materialize = || -> Result<()> {
            if placed { return Ok(()); }
            // SAFETY: try_bump reserved two disjoint committed spans in the private
            // Unit. Their checked lengths fit isize and no references escape the join.
            unsafe {
                slabs.fill(image, std::slice::from_raw_parts_mut(ro as *mut u8, h.ro_len as usize),
                    std::slice::from_raw_parts_mut(rw as *mut u8, h.rw_total_len as usize),
                    |id| table.callable(id), &imports, workers)?;
            }
            Ok(())
        };
        // At 4096 slots freeze fills AppendVec in parallel. Reserve its
        // fresh chunks alongside the slab writers, before any FnEntry exists.
        let n = image.total_syms() as usize;
        if workers > 1 && n >= 4096 && image.sealed() {
            let fns = &u.fns;
            crate::pool::scope(|scope| -> Result<()> {
                // One stream reads the images in the order of the file, ahead of the writers.
                if !placed { scope.spawn(|| image.prefault_data()); }
                let fresh = scope.spawn(move || {
                    let _slots = crate::zone_alloc::slots();
                    fns.reserve(n, |p, len| {
                        // MakepadOS backs a page on its first store, and one worker's stores wait
                        // for their pages one by one.
                        let page = page_size as usize;
                        let p = &std::sync::atomic::AtomicPtr::new(p);
                        let per = len.div_ceil(workers).next_multiple_of(page).max(page);
                        crate::pool::scope(|scope| for part in (0..len).step_by(per) {
                            let end = len.min(part + per);
                            scope.spawn(move || for off in (part..end).step_by(page) {
                                // SAFETY: fresh grants exclusive access to len uninitialized
                                // bytes before publishing the chunk, and the parts are disjoint.
                                unsafe { p.load(Ordering::Relaxed).add(off).write(0); }
                            });
                        });
                    });
                });
                materialize()?;
                fresh.join().map_err(|_| Error::Publish(PoolPublishError::Worker))
            })?;
        } else if !placed {
            image.prefault_data();
            materialize()?;
        }
        if extent != 0 { protect_data(ro, extent)?; }
        check(cancel)?;
        let pin = page.clone();
        let row = move |i| pin.image().ok_or(invalid("image map"))?.data_row(i);
        let mut layout = match from_slabs {
            Some((objects, _)) => slabs.into_layout_at(objects.at.into(), row, self.u.syms.dom0())?,
            None => slabs.into_layout(row, self.u.syms.dom0())?,
        };
        for (&(key, _), addr) in boot.imports.iter().zip(imports) { layout.external(key, Local::Symbol(addr))?; }
        for &id in &boot.statics {
            let def = self.def(id)?;
            let (s, obj) = self.image_object(&layout, id, Some(true))?;
            if !self.statics.insert(def.clone()) { return Err(invalid("duplicate image static").into()); }
            self.storage.statics.push(bind::Static { def, unbound: s.id, address: obj.address, size: obj.size, initial: None });
        }
        self.place_read_only(&layout, &boot.vtables, symbols)?;
        let mut tls = data::TlsBindings::default();
        for (&key, desc) in symbols {
            check(cancel)?;
            match desc {
                Desc::ThreadLocal(t) => {
                    if self.tls_abi() != Some((t.key, t.slow)) || !matches!((self.arch(), t.key),
                        (_, KeyShape::TwoLoad) | (TargetArch::X64, KeyShape::X64Disp)
                        | (TargetArch::Arm64, KeyShape::Arm64Scaled | KeyShape::Arm64Signed)) {
                        return Err(invalid("image TLS ABI").into());
                    }
                    tls.insert(key, t)?;
                }
                Desc::Data(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Rw(id) => {
                    layout.bind_image(key, desc, self.permits_absolute(*id))?;
                    let (s, _) = self.image_object(&layout, *id, None)?;
                    self.bound.insert(key, s);
                }
                Desc::Foreign(_) | Desc::Missing(_) => {
                    if !self.bound.contains_key(&key) { return Err(invalid("absent image import").into()); }
                }
                _ => {
                    layout.external(key, data::resolve_external(self, key, desc)?)?;
                    if let Desc::Note(n) = desc { self.bound.insert(key, self.u.syms.note_str(n)); }
                    if matches!(desc, Desc::Thunk(_)) {
                        let s = self.external(desc)?;
                        self.bound.insert(key, s);
                    }
                }
            }
        }
        for key in tls.ordered() {
            let Some(Desc::ThreadLocal(t)) = symbols.get(&key) else { return Err(invalid("image TLS").into()); };
            let (_, init) = self.image_object(&layout, t.initializer, Some(true))?;
            if init.size != u64::from(t.size) || init.align != t.align { return Err(invalid("image TLS shape").into()); }
            let (form, off) = self.reserve_tls(t)?;
            if form != t.form || off % t.align != 0 { return Err(invalid("image TLS placement").into()); }
            layout.external(key, Local::Symbol(u64::from(off)))?;
            self.bound.insert(key, Sym::new(self.storage.tls[&t.def].unbound));
        }
        self.storage.images = Some(layout);
        Ok(std::mem::take(&mut self.bound))
    }

    fn finish(&mut self, mut images: DomainRehomer, fast: bool) -> Result<Locals> {
        let mut symbols = std::mem::take(&mut self.bound);
        let graph = self.graph;
        for (&key, desc) in graph.symbols() {
            let std::collections::hash_map::Entry::Vacant(entry) = symbols.entry(key) else { continue };
            let s = match desc {
                Desc::Data(id) | Desc::Static(id) | Desc::StaticAddr(id) | Desc::Rw(id) => self.object(id)?,
                Desc::Note(n) => self.u.syms.note_str(n),
                Desc::ThreadLocal(t) => Sym::new(self.storage.tls[&t.def].unbound),
                Desc::Foreign(i) | Desc::Missing(i) => {
                    let Local::Symbol(a) = images.code_local(key)? else { return Err(Error::MissingImport(i.def)) };
                    let kind = if matches!(desc, Desc::Missing(_)) { SymKind::Missing(i.name.clone()) }
                        else { SymKind::Foreign(i.name.clone()) };
                    let s = self.u.syms.intern(kind, a);
                    if self.u.syms.value(s) != a { return Err(Error::MissingImport(i.def)); }
                    let binding = bind::Import { name: i.name.clone(), sym_id: s.id, def: Some(self.def(i.def)?) };
                    if self.storage.imports.insert(i.def, binding).is_some() { return Err(invalid("duplicate import").into()); }
                    s
                }
                _ => self.external(desc)?,
            };
            entry.insert(s);
        }
        let u = &self.u;
        let mut private = data::PrivateInitializers::default();
        let rows = images.images_mut()?;
        let records = graph.records();
        if rows.len() != records.len() { return Err(invalid("initializer count").into()); }
        for (i, ((domain, id, image), checked)) in rows.zip(records).enumerate() {
            let (r, meta) = checked.parts();
            if r.data_id != id { return Err(invalid("initializer identity").into()); }
            let at = image.address;
            let s = self.objects[i].ok_or(invalid("unplaced initializer"))?;
            let bytes = checked.direct_init(domain, fast).unwrap_or(&image.bytes);
            // SAFETY: layout checked nonoverlapping extents from alloc in this
            // private Unit. Both mappings are writable until launch.
            unsafe {
                if bytes.is_empty() { std::ptr::write_bytes(at as *mut u8, 0, image.size as usize); }
                else { write_bytes(at, bytes); }
            }
            let target = |local: u32| -> Result<(Id, Sym)> {
                let key = r.syms.get(local as usize).ok_or(invalid("initializer local"))?;
                let sym = if key == SELF_SYM { s } else { *symbols.get(&key).ok_or(invalid("initializer symbol"))? };
                Ok((key, sym))
            };
            if domain.is_some() {
                // Keep the private initializers' symbolic edges for a later
                // capture. Static placeholders also use Rw until front attachment.
                let block = !matches!(meta.owner, data::Owner::Static | data::Owner::ThreadLocal);
                let start = private.pointers.len();
                for p in r.relocs.iter() {
                    let (key, sym) = target(p.local)?;
                    if block {
                        private.pointers.push((sym.id, data::Pointer { off: p.off, field: p.field,
                            role: p.role, symbol: key, addend: p.addend }));
                    } else if matches!(u.syms.kind_ref(sym.id), Some(SymKind::Rw(_)))
                        && u.syms.rw_sym_at(u.syms.addr(sym)).is_some() {
                        private.targets.push(((id, p.off), key));
                    }
                }
                if block {
                    private.objects.push(data::PrivateInitializer { sym: s.id, meta: meta.clone(),
                        kind: r.kind, align: r.align, pointers: start..private.pointers.len() });
                }
                let initial = if image.bytes.is_empty() {
                    u.syms.initial_meta.lock().unwrap_or_else(|e| e.into_inner())
                        .insert(s.id, syms::INITIAL_ALL_ZERO | syms::INITIAL_NO_DOMAIN_PTR);
                    buffer(image.size)?
                } else if fast { std::mem::take(&mut image.bytes) } else { image.bytes.clone() };
                u.syms.initial_data.lock().unwrap_or_else(|e| e.into_inner()).insert(s.id, initial);
                continue;
            }
            // Mapped launches keep the live immutable allocation and the
            // pinned source record. No consumer needs a third byte copy.
            if fast { image.bytes = Vec::new(); }
            if !r.relocs.is_empty() {
                let mut pointers = Vec::with_capacity(r.relocs.len());
                for p in r.relocs.iter() {
                    pointers.push((p.off, target(p.local)?.1.plus(p.addend)));
                }
                u.syms.set_data_kind(at, syms::DataKind::Relocs(pointers));
            }
            if let Some(name) = &meta.name {
                if name.starts_with(syms::VTABLE_NAME) != meta.vtable.is_some() { return Err(invalid("vtable name").into()); }
                // Naming a vtable can enqueue it in the active program's RT
                // reach. Startup cannot expose an unpublished address there.
                if meta.vtable.is_some() && RT_NOTES.load(Ordering::Acquire) {
                    return Err(Error::Unsupported("active realtime reach"));
                }
                u.syms.set_data_name(at, name.clone());
            }
        }
        images.private = private;
        self.storage.images = Some(images);
        Ok(symbols)
    }
}

impl DataReceiver for Placement<'_, '_> {
    fn arch(&self) -> TargetArch {
        if cfg!(target_arch = "aarch64") { TargetArch::Arm64 } else { TargetArch::X64 }
    }

    fn domain_base(&self, _: u32) -> BindingResult<u64> { Ok(self.u.syms.dom0()) }
    fn permits_absolute(&self, id: Id) -> bool { self.host.absolute_statics.contains(&id) }

    fn reserve(&mut self, domain: Option<u32>, r: &DataRecord<'_>, meta: &DataMeta) -> BindingResult<u64> {
        let index = self.graph.object_index(&r.data_id)?;
        if let Some(v) = self.objects[index] {
            if domain.is_some() { return Err(invalid("domain-dependent vtable")); }
            return Ok(self.u.syms.addr(v));
        }
        self.alloc(index, r, meta, domain.is_some())
    }

    fn lookup(&self, i: &data::Import) -> BindingResult<data::ImportLookup> {
        self.host.import(i).ok_or(invalid("foreign binding"))
    }

    fn diagnostic_stub(&mut self, i: &data::Import) -> BindingResult<u64> {
        if let Some(h) = self.host.imports.get(&i.def) { return h.diagnostic.ok_or(invalid("missing diagnostic")); }
        let known = self.u.missing_stubs.lock().unwrap_or_else(|e| e.into_inner()).get(&i.name).copied();
        Ok(known.unwrap_or_else(|| self.u.syms.value(self.u.snapshot_missing_foreign(&i.name))))
    }

    fn tls_abi(&self) -> Option<(KeyShape, Id)> { Some((tls_key_of(self.u).0, self.host.tls_slow_abi?)) }

    fn reserve_tls(&mut self, t: &data::Tls) -> BindingResult<(TlsForm, u32)> {
        let size = t.size.checked_add(u32::from(t.first_use.is_some())).ok_or(invalid("TLS extent"))?;
        let placed = match &self.slab {
            Some(s) => s.tls_at(&t.def, t.form == TlsForm::FixedTp, size, t.align).map_err(invalid)?,
            None => None,
        };
        let off = match t.form {
            TlsForm::FixedTp => match placed {
                Some(off) => off,
                None => self.tls.place_fixed(size, t.align).map_err(|_| invalid("fixed TLS"))? as u32,
            },
            TlsForm::Block => {
                let off = match placed {
                    Some(off) => off,
                    None => self.tls.place_block(size, t.align).map_err(|_| invalid("dynamic TLS"))?,
                };
                self.u.tls_next = self.u.tls_next.max(off + size);
                off
            }
        };
        let value = u64::from(off);
        let def = self.def(t.def)?;
        self.storage.tls.insert(t.def, bind::Tls { def: def.clone(), order: t.order, unbound: self.u.syms.snapshot_tls(value).id,
            value, fixed: t.form == TlsForm::FixedTp, init: t.first_use });
        // Code that copies the static's own image has it stored beside the template.
        if !self.statics.contains(&def) {
            let s = self.object(&t.initializer)?;
            self.storage.statics.push(bind::Static { def, unbound: s.id, address: self.u.syms.addr(s),
                size: u64::from(t.size), initial: None });
        }
        Ok((t.form, off))
    }

    fn bind(&mut self, key: Id, desc: &Desc) -> BindingResult<Local> {
        if let Desc::Thunk(sym) = desc {
            let id = self.slot(*sym)?;
            let slots = &self.u.slots;
            return Ok(Local::Function { table: slots.table(id), body: slots.body(id),
                callable: slots.callable(id), thunk: slots.thunk(id) });
        }
        let s = self.external(desc)?;
        self.bound.insert(key, s);
        Ok(Local::Symbol(self.u.syms.value(s)))
    }
}

/// A runtime entry's symbol: those that lowering names on first use are not in a new unit yet.
fn runtime_sym(u: &mut Unit, entry: &str) -> Option<Sym> {
    if let Some(known) = u.syms.find_rt(entry) { return Some(known); }
    crate::lower::intern_lazy_rt(u, entry)
}

/// Reserve final thunk addresses before graph layout. No slot has been named,
/// initialized or made reachable at this point.
fn reserve_slots(u: &mut Unit, n: usize) -> Result<()> {
    let last = u32::try_from(n.checked_sub(1).ok_or(invalid("empty launch"))?).map_err(|_| Error::RelayoutRequired)?;
    if u.prog.ptr_bytes != 8 || u.slots.has_callable_hook() || u.fns.len() != 0 || u.slots.has_seg(0) {
        return Err(Error::Unsupported("pool namespace"));
    }
    let mut end = u.code_next.load(Ordering::Relaxed);
    for seg in 0..=SlotTable::locate(last).0 {
        end = end.checked_next_multiple_of(1 << 16)
            .and_then(|at| at.checked_add((SlotTable::seg_slots(seg) * THUNK_SIZE) as u64))
            .filter(|&v| v <= u.code_end).ok_or(Error::RelayoutRequired)?;
    }
    *u.slots = SlotTable::new(THUNK_SIZE as u64, STUB_SIZE as u64, POOL_STRIDE, TIER_REC as u64);
    u.ensure_slots(0, n);
    Ok(())
}

/// Indexed work keeps item relocations and registration in recipe order
/// even when the pool runs child jobs on the calling thread.
pub(super) fn parallel_map<T: Sync, R: Send>(items: &[T], workers: usize, map: impl Fn(usize, &T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let per = items.len().div_ceil(workers.max(1)).max(1);
    let work = |(chunk, rows): (usize, &[T])| -> Result<Vec<R>> {
        let _kept = crate::zone_alloc::kept();
        let mut out = Vec::with_capacity(if chunk == 0 { items.len() } else { rows.len() });
        for (i, row) in rows.iter().enumerate() { out.push(map(chunk * per + i, row)?); }
        Ok(out)
    };
    if items.len() <= per { return work((0, items)); }
    crate::pool::scope(|scope| {
        let mut chunks = items.chunks(per).enumerate();
        let Some(first) = chunks.next() else { return Ok(Vec::new()) };
        let work = &work;
        let jobs: Vec<_> = chunks.map(|chunk| scope.spawn(move || work(chunk))).collect();
        let mut out = work(first)?;
        for job in jobs {
            out.extend(job.join().map_err(|_| Error::Publish(PoolPublishError::Worker))??);
        }
        Ok(out)
    })
}

struct Body {
    sym: Id,
    slot: u32,
    kind: CodeKind,
    len: u32,
    code: Vec<u8>,
    relocs: Vec<WireReloc>,
    binds: Vec<Bind>,
    align: u64,
    object: Object,
}

pub(super) fn proof_links(bridge: &Bridge, reads: &[cert::CertRead]) -> Result<Links> {
    let mut links = Links::default();
    for read in reads {
        let id = match read.subject {
            cert::Subject::Code(s) => bridge.slot(s).ok_or(Error::MissingCompulsoryObject(s))?,
            // A detached inlinee needs a slot only if the launch
            // independently prepares that function.
            cert::Subject::InlineOnly(s) => match bridge.slot(s) { Some(id) => id, None => continue },
            _ => continue,
        };
        match read.kind {
            cert::ReadKind::InlineCopy => links.inlined.push(id),
            cert::ReadKind::KeptCall => links.kept.push(id),
            cert::ReadKind::Nounwind => links.nounwind.push(id),
            cert::ReadKind::Nocapture => links.nocapture.push(id),
            cert::ReadKind::AddressTaken => links.taken.push(id),
            _ => {}
        }
    }
    // Context digests and retained family reads can name the same copy.
    links.inlined.sort_unstable();
    let mut last = None;
    links.inlined.retain(|id| last.replace(*id) != Some(*id));
    Ok(links)
}

/// One local may occur in multiple fields. A symbolic pointer can name a
/// callable only when every use is a zero-offset pointer in the address pool.
#[derive(Clone, Copy)]
pub(super) struct FunctionUse(u8);

impl FunctionUse {
    const TAKEN: u8 = 1;
    const BODY: u8 = 2;
    const POINTER: u8 = 4;
    const OTHER_SYMBOL: u8 = 8;
    const DISPATCH: u8 = 16;

    pub(super) fn collect(r: &FnRecord<'_>) -> Result<(Vec<WireReloc>, Vec<Self>)> {
        let relocs = r.relocs.iter().collect::<Vec<_>>();
        let uses = Self::roles(&relocs, r.syms.len())?;
        Ok((relocs, uses))
    }

    pub(super) fn roles(relocs: &[WireReloc], count: usize) -> Result<Vec<Self>> {
        let mut uses = Vec::new();
        Self::roles_into(relocs, count, &mut uses)?;
        Ok(uses)
    }

    pub(super) fn roles_into(relocs: &[WireReloc], count: usize, uses: &mut Vec<Self>) -> Result<()> {
        uses.clear();
        uses.resize(count, Self(0));
        for p in relocs {
            let bit = match p.role {
                RelocRole::Thunk => Self::TAKEN,
                RelocRole::Body => Self::BODY,
                RelocRole::Sym if p.field == relax_pool_wire::RelocField::Pool64 && p.addend == 0 => Self::POINTER,
                RelocRole::Sym => Self::OTHER_SYMBOL,
                RelocRole::Slot | RelocRole::Call => Self::DISPATCH,
                _ => continue,
            };
            uses.get_mut(p.local as usize).ok_or(invalid("callee local"))?.0 |= bit;
        }
        Ok(())
    }

    pub(super) fn bind(self, object: &mut Object, key: Id, target: Id, slot: u32, table: &SlotTable, callable: u64) -> Result<Bind> {
        let proven = self.0 == Self::POINTER && key != target
            && key == crate::cache::pool_capture::sym_desc_id(&Desc::Thunk(target))?
            && object.proof.reads().iter().any(|r| r.kind == cert::ReadKind::AddressTaken
                && r.subject == cert::Subject::Code(target) && r.context == Id::ZERO && r.fact == cert::Fact::Bool(true));
        self.resolved(object, slot, table, callable, proven)
    }

    pub(super) fn resolved(self, object: &mut Object, slot: u32, table: &SlotTable, callable: u64, proven: bool) -> Result<Bind> {
        let local = if self.0 & (Self::POINTER | Self::OTHER_SYMBOL) != 0 {
            if self.0 != Self::POINTER || !proven || callable == 0 { return Err(invalid("unproven callable symbol").into()); }
            Local::Symbol(callable)
        } else {
            Local::Function { table: table.table(slot), body: table.body(slot), thunk: table.thunk(slot), callable }
        };
        object.references.push(slot);
        if self.0 & Self::TAKEN != 0 { object.links.taken.push(slot); }
        if self.0 & Self::BODY != 0 { object.links.body_calls.push(slot); }
        Ok(Bind::Fixed(local))
    }
}

impl FastDemand {
    /// Resolve the sealed operands back to the same structural keys used
    /// by the ordinary root linker. The root certificate remains mandatory.
    fn sealed_root(&self, slot: u32, entry: &FunctionEntry, proof: &cert::Cert, closure: &Closure)
        -> Result<(record::startup::Body, Vec<Id>)> {
        use record::startup::Body;
        let page = &self.page.page;
        let image = page.image().ok_or(Error::CorruptFrame)?;
        let item = image.startup_rows(image.startup.len() as u32)?.get(slot as usize)?;
        if item.slot_id != slot || item.pack_idx != 0 || item.object_id != entry.object_id {
            return Err(Error::CorruptFrame);
        }
        let loc = page.locator(0, item.frame_id, item.raw_off, item.raw_len)?;
        let bytes = self.page.record(loc, item.object_id, RecordKind::Fn, &*self.request.cancel)?;
        let body = Body::decode(&bytes, slot, item.object_id, page.inputs, ARCH, image.total_syms())?;
        let mut expected = image.row(slot)?;
        expected.dep_summary_digest = entry.dep_summary_digest;
        if body.row != expected || body.abi & !(self.request.abi_flags & ARCH.abi_flags()) != 0
            || item.exec_off % u64::from(expected.code_align) != 0
            || proof.features() != Some(*page.stamps.get(body.stamp as usize).ok_or(Error::CorruptFrame)?)
            || (item.code_len, item.unwind_len, item.verdict_packed) != (expected.code_len, expected.unwind_len, expected.verdict_packed) {
            return Err(Error::CorruptFrame);
        }
        let keys = Self::operand_keys(image, &body.targets, closure)?;
        Ok((body, keys))
    }

    /// What a compulsory body of an archive is linked from. The archive's root covers the body with
    /// its edges as slots, so its proof needs no read of an identity.
    fn archived_root(&self, slot: u32, sym: &Id, entry: &FunctionEntry, closure: &Closure) -> Result<(record::startup::Body, Vec<Id>, cert::Cert, Links)> {
        let page = &self.page.page;
        let image = page.image().ok_or(Error::CorruptFrame)?;
        let app = image.archive().ok_or(Error::CorruptFrame)?;
        if !app.is_sym(slot, sym)? || self.request.facts.sealed_inputs() != Some(page.inputs) { return Err(invalid("archive owner").into()); }
        let mut body = app.body(slot, &mut app.reader())?.ok_or(Error::CorruptFrame)?;
        if page.function(&body.row)? != *entry || body.abi & !(self.request.abi_flags & ARCH.abi_flags()) != 0 { return Err(Error::CorruptFrame); }
        let keys = Self::operand_keys(image, &body.targets, closure)?;
        let [inlined, kept, nounwind, nocapture, taken] = std::mem::take(&mut body.edges);
        let mut links = Links { taken, ..Default::default() };
        links.inlined.extend(inlined);
        links.kept.extend(kept);
        links.nounwind.extend(nounwind);
        links.nocapture.extend(nocapture);
        let proof = page.pin_archived(slot, body.stamp)?;
        Ok((body, keys, proof, links))
    }

    /// The identities of a body's operands, each of which the launch has prepared.
    fn operand_keys(image: &crate::cache::pool_index::MappedImage, targets: &[record::startup::Target], closure: &Closure) -> Result<Vec<Id>> {
        use record::startup::Target;
        let external = |n: u32, tls: bool| {
            let key = image.boot.declarations.iter().filter(|(tag, ..)| *tag == dictionary::SYMBOL)
                .nth(n as usize).ok_or(Error::CorruptFrame)?.1;
            match closure.symbols.get(&key) {
                Some(Desc::ThreadLocal(_)) if tls => Ok(key),
                Some(Desc::Provided { .. } | Desc::Rt { .. }) if !tls => Ok(key),
                _ => Err(Error::CorruptFrame),
            }
        };
        let mut keys = Vec::with_capacity(targets.len());
        for target in targets {
            let key = match *target {
                Target::SelfOff => SELF_SYM,
                Target::Slot(i) => Self::operand_symbol(image, i)?,
                Target::Import(n) => image.boot.imports.get(n as usize).ok_or(Error::CorruptFrame)?.0,
                Target::Runtime(n) => external(n.into(), false)?,
                Target::Tls(n) => external(n, true)?,
                _ => {
                    let mut desc = Self::operand_desc(image, target)?.ok_or(Error::CorruptFrame)?;
                    if let Desc::Rw(id) = desc {
                        if closure.symbols.contains_key(&crate::cache::pool_capture::sym_desc_id(&Desc::Static(id))?) { desc = Desc::Static(id); }
                    }
                    let key = crate::cache::pool_capture::sym_desc_id(&desc)?;
                    if closure.symbols.get(&key) != Some(&desc) { return Err(Error::CorruptFrame); }
                    key
                }
            };
            keys.push(key);
        }
        Ok(keys)
    }

    /// What the launch calls function `slot`, which a compulsory body names.
    fn operand_symbol(image: &crate::cache::pool_index::MappedImage, slot: u32) -> Result<Id> {
        if let Some(app) = image.archive() { return Ok(app.launch_sym(slot)?); }
        image.root_symbol(slot)?.ok_or(Error::CorruptFrame)
    }

    /// The descriptor an operand stands for. None: the body itself, a function, or an entry of the
    /// boot plan.
    fn operand_desc(image: &crate::cache::pool_index::MappedImage, target: &record::startup::Target) -> Result<Option<Desc>> {
        use record::startup::Target;
        use relax_pool_wire::image::FastDataReloc;
        let symbol = |i| Self::operand_symbol(image, i);
        let data = |n: u32, slab| image.prepared_data_rows().and_then(|rows| rows.get(n as usize))
            .filter(|r| r.slab == slab).map(|r| r.data_id).ok_or(Error::CorruptFrame);
        Ok(Some(match *target {
            Target::SelfOff | Target::Slot(_) | Target::Import(_) | Target::Runtime(_) | Target::Tls(_) => return Ok(None),
            Target::Callable(i) => Desc::Thunk(symbol(i)?),
            Target::TierRec(i, field) => Desc::TierRec { slot: symbol(i)?, field: match field {
                1 => data::TierField::Loop,
                _ => return Err(Error::CorruptFrame),
            }},
            Target::DataRo(n) => Desc::Data(data(n, FastDataReloc::RO)?),
            Target::DataRw(n) => Desc::Rw(data(n, FastDataReloc::RW)?),
            Target::StaticAddr(n) => Desc::StaticAddr(data(n, FastDataReloc::RW)?),
            Target::Made(n) => Desc::Made(data(n, FastDataReloc::RO)?),
            Target::Note(ref note) => Desc::Note(note.clone()),
            Target::Site { file, pos, line, col, ref msg, .. } => Desc::Site {
                file: image.site_files().nth(file as usize).ok_or(Error::CorruptFrame)?, pos, line, col, msg: msg.clone() },
        }))
    }
}

impl Body {
    fn prepare(sym: Id, entry: FunctionEntry, item: u32, fetch: &Fetch, closure: &Closure, bridge: &Bridge, symbols: &Locals,
        slots: &SlotTable, certs: &HashMap<Id, cert::Cert>, fast: Option<&FastDemand>) -> Result<Self> {
        let slot = bridge.slot(sym).ok_or(Error::MissingCompulsoryObject(sym))?;
        let archived = match fast {
            Some(fast) if fast.page.page.image().is_some_and(|image| image.archive().is_some()) => Some(fast.archived_root(slot, &sym, &entry, closure)?),
            _ => None,
        };
        let (mut archived, proof, links) = if let Some((body, keys, proof, links)) = archived {
            (Some((body, keys)), proof, links)
        } else if let Some(fast) = fast {
            let proof = fast.page.page.verify(slot, sym, fast.request.facts.as_ref())?;
            let links = proof_links(bridge, proof.reads())?;
            (None, proof, links)
        } else {
            let proof = &certs[&entry.cert_digest];
            (None, proof.clone(), proof_links(bridge, proof.reads())?)
        };
        // An archive's edges are the reads that prove a pointer.
        let taken = archived.is_some().then(|| links.taken.clone());
        let keys;
        let (code, len, frame, part, align, abi, syms, relocs) = if fetch.sealed_roots {
            let (body, ids) = match archived.take() {
                Some(body) => body,
                None => fast.ok_or(Error::CorruptFrame)?.sealed_root(slot, &entry, &proof, closure)?,
            };
            keys = ids;
            (body.code, body.row.code_len, body.frame, (body.part != 0).then_some(u64::from(body.part)),
                body.row.code_align, body.abi, record::Table::new(&keys), body.relocs)
        } else {
            let bytes = fetch.bytes(entry.object_id, entry.locator)?;
            let r = if let Some(fast) = fast {
                fast.page.body(bytes, &entry, &proof, fast.request.abi_flags).map_err(|e| match e {
                    Refusal::Corrupt => Error::CorruptFrame,
                    Refusal::Stale => Error::MissingCompulsoryObject(sym),
                })?
            } else { hot_body(bytes)? };
            (body_bytes(&r)?, u32::try_from(r.code.len()).map_err(|_| Error::RelayoutRequired)?, r.frame_size,
                r.part.map(|p| p.offset), u32::from(r.code_align), r.abi_flags, r.syms, r.relocs.iter().collect())
        };
        let split = rir::split_unwind_info(&code);
        if split.code_len != len as usize || split.host.as_ref().map(|h| h.sp_off) != Some(frame)
            || split.part.as_ref().map(|p| u64::from(p.0)) != part
            || code.len() % 4 != 0 {
            return Err(PoolPublishError::Unwind { item, what: "record boundaries or frame size" }.into());
        }
        let kind = CodeKind::from_pool_tier(entry.verdict, origin::IMAGE).ok_or(invalid("tier"))?;
        let images = bridge.boot.storage.images.as_ref().ok_or(invalid("data layout"))?;
        let mut object = Object::new(entry, proof, u64::from(abi), links)?;
        let mut binds = Vec::with_capacity(syms.len());
        let uses = FunctionUse::roles(&relocs, syms.len())?;
        for (i, key) in syms.iter().enumerate() {
            if key == SELF_SYM { binds.push(Bind::Item(item)); continue; }
            // An unqualified reference to a prepared function is a slot
            // relocation. Only named descriptors need a graph or symbol row.
            let desc = closure.symbols.get(&key);
            if matches!(desc, None | Some(Desc::Thunk(_))) {
                let target = match desc { Some(Desc::Thunk(s)) => *s, _ => key };
                let id = bridge.slot(target).ok_or(Error::MissingCompulsoryObject(target))?;
                binds.push(match &taken {
                    Some(taken) => uses[i].resolved(&mut object, id, slots, slots.callable(id), key != target && taken.contains(&id))?,
                    None => uses[i].bind(&mut object, key, target, id, slots, slots.callable(id))?,
                });
                continue;
            }
            let s = *symbols.get(&key).ok_or(invalid("missing prepared symbol"))?;
            match desc.unwrap() {
                Desc::TierRec { slot, .. } => {
                    object.references.push(bridge.slot(*slot).ok_or(Error::MissingCompulsoryObject(*slot))?);
                }
                Desc::Static(d) | Desc::StaticAddr(d) | Desc::Rw(d) | Desc::Data(d) => {
                    object.data.bind(Some(images), object.domain, *d)?;
                }
                Desc::Made(d) => object.links.makes.push(object.data.bind(Some(images), object.domain, *d)?),
                Desc::ThreadLocal(t) => object.tls.push(t.def),
                Desc::Foreign(i) | Desc::Missing(i) => object.imports.push(i.def),
                _ => {}
            }
            object.links.symbols.push(s.id);
            binds.push(Bind::Fixed(images.code_local(key)?));
        }
        object.links.body_calls.sort_unstable();
        object.links.body_calls.dedup();
        // Makers may be known from the graph without an explicit Made
        // relocation in this tier. Keep them through the front join.
        if let Some(vtables) = closure.made_by.get(&sym).or_else(|| fast?.page.image_makers.get(&slot)) {
            for &id in vtables {
                object.links.makes.push(object.data.bind(Some(images), object.domain, id)?);
            }
            object.links.makes.sort_unstable();
            object.links.makes.dedup();
        }
        Ok(Self { sym, slot, kind, len, code, relocs, binds, align: u64::from(align), object })
    }

    fn piece(&self) -> PoolCode<'_> {
        let twin = self.object.verdict().mode == LoweringMode::Plain;
        PoolCode { kind: PoolCodeKind::Body { id: self.slot, kind: self.kind, twin }, code: &self.code,
            relocs: &self.relocs, binds: &self.binds, align: self.align, group: None }
    }
}

/// An installed body's tier. An auxiliary unit's (a pooled child's) slots are its own: their
/// rank never charges the program unit's O3 baseline sweep.
pub(super) fn linked_tier(f: &FnEntry, rank: relax_pool_wire::TierRank, aux: bool) {
    use relax_pool_wire::TierRank;
    match rank {
        TierRank::O3Baseline | TierRank::O3Full => {
            if o3_baseline::enabled() && !aux { o3_baseline::note_linked(f); }
            else { f.set_o3_baseline(true, Ordering::Relaxed); }
            jit_obs().inc_linked_o3_baseline(1);
        }
        TierRank::O3Pgo => {
            f.set_o3(true, Ordering::Relaxed);
            jit_obs().inc_linked_o3_pgo(1);
        }
        _ => {}
    }
}

fn install(u: &mut Unit, bodies: Vec<Body>, batch: &PublishedPoolBatch, req: &PoolLinkRequest<'_>) -> Result<()> {
    let stamp = Unit::first_code_timestamp();
    let mut releases = Vec::with_capacity(bodies.len());
    {
        let mut tables = u.code.write().unwrap_or_else(|e| e.into_inner());
        let mut groups = u.code_groups.lock().unwrap_or_else(|e| e.into_inner());
        let mut refs = RefList::default();
        for (mut body, &at) in bodies.into_iter().zip(&batch.at) {
            check(req.cancel)?;
            // SAFETY: the synchronized resident batch owns this exact code
            // extent. It remains immutable and pinned by the bridge lease.
            unsafe { body.object.linked_at(batch, at, body.len); }
            let o = &body.object;
            refs.slots.extend_from_slice(&o.references);
            for &id in &o.links.taken { refs.slot(id, true); }
            for &id in &o.links.symbols { refs.sym_ref(id, &u.syms); }
            tables.note_pool_refs(at, &mut refs);
            tables.note_inlined(at, &o.links.inlined);
            groups.pool_tiers.insert(at, o.verdict());
            let word = SlotWord::of(&u.slots, body.slot);
            if !word.initialized() { return Err(invalid("uninitialized dispatch").into()); }
            releases.push((body.sym, word.version(), at, body.len, Arc::new(body.object)));
        }
    }
    check(req.cancel)?;
    // Suppress legacy alias order/reach notifications while the entire
    // namespace is private. The recipe supplies its own observed prefix.
    let aux = u.aux;
    u.aux = true;
    let mut heads = Vec::with_capacity(releases.len());
    for (sym, expected, at, len, object) in releases {
        check(req.cancel)?;
        let mut committed = false;
        let ok = Bridge::publish(u, sym, 0, object, req.facts, |u, id| {
            let f = &mut u.fns[id as usize];
            f.code = at;
            f.code_len = len;
            f.version = 1;
            f.set_compiled(true);
            u.note_first_code_prelink(id, stamp);
            let word = SlotWord::of(&u.slots, id);
            // SAFETY: all code and metadata are resident. There are no other
            // writers to these fresh slots until the Unit is handed off.
            let turned = unsafe { word.commit_install_deferred_head(expected, at) };
            committed = turned.is_ok();
            if turned == Ok(true) { heads.push(id); }
        });
        if !ok || !committed { return Err(Error::Bridge("pool release refused".into())); }
        u.first_code.fetch_add(u64::from(len), Ordering::Relaxed);
    }
    SlotWord::flush_heads(&u.slots, &mut heads);
    u.aux = aux;
    Ok(())
}

/// A linked launch whose code and thread-local places are still its own. `commit` keeps them for
/// the process once the host has enabled cold demand on the same generation lease and checked
/// the entry (`startup::pool_launch`). Dropped, the Unit and its code go first, then every place
/// goes back: a failed launch leaves nothing a later launch could see.
pub struct PendingLaunch<'r> {
    pub outcome: PoolLinkOutcome,
    tls: os::tls::TlsReservation<'r>,
    selections: LaunchSelections,
}

struct LaunchSelections {
    bodies: Vec<(u32, relax_pool_wire::TierRank)>,
    aliases: Vec<u32>,
    stale: Vec<u32>,
    /// A prelinked child domain's O3 baseline and PGO bodies, ranked before commit.
    child: Option<[u64; 2]>,
}

impl PendingLaunch<'_> {
    /// Every compulsory root (entry, main, the lang item, each constructor, each callback) runs
    /// installed code through the immutable dispatch: nothing the domain enters first meets a
    /// lazy edge.
    pub fn validate(&self) -> Result<()> {
        let o = &self.outcome;
        let u = &o.unit;
        let b = u.hydrate.pool_bridge().ok_or_else(|| Error::Bridge("missing bridge".into()))?;
        if !u.immutable_dispatch() || b.boot.launch.dispatch_abi.is_zero() { return Err(Error::Unsupported("launch dispatch")); }
        for &id in [o.entry, o.main].iter().chain(&o.lang).chain(&o.ctors).chain(&o.callbacks) {
            let installed = b.installed(id).is_some_and(|hit| SlotWord::of(&u.slots, id).load(Ordering::Acquire) == hit.code);
            if !installed { return Err(Error::MissingCompulsoryObject(b.symbol(id).unwrap_or(Id::ZERO))); }
        }
        Ok(())
    }

    /// A child domain's startup before entry: its sealed startup pack
    /// (`pool_demand::prelink_pending_child`). Every other body links beside its `main`
    /// (`pool_demand::ChildSettle`) or on the child's demand: each unit's lazy entry names that
    /// unit, so a callback or TLS destructor entering outside the child's stack still links in
    /// the child.
    pub(crate) fn prelink_child(&mut self, cancel: &(dyn Cancel + Sync)) -> Result<()> {
        use relax_pool_wire::TierRank;
        let selections = &mut self.selections;
        if selections.child.is_some() { return Err(Error::Unsupported("duplicate child prelink")); }
        let u = &mut *self.outcome.unit;
        u.aux = true;
        // SAFETY: the pending launch pins this private Unit until the last
        // prelink worker has joined. No child thread has been created.
        if !slab_load::runs_slabs(u) { unsafe { pool_demand::prelink_pending_child(u, &mut selections.bodies, cancel) }; }
        check(cancel)?;
        if u.pool_stopped() { return Err(Error::Cancelled); }
        // The child's slots are private. Set ranks before taking the
        // domain registry, without charging the primary Unit's O3 sweep.
        let mut ranked = [0u64; 2];
        for &(id, rank) in &selections.bodies {
            let f = &u.fns[id as usize];
            match rank {
                TierRank::O3Baseline | TierRank::O3Full => {
                    f.set_o3_baseline(true, Ordering::Relaxed);
                    ranked[0] += 1;
                }
                TierRank::O3Pgo => {
                    f.set_o3(true, Ordering::Relaxed);
                    ranked[1] += 1;
                }
                _ => {}
            }
        }
        selections.child = Some(ranked);
        Ok(())
    }

    /// The launch's places stay the process's and its Unit's mappings outlive the Unit.
    pub fn commit(self) -> PoolLinkOutcome {
        let Self { mut outcome, tls, selections } = self;
        tls.commit();
        outcome.unit.retired = false;
        // A cancelled pending launch must not charge the run for installed
        // tiers or reserve its observation table with another unit's size.
        let obs = jit_obs();
        let slots = outcome.unit.fns.len();
        obs.inc_slots_prepared(slots as u64);
        obs.inc_mapped_o1(outcome.mapped_o1);
        obs.inc_mapped_o3_baseline(outcome.mapped_o3_baseline);
        obs.inc_mapped_o3_pgo(outcome.mapped_o3_pgo);
        let LaunchSelections { bodies, aliases, stale, child } = selections;
        if let Some([baseline, pgo]) = child {
            // A child's slot numbers are its own: count, never record per slot.
            obs.inc_linked_o3_baseline(baseline);
            obs.inc_linked_o3_pgo(pgo);
            obs.count_selections(bodies.len() as u64, SelectionReason::Prelinked);
            obs.count_selections(aliases.len() as u64, SelectionReason::Alias);
            obs.count_rejections(stale.len() as u64, RejectionReason::StaleEpoch);
            return outcome;
        }
        obs.reserve_symbols(slots as u32);
        let aux = outcome.unit.aux;
        for &(id, rank) in &bodies { linked_tier(&outcome.unit.fns[id as usize], rank, aux); }
        obs.record_selections(bodies.into_iter().map(|(id, _)| id), SelectionReason::Prelinked);
        obs.record_selections(aliases, SelectionReason::Alias);
        obs.record_rejections(stale, RejectionReason::StaleEpoch);
        obs.set_boot_path(BootPath::PoolV2);
        outcome
    }
}

/// `link_pending`, committed at once: for a host that enables no cold demand before entry.
pub fn link<R: PoolReader + Sync>(reader: &R, req: &PoolLinkRequest<'_>) -> Result<PoolLinkOutcome>
where R::Lease: Send + Sync + 'static {
    let pending = link_pending(reader, req)?;
    pending.validate()?;
    Ok(pending.commit())
}

struct LinkTime(std::time::Instant);

pub(super) fn checkpoint(start: &mut std::time::Instant, stage: ObsTiming) {
    let now = std::time::Instant::now();
    let ms = now.duration_since(*start).as_secs_f64() * 1e3;
    jit_obs().record_timing_ms(stage, ms);
    if crate::run::VERBOSE.load(Ordering::Relaxed) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let kept = crate::zone_alloc::system_held::bytes();
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        let kept = 0;
        eprintln!("relax pool: {}={ms:.2} rss={} kept={kept}", stage.name(), crate::memstat::resident());
    }
    *start = now;
}

impl Drop for LinkTime {
    fn drop(&mut self) { jit_obs().record_timing_ms(ObsTiming::Link, self.0.elapsed().as_secs_f64() * 1e3); }
}

/// Slot selection is the verified, immutable binding table for a fast
/// image. A general index can select a smaller closure in a new order.
enum PreparedSlots {
    Mapped(Arc<cert::ProofMap>, u32),
    Selected(HashMap<Id, u32>),
}

impl PreparedSlots {
    fn len(&self) -> usize {
        match self {
            Self::Selected(slots) => slots.len(),
            Self::Mapped(_, count) => *count as usize,
        }
    }

    fn get(&self, sym: &Id) -> Option<u32> {
        match self {
            Self::Selected(slots) => slots.get(sym).copied(),
            Self::Mapped(page, count) => page.slot(*count as usize, sym),
        }
    }
}

struct Prepared<'a> {
    fetch: &'a Fetch,
    records: Vec<CheckedData<'a>>,
    lease: Arc<dyn PoolLease + Send + Sync>,
    launch: bind::Launch,
    entry: Id,
    hot: Vec<u32>,
    order: Vec<Id>,
    remaining: Vec<u32>,
    slots: PreparedSlots,
    certs: HashMap<Id, cert::Cert>,
    defs: HashMap<Id, DefBytes>,
    files: HashMap<Id, String>,
    closure: Closure,
    mapped: [u64; 3],
}

impl<'a> Prepared<'a> {
    fn validate_data(mut self) -> Result<(Self, DataGraph<'a>)> {
        let _kept = crate::zone_alloc::kept();
        let mut start = std::time::Instant::now();
        let symbols = match &self.slots {
            PreparedSlots::Mapped(page, _) if page.image().is_some() => BTreeMap::new(),
            _ => std::mem::take(&mut self.closure.symbols),
        };
        let graph = DataGraph::from_tables(std::mem::take(&mut self.records), symbols,
            |key| matches!(&self.slots, PreparedSlots::Mapped(..)) && self.slots.get(key).is_some())?;
        checkpoint(&mut start, ObsTiming::Data);
        Ok((self, graph))
    }
}

/// The import-free part of a launch. These inputs are valid
/// before the main thread has finished loading the host libraries.
struct FastInputs<'a> {
    seal: AppSeal,
    source: SourceFence,
    dispatch_abi: Id,
    abi_flags: u32,
    routes_allocator: bool,
    callbacks: &'a [Id],
    workers: usize,
    cancel: &'a (dyn Cancel + Sync),
}

struct FastDemand {
    page: FastPage,
    request: PoolDemandRequest,
}

/// A small worker grant serializes the extra directory tasks on the
/// calling thread. Larger grants leave the remaining lanes for record work.
pub(super) enum PlanTask<'s, T> {
    Ready(Result<T>),
    Worker(crate::pool::ScopedJoinHandle<'s, Result<T>>),
}

impl<'s, T: Send + 's> PlanTask<'s, T> {
    pub(super) fn start<'env: 's>(scope: &'s crate::pool::Scope<'s, 'env>, parallel: bool, f: impl FnOnce() -> Result<T> + Send + 's) -> Self {
        if parallel { Self::Worker(scope.spawn(f)) } else { Self::Ready(f()) }
    }

    pub(super) fn join(self) -> Result<T> {
        match self {
            Self::Ready(result) => result,
            Self::Worker(job) => job.join().map_err(|_| Error::Publish(PoolPublishError::Worker))?,
        }
    }
}

/// Keep the columns consumed by the launcher. Family keys and structural
/// identities remain in the authenticated page, aliases are sparse.
struct FastSlots {
    symbols: Vec<Id>,
    aliases: BTreeMap<u32, Id>,
    mapped: [u64; 3],
}

impl FastSlots {
    fn read(page: &cert::ProofMap, count: u32, projected: bool, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Self> {
        use relax_pool_wire::fast::FastTag;
        let bindings = page.bindings()?;
        // Count tiers in each worker's own range. Updating one shared
        // counter per slot serializes the all-O3 case.
        let per = (count as usize).div_ceil(workers);
        let parts: Vec<_> = (0..count as usize).step_by(per).collect();
        let chunks = parallel_map(&parts, workers, |_, &start| {
            let end = (start + per).min(count as usize);
            let capacity = if start == 0 { count as usize } else { end - start };
            let mut symbols = Vec::with_capacity(capacity);
            let mut aliases = BTreeMap::new();
            let mut mapped = [0u64; 3];
            for id in start as u32..end as u32 {
                check(cancel)?;
                let row = page.row(id)?;
                if (row.flags != 0) != projected { return Err(invalid("mixed dictionary projection").into()); }
                if row.alias_target != u32::MAX {
                    if row.alias_target >= count { return Err(invalid("fast alias").into()); }
                    let target = page.row(row.alias_target)?;
                    if target.alias_target != u32::MAX || target.family != row.family { return Err(invalid("fast alias").into()); }
                    aliases.insert(id, target.sym);
                }
                let target = if projected { bindings.direct_slot(&row.sym)? }
                    else { bindings.lookup(&row.sym)?.filter(|t| t.tag == FastTag::Slot).map(|t| t.a) };
                if row.sym.is_zero() || row.family.is_zero() || target != Some(id) {
                    return Err(invalid("fast slot identity").into());
                }
                if row.raw_len != 0 {
                    match row.verdict()?.rank {
                        relax_pool_wire::TierRank::O1 => { mapped[0] += 1; }
                        relax_pool_wire::TierRank::O3Baseline | relax_pool_wire::TierRank::O3Full => { mapped[1] += 1; }
                        relax_pool_wire::TierRank::O3Pgo => { mapped[2] += 1; }
                        _ => {}
                    }
                }
                // Names stay in the page: a slot reads its own as it first gets code.
                symbols.push(row.sym);
            }
            Ok((symbols, aliases, mapped))
        })?;
        let mut chunks = chunks.into_iter();
        let (mut symbols, mut aliases, mut mapped) = chunks.next().ok_or(invalid("empty fast slots"))?;
        for (ids, forwards, tiers) in chunks {
            symbols.extend(ids);
            aliases.extend(forwards);
            for (count, n) in mapped.iter_mut().zip(tiers) { *count += n; }
        }
        Ok(Self { symbols, aliases, mapped })
    }
}

/// Launch from the selected generation while the host prepares its imports.
/// Only generations without a fast projection need the canonical linker.
pub fn launch_paged<R, T>(pin: &pool_runtime::PoolGenerationLease<R>, req: &PoolLinkRequest<'_>,
    demand: PoolDemandRequest, setup: impl FnOnce() -> std::result::Result<T, String>) -> Result<(PoolLinkOutcome, T)>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    launch_paged_if(pin, req, demand, setup, || true)
}

/// For receivers with a separate durable source clock, check it before
/// committing either the mapped or canonical launch and its TLS places.
pub fn launch_paged_if<R, T>(pin: &pool_runtime::PoolGenerationLease<R>, req: &PoolLinkRequest<'_>,
    demand: PoolDemandRequest, setup: impl FnOnce() -> std::result::Result<T, String>, current_source: impl FnOnce() -> bool)
    -> Result<(PoolLinkOutcome, T)>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let _kept = crate::zone_alloc::kept();
    let stop = demand.cancel.clone();
    commit_staged(stage_paged(pin, req, demand, setup)?, &stop, req, current_source)
}

/// Launch an app of a release archive while the host prepares its imports. The receiver's seal
/// picks the app: an archive without it, or with one built from other inputs, launches nothing.
pub fn launch_archive<T>(archive: &Arc<ReleaseArchive>, req: &PoolLinkRequest<'_>, demand: PoolDemandRequest,
    setup: impl FnOnce() -> std::result::Result<T, String>, current_source: impl FnOnce() -> bool) -> Result<(PoolLinkOutcome, T)> {
    let _kept = crate::zone_alloc::kept();
    let stop = demand.cancel.clone();
    commit_staged(stage_archive(archive, req, demand, setup)?, &stop, req, current_source)
}

/// As [`stage_paged`], from a release archive.
pub(crate) fn stage_archive<'r, T>(archive: &Arc<ReleaseArchive>, req: &PoolLinkRequest<'r>, demand: PoolDemandRequest,
    setup: impl FnOnce() -> std::result::Result<T, String>) -> Result<(PendingLaunch<'r>, T)> {
    let lease = Arc::new(ArchiveLease(relax_pool_wire::SelectorV2::new(archive_tuple(archive), None)?));
    let (seal, workers) = (&req.seal, req.workers);
    stage_fast(lease, req, demand, setup, |inputs| FastPage::open_archive(archive, seal, inputs, workers).map(Some),
        |_| Err(Error::AppSealMismatch))
}

/// The generation a launch from `archive` names.
pub(crate) fn archive_tuple(archive: &ReleaseArchive) -> relax_pool_wire::GenTuple {
    let root = archive.root();
    relax_pool_wire::GenTuple { generation: 1, index_id: archive_file(&root), root_len: archive.len(), root_sha256: root }
}

/// What a bridge keeps to name the archive it links from. The page pins the bytes.
struct ArchiveLease(relax_pool_wire::SelectorV2);

impl PoolLease for ArchiveLease {
    fn selector(&self) -> &relax_pool_wire::SelectorV2 { &self.0 }
}

/// An archive is one file: its bodies' locators all name it.
fn archive_file(root: &Id) -> FileId16 { FileId16(std::array::from_fn(|i| root.0[i])) }

fn commit_staged<T>((pending, ready): (PendingLaunch<'_>, T), stop: &AtomicBool, req: &PoolLinkRequest<'_>, current_source: impl FnOnce() -> bool)
    -> Result<(PoolLinkOutcome, T)> {
    let current = req.current.try_read().map_err(|_| Error::AppSealMismatch)?;
    if *current != req.source || !current_source() { return Err(Error::AppSealMismatch); }
    check(req.cancel)?;
    if stop.cancelled() || pending.outcome.unit.pool_stopped() { return Err(Error::Cancelled); }
    Ok((pending.commit(), ready))
}

/// Stage the receiver's own storage and launch roots. A domain must keep the
/// TLS reservation reversible until it can release its new thread. The host,
/// its facts and the dispatch ABI must attest the seal; a generation without
/// a fast page links through the canonical linker.
pub(crate) fn stage_paged<'r, R, T>(pin: &pool_runtime::PoolGenerationLease<R>, req: &PoolLinkRequest<'r>,
    demand: PoolDemandRequest, setup: impl FnOnce() -> std::result::Result<T, String>)
    -> Result<(PendingLaunch<'r>, T)>
where R: PoolReader + Send + Sync + 'static, R::Lease: Send + Sync + 'static {
    let (seal, workers, cancel) = (&req.seal, req.workers, req.cancel);
    stage_fast(Arc::new(pin.clone()), req, demand, setup, |inputs| FastPage::open(pin, seal, inputs, workers, cancel),
        |demand| super::startup::stage_pool_launch(pin, req, demand))
}

/// `open` finds the app's page under the receiver's measured inputs. Without one, `canonical` links.
fn stage_fast<'r, T>(lease: Arc<dyn PoolLease + Send + Sync>, req: &PoolLinkRequest<'r>, demand: PoolDemandRequest,
    setup: impl FnOnce() -> std::result::Result<T, String>, open: impl FnOnce(Id) -> Result<Option<(FastPage, Id, usize)>> + Send,
    canonical: impl FnOnce(PoolDemandRequest) -> Result<PendingLaunch<'r>>) -> Result<(PendingLaunch<'r>, T)> {
    let _kept = crate::zone_alloc::kept();
    let start = std::time::Instant::now();
    let (seal, workers, cancel) = (&req.seal, req.workers, req.cancel);
    let inputs = req.facts.sealed_inputs().filter(|inputs| req.facts.attests_seal(seal)
        && req.dispatch_abi == crate::codegen_id::pool_abi().0
        && demand.abi_flags == req.host.abi_flags && demand.facts.attests_seal(seal)
        && demand.facts.sealed_inputs() == Some(*inputs)
        && req.host.receiver.as_ref().is_some_and(|r| r.pool_abi == req.dispatch_abi
            && r.host_provided_abi == seal.host_provided_abi && r.environment == *inputs
            && Some(r.environment) == req.facts.graph_env())).ok_or(Error::AppSealMismatch)?;
    let mut frames = Fetch::default();
    let fetch = &mut frames;
    // The verified dictionary and the directories are independent of
    // receiver storage. Overlap both with the file watch and host imports.
    crate::pool::scope(|scope| -> Result<_> {
        let plan = FastInputs { seal: *seal, source: req.source, dispatch_abi: req.dispatch_abi, routes_allocator: req.routes_allocator,
            abi_flags: req.host.abi_flags, callbacks: req.callbacks, workers: workers.saturating_sub(1).max(1), cancel };
        let stop = demand.cancel.clone();
        let map = scope.spawn(move || {
            let _kept = crate::zone_alloc::kept();
            let mut lap = start;
            let fast = open(inputs)?;
            checkpoint(&mut lap, ObsTiming::MapImage);
            let Some((mut fast, root, offset)) = fast else { return Ok(None) };
            fast.start_prefetch(workers, stop)?;
            let page = fast.page.clone();
            let dict = if page.image().is_some() {
                PlanTask::Ready(Ok(bind::Dictionary::Projected(page, Vec::new())))
            } else { PlanTask::start(scope, workers > 1, move || -> Result<bind::Dictionary> {
                let _kept = crate::zone_alloc::kept();
                check(cancel)?;
                let mut start = std::time::Instant::now();
                let dict = if page.row(0)?.flags == 0 {
                    bind::Dictionary::Owned(page.arena()?)
                } else {
                    let heads = SymArena::projected_heads(page.dictionary(), root).map_err(|_| invalid("fast dictionary"))?;
                    bind::Dictionary::Projected(page, heads)
                };
                checkpoint(&mut start, ObsTiming::Dictionary);
                Ok(dict)
            }) };
            // Start the binding checks once the root slots are known, while
            // the rest of the launch verifies and places initializers.
            let page = fast.page.clone();
            let bind = |launch: bind::Launch, count| PlanTask::start(scope, workers > 1, move || -> Result<_> {
                let _kept = crate::zone_alloc::kept();
                let arena = dict.join()?;
                check(cancel)?;
                if let bind::Dictionary::Owned(arena) = &arena {
                    if arena.krate(arena.lookup(&launch.main).ok_or(invalid("fast root"))?) != launch.root.0 {
                        return Err(Error::AppSealMismatch);
                    }
                }
                let plan = bind::BindingPlan::for_page(&launch, &arena, page, count);
                check(cancel)?;
                Ok((arena, bind::BindingRows::Checked(plan.map_err(Error::Bridge)?)))
            });
            let (prepared, bindings) = fast.plan(&plan, lease, &mut lap, offset, fetch, bind)?;
            let graph = scope.spawn(move || prepared.validate_data());
            Ok::<_, Error>(Some((fast, bindings, graph)))
        });
        let ready = setup().map_err(Error::Backend)?;
        let fast = map.join().map_err(|_| Error::Publish(PoolPublishError::Worker))??;
        check_request(req)?;
        if demand.cancel.cancelled() { return Err(Error::Cancelled); }
        let _time = fast.is_some().then(|| LinkTime(start));
        let pending = if let Some((fast, bindings, graph)) = fast {
            if req.session.options.verbose { eprintln!("relax pool: mapped fast launch"); }
            let fast = FastDemand { page: fast, request: demand };
            assemble(req, Some(fast),
                || graph.join().map_err(|_| Error::Publish(PoolPublishError::Worker))?,
                || bindings.join())?
        } else {
            canonical(demand)?
        };
        pending.validate()?;
        Ok((pending, ready))
    })
}

pub(crate) fn image_desc(image: &crate::cache::pool_index::MappedImage, key: Id, launching: bool) -> Result<Option<Desc>> {
    use relax_pool_wire::fast::FastTag;
    let projected = image.root_descriptor(&key);
    let desc = if let Some(bytes) = projected.filter(|_| launching) {
        Desc::decode(bytes)?
    } else {
        let Some(t) = image.columns()?.descriptors.descriptor(&key, &pack::WireSha)? else {
            if projected.is_some() { return Err(invalid("missing projected descriptor").into()); }
            return Ok(None);
        };
        let slot = |id| -> Result<Id> {
            let sym = image.digest(id)?.sym;
            if image.slot(&sym)? != Some(id) { return Err(invalid("image descriptor slot").into()); }
            Ok(sym)
        };
        let desc = match t.tag {
            FastTag::Slot if t.flags == 1 && t.aux == 0 && t.b == 0 => Desc::Thunk(slot(t.a)?),
            FastTag::TierRec if t.flags == 0 && t.b == 0 => Desc::TierRec { slot: slot(t.a)?, field: match t.aux {
                1 => data::TierField::Loop,
                _ => return Err(invalid("image tier field").into()),
            }},
            _ => {
                let d = Desc::decode(&image.payload(t)?)?;
                let tag = match d {
                    Desc::Data(_) => FastTag::RoData,
                    Desc::Static(_) | Desc::Rw(_) => FastTag::RwData,
                    Desc::StaticAddr(_) => FastTag::StaticAddr,
                    Desc::Made(_) => FastTag::Made,
                    Desc::Site { .. } => FastTag::Site,
                    Desc::Note(_) => FastTag::Note,
                    _ => return Err(invalid("image code descriptor").into()),
                };
                if tag != t.tag || t.flags != 0 || t.aux != 0 { return Err(invalid("image descriptor tag").into()); }
                d
            }
        };
        if let Some(bytes) = projected {
            if desc != Desc::decode(bytes)? { return Err(invalid("root descriptor mismatch").into()); }
        }
        desc
    };
    if crate::cache::pool_capture::sym_desc_id(&desc)? != key { return Err(invalid("image descriptor identity").into()); }
    Ok(Some(desc))
}

pub(crate) fn image_path(image: &crate::cache::pool_index::MappedImage, file: Id, launching: bool) -> Result<String> {
    let projected = image.root_file(&file);
    let path = if let Some(bytes) = projected.filter(|_| launching) {
        if bytes.is_empty() { return Ok(String::new()); }
        std::borrow::Cow::Borrowed(bytes)
    } else {
        let Some(t) = image.columns()?.descriptors.descriptor(&file, &pack::WireSha)? else {
            if projected.is_some_and(|p| !p.is_empty()) { return Err(invalid("missing projected path").into()); }
            return Ok(String::new());
        };
        if t.tag != relax_pool_wire::fast::FastTag::TlsSpec { return Err(invalid("image file tag").into()); }
        let path = image.payload(t)?;
        if projected.is_some_and(|p| !p.is_empty() && p != path.as_slice()) { return Err(invalid("root path mismatch").into()); }
        std::borrow::Cow::Owned(path)
    };
    let name = std::str::from_utf8(&path).map_err(|_| invalid("image file"))?;
    if name.is_empty() || name.contains('\0') { return Err(invalid("image file").into()); }
    Ok(name.to_owned())
}

impl FastPage {
    /// The launch verifies every initializer. Callback closure can walk
    /// the same pinned plan later without an eager second data directory.
    pub(super) fn initializers(&self)
        -> Result<impl ExactSizeIterator<Item = Result<(index::DataEntry, Id, &[u8])>>> {
        let externs = self.page.bindings()?.externs;
        let after_dict = externs.0.len() - (self.page.index.end - self.page.dictionary.end);
        Ok(self.page.tables()?.fast_data_plan()?.iter().map(move |item| {
            let d = item?;
            if d.static_def_off < after_dict as u64 { return Err(invalid("initializer overlaps dictionary").into()); }
            let mut bytes = relax_pool_wire::WireReader::new(externs.bytes(d.static_def_off, d.static_def_len)?);
            let data_id = Id(bytes.array()?);
            let size = bytes.u64()?;
            let align = bytes.u64()?;
            let kind = match bytes.u8()? {
                0 => index::DataKind::Immutable, 1 => index::DataKind::Mutable, 2 => index::DataKind::Bss,
                3 => index::DataKind::Tls, 4 => index::DataKind::Vtable, 5 => index::DataKind::Static,
                _ => return Err(invalid("fast data kind").into()),
            };
            let digest = Id(bytes.array()?);
            let metadata = bytes.take(bytes.remaining())?;
            let locator = self.page.locator(d.pack_idx, d.frame_id, d.raw_off, d.raw_len)?;
            Ok((index::DataEntry { data_id, locator, size, align, kind }, digest, metadata))
        }))
    }

    fn image_plan<'a, T>(&mut self, image: &crate::cache::pool_index::MappedImage, req: &FastInputs<'_>,
        lease: Arc<dyn PoolLease + Send + Sync>, fetch: &'a mut Fetch, bind: impl FnOnce(bind::Launch, usize) -> T)
        -> Result<(Prepared<'a>, T)> {
        let header = image.launch()?;
        let boot = &image.boot;
        let count = image.total_syms();
        if count == 0 || !(2..=3).contains(&header.roots.len()) { return Err(invalid("image roots").into()); }
        let sym = |id| image.digest(id).map(|d| d.sym);
        let entry = sym(header.roots.get(0)?)?;
        let main = sym(header.roots.get(1)?)?;
        let lang = if header.roots.len() > 2 { Some(sym(header.roots.get(2)?)?) } else { None };
        let ctors = header.ctors.iter().map(|n| sym(n?)).collect::<std::result::Result<Vec<_>, _>>()?;
        let launch = bind::Launch { index: lease.selector().current, seal: req.seal, source: req.source,
            root: CrateLogicalId(header.head.root_crate), revision: CrateRevId(req.seal.source_seal), dispatch_abi: req.dispatch_abi,
            routes_allocator: req.routes_allocator, ctors, main, lang };
        let bindings = bind(launch.clone(), count as usize);
        let slots = PreparedSlots::Mapped(self.page.clone(), count);
        let mut closure = Closure::default();
        let mut aliases = HashMap::with_capacity(boot.aliases.len());
        let mut need = Vec::with_capacity(boot.aliases.len() + header.roots.len() + launch.ctors.len() + req.callbacks.len());
        for a in &boot.aliases {
            if aliases.insert(a.slot_id, a.target).is_some() { return Err(invalid("image alias").into()); }
            need.push(a.target);
        }
        let physical = |id| aliases.get(&id).copied().unwrap_or(id);
        // Share the root alias lookup with the makers instead of searching
        // the sorted wire list once per vtable edge.
        self.image_makers.clear();
        for &(id, _, ref makers) in &boot.vtables {
            for &slot in makers { self.image_makers.entry(physical(slot)).or_default().push(id); }
        }
        for key in [entry, main].iter().chain(&lang).chain(&launch.ctors).chain(req.callbacks) {
            let id = image.slot(key)?.ok_or(Error::MissingCompulsoryObject(*key))?;
            if sym(id)? != *key { return Err(invalid("image root identity").into()); }
            need.push(physical(id));
        }
        // A sealed root keeps its canonical locator for edits. Bind from
        // the authenticated root declaration while the reader approaches
        // Pack 0, and take its executable record only after freeze.
        // An archive's body is bound from operands wherever it is.
        let archive = image.archive();
        let sealed = archive.is_some() || !image.startup.is_empty() && need.iter().all(|&id|
            (id as usize) < image.startup.len() && image.has_root(id));
        let mut reads = Vec::with_capacity(need.len());
        let mut seen = HashSet::with_capacity(need.len());
        for id in need {
            check(req.cancel)?;
            if !seen.insert(id) { continue; }
            // An archive's row has the name its launch links the function under.
            let row = self.page.row(id)?;
            let key = row.sym;
            if row.raw_len == 0 || row.alias_target != u32::MAX { return Err(Error::MissingCompulsoryObject(key)); }
            let f = self.page.function(&row)?;
            if !sealed { reads.push((f.object_id, f.locator, RecordKind::Fn)); }
            closure.bodies.insert(key, f);
        }
        *fetch = if sealed { Fetch { sealed_roots: true, ..Default::default() } }
            else { self.fetch(&reads, req.workers, req.cancel)? };
        // Target images use the sealed app environment for storage. Static
        // and StaticAddr share a storage key even when both descriptors are cold.
        let scope = header.head.sealed_inputs;
        let statics: HashSet<_> = boot.statics.iter().copied().collect();
        if statics.len() != boot.statics.len() { return Err(invalid("duplicate image static").into()); }
        let mut defs = HashMap::new();
        for &(tag, key, ref bytes) in &boot.declarations {
            let bytes = bytes.as_ref();
            match tag {
                dictionary::DEF => {
                    let def = pack::digest(bytes);
                    let expected = if statics.contains(&key) {
                        cert::key_of(b"relax-target-static-v2", &[&def.0, &scope.0])
                    } else { def };
                    if key != expected || defs.insert(key, DefBytes(bytes.into())).is_some() {
                        return Err(invalid("image declaration").into());
                    }
                }
                dictionary::SYMBOL if closure.symbols.insert(key, Desc::decode(bytes)?).is_none() => {}
                _ => return Err(invalid("image declaration").into()),
            }
        }
        for &(key, ref bytes) in &boot.imports {
            if closure.symbols.insert(key, Desc::decode(bytes)?).is_some() { return Err(invalid("image import").into()); }
        }
        // A root may reference a cold callee directly. Only a named local
        // requires a descriptor. A page without the sparse projection still
        // resolves just the root's referenced locals through VerifiedBlocks.
        let mut files = HashMap::new();
        for (&key, desc) in &closure.symbols {
            if crate::cache::pool_capture::sym_desc_id(desc)? != key { return Err(invalid("image declaration identity").into()); }
            // TLS keeps the plain definition key and scopes only the template.
            if let Desc::ThreadLocal(t) = desc {
                if statics.contains(&t.def) || !defs.contains_key(&t.def)
                    || cert::key_of(b"relax-target-tls-v2", &[&t.def.0, &scope.0]) != t.initializer {
                    return Err(invalid("image TLS initializer").into());
                }
            }
        }
        let mut add_desc = |key, symbols: &mut BTreeMap<Id, Desc>| -> Result<()> {
            let desc = image_desc(image, key, true)?.ok_or(Error::MissingCompulsoryObject(key))?;
            if matches!(desc, Desc::Foreign(_) | Desc::Missing(_) | Desc::ThreadLocal(_) | Desc::Rt { .. } | Desc::Provided { .. }) {
                return Err(invalid("missing image declaration").into());
            }
            if let Desc::Site { file, .. } = &desc {
                if !files.contains_key(file) { files.insert(*file, image_path(image, *file, true)?); }
            }
            symbols.insert(key, desc);
            Ok(())
        };
        if let Some(app) = archive {
            let mut reader = app.reader();
            for key in closure.bodies.keys() {
                check(req.cancel)?;
                let id = image.slot(key)?.ok_or(Error::MissingCompulsoryObject(*key))?;
                for target in &app.body(id, &mut reader)?.ok_or(Error::MissingCompulsoryObject(*key))?.targets {
                    let Some(desc) = FastDemand::operand_desc(image, target)? else { continue };
                    if let Desc::Site { file, .. } = &desc {
                        if !files.contains_key(file) { files.insert(*file, image_path(image, *file, true)?); }
                    }
                    closure.symbols.insert(crate::cache::pool_capture::sym_desc_id(&desc)?, desc);
                }
            }
        } else if sealed {
            for key in image.root_descriptors() { add_desc(key, &mut closure.symbols)?; }
        } else {
            for (&owner, f) in &closure.bodies {
                check(req.cancel)?;
                let bytes = fetch.bytes(f.object_id, f.locator)?;
                let r = admit_body(bytes, f, req.abi_flags).map_err(|why| match why {
                    Refusal::Corrupt => Error::CorruptFrame,
                    Refusal::Stale => Error::MissingCompulsoryObject(owner),
                })?;
                for key in r.syms.iter() {
                    if key == SELF_SYM || closure.symbols.contains_key(&key) || image.slot(&key)?.is_some() { continue; }
                    add_desc(key, &mut closure.symbols)?;
                }
            }
        }
        // An archive counts its stored descriptors: slots, data and sites are operands of their own.
        if archive.is_none() && closure.symbols.len() > boot.symbol_count as usize { return Err(invalid("image symbol count").into()); }
        let mut remaining = boot.order.clone();
        let hot = if !image.sealed() {
            let selected: HashSet<_> = boot.startup.iter().copied().collect();
            remaining.retain(|n| !selected.contains(n));
            boot.startup.clone()
        } else {
            let n = header.head.startup_slot_count;
            if !boot.startup.is_empty() || remaining.iter().any(|&id| id < n) { return Err(invalid("duplicate sealed prefix").into()); }
            (0..n).collect()
        };
        let mut mapped = [header.head.mapped_o1, header.head.mapped_o3_baseline, header.head.mapped_o3_pgo].map(u64::from);
        // The launch leaves out the slots sharing a record, all at baseline O3.
        let o3 = boot.traits.iter().filter(|&&t| t & relax_pool_wire::image::FastBootPlan::O3 != 0).count() as u64;
        mapped[1] = o3.checked_sub(mapped[2]).ok_or(invalid("mapped tiers"))?;
        Ok((Prepared { fetch, records: Vec::new(), lease, launch, entry, hot, order: Vec::new(), remaining, slots,
            certs: HashMap::new(), defs, files, closure, mapped }, bindings))
    }

    fn plan<'a, T>(&mut self, req: &FastInputs<'_>, lease: Arc<dyn PoolLease + Send + Sync>, lap: &mut std::time::Instant,
        offset: usize, fetch: &'a mut Fetch,
        bind: impl FnOnce(bind::Launch, usize) -> T) -> Result<(Prepared<'a>, T)> {
        use relax_pool_wire::fast::FastTag;
        let page = self.page.clone();
        if let Some(image) = page.image() { return self.image_plan(image, req, lease, fetch, bind); }
        let page = &page;
        let header = page.tables()?.fast_launch()?;
        let count = header.header.frontier_slots;
        if count == 0 || count != header.header.total_syms || !(2..=3).contains(&header.roots.len()) {
            return Err(invalid("fast launch shape").into());
        }
        let bindings = page.bindings()?;
        let mut input = relax_pool_wire::WireReader::new(bindings.externs.0);
        input.take(offset)?;
        let projected = page.row(0)?.flags != 0;
        let cancel = req.cancel;
        let slots = PreparedSlots::Mapped(page.clone(), count);
        let mut flags = vec![0u8; count as usize];
        let mut closure = Closure::default();
        let mut defs = HashMap::new();
        let mut files = HashMap::new();
        // Until the slot proof is installed, descriptor lookups check the
        // full reverse identity against the pinned cold row.
        let directory = || -> Result<_> {
            let _kept = crate::zone_alloc::kept();
            let mut stream = |bit: u8| -> Result<Vec<u32>> {
                let len = input.u32()?;
                if len > count { return Err(invalid("fast order count").into()); }
                (0..len).map(|_| {
                    let id = input.u32()?;
                    let f = flags.get_mut(id as usize).ok_or(invalid("fast order slot"))?;
                    if *f & bit != 0 { return Err(invalid("duplicate fast slot").into()); }
                    *f |= bit;
                    Ok(id)
                }).collect()
            };
            let hot = stream(1)?;
            let remaining = stream(2)?;
            for _ in 0..input.u32()? {
                check(req.cancel)?;
                let tag = input.u16()?;
                let key = Id(input.array()?);
                let len = input.u32()?;
                let bytes = input.take(len as usize)?;
                let duplicate = match tag {
                    dictionary::SYMBOL => {
                        let desc = Desc::decode(bytes)?;
                        if let Desc::Thunk(s) | Desc::TierRec { slot: s, .. } = &desc {
                            if slots.get(s).is_none() { return Err(Error::MissingCompulsoryObject(*s)); }
                        }
                        closure.symbols.insert(key, desc).is_some()
                    }
                    dictionary::DEF => defs.insert(key, DefBytes(bytes.into())).is_some(),
                    dictionary::FILE => {
                        let path = std::str::from_utf8(bytes).map_err(|_| invalid("fast file"))?;
                        if path.is_empty() || path.contains('\0') { return Err(invalid("fast site path").into()); }
                        files.insert(key, path.to_owned()).is_some()
                    }
                    _ => return Err(invalid("fast descriptor").into()),
                };
                if duplicate { return Err(invalid("duplicate fast descriptor").into()); }
            }
            Ok((hot, remaining))
        };
        let initializers = || -> Result<_> {
            let _kept = crate::zone_alloc::kept();
            let records = self.initializers()?;
            let mut reads = Vec::with_capacity(records.len());
            let mut data = Vec::with_capacity(records.len());
            for item in records {
                check(cancel)?;
                let (entry, digest, metadata) = item?;
                reads.push((entry.data_id, entry.locator, RecordKind::Data));
                data.push((entry, digest, metadata));
            }
            // Preserve pack read order separately from placement order.
            data.sort_unstable_by_key(|(entry, _, _)| entry.data_id);
            Ok((reads, data))
        };
        let hints = || -> Result<()> {
            let _kept = crate::zone_alloc::kept();
            if projected { bindings.check_direct_count(count)?; }
            // Hints never substitute for receiver roots. They must describe
            // the elected physical records exactly, within the measured window.
            for hint in page.tables()?.fast_startup_fns()?.iter() {
                check(cancel)?;
                let h = hint?;
                let row = page.row(h.slot_id)?;
                if row.alias_target != u32::MAX || row.raw_len == 0 || !row.code_align.is_power_of_two()
                    || h.object_id != row.object_id || h.verdict_packed != row.verdict_packed
                    || (h.code_len, h.unwind_len) != (row.code_len, row.unwind_len)
                    || (h.pack_idx, h.frame_id, h.raw_off, h.raw_len) != (row.pack_idx, row.frame_id, row.raw_off, row.raw_len)
                    || h.exec_off % u64::from(row.code_align) != 0
                    || h.exec_off.checked_add(pool_demand::prelink_size(&row)).is_none_or(|end| end > header.header.exec_len) {
                    return Err(invalid("fast launch placement").into());
                }
            }
            Ok(())
        };
        let (checked, entry, launch, binding_plan, fetch, records, (hot, mut remaining)) = crate::pool::scope(|scope| -> Result<_> {
            let fetch = fetch;
            let directory = PlanTask::start(scope, req.workers > 1, directory);
            let initializers = PlanTask::start(scope, req.workers > 2, initializers);
            let hints = PlanTask::start(scope, req.workers > 3, hints);
            let checked = FastSlots::read(page, count, projected, req.workers.saturating_sub(3).max(1), cancel)?;
            hints.join()?;
            checkpoint(lap, ObsTiming::Bindings);
            // Each of the count distinct ids resolved from its own symbol.
            // The count check excludes every other direct key, including a
            // duplicate or an unexpected alias hidden by a malformed bucket.
            if projected { page.direct_slots.set(count).map_err(|_| invalid("duplicate fast slot proof"))?; }
            let sym = |id: u32| checked.symbols.get(id as usize).copied().ok_or(invalid("fast slot number"));
            let entry = sym(header.roots.get(0)?)?;
            let main = sym(header.roots.get(1)?)?;
            let lang = if header.roots.len() > 2 { Some(sym(header.roots.get(2)?)?) } else { None };
            let ctors = header.ctors.iter().map(|n| sym(n?)).collect::<std::result::Result<Vec<_>, _>>()?;
            let root = CrateLogicalId(header.header.root_crate);
            let launch = bind::Launch { index: lease.selector().current, seal: req.seal, source: req.source,
                root, revision: CrateRevId(req.seal.source_seal), dispatch_abi: req.dispatch_abi,
                routes_allocator: req.routes_allocator, ctors, main, lang };
            let binding_plan = bind(launch.clone(), checked.symbols.len());
            let (mut reads, data) = initializers.join()?;
            let mut need = Vec::new();
            // Closing the bridge on an immediate edit requires every prepared
            // alias to point at its installed physical body, even if never called.
            for target in checked.aliases.values() {
                need.push(slots.get(target).ok_or(Error::MissingCompulsoryObject(*target))?);
            }
            for s in [entry, main].iter().chain(&lang).chain(&launch.ctors).chain(req.callbacks) {
                let target = bindings.lookup(s)?.ok_or(Error::MissingCompulsoryObject(*s))?;
                if target.tag != FastTag::Slot || sym(target.a)? != *s { return Err(invalid("fast launch binding").into()); }
                let id = checked.aliases.get(&target.a).copied().unwrap_or(*s);
                need.push(slots.get(&id).ok_or(Error::MissingCompulsoryObject(id))?);
            }
            for id in need {
                check(req.cancel)?;
                let key = sym(id)?;
                if closure.bodies.contains_key(&key) { continue; }
                let row = page.row(id)?;
                if row.raw_len == 0 { return Err(Error::MissingCompulsoryObject(key)); }
                let f = self.page.function(&row)?;
                reads.push((f.object_id, f.locator, RecordKind::Fn));
                closure.bodies.insert(key, f);
            }
            // The initializer records and compulsory bodies share pack
            // frames. Fetch them once while the descriptor stream decodes.
            let workers = req.workers.saturating_sub(1).max(1);
            *fetch = self.fetch(&reads, workers, req.cancel)?;
            let fetch: &'a Fetch = &*fetch;
            let records = parallel_map(&data, workers, |_, &(d, digest, bytes)| {
                check(req.cancel)?;
                let id = d.data_id;
                let checked = CheckedData::decode(fetch.bytes(id, d.locator)?, digest, bytes)
                    .map_err(|_| Error::CorruptFrame)?;
                let (r, meta) = checked.parts();
                if r.data_id != id || r.size != d.size || u64::from(r.align) != d.align {
                    return Err(Error::CorruptFrame);
                }
                if pack::index_data_kind(r.kind, meta.owner == data::Owner::Static).map_err(|_| invalid("fast storage"))? != d.kind {
                    return Err(invalid("fast storage role").into());
                }
                Ok(checked)
            })?;
            let directory = directory.join()?;
            checkpoint(lap, ObsTiming::Directory);
            Ok((checked, entry, launch, binding_plan, fetch, records, directory))
        })?;
        let FastSlots { symbols, aliases, mapped, .. } = checked;
        let order = if remaining.iter().copied().eq(0..count) { symbols }
            else { remaining.iter().map(|&id| symbols[id as usize]).collect() };
        remaining.retain(|&id| flags[id as usize] & 1 == 0);
        for (r, meta) in records.iter().map(CheckedData::parts) {
            let id = r.data_id;
            if let Some(vtable) = &meta.vtable {
                for &maker in &vtable.makers {
                    let slot = slots.get(&maker).ok_or(Error::MissingCompulsoryObject(maker))?;
                    closure.made_by.entry(aliases.get(&slot).copied().unwrap_or(maker)).or_default().push(id);
                }
            }
        }
        checkpoint(lap, ObsTiming::Records);
        let certs = HashMap::new();
        Ok((Prepared { fetch, records, lease, launch, entry, hot, order, remaining, slots, certs, defs, files, closure, mapped }, binding_plan))
    }
}

fn check_request(req: &PoolLinkRequest<'_>) -> Result<()> {
    check(req.cancel)?;
    if req.session.options.no_codegen || !cfg!(any(target_arch = "aarch64", target_arch = "x86_64"))
        || check_pool_caps(os::mem::code_mem_caps()).is_err() { return Err(Error::SyncUnsupported); }
    if !req.current.try_read().is_ok_and(|f| *f == req.source) || req.source.seal != req.seal.source_seal {
        return Err(Error::AppSealMismatch);
    }
    Ok(())
}

/// Call on a loader thread before domain entry. Pinning, election and I/O do
/// not need the program owner. The final owner turn constructs a single Unit.
/// Pass a `PoolGenerationLease` as `reader` to keep one hold across the link,
/// cold demand (`pool_demand::enable`) and the frontend's attach.
pub fn link_pending<'r, R: PoolReader + Sync>(reader: &R, req: &PoolLinkRequest<'r>) -> Result<PendingLaunch<'r>>
where R::Lease: Send + Sync + 'static {
    let _kept = crate::zone_alloc::kept();
    let mut lap = std::time::Instant::now();
    let _time = LinkTime(lap);
    check_request(req)?;
    if pool_demand::on_ui_thread() { jit_obs().inc_ui_sync_io(1); }
    let lease = Arc::new(reader.pin_generation()?.ok_or(Error::MissingCompulsoryObject(req.seal.key.app_id_digest))?);
    let held = &*lease;
    held.selector().validate()?;
    let tuple = held.selector().current;
    let mut bytes = IndexBytes::default();
    let index = open_app(reader, held, tuple, &req.seal, &mut bytes, req.cancel)?.ok_or(Error::MissingCompulsoryObject(req.seal.key.app_id_digest))?;
    let index = &index;
    let app = index.app(req.seal.key).map_err(|_| Error::MissingCompulsoryObject(req.seal.key.app_id_digest))?;
    let recipe = index.recipe(&app)?;
    if recipe.seal != req.seal { return Err(Error::AppSealMismatch); }
    let (mut dir, ordinals) = Directory::open(index, &app, req.cancel)?;
    jit_obs().inc_dict_rows_visited(app.binding_count);
    let symbol = |ordinal: u64| -> Result<Id> {
        ordinals.get(usize::try_from(ordinal).map_err(|_| invalid("slot ordinal"))?)
            .copied().flatten().ok_or_else(|| invalid("non-callable ordinal").into())
    };
    let stream = |items: relax_pool_wire::recipe::Ordinals<'_>| -> Result<Vec<Id>> {
        let mut seen = HashSet::new();
        items.iter().map(|n| {
            if !seen.insert(n) { return Err(invalid("duplicate ordinal").into()); }
            symbol(n)
        }).collect()
    };
    let entry = symbol(recipe.entry)?;
    let main = symbol(recipe.main)?;
    // The root crate is the one that defines the entry: the authenticated dictionary says which.
    let root = CrateLogicalId(dir.arena.krate(dir.arena.lookup(&main).ok_or(Error::MissingCompulsoryObject(main))?));
    // Constructors run in order and as often as the program lists them, as natively.
    let ctors = recipe.ctors.iter().map(symbol).collect::<Result<Vec<_>>>()?;
    let launch = bind::Launch { index: tuple, seal: req.seal, source: req.source, root,
        revision: CrateRevId(req.seal.source_seal), dispatch_abi: req.dispatch_abi, routes_allocator: req.routes_allocator,
        ctors, main, lang: recipe.lang_item.map(symbol).transpose()? };
    let hot = stream(recipe.startup)?;
    let observed: HashSet<_> = hot.iter().copied().collect();
    let order = stream(recipe.order)?;
    let mut roots: HashSet<_> = [entry, launch.main].into_iter().chain(launch.lang)
        .chain(launch.ctors.iter().copied()).collect();
    roots.extend(req.callbacks.iter().copied());
    let cold = stream(recipe.cold)?;
    if cold.iter().any(|s| roots.contains(s) || observed.contains(s)) { return Err(invalid("cold root").into()); }
    let mut todo: Vec<_> = roots.iter().chain(&hot).copied().map(Need::Body).collect();
    // A cold caller can refer directly to another function identity, without
    // a separate Thunk descriptor. Reserve those slots before freezing the Unit.
    todo.extend(cold.into_iter().map(Need::Prepare));
    let mut data_ids = HashSet::new();
    for (items, role) in [(recipe.data, None), (recipe.statics, Some(index::DataKind::Static)),
        (recipe.vtables, Some(index::DataKind::Vtable))] {
        for n in items.iter() {
            let d = index.data(n)?;
            if role.is_some_and(|k| d.kind != k) || !data_ids.insert(d.data_id) { return Err(invalid("recipe data").into()); }
            todo.push(Need::Data(d.data_id));
        }
    }
    let mut packs = HashMap::new();
    for i in 0..index.count(Section::Packs) {
        let p = index.pack(i)?;
        packs.insert(p.pack_id, Pack { entry: p, bytes: OnceLock::new() });
    }
    let mut tables = HashMap::new();
    checkpoint(&mut lap, ObsTiming::Directory);
    let mut closure = Closure::load(index, &mut dir, &roots, todo, req,
        |fetch, reads| fetch.fetch(reader, held, &packs, &mut tables, reads, req))?;
    checkpoint(&mut lap, ObsTiming::Fetch);
    // The closure owns its fetched frames and descriptors. Release the index
    // and lookup tables before allocating the data graph and executable batch.
    drop(tables);
    let Directory { arena, mut rows, certs, symbols, metadata, positions, defs, names: mut labels, files } = dir;
    drop((packs, metadata, symbols, positions, ordinals, data_ids, roots));
    drop(bytes);
    let mut slots = HashMap::new();
    let mut names = std::mem::take(&mut closure.names);
    for row in &mut rows {
        row.name = labels.remove(&row.sym).or_else(|| names.remove(&row.sym)).unwrap_or_else(|| unnamed(&row.sym)).into();
        if row.prepared {
            let slot = u32::try_from(slots.len()).map_err(|_| Error::RelayoutRequired)?;
            slots.insert(row.sym, slot);
        }
    }
    drop((names, labels));
    rows.shrink_to_fit();
    let remaining = order.iter().filter(|s| !observed.contains(*s)).filter_map(|s| slots.get(s).copied()).collect();
    let hot = hot.iter().map(|s| slots.get(s).copied().ok_or(Error::MissingCompulsoryObject(*s))).collect::<Result<_>>()?;
    let slots = PreparedSlots::Selected(slots);
    let fetch = std::mem::take(&mut closure.fetch);
    let mut records = Vec::with_capacity(closure.data.len());
    for (id, (loc, m)) in std::mem::take(&mut closure.data) {
        let r = DataRecord::decode_hot(fetch.bytes(id, loc)?)?;
        if r.data_id != id { return Err(Error::CorruptFrame); }
        records.push(CheckedData::new(r, m)?);
    }
    let prepared = Prepared { fetch: &fetch, records, lease, launch, entry, hot, order, remaining,
        slots, certs, defs, files, closure, mapped: [0; 3] };
    assemble(req, None, || prepared.validate_data(), || Ok((bind::Dictionary::Owned(arena), bind::BindingRows::Raw(rows))))
}

fn assemble<'r, 'a>(req: &PoolLinkRequest<'r>, fast: Option<FastDemand>,
    prepare: impl FnOnce() -> Result<(Prepared<'a>, DataGraph<'a>)>,
    dictionary: impl FnOnce() -> Result<(bind::Dictionary, bind::BindingRows)>)
    -> Result<PendingLaunch<'r>> {
    let mut staged = false;
    assemble_by(req, fast, prepare, dictionary, &mut staged).map_err(|e| if staged { e.beside_slabs() } else { e })
}

/// `staged`: whether the slabs of a mapped image got places in the Unit, which then runs by them or
/// not at all.
fn assemble_by<'r, 'a>(req: &PoolLinkRequest<'r>, fast: Option<FastDemand>,
    prepare: impl FnOnce() -> Result<(Prepared<'a>, DataGraph<'a>)>,
    dictionary: impl FnOnce() -> Result<(bind::Dictionary, bind::BindingRows)>, staged: &mut bool)
    -> Result<PendingLaunch<'r>> {
    let mut u = Unit::new_code_only(req.session, req.routes_allocator);
    // Drop releases the private mappings on every exit until commit.
    u.retired = true;
    let (prepared, graph) = prepare()?;
    let Prepared { fetch, records: _, lease, launch, entry, hot, order, remaining, slots, certs, defs, files, mut closure, mapped } = prepared;
    // The slabs opened beside the link, if they are this image's.
    let mut slab = fast.as_ref().and_then(|f| {
        let archive = f.page.page.image().and_then(|image| image.archive());
        req.slabs?.take(&launch.seal, archive.map_or(f.page.identity, |app| app.root()))
    }).and_then(|files| files.inspect_err(|e| slab_load::declined(e)).ok());
    if fast.is_some() {
        for desc in graph.symbols().values() {
            if let Desc::Foreign(i) | Desc::Missing(i) = desc {
                if !req.host.admits(i) { return Err(Error::MissingImport(i.def)); }
            }
        }
    }
    let slot = |s: &Id| slots.get(s).ok_or(Error::MissingCompulsoryObject(*s));
    let entry = slot(&entry)?;
    let main = slot(&launch.main)?;
    let lang = launch.lang.as_ref().map(slot).transpose()?;
    let ctors = launch.ctors.iter().map(slot).collect::<Result<Vec<_>>>()?;
    let callbacks = req.callbacks.iter().map(slot).collect::<Result<Vec<_>>>()?;
    check(req.cancel)?;
    let mut lap = std::time::Instant::now();
    // The Unit is private until commit: this thread places its data and fills its slots, which
    // take seconds on a slow board, while the owner serves the running programs. The places in the
    // process's thread-local block come from its atomic arena.
    crate::domain::link_phase("place data");
    let (tls, storage, symbols) = (|| -> Result<_> {
        let _kept = crate::zone_alloc::kept();
        check(req.cancel)?;
        if !req.current.try_read().is_ok_and(|f| *f == req.source) { return Err(Error::AppSealMismatch); }
        reserve_slots(&mut u, slots.len())?;
        let records = graph.records();
        if graph.symbols().len().saturating_add(records.len()).saturating_add(u.syms.len()) > syms::SYM_CAP {
            return Err(Error::RelayoutRequired);
        }
        let block = shared_tls(req.host);
        let fixed = if u.static_tls_ok() { os::tls::static_tls_arena() } else { None };
        let mut placement = Placement { u: &mut u, slots: &slots, host: req.host, defs: &defs, paths: &files,
            tls: os::tls::TlsReservation::new(fixed, block), graph: &graph, objects: vec![None; records.len()], image_objects: HashMap::new(), slab: None, files: HashMap::new(),
            bound: Locals::with_capacity_and_hasher(graph.symbols().len(), Default::default()), statics: HashSet::new(), storage: Storage::default() };
        let mapped = if let PreparedSlots::Mapped(page, _) = &slots { page.image().map(|image| (page, image)) } else { None };
        // (the slabs that a pool keeps for itself do not say where they have each object of its page)
        if let (Some((_, image)), Some(f)) = (mapped, &slab) {
            if image.archive().is_none() && f.objects() != image.data_head()?.data_map_count as usize {
                slab = None;
                slab_load::declined("the launch maps its image");
            }
        }
        if let Some(mut f) = slab.take() {
            *staged = mapped.is_some();
            let key = tls_key_of(placement.u).1;
            match f.reserve(placement.u, &mut placement.tls, TLS_FIRST_FREE, key, req.workers) {
                Ok(()) => {
                    // The call sites keep the numbers slab code has them by, so they come before
                    // any other. An edit may meet one that this launch does not name.
                    f.place_sites(placement.u);
                    placement.storage.site_files = f.site_files().collect();
                    placement.files = f.site_files().map(|(n, file)| (file, n)).collect();
                    placement.slab = Some(slab.insert(f).places());
                }
                Err(e) if *staged => return Err(Error::Slabs(e)),
                Err(e) => {
                    slab_load::declined(&e);
                    // What it took of the thread-local storage goes back.
                    let block = placement.u.tls_layout.as_ref().map_or(block, |l| l.arena());
                    placement.tls.restart(block);
                }
            }
        }
        if let Some((page, _)) = mapped {
            let symbols = placement.place_image(page, &closure.symbols, slab.as_mut(), req.workers, req.cancel)?;
            let Placement { tls, storage, .. } = placement;
            checkpoint(&mut lap, ObsTiming::Place);
            return Ok((tls, storage, symbols));
        }
        // Made cells are resolved before DataReceiver::reserve, so assign
        // their vtable identities first.
        for (i, (r, meta)) in records.iter().map(CheckedData::parts).enumerate() {
            if meta.vtable.is_some() { placement.alloc(i, r, meta, false)?; }
        }
        let workers = if fast.is_some() { req.workers } else { 1 };
        let images = DomainRehomer::layout_with_workers(&graph, &[0], &mut placement, workers, fast.is_some())?;
        let symbols = placement.finish(images, fast.is_some())?;
        let Placement { tls, storage, .. } = placement;
        closure.symbols = graph.into_tables().1;
        check(req.cancel)?;
        checkpoint(&mut lap, ObsTiming::Place);
        Ok((tls, storage, symbols))
    })()?;
    drop((defs, files));
    // The edit dictionary is independent of receiver-owned data placement.
    let (arena, rows) = dictionary()?;
    if fast.is_some() { checkpoint(&mut lap, ObsTiming::Fetch); }
    crate::domain::link_phase("prepare functions");
    let bridge = {
        let _kept = crate::zone_alloc::kept();
        check(req.cancel)?;
        let boot = Boot { launch, lease, current: req.current.clone(), arena,
            bindings: rows, sharing: SharingTable::default(), storage };
        let app = fast.as_ref().filter(|_| req.workers > 1).and_then(|f| f.page.page.image()).and_then(|image| image.archive());
        let stop = std::sync::atomic::AtomicBool::new(false);
        crate::pool::scope(|scope| {
            // The startup bodies arrive while the slots' code is written, and never hold it up.
            if let Some(app) = app { scope.spawn(|| app.prefault_startup(pool_demand::pre_entry_slots(app.startup()) as usize, &stop)); }
            let bridge = Bridge::freeze_linked(&mut u, boot, req.cancel);
            stop.store(true, Ordering::Release);
            bridge
        }).map_err(|e| if req.cancel.cancelled() { Error::Cancelled } else { Error::Bridge(e) })?
    };
    checkpoint(&mut lap, ObsTiming::Freeze);
    let (selections, extent, runtime) = owner::call(owner::Class::Program, || -> Result<_> {
        // The owner normally allocates in the compiler generation. The live
        // code-only Unit does not belong to it.
        let _kept = crate::zone_alloc::kept();
        check(req.cancel)?;
        let mut runtime = pool_demand::RuntimeSlots::fresh(&u)?;
        let todo: Vec<_> = if fast.is_some() {
            closure.bodies.iter().map(|(&sym, &f)| (sym, f)).collect()
        } else {
            bridge.boot.bindings.iter().filter_map(|row| closure.bodies.get(&row.sym).map(|f| (row.sym, *f))).collect()
        };
        let cancel = req.cancel;
        let table = &*u.slots;
        let fast = fast.as_ref();
        if fetch.sealed_roots {
            fast.and_then(|f| f.page.page.image()).ok_or(Error::CorruptFrame)?.prepare_data_map()?;
        }
        let bodies = parallel_map(&todo, req.workers, |item, &(sym, f)| {
            check(cancel)?;
            Body::prepare(sym, f, item as u32, fetch, &closure, &bridge, &symbols, table, &certs, fast)
        })?;
        let pieces: Vec<_> = bodies.iter().map(Body::piece).collect();
        let batch = PoolBatch { code: &pieces, target: u.pool_window(), tls_key: Some(tls_key_of(&u).1),
            tls_slow: Some(u.env.tls_slow), resume: Some(u.env.resume), separate_groups: None,
            strict_wx: true, workers: req.workers };
        checkpoint(&mut lap, ObsTiming::Prepare);
        // Sealed where the band holds it: the launch's thunks then branch straight to its bodies.
        let published = code_mem::link_sealed_first(Some(&u.code), u.sealed_window(), &batch, req.cancel)?;
        checkpoint(&mut lap, ObsTiming::MapCode);
        #[cfg(test)]
        tests::LAST_CODE.store(published.at[0], Ordering::Release);
        install(&mut u, bodies, &published, req)?;
        checkpoint(&mut lap, ObsTiming::Install);
        let current = req.current.try_read().map_err(|_| Error::AppSealMismatch)?;
        if *current != req.source { return Err(Error::AppSealMismatch); }
        if u.pool_stopped() { return Err(Error::Cancelled); }
        check(req.cancel)?;
        for &id in &hot {
            if fast.is_none() && !u.fns[id as usize].is_compiled() { continue; }
            u.start_order.push(id);
            u.fns[id as usize].set_ran_before(true, Ordering::Relaxed);
        }
        u.observed_startup_len = u.start_order.len();
        u.start_order.extend_from_slice(&remaining);
        u.pool_order_len = u.start_order.len();
        let bodies = todo.iter().map(|(sym, f)| Ok((slot(sym)?, f.verdict.rank))).collect::<Result<Vec<_>>>()?;
        let aliases = bridge.installed_aliases();
        runtime.installed(&u, bodies.iter().map(|&(id, _)| id).chain(aliases.iter().copied()));
        let stale = closure.stale.iter().filter_map(|s| slots.get(s)).collect();
        Ok((LaunchSelections { bodies, aliases, stale, child: None }, (published.base, published.len), runtime))
    })?;
    if let Some(slab) = slab {
        let binding = slab_load::Binding { workers: req.workers, value: &|key| symbols.get(key).map(|s| u.syms.value(*s)) };
        match slab.load(&u, &binding) {
            Ok(done) => if req.session.options.verbose { eprintln!("relax slab: {done}"); },
            Err(e) if *staged => return Err(Error::Slabs(e)),
            Err(e) => slab_load::declined(&e),
        }
    }
    // The Unit's gate alone holds it from here: `enable_fast` completes it in place.
    drop(bridge);
    let frames = fetch.frames.len();
    if let Some(mut fast) = fast {
        // Every entry has been synchronized, and the Unit is still private.
        // Leave the executable view intact and release writable aliases.
        let mut first = 0;
        while first < slots.len() {
            let (seg, ix) = SlotTable::locate(first as u32);
            let run = (SlotTable::seg_slots(seg) - ix).min(slots.len() - first);
            os::mem::release_rw_alias(u.slots.thunk(first as u32), run * THUNK_SIZE);
            os::mem::release_rw_alias(u.slots.stub(first as u32), run * STUB_SIZE);
            first += run;
        }
        os::mem::release_rw_alias(extent.0, extent.1 as usize);
        fast.page.finish_prefetch()?;
        pool_demand::enable_fast(&mut u, fast.page, fast.request, closure.symbols, symbols, closure.made_by, req.workers, runtime, req.host.absolute_statics.clone())?;
    }
    let [mapped_o1, mapped_o3_baseline, mapped_o3_pgo] = mapped;
    Ok(PendingLaunch { outcome: PoolLinkOutcome { unit: u, entry, main, lang, ctors, callbacks, order, frames,
        mapped_o1, mapped_o3_baseline, mapped_o3_pgo }, tls, selections })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{PoolBackendMode, pool_runtime::PoolGenerationLease, pool_symbols::AliasKind};
    use pack::tests::{d, family, seal, verdict, MemFile, MemPool};
    use record::{DataKind, DiagEntry, DiagTail, FnName, Record, Table};
    use relax_pool_wire::{GenTuple, RelocField, SelectorV2, TierRank, SectionEncoding};

    // These tests run in isolated processes, like the other Unit tests.
    pub(super) static LAST_CODE: AtomicU64 = AtomicU64::new(0);

    struct Facts {
        pgo: bool,
        cancel_at_release: bool,
        stop: AtomicBool,
    }

    impl cert::FactEnv for Facts {
        fn answer(&self, kind: cert::ReadKind, _: &cert::Subject, context: &Id) -> Option<cert::Fact> {
            // Election happens on the loader. The owner checks the proof again
            // after sync and registration, immediately before dispatch.
            if self.cancel_at_release && owner::is_owner() { self.stop.store(true, Ordering::Release); }
            if kind == cert::ReadKind::AddressTaken && *context == Id::ZERO { return Some(cert::Fact::Bool(true)); }
            (self.pgo || *context != d(13)).then_some(cert::Fact::Digest(*context))
        }
        fn graph_env(&self) -> Option<Id> { None }
    }

    #[derive(Default)]
    struct Reader {
        pool: MemPool,
        reads: std::sync::Mutex<HashSet<(FileId16, u64)>>,
    }

    impl PoolReader for Reader {
        type Lease = pack::tests::MemLease;
        fn pin_generation(&self) -> std::result::Result<Option<Self::Lease>, PoolError> {
            self.reads.lock().unwrap().clear();
            self.pool.pin_generation()
        }
        fn file_len(&self, l: &Self::Lease, f: PoolFile) -> std::result::Result<u64, PoolError> {
            self.pool.file_len(l, f)
        }
        fn read_at(&self, l: &Self::Lease, f: PoolFile, off: u64, out: &mut [u8]) -> std::result::Result<(), PoolError> {
            if f.kind == PoolFileKind::Pack {
                assert!(self.reads.lock().unwrap().insert((f.id, off)), "duplicate pack read");
            }
            self.pool.read_at(l, f, off, out)
        }
    }

    struct Fixture {
        session: Arc<crate::Session>,
        host: PoolHost,
        reader: Reader,
        model: pack::IndexModel,
        alias: Id,
        called: Id,
        leafy: Id,
        leafy_cert: cert::Cert,
        /// The pack only app 3's cold body of called lives in.
        cold_pack: FileId16,
        ids: pack::FileIds,
    }

    fn dictionary_row(tag: u16, key: Id, bytes: &[u8]) -> pack::BindingModel {
        let mut encoded = Vec::new();
        index::Identity { namespace: key, tag, payload: bytes }.encode(&mut encoded).unwrap();
        pack::BindingModel::new(encoded, Id::ZERO, LoweringMode::Normal, None).unwrap()
    }

    fn word(off: u32, role: RelocRole, local: u32) -> WireReloc {
        WireReloc { off, field: RelocField::Pool64, role, local, addend: 0 }
    }

    fn trailer() -> Vec<u8> {
        rir::unwind_info_words(&[], &[], &[], 0).into_iter().flat_map(u32::to_le_bytes).collect()
    }

    fn proof(context: u32, inline: Option<Id>) -> cert::Cert {
        let mut b = cert::CertBuilder::new();
        b.read(cert::ReadKind::OwnLowering, cert::Subject::SelfRef, d(context), cert::Fact::Digest(d(context)));
        if let Some(s) = inline {
            b.read(cert::ReadKind::InlineCopy, cert::Subject::Code(s), d(14), cert::Fact::Digest(d(14)));
        }
        b.seal(None).unwrap()
    }

    fn leaf<'a>(code: &'a [u8], unwind: &'a [u8], cert: &cert::Cert, rank: TierRank) -> FnRecord<'a> {
        let mut r = pack::tests::fn_record(code, family(1), cert.digest(), verdict(rank));
        r.target_arch = ARCH;
        r.unwind = unwind;
        r.object_id = r.digest(&pack::WireSha).unwrap();
        r
    }

    #[cfg(target_arch = "aarch64")]
    const LEAF: [u8; 8] = [0x40, 0x05, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6];
    #[cfg(not(target_arch = "aarch64"))]
    const LEAF: [u8; 8] = [0xb8, 42, 0, 0, 0, 0xc3, 0x90, 0x90];

    // Tail-call through the literal at +16.
    #[cfg(target_arch = "aarch64")]
    const TAIL: [u8; 8] = [0x90, 0x00, 0x00, 0x58, 0x00, 0x02, 0x1f, 0xd6];
    #[cfg(not(target_arch = "aarch64"))]
    const TAIL: [u8; 8] = [0xff, 0x25, 10, 0, 0, 0, 0x90, 0x90];

    impl Fixture {
        fn new(malformed: bool) -> Self {
            let mut session = crate::Session::default();
            session.options.tier1 = false;
            session.options.tyck_ahead = false;
            let mut arena = SymArena::new();
            let def = |n: u8| DefBytes(vec![n].into());
            let main = arena.intern(d(1), Node::Instance { def: def(1), args: vec![] }).unwrap();
            let called = arena.intern(d(1), Node::Instance { def: def(2), args: vec![] }).unwrap();
            let alias = arena.intern(d(1), Node::Alias { target: called, kind: AliasKind::MonoFold, def: def(3), args: vec![] }).unwrap();
            let mut bindings = Vec::new();
            for (i, r) in [main, called, alias].into_iter().enumerate() {
                let mut bytes = Vec::new();
                arena.identity(d(1), r, &mut Vec::new()).encode(&mut bytes).unwrap();
                bindings.push(pack::BindingModel::new(bytes, family(i as u32), LoweringMode::Normal, None).unwrap());
            }
            let mut host = PoolHost { tls_slow_abi: Some(d(51)), ..Default::default() };
            host.imports.insert(d(52), HostImport { name: "foreign".into(), binding: data::ImportLookup {
                kind: data::ImportKind::Function, abi: d(53), address: Some(trailer as *const () as usize as u64),
                policy: data::ImportPolicy::Required }, diagnostic: None });
            let leafy = arena.intern(d(1), Node::Instance { def: def(4), args: vec![] }).unwrap();
            let (c, l) = (proof(15, None), proof(16, None));
            let mut fx = Self { session: Arc::new(session), reader: Reader::default(), model: pack::IndexModel::default(),
                host, alias: arena.sym(alias), called: arena.sym(called), leafy: arena.sym(leafy), leafy_cert: l.clone(),
                cold_pack: FileId16([0; 16]), ids: pack::FileIds::seeded(10) };
            let (a, b) = (proof(10, Some(arena.sym(called))), proof(11, None));
            let unwind = trailer();
            let mut code = vec![0; 64];
            code[..8].copy_from_slice(&TAIL);
            let locals = [d(20), d(21), d(22), d(23), d(24)];
            let relocs = [word(16, RelocRole::Call, 0), word(24, RelocRole::Sym, 1),
                word(32, RelocRole::Sym, 2), word(40, RelocRole::Sym, 3), word(48, RelocRole::Sym, 4),
                word(56, RelocRole::Body, 0)];
            let mut first = leaf(&code, &unwind, &a, TierRank::O1);
            first.fn_code_key = family(0);
            first.text_len = 8;
            first.syms = Table::new(&locals);
            first.relocs = Table::new(&relocs);
            first.object_id = first.digest(&pack::WireSha).unwrap();
            let outlined = [LEAF, LEAF].concat();
            let mut last = leaf(&outlined, &unwind, &b, TierRank::O1);
            last.part = Some(record::FnPart { offset: 8, unwind: &unwind });
            if malformed { last.frame_size = 8; }
            last.object_id = last.digest(&pack::WireSha).unwrap();
            let mut vt = [0u8; 32];
            vt[16] = 8;
            let mut vtable = pack::tests::data_record(d(30), DataKind::Vtable, &vt);
            let vsyms = [d(20)];
            let vrelocs = [word(24, RelocRole::Thunk, 0)];
            vtable.syms = Table::new(&vsyms);
            vtable.relocs = Table::new(&vrelocs);
            vtable.align = 8;
            let mut bss = pack::tests::data_record(d(31), DataKind::Bss, &[]);
            bss.align = 8;
            let mut tls = pack::tests::data_record(d(32), DataKind::Tls, &[7; 8]);
            tls.align = 8;
            let records = [Record::Fn(first), Record::Fn(last), Record::Data(vtable), Record::Data(bss), Record::Data(tls)];
            fx.append(&records, &[a.clone(), b.clone()]);
            for (i, f) in [first, last].iter().enumerate() {
                bindings[i].selected = Some(fx.model.functions[&(f.fn_code_key, f.cert_digest)].selection());
            }
            for p in [a, b] { bindings.push(dictionary_row(dictionary::CERT, p.digest(), &p.encode())); }
            for key in [d(31), d(50), d(52)] { bindings.push(dictionary_row(dictionary::DEF, key, &[1, key.0[0]])); }
            for (r, owner) in [(vtable, data::Owner::Named), (bss, data::Owner::Static), (tls, data::Owner::ThreadLocal)] {
                let v = r.kind == DataKind::Vtable;
                let meta = DataMeta { data_id: r.data_id, owner, layout: d(44), name: v.then(|| "vtable:T#00000001:D".into()),
                    provenance: data::Provenance::Words, initialized: vec![0..r.size],
                    vtable: v.then(|| data::Vtable { concrete: d(45), dyn_type: d(46), made: d(25), makers: vec![arena.sym(main)] }) };
                let mut bytes = r.digest(&pack::WireSha).unwrap().0.to_vec();
                meta.encode(&mut bytes).unwrap();
                bindings.push(dictionary_row(dictionary::DATA, r.data_id, &bytes));
            }
            #[cfg(target_arch = "aarch64")]
            let native = if x64::TLS_BYTE_OFFSET { KeyShape::Arm64Signed } else { KeyShape::Arm64Scaled };
            #[cfg(not(target_arch = "aarch64"))]
            let native = KeyShape::X64Disp;
            let key = if x64::TLS_TWO_LOAD { KeyShape::TwoLoad } else { native };
            for (key, desc) in [(20, Desc::Thunk(fx.alias)), (21, Desc::Data(d(30))), (22, Desc::Static(d(31))),
                (23, Desc::ThreadLocal(data::Tls { def: d(50), order: 0, initializer: d(32), size: 8, align: 8,
                    first_use: Some(8), form: TlsForm::Block, key, slow: d(51) })),
                (24, Desc::Foreign(data::Import { name: "foreign".into(), kind: data::ImportKind::Function,
                    abi: d(53), def: d(52), policy: data::ImportPolicy::Required })), (25, Desc::Made(d(30)))] {
                let mut bytes = Vec::new();
                desc.encode(&mut bytes).unwrap();
                bindings.push(dictionary_row(dictionary::SYMBOL, d(key), &bytes));
            }
            for app in [1, 2] {
                let recipe = pack::RecipeSpec { seal: seal(app), entry: 0, main: 0, lang_item: Some(1),
                    startup: vec![2, 0], ctors: vec![1], cold: vec![], order: vec![2, 0, 1],
                    data: vec![d(32)], statics: vec![d(31)], vtables: vec![d(30)] };
                fx.model.apps.insert(recipe.seal.key, pack::AppModel { recipe, bindings: bindings.clone() });
            }
            // App 3 starts from main alone: main reaches called through the alias, and called (its
            // own body here, which reads the private static) reaches leafy, a stamped body naming
            // itself. Both bodies are cold and live in packs of their own.
            let mut middle = leaf(&code[..32], &unwind, &c, TierRank::O1);
            middle.fn_code_key = family(5);
            middle.text_len = 8;
            let (msyms, mrelocs) = ([d(22), arena.sym(leafy)], [word(16, RelocRole::Call, 1), word(24, RelocRole::Sym, 0)]);
            middle.syms = Table::new(&msyms);
            middle.relocs = Table::new(&mrelocs);
            middle.object_id = middle.digest(&pack::WireSha).unwrap();
            fx.append(&[Record::Fn(middle)], std::slice::from_ref(&c));
            let middle = fx.model.functions[&(family(5), c.digest())];
            let mut name = Vec::new();
            FnName("cold::leafy").encode(&mut name).unwrap();
            let diag = [DiagEntry { kind: DiagKind::FnName, bytes: &name }];
            let mut body = leaf(&LEAF, &unwind, &l, TierRank::O1);
            body.fn_code_key = family(6);
            body.diag = DiagTail::new(&diag);
            let named = fx.append_stamped(body, None, &l);
            fx.cold_pack = middle.locator.pack_id;
            let mut cold = bindings.clone();
            for (at, r, f) in [(1, called, middle), (3, leafy, named)] {
                let mut bytes = Vec::new();
                arena.identity(d(1), r, &mut Vec::new()).encode(&mut bytes).unwrap();
                let mut row = pack::BindingModel::new(bytes, f.fn_code_key, LoweringMode::Normal, None).unwrap();
                row.selected = Some(f.selection());
                if at == 1 { cold[1] = row; } else { cold.insert(at, row); }
            }
            for p in [&c, &l] { cold.push(dictionary_row(dictionary::CERT, p.digest(), &p.encode())); }
            let recipe = pack::RecipeSpec { seal: seal(3), entry: 0, main: 0, lang_item: None, startup: vec![0],
                ctors: vec![], cold: vec![1, 3], order: vec![0, 1, 3], data: vec![d(32)], statics: vec![d(31)], vtables: vec![d(30)] };
            fx.model.apps.insert(recipe.seal.key, pack::AppModel { recipe, bindings: cold });
            fx.publish(1);
            fx
        }

        /// Packs `body` as a stamped (schema 2) record in a pack of its own, under `epoch` (None:
        /// this receiver's), and indexes it.
        fn append_stamped(&mut self, body: FnRecord<'_>, epoch: Option<Id>, proof: &cert::Cert) -> FunctionEntry {
            let mut stamp = pack::body_feature_stamp(ARCH, 0).unwrap();
            if let Some(e) = epoch { stamp.feature_epoch = e; }
            let mut rec = StampedFnRecord { body, stamp };
            rec.body.object_id = rec.digest(&pack::WireSha).unwrap();
            let mut builder = relax_pool_wire::frame::PackBuilder::new(500).unwrap();
            let row = builder.push_stamped(&rec).unwrap();
            let bytes = builder.finish(&pack::WireSha).unwrap();
            let pack_id = self.ids.next();
            self.model.packs.insert(pack_id, PackEntry { pack_id, file_len: bytes.len() as u64,
                sha256: pack::digest(&bytes), pack_flags: 0 });
            self.reader.pool.lock().files.insert(PoolFile { kind: PoolFileKind::Pack, id: pack_id }, MemFile::Bytes(Arc::new(bytes)));
            let locator = FrameLocator { pack_id, frame_id: 0, raw_offset: row.stream_off, raw_len: row.len };
            let f = FunctionEntry { fn_code_key: rec.body.fn_code_key, cert_digest: rec.body.cert_digest,
                object_id: rec.body.object_id, verdict: rec.body.verdict, locator, cert_locator: None,
                dep_summary_digest: proof.summary_digest() };
            self.model.functions.insert((f.fn_code_key, f.cert_digest), f);
            f
        }

        fn append(&mut self, records: &[Record<'_>], proofs: &[cert::Cert]) {
            let goals = pack::PackGoals { frame_raw: 500, ..Default::default() };
            let (packs, locations) = pack::build_packs(records, &goals, &self.ids).unwrap();
            for p in packs {
                self.model.packs.insert(p.entry.pack_id, p.entry);
                self.reader.pool.lock().files.insert(PoolFile { kind: PoolFileKind::Pack, id: p.entry.pack_id },
                    MemFile::Bytes(Arc::new(p.bytes)));
            }
            for (i, record) in records.iter().enumerate() {
                let locator = locations[&record.id()];
                match record {
                    Record::Fn(f) => {
                        let row = FunctionEntry { fn_code_key: f.fn_code_key, cert_digest: f.cert_digest,
                            object_id: f.object_id, verdict: f.verdict, locator, cert_locator: None,
                            dep_summary_digest: proofs[i].summary_digest() };
                        self.model.functions.insert((row.fn_code_key, row.cert_digest), row);
                    }
                    Record::Data(r) => {
                        let kind = pack::index_data_kind(r.kind, r.data_id == d(31)).unwrap();
                        self.model.data.insert(r.data_id, index::DataEntry { data_id: r.data_id, locator,
                            size: r.size, align: u64::from(r.align), kind });
                    }
                }
            }
        }

        fn publish(&self, generation: u64) {
            let bytes = self.model.encode(generation).unwrap();
            let index_id = self.ids.next();
            let tuple = GenTuple { generation, index_id, root_len: bytes.len() as u64, root_sha256: pack::digest(&bytes) };
            let selector = SelectorV2::new(tuple, None).unwrap();
            let mut state = self.reader.pool.lock();
            state.files.insert(PoolFile { kind: PoolFileKind::Index, id: index_id }, MemFile::Bytes(Arc::new(bytes)));
            state.selector = Some(SelectorV2::decode(&selector.encode().unwrap()).unwrap());
        }

        fn run(&self, workers: usize, app: u32, cancel_at_release: bool) -> Result<PoolLinkOutcome> {
            let facts = Facts { pgo: app == 1, cancel_at_release, stop: AtomicBool::new(false) };
            let source = SourceFence { sequence: 1, seal: seal(app).source_seal };
            let req = PoolLinkRequest { session: &self.session, seal: seal(app), source,
                current: Arc::new(RwLock::new(source)),
                dispatch_abi: d(3), routes_allocator: false, host: &self.host, facts: &facts,
                callbacks: &[self.alias], workers, cancel: &facts.stop, slabs: None };
            assert!(pool_startup(PoolBackendMode::LegacyV1, &self.reader, &req)?.is_none());
            pool_startup(PoolBackendMode::PoolV2, &self.reader, &req).map(Option::unwrap)
        }

        fn hold(&self) -> PoolGenerationLease<MemPool> {
            PoolGenerationLease::pin(Arc::new(self.reader.pool.clone())).unwrap().unwrap()
        }

        /// The whole launch of `app` (`startup::pool_launch`) on `lease`, from its compulsory roots
        /// alone.
        fn launch(&self, lease: &PoolGenerationLease<MemPool>, app: u32) -> Result<PoolLinkOutcome> {
            let facts = Arc::new(Facts { pgo: true, cancel_at_release: false, stop: AtomicBool::new(false) });
            let source = SourceFence { sequence: 1, seal: seal(app).source_seal };
            let req = PoolLinkRequest { session: &self.session, seal: seal(app), source,
                current: Arc::new(RwLock::new(source)), dispatch_abi: d(3), routes_allocator: false, host: &self.host,
                facts: &*facts, callbacks: &[], workers: 2, cancel: &facts.stop, slabs: None };
            pool_launch(lease, &req, PoolDemandRequest { facts: facts.clone(), abi_flags: 0,
                reach: pool_demand::ClosedReach::default(), cancel: Arc::default() })
        }
    }

    /// Enters the launch's main as the domain does. A cold miss fails the run instead of waiting
    /// for a frontend that never comes.
    fn enter(out: &mut PoolLinkOutcome) -> u64 {
        let u = &mut *out.unit;
        let gate = Arc::downgrade(&u.hydrate);
        u.hydrate.set_on_urgent(Box::new(move || gate.upgrade().unwrap().mark_failed("unexpected miss".into())));
        let entry = u.entry(out.main);
        // SAFETY: main tail-calls a chain of zero-argument bodies ending in a leaf returning u64.
        // call_jit reports recovery status; the value comes through the host ABI.
        unsafe { call_jit(u, entry, 0) }.unwrap_or_else(|e| panic!("{}", e.message));
        let f: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(entry as usize) };
        unsafe { f() }
    }

    /// The word a live body holds at `at`.
    fn word_at(at: u64) -> u64 {
        // SAFETY: callers read inside code and images their live Unit owns.
        unsafe { (at as *const u64).read_unaligned() }
    }

    #[test]
    fn pooled_relocation_roles_are_reset_after_bad_and_shorter_records() {
        let mut uses = FunctionUse::roles(&[word(0, RelocRole::Sym, 1)], 2).unwrap();
        assert_eq!(uses[1].0, FunctionUse::POINTER);
        let bad = [word(0, RelocRole::Body, 0), word(8, RelocRole::Sym, 1)];
        assert!(FunctionUse::roles_into(&bad, 1, &mut uses).is_err());
        FunctionUse::roles_into(&[word(0, RelocRole::Call, 0)], 2, &mut uses).unwrap();
        assert_eq!([uses[0].0, uses[1].0], [FunctionUse::DISPATCH, 0]);
    }

    #[test]
    fn a_named_thunk_symbol_needs_a_checked_callable_pointer_and_proof() {
        isolated_test!(a_named_thunk_symbol_needs_a_checked_callable_pointer_and_proof);
        let mut fx = Fixture::new(false);
        let desc = Desc::Thunk(fx.alias);
        let key = crate::cache::pool_capture::sym_desc_id(&desc).unwrap();
        let mut reads = cert::CertBuilder::new();
        reads.read(cert::ReadKind::OwnLowering, cert::Subject::SelfRef, d(16), cert::Fact::Digest(d(16)));
        reads.read(cert::ReadKind::AddressTaken, cert::Subject::Code(fx.alias), Id::ZERO, cert::Fact::Bool(true));
        let proof = reads.seal(None).unwrap();
        let code = [LEAF, [0; 8], [0; 8]].concat();
        let unwind = trailer();
        let locals = [key];
        let relocs = [word(8, RelocRole::Sym, 0), word(16, RelocRole::Sym, 0)];
        let mut body = leaf(&code, &unwind, &proof, TierRank::O1);
        body.fn_code_key = family(6);
        body.text_len = 8;
        body.syms = Table::new(&locals);
        body.relocs = Table::new(&relocs);
        fx.model.functions.remove(&(family(6), fx.leafy_cert.digest()));
        let entry = fx.append_stamped(body, None, &proof);
        let mut bytes = Vec::new();
        desc.encode(&mut bytes).unwrap();
        let app = fx.model.apps.get_mut(&seal(3).key).unwrap();
        app.bindings[3].selected = Some(entry.selection());
        app.bindings.push(dictionary_row(dictionary::SYMBOL, key, &bytes));
        app.bindings.push(dictionary_row(dictionary::CERT, proof.digest(), &proof.encode()));
        fx.publish(2);
        let lease = fx.hold();
        let mut out = fx.launch(&lease, 3).unwrap();
        out.unit.retired = true;
        assert_eq!(enter(&mut out), 42);
        let b = out.unit.hydrate.pool_bridge().unwrap();
        let id = b.slot(fx.alias).unwrap();
        let callable = out.unit.slots.callable(id);
        let installed = b.installed(b.slot(fx.leafy).unwrap()).unwrap();
        assert_eq!([word_at(installed.code + 8), word_at(installed.code + 16)], [callable; 2]);
        assert!(installed.object.links.taken.contains(&id));
        let bind = |key, proof, second| {
            let mut object = Object::new(entry, proof, 0, Links::default()).unwrap();
            let relocs = [relocs[0], second];
            let mut r = body;
            r.relocs = Table::new(&relocs);
            let (_, uses) = FunctionUse::collect(&r).unwrap();
            uses[0].bind(&mut object, key, fx.alias, id, &out.unit.slots, callable)
        };
        assert!(bind(fx.alias, proof.clone(), relocs[1]).is_err());
        assert!(bind(d(99), proof.clone(), relocs[1]).is_err());
        assert!(bind(key, fx.leafy_cert.clone(), relocs[1]).is_err());
        assert!(bind(key, proof.clone(), WireReloc { addend: 1, ..relocs[1] }).is_err());
        assert!(bind(key, proof, word(16, RelocRole::Call, 0)).is_err());
    }

    #[test]
    fn cold_only_runtime_and_provided_calls_need_no_frontend() {
        isolated_test!(cold_only_runtime_and_provided_calls_need_no_frontend);
        extern "C" fn provided() -> u64 { 37 }
        let code = [TAIL, [0; 8], [0; 8]].concat();
        let unwind = trailer();
        let relocs = [word(16, RelocRole::Sym, 0)];
        for (desc, expected) in [
            (Desc::Rt { entry: "panicking".into(), abi: d(54) }, 0),
            (Desc::Provided { binding: d(55), name: "shim:answer".into() }, 37),
        ] {
            let mut fx = Fixture::new(false);
            let proof = fx.leafy_cert.clone();
            let syms = [crate::cache::pool_capture::sym_desc_id(&desc).unwrap()];
            let mut body = leaf(&code, &unwind, &proof, TierRank::O1);
            body.fn_code_key = family(6);
            body.text_len = 8;
            body.syms = Table::new(&syms);
            body.relocs = Table::new(&relocs);
            let selected = fx.append_stamped(body, None, &proof).selection();
            let mut bytes = Vec::new();
            desc.encode(&mut bytes).unwrap();
            let app = fx.model.apps.get_mut(&seal(3).key).unwrap();
            app.bindings[3].selected = Some(selected);
            app.bindings.push(dictionary_row(dictionary::SYMBOL, syms[0], &bytes));
            fx.publish(2);
            let lease = fx.hold();
            assert!(matches!(fx.launch(&lease, 3), Err(Error::Invalid(_))), "missing host ABI");
            fx.host.runtime_abi.insert("panicking".into(), d(54));
            fx.host.provided.insert(d(55), ("shim:answer".into(), provided as *const () as usize as u64));
            let before = jit_obs().snapshot().counters;
            let mut out = fx.launch(&lease, 3).unwrap();
            out.unit.retired = true;
            let b = out.unit.hydrate.pool_bridge().unwrap();
            assert!(b.installed(b.slot(fx.leafy).unwrap()).is_none());
            assert_eq!(enter(&mut out), expected);
            let after = jit_obs().snapshot().counters;
            assert_eq!(after.frontend_requests, before.frontend_requests);
            assert_eq!(after.direct_installs, before.direct_installs + 2);
        }
    }

    /// Startup links main alone (Set 1) and provisions every place a cold body can name (Set 2).
    /// The cold chain main -> alias -> called -> leafy, its private static and the made vtable's
    /// entry then run on cold demand alone: no frontend, one generation hold.
    #[test]
    fn three_set_launch_runs_cold_chains_without_the_frontend() {
        isolated_test!(three_set_launch_runs_cold_chains_without_the_frontend);
        let fx = Fixture::new(false);
        let lease = fx.hold();
        let before = jit_obs().snapshot().counters;
        let mut out = fx.launch(&lease, 3).unwrap();
        out.unit.retired = true;
        assert_eq!(fx.reader.pool.lock().leases.len(), 1, "link and cold demand share the launch's hold");
        let gate = out.unit.hydrate.clone();
        let b = gate.pool_bridge().unwrap();
        let (alias, called, leafy) = (b.slot(fx.alias).unwrap(), b.slot(fx.called).unwrap(), b.slot(fx.leafy).unwrap());
        assert!(out.lang.is_none() && out.ctors.is_empty() && out.callbacks.is_empty());
        assert!(b.installed(out.main).is_some());
        let main_len = u64::from(out.unit.fns[out.main as usize].code_len);
        assert!(main_len > 0);
        assert_eq!(out.unit.first_code.load(Ordering::Relaxed), main_len);
        for id in [alias, called, leafy] { assert!(b.installed(id).is_none(), "slot {id} starts cold"); }
        assert_eq!(enter(&mut out), 42);
        let u = &*out.unit;
        for id in [called, leafy] {
            let at = u.fns[id as usize].code;
            assert_eq!(b.installed(id).map(|hit| hit.code), Some(at));
            assert!(u.owns_code(at), "the watchdog and the sampler see slot {id}");
            assert!(u.code.read().unwrap().unwind_at(at).is_some());
            assert_eq!(u.find_fn(at), Some(id));
        }
        let physical = [out.main, called, leafy].map(|id| u64::from(u.fns[id as usize].code_len));
        assert_eq!(u.first_code.load(Ordering::Relaxed), physical.into_iter().sum::<u64>());
        let main = u.fns[out.main as usize].code;
        assert_eq!(word_at(u.fns[called as usize].code + 24), word_at(main + 32), "the cold body reads the caller's private static");
        let vt = b.boot.storage.images.as_ref().unwrap().image(0, d(30)).unwrap().address;
        assert_eq!(b.installed(out.main).unwrap().object.links.makes, [vt]);
        assert_eq!(word_at(vt + 24), u.entry(alias));
        // SAFETY: the vtable's method is the alias's thunk, now dispatching to installed code.
        let method: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(word_at(vt + 24) as usize) };
        assert_eq!(unsafe { method() }, 42);
        assert_eq!(pool_demand::slot_diag_name(&u.hydrate, leafy).as_deref(), Some("cold::leafy"));
        assert!(!u.hydrate.is_urgent() && u.fn_map.snapshot().is_empty());
        let after = jit_obs().snapshot();
        assert_eq!(after.boot_path, Some(BootPath::PoolV2));
        assert!(after.counters.direct_installs >= before.direct_installs + 2);
        assert_eq!(after.counters.frontend_requests, before.frontend_requests);
        assert_eq!(after.counters.genuine_misses, before.genuine_misses);
        drop(out);
        drop(gate);
        drop(lease);
        assert!(fx.reader.pool.lock().leases.is_empty());
    }

    /// Constructors run as often as the recipe lists them. A launch that fails after its link (on
    /// cold demand's pack) gives back its thread-local places and its code. A restart after
    /// `reset_statics` launches and runs as the first run did.
    #[test]
    fn launches_keep_ctor_multiplicity_roll_back_and_restart_alike() {
        isolated_test!(launches_keep_ctor_multiplicity_roll_back_and_restart_alike);
        let tls_use = |fx: &Fixture| os::tls::TlsArena::new(&TLS_NEXT, &fx.host.returned_tls, TLS_FIRST_FREE, TLS_CAP as u32).in_use();
        let mut fx = Fixture::new(false);
        fx.model.apps.get_mut(&seal(1).key).unwrap().recipe.ctors = vec![1, 1];
        fx.publish(2);
        let mut out = fx.run(2, 1, false).unwrap();
        out.unit.retired = true;
        assert_eq!(out.ctors, [1, 1]);
        drop(out);
        let before = tls_use(&fx);
        let lease = fx.hold();
        let file = PoolFile { kind: PoolFileKind::Pack, id: fx.cold_pack };
        let whole = {
            let mut state = fx.reader.pool.lock();
            let MemFile::Bytes(raw) = state.files.get_mut(&file).unwrap() else { unreachable!() };
            let whole = raw.clone();
            *raw = Arc::new(whole[..whole.len() - 1].to_vec());
            whole
        };
        assert!(matches!(fx.launch(&lease, 3), Err(Error::CorruptFrame)));
        assert_eq!(tls_use(&fx), before);
        let at = LAST_CODE.swap(0, Ordering::AcqRel);
        assert_ne!(at, 0);
        // SAFETY: sync checks registration without reading or writing code.
        assert_eq!(unsafe { os::mem::try_sync_icache(at, 1) }, Err(os::mem::CodeMemError::InvalidRange));
        fx.reader.pool.lock().files.insert(file, MemFile::Bytes(whole));
        let mut runs = Vec::new();
        for _ in 0..2 {
            let installs = jit_obs().snapshot().counters.direct_installs;
            let mut out = fx.launch(&lease, 3).unwrap();
            out.unit.retired = true;
            assert_eq!(enter(&mut out), 42);
            let b = out.unit.hydrate.pool_bridge().unwrap();
            let slots = [fx.alias, fx.called, fx.leafy].map(|s| b.slot(s).unwrap());
            let main = out.unit.fns[out.main as usize].code;
            let words: Vec<_> = (16..40).step_by(8).map(|off| word_at(main + off) != 0).collect();
            runs.push((slots, words, pool_demand::slot_diag_name(&out.unit.hydrate, slots[2]).map(|s| s.to_string()),
                jit_obs().snapshot().counters.direct_installs - installs));
            drop(out);
            pool_demand::reset_statics();
        }
        assert_eq!(runs[0], runs[1]);
        drop(lease);
        assert!(fx.reader.pool.lock().leases.is_empty());
    }

    /// A stamped body names its code alike whether startup links it or cold demand does. One
    /// stamped under another feature epoch misses on either path, and fails a launch whose
    /// compulsory root it is.
    #[test]
    fn stamped_bodies_name_alike_and_stale_epochs_miss() {
        isolated_test!(stamped_bodies_name_alike_and_stale_epochs_miss);
        fn app(fx: &mut Fixture) -> &mut pack::AppModel { fx.model.apps.get_mut(&seal(3).key).unwrap() }
        let mut fx = Fixture::new(false);
        let mut lease = fx.hold();
        let launch = |fx: &Fixture, lease: &PoolGenerationLease<MemPool>| {
            let mut out = fx.launch(lease, 3).unwrap();
            out.unit.retired = true;
            let leafy = out.unit.hydrate.pool_bridge().unwrap().slot(fx.leafy).unwrap();
            (out, leafy)
        };
        let (mut out, leafy) = launch(&fx, &lease);
        let name_ptr = out.unit.fns[leafy as usize].name().as_ptr();
        assert_ne!(out.unit.fns[leafy as usize].name().to_string(), "cold::leafy");
        assert_eq!(pool_demand::slot_diag_name(&out.unit.hydrate, leafy), None);
        assert_eq!(enter(&mut out), 42);
        assert_eq!(out.unit.fns[leafy as usize].name().as_ptr(), name_ptr, "live Unit::fns[id].name() must remain immutable across cold demand");
        let demanded = pool_demand::slot_diag_name(&out.unit.hydrate, leafy).expect("cold DiagTail FnName").to_string();
        assert_eq!(demanded, "cold::leafy");
        drop(out);
        let recipe = &mut app(&mut fx).recipe;
        (recipe.startup, recipe.cold) = (vec![0, 3], vec![1]);
        fx.publish(2);
        lease = fx.hold();
        let (out, leafy) = launch(&fx, &lease);
        assert!(out.unit.hydrate.pool_bridge().unwrap().installed(leafy).is_some(), "Set 3 links it before entry");
        assert_eq!(out.unit.fns[leafy as usize].name().to_string(), demanded);
        drop(out);
        let unwind = trailer();
        let cert = fx.leafy_cert.clone();
        let mut body = leaf(&LEAF, &unwind, &cert, TierRank::O1);
        body.fn_code_key = family(6);
        let stale = fx.append_stamped(body, Some(d(99)), &cert);
        app(&mut fx).bindings[3].selected = Some(stale.selection());
        fx.publish(3);
        lease = fx.hold();
        let rejected = |s: &ObsSnapshot| s.rejections.iter().find(|r| r.0 == RejectionReason::StaleEpoch).map_or(0, |r| r.1);
        let before = jit_obs().snapshot();
        let (mut out, leafy) = launch(&fx, &lease);
        assert!(out.unit.hydrate.pool_bridge().unwrap().installed(leafy).is_none(), "a stale startup body stays cold");
        assert_eq!(rejected(&jit_obs().snapshot()), rejected(&before) + 1);
        // SAFETY: the Unit is live, and demand neither waits nor runs code.
        assert_eq!(unsafe { pool_demand::demand(&mut *out.unit, leafy) }, None);
        assert_eq!(jit_obs().snapshot().counters.genuine_misses, before.counters.genuine_misses + 1);
        drop(out);
        let recipe = &mut app(&mut fx).recipe;
        (recipe.entry, recipe.main) = (3, 3);
        fx.publish(4);
        lease = fx.hold();
        assert!(matches!(fx.launch(&lease, 3), Err(Error::MissingCompulsoryObject(id)) if id == fx.leafy));
        drop(lease);
        assert!(fx.reader.pool.lock().leases.is_empty());
    }

    #[test]
    fn one_and_many_workers_execute_identical_roots_and_relocations() {
        isolated_test!(one_and_many_workers_execute_identical_roots_and_relocations);
        let fx = Fixture::new(false);
        let mut reference = None;
        for workers in [1, 4] {
            let mut out = fx.run(workers, 1, false).unwrap();
            let u = &mut out.unit;
            u.retired = true;
            assert!(u.immutable_dispatch());
            assert_eq!((out.entry, out.main, out.lang), (0, 0, Some(1)));
            assert_eq!(out.ctors, [1]);
            assert_eq!(out.callbacks, [2]);
            assert_eq!(u.start_order, [2, 0, 1]);
            assert_eq!(u.observed_startup_len, 2);
            assert!(!u.fns[1].is_ran_before(Ordering::Acquire));
            let b = u.hydrate.pool_bridge().unwrap();
            assert_eq!(b.slot(fx.alias), Some(2));
            assert_eq!(u.fns[2].alias_of(), Some(1));
            assert_eq!(b.installed(2).unwrap().code, u.fns[1].code);
            assert!(out.frames > 1 && out.frames < 5);
            assert_eq!(fx.reader.reads.lock().unwrap().len(), out.frames + 2);
            let pack_id = *fx.model.packs.keys().next().unwrap();
            {
                let state = fx.reader.pool.lock();
                let MemFile::Bytes(raw) = &state.files[&PoolFile { kind: PoolFileKind::Pack, id: pack_id }] else { unreachable!() };
                let (_, t) = relax_pool_wire::frame::check_pack(raw, &pack::WireSha).unwrap();
                assert!(t.frames().any(|f| f.encoding == SectionEncoding::Lz4Block));
            }
            let at = u.fns[0].code;
            let callee = u.fns[1].code;
            let images = b.boot.storage.images.as_ref().unwrap();
            let vt = images.image(0, d(30)).unwrap().address;
            assert_eq!(b.installed(0).unwrap().object.links.makes, [vt]);
            let bss = images.image(0, d(31)).unwrap().address;
            let static_id = b.boot.storage.statics.iter().find(|s| s.address == bss).unwrap().unbound;
            assert_eq!(u.syms.initial_meta(static_id), syms::INITIAL_ALL_ZERO | syms::INITIAL_NO_DOMAIN_PTR);
            let tls = &b.boot.storage.tls[&d(50)];
            assert_eq!(tls.init, Some(8));
            // SAFETY: all these extents are live, resident and owned by u.
            let mut bytes = unsafe { std::slice::from_raw_parts(at as *const u8, 64) }.to_vec();
            assert_eq!(unsafe { std::slice::from_raw_parts(bss as *const u8, 64) }, &[0; 64]);
            assert_eq!(unsafe { *((vt + 24) as *const u64) }, u.entry(2));
            assert_eq!(images.image(0, d(32)).unwrap().bytes, [7; 8]);
            // Compare each patched word to its actual destination, then
            // rebase to logical ordinals for byte parity across ASLR mappings.
            for (i, expected) in [u.slots.thunk(2), vt, bss - u.syms.dom0(), tls.value,
                trailer as *const () as usize as u64, u.slots.body(2)].into_iter().enumerate() {
                let pos = 16 + i * 8;
                assert_eq!(bytes[pos..pos + 8], expected.to_le_bytes());
                bytes[pos..pos + 8].copy_from_slice(&(i as u64).to_le_bytes());
            }
            let tables = u.code.read().unwrap();
            assert_eq!(tables.refs_at(at).unwrap().slots(), [2]);
            assert_eq!(tables.inlined_at(at).unwrap().len(), 1);
            assert!(tables.unwind_at(at).is_some() && tables.unwind_at(callee + 8).is_some());
            drop(tables);
            for slot in out.ctors.iter().copied().chain([out.main]).chain(out.lang).chain(out.callbacks.iter().copied()) {
                // SAFETY: the fixture emits only the zero-argument leaf and
                // its tail caller, both returning 42 in the host ABI.
                let f: unsafe extern "C" fn() -> u64 = unsafe { std::mem::transmute(u.entry(slot) as usize) };
                assert_eq!(unsafe { f() }, 42);
            }
            let actual = (callee - at, bytes, out.frames);
            if let Some(prev) = reference.replace(actual.clone()) { assert_eq!(prev, actual); }
        }
        assert!(fx.reader.pool.lock().leases.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn a_mapped_image_registers_its_read_only_data_by_address() {
        isolated_test!(a_mapped_image_registers_its_read_only_data_by_address);
        // This unit has no core: what unsizing to a trait object asks of it.
        let src = r#"#![no_std]
            #[lang = "sized"] trait Sized: MetaSized {}
            #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
            #[lang = "pointee_sized"] trait PointeeSized {}
            #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
            #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
            impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
            #[lang = "coerce_unsized"] trait CoerceUnsized<T: PointeeSized> {}
            impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}
            pub trait Shape { fn area(&self) -> u64; }
            pub struct Square(u64);
            pub struct Strip(u64);
            impl Shape for Square { fn area(&self) -> u64 { self.0 * self.0 } }
            impl Shape for Strip { fn area(&self) -> u64 { self.0 } }
            #[inline(never)] pub fn area(shape: &dyn Shape) -> u64 { shape.area() }
            pub extern "C" fn main() -> u64 { area(&Strip(3)) + area(&Square(4)) }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |out, _| {
            let (u, bridge) = (&out.unit, out.unit.hydrate.pool_bridge().unwrap());
            let placed = &bridge.boot.storage.ro_addrs;
            assert!(placed.len() >= 2, "both vtables: {placed:x?}");
            assert!(placed.windows(2).all(|w| w[0] < w[1]), "{placed:x?}");
            for &at in placed {
                assert_eq!(u.syms.object_of(at).map(|o| (o.0, o.3)), Some((at, false)));
                assert_eq!(u.syms.data_at(at).map(|s| u.syms.addr(s)), Some(at));
            }
        });
    }

    #[test]
    fn literal_before_preallocated_vtable_keeps_both_relocation_tables() {
        isolated_test!(literal_before_preallocated_vtable_keeps_both_relocation_tables);
        let mut fx = Fixture::new(false);
        let mut literal = pack::tests::data_record(d(29), DataKind::Rodata, &[7; 64]);
        literal.align = 64;
        fx.append(&[Record::Data(literal)], &[]);
        let meta = DataMeta { data_id: literal.data_id, owner: data::Owner::Content, layout: d(44), name: None,
            provenance: data::Provenance::Bytes, initialized: vec![0..literal.size], vtable: None };
        let mut bytes = literal.digest(&pack::WireSha).unwrap().0.to_vec();
        meta.encode(&mut bytes).unwrap();
        let app = fx.model.apps.get_mut(&seal(1).key).unwrap();
        app.recipe.data.insert(0, literal.data_id);
        app.bindings.push(dictionary_row(dictionary::DATA, literal.data_id, &bytes));
        fx.publish(2);
        let mut out = fx.run(2, 1, false).unwrap();
        let u = &mut out.unit;
        u.retired = true;
        let images = u.hydrate.pool_bridge().unwrap().boot.storage.images.as_ref().unwrap();
        let row = images.image(0, literal.data_id).unwrap();
        assert_eq!(row.bytes, literal.init);
        assert_eq!(row.address % 64, 0);
        assert_eq!(u.syms.object_of(row.address), Some((row.address, literal.size, 64, false)));
        assert_eq!(u.syms.object_of(row.address + literal.size), None);
        // SAFETY: this live Unit owns the checked literal extent above.
        assert_eq!(unsafe { std::slice::from_raw_parts(row.address as *const u8, literal.init.len()) }, literal.init);
        assert!(matches!(u.syms.kind_at(row.address), syms::DataKind::Relocs(p) if p.is_empty()));
        let vt = images.image(0, d(30)).unwrap().address;
        assert_eq!(syms::vtable_word_thunk(u, vt, 3), Some(2));
    }

    /// A launch reads no pack up front. Each is checked on its first read against the head, length
    /// and directory checksum the authenticated launch names, before any frame of it is decoded.
    #[test]
    fn a_pack_opened_on_first_read_must_match_its_launch_proof() {
        struct Mapped(Vec<u8>);
        impl AsRef<[u8]> for Mapped {
            fn as_ref(&self) -> &[u8] { &self.0 }
        }
        impl relax_pool_wire::MappedBytes for Mapped {}
        let mapper = |bytes: Vec<u8>| -> Arc<dyn relax_pool_wire::MappedBytes> { Arc::new(Mapped(bytes)) };
        let unwind = trailer();
        let cert = proof(10, None);
        let bodies: Vec<_> = (0..12u8).map(|i| {
            let mut code = LEAF.to_vec();
            code.extend_from_slice(&[i; 8]);
            code
        }).collect();
        let records: Vec<_> = bodies.iter().map(|code| Record::Fn(leaf(code, &unwind, &cert, TierRank::O1))).collect();
        let goals = pack::PackGoals { frame_raw: 256, ..Default::default() };
        let (packs, locs) = pack::build_packs(&records, &goals, &pack::FileIds::seeded(1)).unwrap();
        let [built] = &packs[..] else { panic!("one pack") };
        let proof = built.block_entry().unwrap();
        let p = MappedPack::open(&mapper(built.bytes.clone()), &proof).unwrap();
        let mut frames = HashSet::new();
        for r in &records {
            let loc = locs[&r.id()];
            let last = p.directory.record_spans(r.id(), RecordKind::Fn, &loc).unwrap().last().unwrap().frame_id;
            assert!(last >= loc.frame_id);
            frames.extend(loc.frame_id..=last);
        }
        assert!(frames.len() > 1, "the records span several frames");
        for &n in &frames { p.decode(n).unwrap(); }
        // Another head, another length or a damaged directory: refused.
        let mut other = proof;
        other.head_sha256.0[0] ^= 1;
        assert!(matches!(MappedPack::open(&mapper(built.bytes.clone()), &other), Err(Error::CorruptFrame)));
        let mut short = proof;
        short.entry.file_len -= 1;
        assert!(matches!(MappedPack::open(&mapper(built.bytes.clone()), &short), Err(Error::CorruptFrame)));
        let (start, end) = PackLayout::parse(&built.bytes[..PackLayout::HEAD_LEN], proof.entry.file_len).unwrap().tables_range();
        assert!(start < end);
        let mut damaged = built.bytes.clone();
        damaged[(start + end) as usize / 2] ^= 1;
        assert!(MappedPack::open(&mapper(damaged), &proof).is_err());
    }

    #[test]
    fn frame_cache_keeps_the_recent_frames_within_its_bounds() {
        let cache = FrameCache::new();
        let pack = |n: u8| FileId16([n; 16]);
        let frame = |len: usize| Arc::new(vec![0u8; len]);
        let small = 64 << 10;
        for n in 0..FrameCache::FRAMES as u64 { cache.put((pack(1), n), &frame(small)); }
        // A hit renews a frame: the next insert evicts the oldest other one.
        assert!(cache.get((pack(1), 0)).is_some());
        cache.put((pack(2), 0), &frame(small));
        assert_eq!(cache.held(), (FrameCache::FRAMES, FrameCache::FRAMES * small));
        assert!(cache.get((pack(1), 1)).is_none(), "the least recently used frame went");
        assert!(cache.get((pack(1), 0)).is_some() && cache.get((pack(2), 0)).is_some());
        // Bytes bound it as well as frames. A frame near the budget is not kept.
        let big = FrameCache::BYTES / 4;
        for n in 0..8 { cache.put((pack(3), n), &frame(big)); }
        let (frames, bytes) = cache.held();
        assert!(bytes <= FrameCache::BYTES && frames <= FrameCache::FRAMES, "{frames} frames, {bytes} bytes");
        cache.put((pack(4), 0), &frame(big + 1));
        assert!(cache.get((pack(4), 0)).is_none());
        // Taking the startup image returns every frame and reports the hits. A few come back.
        assert_eq!(cache.release(), 3);
        assert_eq!(cache.held(), (0, 0));
        for n in 0..2 * FrameCache::SETTLED as u64 { cache.put((pack(5), n), &frame(small)); }
        assert_eq!(cache.held(), (FrameCache::SETTLED, FrameCache::SETTLED * small));
    }

    #[test]
    fn split_record_reassembles_across_frame_boundaries() {
        isolated_test!(split_record_reassembles_across_frame_boundaries);
        let mut fx = Fixture::new(false);
        // Force the large-record path with small physical frames.
        let mut tls = pack::tests::data_record(d(32), DataKind::Tls, &[7; 8]);
        tls.align = 8;
        let mut builder = relax_pool_wire::frame::PackBuilder::new(48).unwrap();
        builder.push(&Record::Data(tls)).unwrap();
        let bytes = builder.finish(&pack::WireSha).unwrap();
        let pack_id = fx.ids.next();
        fx.model.packs.insert(pack_id, PackEntry { pack_id, file_len: bytes.len() as u64,
            sha256: pack::digest(&bytes), pack_flags: 0 });
        fx.reader.pool.lock().files.insert(PoolFile { kind: PoolFileKind::Pack, id: pack_id }, MemFile::Bytes(Arc::new(bytes)));
        fx.model.data.get_mut(&d(32)).unwrap().locator = FrameLocator { pack_id, frame_id: 0, raw_offset: 0,
            raw_len: tls.encoded_len().unwrap() };
        fx.publish(2);
        for workers in [1, 4] {
            let mut out = fx.run(workers, 1, false).unwrap();
            out.unit.retired = true;
            let b = out.unit.hydrate.pool_bridge().unwrap();
            assert_eq!(b.boot.storage.images.as_ref().unwrap().image(0, d(32)).unwrap().bytes, [7; 8]);
            let reads = fx.reader.reads.lock().unwrap();
            assert_eq!(reads.iter().filter(|(p, _)| *p == pack_id).count() as u64, 2 + tls.encoded_len().unwrap().div_ceil(48));
        }
    }

    #[test]
    fn upgrades_re_elect_per_app_without_rewriting_startup() {
        isolated_test!(upgrades_re_elect_per_app_without_rewriting_startup);
        let mut fx = Fixture::new(false);
        let startup = fx.model.apps[&seal(1).key].recipe.clone();
        let launch = |fx: &Fixture, app, rank| {
            let mut out = fx.run(2, app, false).unwrap();
            out.unit.retired = true;
            assert_eq!(out.unit.pool_verdict(1).unwrap().rank, rank);
            assert_eq!(out.unit.fns[1].is_o3_baseline(Ordering::Acquire), rank == TierRank::O3Baseline);
            assert_eq!(out.unit.fns[1].is_o3(Ordering::Acquire), rank == TierRank::O3Pgo);
            assert_eq!(out.unit.pool_verdict(2), None);
            assert!(!out.unit.fns[1].is_ran_before(Ordering::Acquire));
            assert_eq!(out.unit.start_order, [2, 0, 1]);
        };
        launch(&fx, 1, TierRank::O1);
        for (generation, rank) in [(2, TierRank::O3Baseline), (3, TierRank::O3Pgo)] {
            let cert = proof(10 + generation, None);
            let unwind = trailer();
            let record = leaf(&LEAF, &unwind, &cert, rank);
            fx.append(&[Record::Fn(record)], std::slice::from_ref(&cert));
            for app in fx.model.apps.values_mut() {
                app.bindings.push(dictionary_row(dictionary::CERT, cert.digest(), &cert.encode()));
            }
            fx.publish(u64::from(generation));
            launch(&fx, 1, rank);
            assert_eq!(fx.model.apps[&seal(1).key].recipe, startup);
        }
        launch(&fx, 2, TierRank::O3Baseline);
    }

    #[test]
    fn failures_drop_the_private_launch_and_pin() {
        isolated_test!(failures_drop_the_private_launch_and_pin);
        let tls_use = |fx: &Fixture| os::tls::TlsArena::new(&TLS_NEXT, &fx.host.returned_tls, TLS_FIRST_FREE, TLS_CAP as u32).in_use();
        let bad = Fixture::new(true);
        let before = tls_use(&bad);
        assert!(matches!(bad.run(2, 1, false), Err(Error::Publish(PoolPublishError::Unwind { item: 1, .. }))));
        assert!(bad.reader.pool.lock().leases.is_empty());
        assert_eq!(tls_use(&bad), before);
        let mut fx = Fixture::new(false);
        let prepared = jit_obs().snapshot().counters.slots_prepared;
        for _ in 0..2 {
            assert!(matches!(fx.run(3, 1, true), Err(Error::Cancelled)));
            assert_eq!(jit_obs().snapshot().counters.slots_prepared, prepared);
            assert!(fx.reader.pool.lock().leases.is_empty());
            assert_eq!(tls_use(&fx), before);
            let at = LAST_CODE.swap(0, Ordering::AcqRel);
            assert_ne!(at, 0);
            // SAFETY: sync checks registration without reading or writing code.
            assert_eq!(unsafe { os::mem::try_sync_icache(at, 1) }, Err(os::mem::CodeMemError::InvalidRange));
        }
        let mut retry = fx.run(2, 1, false).unwrap();
        retry.unit.retired = true;
        drop(retry);
        let import = fx.host.imports.remove(&d(52)).unwrap();
        assert!(matches!(fx.run(2, 1, false), Err(Error::MissingImport(_))));
        fx.host.imports.insert(d(52), import);
        let bindings = &mut fx.model.apps.get_mut(&seal(1).key).unwrap().bindings;
        let i = bindings.iter().position(|b| {
            let row = index::Identity::decode(&b.identity).unwrap();
            row.tag == dictionary::DATA && row.namespace == d(31)
        }).unwrap();
        let meta = bindings.remove(i);
        fx.publish(2);
        assert!(matches!(fx.run(2, 1, false), Err(Error::MissingCompulsoryObject(id)) if id == d(31)));
        fx.model.apps.get_mut(&seal(1).key).unwrap().bindings.insert(i, meta);
        fx.publish(3);
        {
            let mut state = fx.reader.pool.lock();
            let file = PoolFile { kind: PoolFileKind::Pack, id: *fx.model.packs.keys().next().unwrap() };
            let MemFile::Bytes(raw) = state.files.get_mut(&file).unwrap() else { unreachable!() };
            *Arc::make_mut(raw).last_mut().unwrap() ^= 1;
        }
        assert!(matches!(fx.run(2, 1, false), Err(Error::CorruptFrame)));
        fx.model.functions.retain(|(k, _), _| *k != family(1));
        for app in fx.model.apps.values_mut() { app.bindings[1].selected = None; }
        fx.publish(4);
        assert!(matches!(fx.run(2, 1, false), Err(Error::MissingCompulsoryObject(_))));
        fx.model.apps.get_mut(&seal(1).key).unwrap().recipe.seal.abi = d(70);
        fx.publish(5);
        assert!(matches!(fx.run(2, 1, false), Err(Error::AppSealMismatch)));
        assert!(matches!(fx.run(2, 9, false), Err(Error::MissingCompulsoryObject(id)) if id == seal(9).key.app_id_digest), "an app no run has stored");
        assert!(fx.reader.pool.lock().leases.is_empty());
    }
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod image_tests {
    use super::*;
    use crate::cache::pool_publish;
    use crate::codegen_id::{self, TargetKeyOverride};
    use crate::jit::cache_target::{MakepadOsTarget, TargetFacts};
    use crate::jit::pool_demand::{prepare_prelink, PrelinkOrder};
    use relax_pool_wire::{image::{check_image, SliceSource}, NeverCancel};

    fn hydrate_graph(u: &mut Unit, dir: &std::path::Path) {
        let gate = u.hydrate.clone();
        let session = u.session.clone();
        gate.request(HydrateDemand::Host);
        let mut prog = crate::program::Program::new(&session);
        prog.load_crate("pool_graph", dir.join("graph.rs").to_str().unwrap(), 2021,
            crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let ids = pool_runtime::front_ids_for_program(&gate, &prog, crate::dirs::Anchors::current(&crate::std_dir())).unwrap();
        let stage = Unit::stage_pool_front(&gate, prog, tcx, 0, vec![], ids).unwrap();
        // SAFETY: the isolated test owns this Unit and all prelink workers have joined.
        unsafe { Unit::attach_pool_front(u, stage, |_| {}).unwrap(); }
        assert_eq!(gate.state(), HydrateState::Ready);
        assert!(gate.pool_bridge().unwrap().ready_arena().is_some());
    }

    #[test]
    fn desktop_target_pool_imports_structural_startup_symbols() {
        isolated_test!(desktop_target_pool_imports_structural_startup_symbols);
        use crate::jit::pool_demand::cohort;
        use crate::cache::pool_index::MappedAppPage;
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-desktop-cohort-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(never)] fn draw(x: u8) -> u8 { x ^ 42 }
            #[inline(never)] fn callback(x: u8) -> u8 { x ^ 17 }
            pub fn main() { let _v = draw(callback(12)); }"#);
        let keys = TargetKeyOverride::for_prewarm(&graph.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let seal = target.test_seal();
        assert_ne!(seal.key.profile_digest, pool_publish::release_profile());
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let names = pool.startup_names().unwrap();
        let draw = names.iter().find(|(name, _)| name.ends_with("draw")).unwrap().1;
        let callback = names.iter().find(|(name, _)| name.ends_with("callback")).unwrap().1;
        pool.set_startup_cohort(&[callback]).unwrap();
        let path = cohort::path(&dir, &seal.key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let previous = Id([7; 32]);
        std::fs::write(&path, cohort::encode(&previous, 100, &[(93, Id([8; 32])), (77, draw)])).unwrap();
        let symbols = cohort::load_symbols(&path);
        pool.set_startup_cohort(&[symbols[0], symbols[1], draw]).unwrap();
        let [required, id] = pool.recipe.startup[..] else { panic!("expected the callback and one surviving startup binding") };
        assert!(!pool.recipe.cold.contains(&id) && !pool.recipe.cold.contains(&required));
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        pool.publish(&publisher, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
        let pin = pool_runtime::PoolGenerationLease::pin(publisher).unwrap().unwrap();
        let entry = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
        let page = MappedAppPage::open(&pin, &entry, &NeverCancel).unwrap();
        assert_eq!(page.fast_cold_row(required as u32).unwrap().sym, callback);
        let row = page.fast_cold_row(id as u32).unwrap();
        assert_eq!(row.sym, draw);
        let placement = page.fast_startup_fns().unwrap().iter().map(|r| r.unwrap()).find(|r| r.slot_id == id as u32).unwrap();
        assert_eq!((placement.pack_idx, placement.object_id), (0, row.object_id));
        assert_eq!(page.fast_pack(0).unwrap().entry.pack_flags, 0);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sealed_prefix_includes_unobserved_roots_and_constructors() {
        isolated_test!(sealed_prefix_includes_unobserved_roots_and_constructors);
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-sealed-roots-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(never)] fn draw(x: u8) -> u8 { x ^ 42 }
            static mut INPUT: u8 = 12;
            #[inline(never)] fn init() { unsafe { INPUT = draw(INPUT); } }
            pub fn main() { init(); }"#);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&graph.unit.session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let names = pool.startup_names().unwrap();
        let named = |suffix| names.iter().find(|(name, _)| name.ends_with(suffix)).unwrap().1;
        let (draw, init) = (named("draw"), named("init"));
        pool.set_startup_cohort(&[init]).unwrap();
        let ctor = pool.recipe.startup.pop().unwrap();
        pool.recipe.ctors.push(ctor);
        pool.set_startup_cohort(&[draw]).unwrap();
        assert!(!pool.recipe.startup.contains(&pool.recipe.main) && !pool.recipe.startup.contains(&ctor));
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        pool.publish(&publisher, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
        let pin = pool_runtime::PoolGenerationLease::pin(publisher).unwrap().unwrap();
        let page = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
        let map = pin.map_file(&pin, PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
        let image = crate::cache::pool_index::MappedImage::open(&map, &page).unwrap();
        let launch = image.launch().unwrap();
        let rows = image.startup_rows(launch.head.startup_slot_count).unwrap();
        assert_eq!(image.packs[0].entry.pack_flags, PackEntry::STARTUP);
        assert_eq!(image.digest(launch.ctors.get(0).unwrap()).unwrap().sym, init);
        for id in launch.roots.iter().chain(launch.ctors.iter()) {
            let id = id.unwrap();
            let row = rows.get(id as usize).unwrap();
            assert_eq!((row.slot_id, row.pack_idx, row.object_id), (id, 0, image.digest(id).unwrap().object_id));
        }
        // Even a map request opens the file on the target. Leave only
        // Pack 0 accessible in this isolated store until launch completes.
        assert!(image.packs.len() > 1);
        for pack in &image.packs[1..] {
            let file = PoolFile { kind: PoolFileKind::Pack, id: pack.entry.pack_id };
            let path = dir.join(target.tag()).join("packs").join(crate::cache::pool_io::file_name(file));
            std::fs::rename(&path, path.with_extension("cold")).unwrap();
        }
        let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
        let (mut abandoned, ..) = FastPage::open(&pin, &seal, facts.environment, 2, &NeverCancel).unwrap().unwrap();
        let pinned = abandoned.page.clone();
        abandoned.start_prefetch(1, Arc::new(AtomicBool::new(true))).unwrap();
        drop(abandoned);
        assert_eq!(Arc::strong_count(&pinned), 1, "cancelled reader still pins the mapping");
        let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
        let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)),
            dispatch_abi: facts.abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 3, cancel: &NeverCancel, slabs: None };
        let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
            reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
        let directories = jit_obs().snapshot().counters.dir_reads;
        let (mut out, ()) = launch_paged(&pin, &req, demand, || Ok(())).unwrap();
        out.unit.retired = true;
        assert_eq!(out.ctors.len(), 1);
        assert_eq!(jit_obs().snapshot().counters.dir_reads - directories, 1);
        drop(out);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn functions_sharing_a_record_link_apart_and_repack() {
        isolated_test!(functions_sharing_a_record_link_apart_and_repack);
        use crate::cache::pool_index::MappedImage;
        use crate::jit::pool_demand::cohort;
        use relax_pool_wire::image::ColdMeta;
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-shared-record-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        // One source body whose instances compile alike, each called and taken by address.
        let text = r#"#![no_std]
            trait N { const N: u8; }
            struct A; struct B; struct C;
            impl N for A { const N: u8 = 1; }
            impl N for B { const N: u8 = 1; }
            impl N for C { const N: u8 = 1; }
            #[inline(never)] fn twin<T: N>(x: u8) -> u8 { x ^ T::N }
            #[inline(never)] fn pick(f: fn(u8) -> u8, x: u8) -> u8 { f(x) }
            pub fn main() { let v = twin::<A>(twin::<B>(twin::<C>(3))); let _ = pick(twin::<A>, v) ^ pick(twin::<B>, v) ^ pick(twin::<C>, v); }"#;
        let mut graph = target.test_graph(&dir, text);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        let write = pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        pool.publish(&publisher, write).unwrap();
        // The same install again keeps the placement, shared records included.
        let mut graph = target.test_graph(&dir, text);
        let again = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let rows = |seal: &AppSeal| {
            let pin = &pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            let page = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
            let map = pin.map_file(pin, PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
            let report = check_image(map.as_ref().as_ref(), Some(&page), &mut SliceSource(map.as_ref().as_ref()), &pack::WireSha, &NeverCancel).unwrap();
            let image = MappedImage::open(&map, &page).unwrap();
            let rows: Vec<_> = (0..image.total_syms()).map(|i| {
                let m = image.meta(i).unwrap();
                (image.row(i).unwrap(), m, image.packs.get(m.pack_idx as usize).map(|p| p.entry.pack_id))
            }).collect();
            assert_eq!(report.shared as usize, rows.iter().filter(|r| r.1.shared_len != 0).count());
            assert_eq!(report.physical, image.launch().unwrap().head.mapped_o3_baseline, "tier counts leave shared slots out");
            assert!(image.complete_o3());
            (page, rows)
        };
        let (_, first) = rows(&seal);
        let done = again.publish(&publisher, write).unwrap();
        assert!(done.report.records_reused > 0);
        let (page, second) = rows(&seal);
        let place = |m: &ColdMeta, pack| (pack, m.frame_id, m.raw_off, m.record_len());
        let shared: Vec<_> = second.iter().filter(|r| r.1.shared_len != 0).collect();
        assert_eq!(shared.len(), 2, "three instances, one stored record");
        for (row, m, pack) in &shared {
            let own = second.iter().find(|r| r.1.raw_len != 0 && place(&r.1, r.2) == place(m, *pack)).unwrap();
            assert!(own.0.object_id != row.object_id && own.0.family != row.family && own.0.cert_digest != row.cert_digest);
            let before = first.iter().find(|r| r.0.sym == row.sym).unwrap();
            assert_eq!((before.0.object_id, before.1.shared_len, before.1.frame_id, before.1.raw_off), (row.object_id, m.shared_len, m.frame_id, m.raw_off));
        }
        let shared: Vec<Id> = shared.iter().map(|r| r.0.sym).collect();
        let twins: Vec<Id> = second.iter().filter(|r| second.iter().any(|s| s.1.shared_len != 0 && place(&s.1, s.2) == place(&r.1, r.2)))
            .map(|r| r.0.sym).collect();
        assert_eq!(twins.len(), 3);
        let check = |seal: AppSeal, startup: bool| {
            let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
            let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
            let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)),
                dispatch_abi: facts.abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 3, cancel: &NeverCancel, slabs: None };
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
                reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
            let (mut out, ()) = launch_paged(&pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap(), &req, demand, || Ok(())).unwrap();
            out.unit.retired = true;
            assert_eq!(out.mapped_o3_baseline, out.unit.fns.len() as u64, "every slot has a final body");
            let gate = out.unit.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            // SAFETY: the isolated test owns the quiescent unit until all workers join.
            if startup { unsafe { prepare_prelink(&mut *out.unit, PrelinkOrder::Observed).unwrap()(); } }
            let mut seen = HashSet::new();
            for sym in &twins {
                let id = bridge.slot(*sym).unwrap();
                if startup && shared.contains(sym) { assert!(bridge.installed(id).is_some(), "linked from the startup pack"); }
                // SAFETY: as above.
                unsafe { pool_demand::demand(&mut *out.unit, id) }.unwrap();
                assert!(bridge.installed(id).is_some());
                // Its own body and its own function address.
                assert!(seen.insert(SlotWord::of(&out.unit.slots, id).load(Ordering::Acquire)));
                assert!(seen.insert(out.unit.slots.thunk(id)));
            }
            ((0..bridge.slot_count() as u32).map(|i| bridge.symbol(i).unwrap()).collect::<Vec<_>>(), shared.iter().map(|s| bridge.slot(*s).unwrap()).collect::<Vec<_>>())
        };
        let (symbols, slots) = check(seal, false);
        // A repack takes a shared record as its slot's startup body.
        assert_eq!(cohort::store(&cohort::path(&dir, &seal.key), &cohort::identity(&page), second.len() as u32, &slots,
            |id| symbols.get(id as usize).copied(), |sym| symbols.iter().position(|s| *s == sym).map(|i| i as u32)).unwrap(), slots.len());
        let packed = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        assert!(matches!(packed, pool_publish::PublishOutcome::Committed(Some(_))), "{packed:?}");
        let (_, third) = rows(&seal);
        for sym in &shared {
            let i = third.iter().position(|r| r.0.sym == *sym).unwrap();
            assert!(i < slots.len() && third[i].1.shared_len != 0, "in the prefix, its canonical row still shared");
        }
        check(seal, true);

        // A second app of the store has the identities, certificates and records of the first
        // one, and still links when that one is gone.
        let mut other = seal;
        other.key.app_id_digest = pack::digest(b"a second app");
        let mut graph = target.test_graph(&dir, text);
        let pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), other, &Default::default(), &[]).unwrap();
        drop(graph);
        let main = pool.startup_names().unwrap().iter().find(|(name, _)| name.ends_with("main")).unwrap().1;
        pool.publish(&publisher, write).unwrap();
        let (_, theirs) = rows(&other);
        assert_eq!(theirs.len(), third.len());
        let own: Vec<_> = theirs.iter().filter(|r| r.1.shared_len == 0).map(|r| r.0.sym).collect();
        assert_eq!(own, [main], "only a startup function is stored again");
        for (row, m, pack) in theirs.iter().filter(|r| r.1.shared_len != 0) {
            assert!(third.iter().any(|r| place(&r.1, r.2) == place(m, *pack)));
            let own = third.iter().find(|r| r.0.sym == row.sym).unwrap();
            assert_eq!((own.0.object_id, own.0.family, own.0.cert_digest), (row.object_id, row.family, row.cert_digest));
        }
        assert!(matches!(publisher.retire_app(write, seal.key), pool_publish::PublishOutcome::Committed(_)));
        check(other, false);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two functions with one stored body, each with an inlined call in an inlined call.
    #[test]
    fn a_pc_in_pooled_code_names_its_own_line_and_inline_chain() {
        isolated_test!(a_pc_in_pooled_code_names_its_own_line_and_inline_chain);
        use crate::inspect::codever;
        use relax_pool_wire::frame::PackSection;
        struct Held(Vec<u8>);
        impl AsRef<[u8]> for Held { fn as_ref(&self) -> &[u8] { &self.0 } }
        impl relax_pool_wire::MappedBytes for Held {}
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-pool-lines-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let text = "#![no_std]\n\
            #[inline(always)] fn inner(x: u32) -> u32 {\n    x ^ 0x9e37\n}\n\
            #[inline(always)] fn middle(x: u32) -> u32 {\n    inner(x) & 5\n}\n\
            #[inline(never)] fn left(x: u32) -> u32 {\n    middle(x)\n}\n\
            #[inline(never)] fn right(x: u32) -> u32 {\n\n\n    middle(x)\n}\n\
            pub fn main() { let _ = left(right(3)); }\n";
        let session = target.test_graph(&dir, text).unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let store = dir.join(target.tag());
        let publisher = crate::store::desktop_pool(&store).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        let write = pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        let install = |seal: AppSeal, text: &str, rows: &str| {
            let mut graph = target.test_graph(&dir, text);
            target.prepare_target_pool(&mut graph, &Default::default(), dir.join(rows), seal, &Default::default(), &[]).unwrap().publish(&publisher, write).unwrap();
        };
        let first = seal.key;
        // The lines of inner's xor, middle's call, and each function's call, all moved by `down`;
        // None: no line is known.
        let check = |seal: AppSeal, down: Option<u32>, archive: Option<&Arc<ReleaseArchive>>| {
            let pin = pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
            let page = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
            let map = pin.map_file(&pin, PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
            let image = crate::cache::pool_index::MappedImage::open(&map, &page).unwrap();
            let place = |name: &str| (0..image.total_syms()).map(|i| (image.row(i).unwrap(), image.meta(i).unwrap()))
                .find(|(row, _)| image.name(row).unwrap().rsplit("::").next() == Some(name)).map(|(_, m)| (m.pack_idx, m.frame_id, m.raw_off, m.record_len())).unwrap();
            // (another app takes a stored body only with the lines it has there)
            if seal.key == first { assert_eq!(place("left"), place("right"), "one body for both"); }
            let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
            let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
            let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)),
                dispatch_abi: facts.abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
                reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
            let derived = || archive.map_or(0, |a| a.derived.load(Ordering::Relaxed));
            let before = derived();
            let (mut out, ()) = match archive {
                Some(archive) => launch_archive(archive, &req, demand, || Ok(()), || true).unwrap(),
                None => launch_paged(&pin, &req, demand, || Ok(())).unwrap(),
            };
            assert_eq!(derived() - before, archive.map_or(0, |_| 3), "the launch hashes main and the two cold functions it calls");
            out.unit.retired = true;
            let gate = out.unit.hydrate.clone();
            let b = gate.pool_bridge().unwrap();
            for (name, call) in [("left", 9), ("right", 14)] {
                let id = (0..b.slot_count() as u32).find(|&i| b.slot_name(i).is_some_and(|n| n.rsplit("::").next() == Some(name))).unwrap();
                // SAFETY: the isolated test owns the quiescent unit.
                unsafe { pool_demand::demand(&mut *out.unit, id) }.unwrap();
                if name == "left" { assert!(archive.is_none_or(|a| a.line_reads.load(Ordering::Relaxed) == 0), "linking read the line tables"); }
                let u = &*out.unit;
                let f = &u.fns[id as usize];
                let mut resolver = codever::Resolver::new();
                let file = dir.join("graph.rs");
                let path = file.to_str().unwrap().to_string();
                let mut deepest = None;
                for pc in f.code..f.code + u64::from(f.code_len) {
                    let c = codever::describe_pc(u, &mut resolver, pc).unwrap();
                    let Some(i) = c.inlined.filter(|i| i.stack.len() == 3) else { continue };
                    deepest = Some((pc, c.at, i));
                    break;
                }
                let Some(down) = down else {
                    assert!(deepest.is_none());
                    assert!(!u.pc_to_src(f.code).unwrap().1.ends_with(|c: char| c.is_ascii_digit()), "no line is made up");
                    continue;
                };
                let (pc, at, inlined) = deepest.expect("an instruction of the inner call");
                let lines: Vec<_> = inlined.stack.iter().map(|(name, _, at)| {
                    let mut at = at.rsplitn(3, ':');
                    let (_, line, file) = (at.next().unwrap(), at.next().unwrap(), at.next().unwrap());
                    assert!(file == path || file.ends_with("graph.rs"), "{file}");
                    (name.rsplit("::").next().unwrap().to_string(), line.parse::<u32>().unwrap())
                }).collect();
                assert_eq!(lines, [("inner".to_string(), 3 + down), ("middle".into(), 6 + down), (name.into(), call + down)]);
                assert_eq!(at, inlined.stack[0].2);
                // The report of a fault there says the same.
                assert_eq!(u.pc_to_src(pc), Some((id, at.clone())));
                let fault = PanicInfo { kind: "fault".into(), message: String::new(), site: u64::MAX, frames: vec![pc], fault_addr: 0, location: String::new() };
                let report = u.report(&fault);
                let levels: Vec<_> = inlined.stack.iter().map(|(_, _, at)| at.as_str()).collect();
                let mut rest = report.split_once("\"inline_stack\":[").expect("an inline chain").1;
                for at in levels { rest = rest.split_once(&format!("\"at\":{at:?}")).expect("the chain in order").1; }
                assert!(report.contains(&format!("\"at\":{at:?},\"off\":")), "{report}");
            }
        };
        install(seal, text, "rows");
        let archive = || crate::cache::pool_archive::release_archive(&*publisher, &NeverCancel).unwrap();
        let open = |bytes: Vec<u8>| ReleaseArchive::open(Arc::new(Held(bytes)), None).unwrap();
        check(seal, Some(0), None);
        let file = open(archive());
        check(seal, Some(0), Some(&file));
        assert!(file.line_reads.load(Ordering::Relaxed) > 0);
        // The same code further down its file: only its lines are new.
        let moved = text.replacen('\n', "\n\n\n", 1);
        install(seal, &moved, "moved");
        check(seal, Some(2), None);
        check(seal, Some(2), Some(&open(archive())));
        // A second app keeps its lines when the first one is gone.
        let mut other = seal;
        other.key.app_id_digest = pack::digest(b"a second app");
        install(other, &moved, "other");
        assert!(matches!(publisher.retire_app(write, seal.key), pool_publish::PublishOutcome::Committed(_)));
        check(other, Some(2), None);
        check(other, Some(2), Some(&open(archive())));
        // Damaged tables cost the lines and nothing else.
        let mut damaged = 0;
        for entry in std::fs::read_dir(store.join("packs")).unwrap() {
            let path = entry.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            let layout = PackLayout::parse(&bytes[..PackLayout::HEAD_LEN], bytes.len() as u64).unwrap();
            let row = layout.row(PackSection::Lines);
            if row.stored_len == 0 { continue; }
            bytes[row.offset as usize] ^= 1;
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, bytes).unwrap();
            damaged += 1;
        }
        assert!(damaged > 0);
        check(other, None, None);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_prebuilt_startup_cohort_packs_and_repacks() {
        isolated_test!(a_prebuilt_startup_cohort_packs_and_repacks);
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-generic-prefix-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(never)] fn read(x: u8) -> u8 { x ^ 42 }
            #[inline(never)] fn twice(x: u8) -> u8 { read(read(x)) }
            pub fn main() { let _v = twice(12); }"#);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let names = pool.startup_names().unwrap();
        let later = names.iter().find(|(name, _)| name.ends_with("read")).unwrap().1;
        let symbols: Vec<_> = names.into_iter().map(|(_, sym)| sym).filter(|&sym| sym != later).collect();
        pool.set_startup_cohort(&symbols).unwrap();
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        let write = pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        pool.publish(&publisher, write).unwrap();
        let pin = pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        let mut index = crate::cache::pool_index::IndexBytes::default();
        let Some(crate::cache::pool_index::Election::Image(info)) = index.open_selected(&pin, &seal, &NeverCancel).unwrap()
            else { panic!("expected a sealed image") };
        assert_ne!(info.optional & relax_pool_wire::image::OPT_BASELINE_O3_COMPLETE, 0);
        let mut winners = 0;
        info.visit_winners(&pin, &pin, &NeverCancel, |_| { winners += 1; Ok(()) }).unwrap();
        assert_eq!(winners, info.launch.mapped_o3_baseline);
        let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
        let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
        let req = PoolLinkRequest { session: &session, seal, source, current: Arc::new(RwLock::new(source)),
            dispatch_abi: facts.abi, routes_allocator: false, host: &host, facts: &*facts, callbacks: &[], workers: 3, cancel: &NeverCancel, slabs: None };
        let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
            reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
        let directories = jit_obs().snapshot().counters.dir_reads;
        let (mut out, ()) = launch_paged(&pin, &req, demand, || Ok(())).unwrap();
        out.unit.retired = true;
        let gate = out.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let count = pool_demand::with_image(bridge, |image| {
            let n = image.launch().unwrap().head.startup_slot_count;
            assert_eq!(image.startup.len(), n as usize);
            assert_eq!(image.packs[0].entry.pack_flags, PackEntry::STARTUP);
            assert!(image.packs.len() > 1 && image.packs[1..].iter().all(|p| p.entry.pack_flags == 0));
            assert!(image.complete_o3());
            for row in image.startup_rows(n).unwrap().iter() {
                let row = row.unwrap();
                assert_eq!(row.pack_idx, 0);
                assert_ne!(image.row(row.slot_id).unwrap().pack_idx, 0);
            }
            n
        });
        assert!(count >= 2 && (0..count).any(|i| bridge.installed(i).is_none()));
        let reads = pool_demand::with_image(bridge, |image| image.certificate_reads.load(Ordering::Relaxed));
        // SAFETY: the isolated test owns the quiescent unit until all workers join.
        unsafe { prepare_prelink(&mut *out.unit, PrelinkOrder::Observed).unwrap()(); }
        assert_eq!(jit_obs().snapshot().counters.dir_reads - directories, 1, "roots and prelink share Pack 0");
        assert!((0..count).all(|i| bridge.installed(i).is_some()));
        pool_demand::with_image(bridge, |image| {
            assert_eq!(image.certificate_reads.load(Ordering::Relaxed), reads);
            assert!(image.startup.iter().all(|cell| cell.get().is_some()));
        });
        drop(out);
        drop(pin);
        // The installer already sealed this prefix. No migration write is needed.
        let unchanged = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        assert!(matches!(unchanged, pool_publish::PublishOutcome::Committed(None)), "{unchanged:?}");
        // Revoke only attestation between opening the page and prelink.
        // Equal inputs and an intact pack must not suffice on their own.
        struct Attestation(Arc<TargetFacts>, std::sync::atomic::AtomicBool);
        impl cert::FactEnv for Attestation {
            fn graph_env(&self) -> Option<Id> { self.0.graph_env() }
            fn sealed_inputs(&self) -> Option<Id> { self.0.sealed_inputs() }
            fn attests_graph_reads(&self) -> bool { self.0.attests_graph_reads() }
            fn attests_seal(&self, seal: &AppSeal) -> bool { self.1.load(Ordering::Acquire) && self.0.attests_seal(seal) }
            fn answer(&self, k: cert::ReadKind, s: &cert::Subject, ctx: &Id) -> Option<cert::Fact> { self.0.answer(k, s, ctx) }
        }
        let pin = pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        let authority = Arc::new(Attestation(facts.clone(), true.into()));
        let demand = PoolDemandRequest { facts: authority.clone(), abi_flags: target.pool_features(),
            reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
        let (mut out, ()) = launch_paged(&pin, &req, demand, || Ok(())).unwrap();
        out.unit.retired = true;
        let gate = out.unit.hydrate.clone();
        let bridge = gate.pool_bridge().unwrap();
        let pending: Vec<_> = (0..count).filter(|&i| bridge.installed(i).is_none()).collect();
        assert!(!pending.is_empty());
        authority.1.store(false, Ordering::Release);
        // SAFETY: this test owns the quiescent unit through the join.
        unsafe { prepare_prelink(&mut *out.unit, PrelinkOrder::Observed).unwrap()(); }
        assert!(pending.iter().all(|&i| bridge.installed(i).is_none()));
        authority.1.store(true, Ordering::Release);
        // SAFETY: no other thread can access the unit between retries.
        unsafe { prepare_prelink(&mut *out.unit, PrelinkOrder::Observed).unwrap()(); }
        assert!(pending.iter().all(|&i| bridge.installed(i).is_some()));
        // A genuine new observation extends the sealed prefix in generation two.
        use pool_demand::cohort;
        let page = pin.desktop_pages(seal.key.app_id_digest).unwrap()[0];
        let extra = bridge.slot(later).unwrap();
        assert!(extra >= count);
        assert_eq!(cohort::store(&cohort::path(&dir, &seal.key), &cohort::identity(&page), info.slots, &[extra],
            |id| bridge.symbol(id), |sym| bridge.slot(sym)).unwrap(), 1);
        drop(out);
        drop(pin);
        let extended = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        assert!(matches!(extended, pool_publish::PublishOutcome::Committed(Some(_))), "{extended:?}");
        let pin = pool_runtime::PoolGenerationLease::pin(publisher).unwrap().unwrap();
        let Some(crate::cache::pool_index::Election::Image(next)) = index.open_selected(&pin, &seal, &NeverCancel).unwrap()
            else { panic!("expected a repacked image") };
        assert_eq!(next.launch.startup_slot_count, count + 1);
        assert_eq!(next.optional, info.optional);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pool_schema3_repack_is_atomic_and_refuses_a_corrupt_startup_frame() {
        isolated_test!(pool_schema3_repack_is_atomic_and_refuses_a_corrupt_startup_frame);
        use crate::cache::pool_publish::{PublishOutcome, PublishRequest};
        use crate::jit::pool_demand::cohort;
        use relax_pool_wire::{PoolLease, image::{ImageHead, ImageSection}};
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-pool-repack-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut source_text = String::from(r#"#![no_std]
            #[inline(never)] fn a(s: &[u8; 4]) -> u8 { s[1] }
            #[inline(never)] fn b(x: u8) -> u8 { x ^ 42 }
            #[inline(never)] fn other(x: u8) -> u8 { x | 4 }
            pub fn main() { let mut v = other(b(a(b"data")));"#);
        for i in 0..64 { source_text.push_str(&format!("v = f{i}(v);")); }
        source_text.push('}');
        for i in 0..64 {
            // Exercise a different literal and callee at each call site.
            let callee = if i == 0 { "b".into() } else { format!("f{}", i - 1) };
            source_text.push_str(&format!("#[inline(never)] fn f{i}(x: u8) -> u8 {{ {callee}(other(x ^ a(b\"{i:04}\"))) }}"));
        }
        let src = source_text.as_str();
        let mut graph = target.test_graph(&dir, src);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let root = dir.join(target.tag());
        let publisher = crate::store::desktop_pool(&root).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        let write = PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel };
        let installed = pool.publish(&publisher, write).unwrap();
        // A cold capture replaces the release image before the next
        // launch observes and repacks its startup cohort.
        let mut graph = target.test_graph(&dir, src);
        let capture = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        let captured = capture.publish(&publisher, write).unwrap();
        assert_eq!(captured.selector.previous, Some(installed.selector.current));
        assert_eq!(captured.selector.current.generation, installed.selector.current.generation + 1);
        assert!(captured.report.records_reused > 0);
        let pin = || pool_runtime::PoolGenerationLease::pin(publisher.clone()).unwrap().unwrap();
        let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
        let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
        let req = PoolLinkRequest { session: &session, seal, source,
            current: Arc::new(RwLock::new(source)), dispatch_abi: facts.abi, routes_allocator: false,
            host: &host, facts: &*facts, callbacks: &[], workers: 3, cancel: &NeverCancel, slabs: None };
        let boot = || {
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
                reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
            let (mut out, ()) = launch_paged(&pin(), &req, demand, || Ok(())).unwrap();
            out.unit.retired = true;
            out.unit
        };
        let before = *pin().selector();
        let (expected, index_before, proofs_before) = {
            let u = boot();
            let bridge = u.hydrate.pool_bridge().unwrap();
            let page = pin().desktop_pages(seal.key.app_id_digest).unwrap().into_iter().find(|p| p.key == seal.key).unwrap();
            let identity = cohort::identity(&page);
            let mut order: Vec<_> = (0..bridge.slot_count() as u32).rev().filter(|&id| !u.fns[id as usize].is_compiled()).collect();
            let cold = order.iter().rposition(|&id| bridge.mapped_o3(id)).unwrap();
            order.remove(cold);
            assert!(order.len() >= 2);
            let path = cohort::path(&dir, &seal.key);
            let slots = bridge.slot_count() as u32;
            let rows: Vec<_> = order.iter().map(|&id| (id, bridge.symbol(id).unwrap())).collect();
            let (startup, early) = rows.split_at(rows.len() / 2);
            let mut bytes = cohort::encode(&identity, slots, startup);
            bytes.extend(cohort::encode(&identity, slots, early));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(cohort::load(&path, &identity, slots), order);
            let proof_len = pool_demand::with_image(bridge, |image| image.columns().unwrap().head.row(ImageSection::FastProofs).stored_len);
            (order.iter().map(|&id| bridge.symbol(id).unwrap()).collect::<Vec<_>>(), page.file_len, proof_len)
        };
        // The new selector is written but has not replaced the old one.
        use crate::cache::pool_io::{cut_after, Step};
        cut_after(Some(Step::SelectorWrite));
        let interrupted = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        cut_after(None);
        assert!(matches!(interrupted, PublishOutcome::Failed { error: pack::PoolOpError::Pool(PoolError::Io), .. }), "{interrupted:?}");
        assert_eq!(*pin().selector(), before);
        pool_demand::check_settled_prelink(&mut boot(), &dir.join("settled"));
        let start = std::time::Instant::now();
        let completed = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        let elapsed = start.elapsed();
        let PublishOutcome::Committed(Some(p)) = completed else { panic!("{completed:?}") };
        assert_eq!(p.selector.previous, Some(before.current));
        assert_eq!(p.selector.current.generation, before.current.generation + 1);
        let pack = {
            let current = pin();
            let page = current.desktop_pages(seal.key.app_id_digest).unwrap().into_iter().find(|p| p.key == seal.key).unwrap();
            let map = current.map_file(&current, PoolFile { kind: PoolFileKind::Index, id: page.file }).unwrap().unwrap();
            let bytes = map.as_ref().as_ref();
            let report = check_image(bytes, Some(&page), &mut SliceSource(bytes), &pack::WireSha, &NeverCancel).unwrap();
            assert_eq!(report.startup_fns, expected.len() as u64);
            assert!(report.peak_scratch < 16 << 20, "image verification scratch: {}", report.peak_scratch);
            let head = ImageHead::open(bytes, &page, &pack::WireSha).unwrap();
            let range = head.range(ImageSection::Packs);
            let zero = PackEntry::decode(&mut relax_pool_wire::WireReader::new(&bytes[range.start as usize..])).unwrap();
            let proofs = head.row(ImageSection::FastProofs).stored_len;
            eprintln!("repack slots={} wall={elapsed:?} pack={} index={index_before}->{} proofs={proofs_before}->{proofs}",
                expected.len(), zero.file_len, page.file_len);
            assert_eq!(zero.pack_flags, PackEntry::STARTUP);
            assert!(elapsed < std::time::Duration::from_secs(1));
            // The new directory and alignment are the only substantial additions.
            let placements = head.row(ImageSection::FastStartupFns).stored_len;
            assert!(page.file_len <= index_before + placements + relax_pool_wire::page::FAST_ALIGN);
            assert!(proofs.abs_diff(proofs_before) < 256, "shared reads must stay shared");
            let file = PoolFile { kind: PoolFileKind::Pack, id: zero.pack_id };
            root.join("packs").join(crate::cache::pool_io::file_name(file))
        };
        let original = std::fs::read(&pack).unwrap();
        let mut damaged = original.clone();
        let layout = PackLayout::parse(&original[..PackLayout::HEAD_LEN], original.len() as u64).unwrap();
        let (start, end) = layout.tables_range();
        let tables = PackTables::parse(&layout, &original[start as usize..end as usize], &pack::WireSha).unwrap();
        assert_eq!(tables.record_count(), expected.len() as u64);
        assert!(tables.frames().all(|f| f.raw_len <= 64 << 10));
        {
            let u = boot();
            let bridge = u.hydrate.pool_bridge().unwrap();
            let frame = tables.frames().next().unwrap();
            let mut raw = vec![0; frame.raw_len as usize];
            tables.decode_frame(0, &original[frame.stored_off as usize..frame.stored_end().unwrap() as usize],
                &pack::WireSha, &mut raw).unwrap();
            let record = tables.record(0).unwrap();
            pool_demand::check_startup_operands(&u, bridge, &raw[..record.len as usize]);
            pool_demand::with_image(bridge, |image| {
                let mut proof = image.packs[0];
                proof.head_sha256.0[0] ^= 1;
                let file = PoolFile { kind: PoolFileKind::Pack, id: proof.entry.pack_id };
                let current = pin();
                let map = current.map_file(&current, file).unwrap().unwrap();
                assert!(MappedPack::open(&map, &proof).is_err());
            });
        }
        damaged[tables.frames().last().unwrap().stored_off as usize] ^= 1;
        std::fs::write(&pack, damaged).unwrap();
        {
            let mut u = boot();
            let gate = u.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let cold = || pool_demand::with_image(bridge, |image| image.cold_accesses());
            let before = cold();
            // SAFETY: this test owns the quiescent unit until the task returns.
            unsafe { prepare_prelink(&mut *u, PrelinkOrder::Observed).unwrap()(); }
            assert_eq!(cold(), before);
            for i in 0..expected.len() {
                assert!(!u.fns[i].is_compiled());
                assert!(u.hydrate.pool_bridge().unwrap().installed(i as u32).is_none());
                assert_eq!(SlotWord::of(&u.slots, i as u32).load(Ordering::Acquire), u.slots.stub(i as u32));
            }
        }
        std::fs::write(&pack, &original).unwrap();
        {
            // A delayed idle worker must not include unrelated later calls.
            let mut u = boot();
            // SAFETY: this isolated test owns the quiescent unit.
            let cohort = unsafe { pool_demand::prepare_prelink_with_cohort(&mut *u, PrelinkOrder::Observed, Some(&dir)) }
                .unwrap().record.unwrap();
            let id = (expected.len()..u.fns.len()).find(|&i| !u.fns[i].is_compiled()).unwrap() as u32;
            let frames = crate::postframe::FRAMES.swap(5, Ordering::AcqRel);
            assert!(unsafe { pool_demand::demand(&mut *u, id) }.is_some());
            crate::postframe::FRAMES.store(frames, Ordering::Release);
            assert_eq!(unsafe { cohort.record(&mut *u) }.unwrap(), (0, 0));
        }
        let mut u = {
            let before = jit_obs().snapshot();
            let mut u = boot();
            let after = jit_obs().snapshot();
            for stage in [ObsTiming::Place, ObsTiming::Freeze] {
                eprintln!("{}={:.4}ms", stage.name(), after.timing_ms(stage) - before.timing_ms(stage));
            }
            let gate = u.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let cold = || pool_demand::with_image(bridge, |image| image.cold_accesses());
            let untouched = cold();
            let reads = jit_obs().snapshot().counters.dir_reads;
            // SAFETY: the isolated test owns the pinned unit through all joins.
            unsafe { prepare_prelink(&mut *u, PrelinkOrder::Observed).unwrap()(); }
            assert_eq!(jit_obs().snapshot().counters.dir_reads - reads, 1);
            assert_eq!(cold(), untouched, "sealed startup must not access any of the eight cold sections");
            pool_demand::with_image(bridge, |image| {
                assert!(!image.startup_indexed());
                for (id, cell) in image.startup.iter().enumerate() {
                    let mut row = cell.get().unwrap().row;
                    assert_eq!(image.startup_name(&row), Some(u.fns[id].name()));
                    row.name_off ^= 1;
                    assert!(image.startup_name(&row).is_none());
                }
                assert!(image.startup_indexed());
            });
            assert_eq!(cold(), untouched);
            for (i, sym) in expected.iter().enumerate() {
                assert_eq!(bridge.symbol(i as u32), Some(*sym));
                assert!(bridge.installed(i as u32).is_some());
                assert!(u.fns[i].is_compiled() && !u.fns[i].name().is_empty());
            }
            let stats = pool_demand::stats(&gate).unwrap();
            assert_eq!((stats.links, stats.installs), (0, 0));
            let generic = pool_demand::generic_startup_size(bridge, expected.len() as u32);
            eprintln!("Pack 0 generic={generic} sealed={} cold accesses={untouched:?}->{:?}", original.len(), cold());
            assert!((original.len() as u64) < generic);
            pool_demand::with_image(bridge, |image| {
                let row = image.row(0).unwrap();
                assert_eq!(image.name(&row).unwrap().as_ref(), u.fns[0].name());
            });
            assert!(cold()[5] > untouched[5]);
            let id = (expected.len()..u.fns.len()).find(|&i| !u.fns[i].is_compiled()).unwrap() as u32;
            let from = u.start_order.len();
            // SAFETY: this test owns the quiescent unit through capture and attach.
            let cohort = unsafe { pool_demand::prepare_prelink_with_cohort(&mut *u, PrelinkOrder::Observed, Some(&dir)) }
                .unwrap().record.unwrap();
            assert!(unsafe { pool_demand::demand(&mut *u, id) }.is_some());
            assert_eq!(&u.start_order[from..], &[id]);
            // The desktop window closed before this demand. The device
            // captures it through its own post-present quiet window.
            let end = ORDER_PRESENT_LEN.swap(from, Ordering::AcqRel);
            assert_eq!(unsafe { cohort.record(&mut *u) }.unwrap(), (1, 1));
            ORDER_PRESENT_LEN.store(end, Ordering::Release);
            let installed = [u.fns[0].code, u.fns[id as usize].code];
            assert_eq!(gate.state(), HydrateState::Deferred);
            hydrate_graph(&mut u, &dir);
            assert_eq!([u.fns[0].code, u.fns[id as usize].code], installed);
            assert!(cold()[4] > untouched[4]);
            u
        };
        pool_demand::check_startup_rollback(&mut boot(), expected.len(), &dir);
        // A single late install extends the original prefix. A re-seal
        // selects canonical records and retires the previous projection.
        let extended = publisher.pool_repack_startup_cohort(write, &seal, &dir);
        assert!(matches!(extended, PublishOutcome::Committed(Some(_))), "{extended:?}");
        {
            let mut u = boot();
            let gate = u.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            let n = expected.len();
            pool_demand::with_image(bridge, |image| {
                assert_eq!(image.startup.len(), n + 1);
                assert_eq!(image.packs.iter().filter(|p| p.entry.pack_flags == PackEntry::STARTUP).count(), 1);
            });
            // SAFETY: this test owns the quiescent unit through the join.
            unsafe { prepare_prelink(&mut *u, PrelinkOrder::Observed).unwrap()(); }
            for (i, sym) in expected.iter().enumerate() { assert_eq!(bridge.symbol(i as u32), Some(*sym)); }
            assert!(bridge.installed(n as u32).is_some());
        }
        // A live edit advances the source fence. Run it last, after
        // verifying the new generation under the original seal.
        let path = dir.join("graph.rs").to_string_lossy().into_owned();
        let file = u.prog.file_paths.iter().position(|p| p == &path).unwrap() as u32;
        let edit = crate::reload::Edit { file, path, src: src.replace("x | 4", "x | 5").into_bytes() };
        // SAFETY: the test has exclusive access to the hydrated Unit.
        let outcome = unsafe { crate::reload::apply(&mut *u, vec![edit]) };
        assert_eq!(outcome.rung, crate::reload::Rung::Patch, "{:?}", outcome.lines);
        assert!(outcome.changed > 0);
        drop(u);
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // The target walk emits the native Linux TLS layout.
    #[cfg(all(target_os = "linux", not(relax)))]
    #[test]
    fn pool_schema3_links_scoped_statics_and_tls() {
        isolated_test!(pool_schema3_links_scoped_statics_and_tls);
        use crate::cache::{pool_capture::sym_desc_id, pool_index::MappedImage};
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-pool-statics-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std] #![feature(thread_local)]
            pub static mut VALUE: u64 = 3;
            #[thread_local] pub static mut LOCAL: u64 = 7;
            pub fn main() { unsafe { VALUE = LOCAL; } }"#);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let mut pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        drop(graph);
        // An absolute reference shares the same definition and storage as a domain reference.
        let id = pool.recipe.statics[0];
        let address = Desc::StaticAddr(id);
        let mut bytes = Vec::new();
        address.encode(&mut bytes).unwrap();
        let identity = dictionary::row(dictionary::SYMBOL, sym_desc_id(&address).unwrap(), &bytes).unwrap();
        pool.bindings.push(pack::BindingSpec { identity: identity.into(), fn_code_key: Id::ZERO, mode: LoweringMode::Normal });
        let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
        let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
        pool.publish(&publisher, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
        let pin = pool_runtime::PoolGenerationLease::pin(publisher).unwrap().unwrap();
        let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
        let mut host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
        host.absolute_statics.insert(id);
        let req = PoolLinkRequest { session: &session, seal, source,
            current: Arc::new(RwLock::new(source)), dispatch_abi: facts.abi, routes_allocator: false,
            host: &host, facts: &*facts, callbacks: &[], workers: 1, cancel: &NeverCancel, slabs: None };
        let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
            reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
        let (mut out, ()) = launch_paged(&pin, &req, demand, || Ok(())).unwrap();
        out.unit.retired = true;
        let bridge = out.unit.hydrate.pool_bridge().unwrap();
        assert_eq!(bridge.boot.storage.tls.len(), 1);
        assert!(out.unit.fns[out.main as usize].is_compiled());

        // Mutate the decoded plan so each refusal tests identity after wire verification.
        let (mut fast, ..) = FastPage::open(&pin, &seal, facts.environment, 1, &NeverCancel).unwrap().unwrap();
        let entry = pin.desktop_pages(seal.key.app_id_digest).unwrap().into_iter().find(|p| p.key == seal.key).unwrap();
        let mut image = MappedImage::open(&fast.page.map, &entry).unwrap();
        for desc in [Desc::Static(id), address] {
            assert_eq!(image_desc(&image, sym_desc_id(&desc).unwrap(), false).unwrap(), Some(desc));
        }
        let inputs = FastInputs { seal, source, dispatch_abi: facts.abi, abi_flags: target.pool_features(),
            routes_allocator: false, callbacks: &[], workers: 1, cancel: &NeverCancel };
        let mut plan = |image: &MappedImage| fast.image_plan(image, &inputs, Arc::new(pin.clone()), &mut Fetch::default(), |_, _| ()).map(|_| ());
        plan(&image).unwrap();
        let index = image.boot.declarations.iter().position(|&(tag, key, _)| tag == dictionary::DEF && key == id).unwrap();
        let row = image.boot.declarations[index].clone();
        image.boot.declarations.push(row.clone());
        assert!(matches!(plan(&image), Err(Error::Invalid(WireError::Invalid { field: "image declaration" }))));
        image.boot.declarations.pop();
        let stale = cert::key_of(b"relax-target-static-v2", &[&pack::digest(&row.2).0, &Id::ZERO.0]);
        image.boot.declarations[index].1 = stale;
        image.boot.statics[0] = stale;
        assert!(matches!(plan(&image), Err(Error::Invalid(WireError::Invalid { field: "image declaration" }))));
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pool_schema3_publishes_and_prelinks_before_hydration() {
        isolated_test!(pool_schema3_publishes_and_prelinks_before_hydration);
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-pool-schema3-{}", std::process::id()));
        let target = if cfg!(target_arch = "x86_64") { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut graph = target.test_graph(&dir, r#"#![no_std]
            #[inline(always)] fn text() -> &'static [u8; 4] { b"pool" }
            #[inline(never)] fn leaf(x: &[u8; 4]) -> &[u8; 4] { if x[0] == 0 { b"cold" } else { x } }
            #[cold] fn slow(x: u64) -> u64 { x + 1 }
            pub fn main() { let _x = leaf(text()); let _y = slow(41); }"#);
        let session = graph.unit.session.clone();
        let keys = TargetKeyOverride::for_prewarm(&session, target, 11, 12).unwrap();
        let old = codegen_id::set_target_key_override(Some(keys));
        let mut seal = target.test_seal();
        seal.key.profile_digest = pool_publish::release_profile();
        let pool = target.prepare_target_pool(&mut graph, &Default::default(), dir.join("rows"), seal, &Default::default(), &[]).unwrap();
        assert!(!pool.data.is_empty() && pool.recipe.startup.is_empty());
        let winners = pool.functions.len() as u64;
        drop(graph);
        {
            let publisher = crate::store::desktop_pool(&dir.join(target.tag())).unwrap();
            let source = SourceFence { sequence: publisher.source_sequence(), seal: seal.source_seal };
            pool.publish(&publisher, pool_publish::PublishRequest { source, overlay_gen: 0, attempts: 1, cancel: &NeverCancel }).unwrap();
            let pin = pool_runtime::PoolGenerationLease::pin(publisher).unwrap().unwrap();
            let facts = Arc::new(TargetFacts::new(&seal, codegen_id::pool_abi().0).unwrap());
            let host = PoolHost::for_receiver(&seal, facts.abi, target.pool_features(), &[]).unwrap();
            let req = PoolLinkRequest { session: &session, seal, source,
                current: Arc::new(RwLock::new(source)), dispatch_abi: facts.abi, routes_allocator: false,
                host: &host, facts: &*facts, callbacks: &[], workers: 3, cancel: &NeverCancel, slabs: None };
            let demand = PoolDemandRequest { facts: facts.clone(), abi_flags: target.pool_features(),
                reach: pool_demand::ClosedReach::default(), cancel: Arc::default() };
            let (mut out, ()) = launch_paged(&pin, &req, demand, || Ok(())).unwrap();
            let u = &mut *out.unit;
            u.retired = true;
            assert!(u.immutable_dispatch() && u.fns[out.main as usize].is_compiled());
            assert_eq!(out.mapped_o1, 1);
            assert_eq!(out.mapped_o1 + out.mapped_o3_baseline + out.mapped_o3_pgo, winners);
            let gate = u.hydrate.clone();
            let bridge = gate.pool_bridge().unwrap();
            assert_eq!(pool_demand::cold_blocks(bridge), [0; 6], "launch must leave every cold block untouched");
            // SAFETY: the test owns this pinned unit until the prelink workers join.
            assert!(unsafe { prepare_prelink(u, PrelinkOrder::Observed) }.is_none());
            let pending: Vec<_> = u.start_order.iter().copied().filter(|&id| !u.fns[id as usize].is_compiled()).collect();
            assert!(pending.len() >= 2);
            // SAFETY: the unit stays private through demand and the following prelink.
            unsafe {
                assert!(pool_demand::demand(u, pending[0]).is_some());
                let [_, _, digests, meta, proofs, names] = pool_demand::cold_blocks(bridge);
                assert!(digests > 0 && meta > 0 && proofs > 0 && names > 0);
                prepare_prelink(u, PrelinkOrder::ObservedOrReachable).unwrap()();
            }
            let installed: Vec<_> = pending.iter().map(|&id| {
                let code = u.fns[id as usize].code;
                assert_eq!(bridge.installed(id).unwrap().code, code);
                code
            }).collect();
            let [directory, payload, ..] = pool_demand::cold_blocks(bridge);
            assert!(directory > 0 && payload > 0, "a cold literal must resolve through its checked descriptor");
            // SAFETY: this test owns the quiescent unit through callback preparation.
            let reached = unsafe { pool_demand::preschedule_callback(u, &[bridge.boot.launch.main]) }.unwrap();
            assert!(reached >= 1);
            assert_eq!(gate.state(), HydrateState::Deferred);
            assert!(!gate.is_urgent() && bridge.ready_arena().is_none());

            hydrate_graph(u, &dir);
            for (&id, code) in pending.iter().zip(installed) {
                assert_eq!(u.fns[id as usize].code, code);
                assert_eq!(bridge.slot(bridge.slot_row(id).unwrap().sym), Some(id));
            }

            // Independently verify the same published file through the wire reader.
            let pages = pin.desktop_pages(seal.key.app_id_digest).unwrap();
            let entry = pages.iter().find(|p| p.key == seal.key).unwrap();
            let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
            let map = pin.map_file(&pin, file).unwrap().unwrap();
            let bytes = map.as_ref().as_ref();
            let report = check_image(bytes, Some(entry), &mut SliceSource(bytes), &pack::WireSha, &NeverCancel).unwrap();
            assert_eq!(report.total_syms as usize, bridge.slot_count());
            assert!(report.data_items > 0);

            struct Damaged(Vec<u8>);
            impl AsRef<[u8]> for Damaged { fn as_ref(&self) -> &[u8] { &self.0 } }
            impl relax_pool_wire::MappedBytes for Damaged {}
            let head = relax_pool_wire::image::ImageHead::open(bytes, entry, &pack::WireSha).unwrap();
            let at = head.range(relax_pool_wire::image::ImageSection::FastColdDigests).start as usize;
            let mut damaged = bytes.to_vec();
            damaged[at] ^= 1;
            let map: Arc<dyn relax_pool_wire::MappedBytes> = Arc::new(Damaged(damaged));
            let bad = crate::cache::pool_index::MappedImage::open(&map, entry).unwrap();
            assert_eq!(bad.touched(), 0);
            assert_eq!(bad.digest(0), Err(WireError::CorruptBlock));
            assert_eq!(bad.touched(), 0);
        }
        codegen_id::set_target_key_override(old);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
