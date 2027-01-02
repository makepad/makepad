//! The wire contract of Relax's global function pool (`/cache/code/`): the bytes and the storage
//! interface every producer and consumer of compiled code shares, the Relax compiler on a desktop,
//! the MakepadOS JIT host, its kernel, boot loader and image tools alike
//! (plans/global-fn-cache-and-realtime-linker.md).
//!
//! The pool is immutable files (`pack-<id>.bin`, `code_index-<id>.bin`) and one mutable key, the
//! 192-byte selector ([`SelectorV2`]) naming the current generation's index root. Publication is
//! stage, flush, then one compare-and-publish of the selector ([`PoolStager`], [`PoolPublisher`]);
//! readers pin a generation before reading ([`PoolReader`]).
//!
//! Every decoder checks its arithmetic and refuses malformed input with a [`WireError`]: no panic,
//! no unchecked cast, no native struct layout. A matching checksum or digest proves the bytes
//! are intact, not that they are trusted: executable bytes come only from a trusted writer of the
//! receiver's own pool.
//!
//! `no_std`, no dependencies; the `alloc` feature adds `Vec<u8>` as a [`WireWriter`].
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;
#[cfg(any(test, feature = "alloc"))]
extern crate alloc;

pub mod blocks;
#[cfg(any(test, feature = "alloc"))]
pub mod census;
pub mod codec;
pub mod fast;
pub mod frame;
pub mod image;
pub mod index;
#[cfg(any(test, feature = "alloc"))]
pub mod lines;
pub mod page;
#[cfg(any(test, feature = "alloc"))]
pub mod proofs;
pub mod recipe;
pub mod record;
pub mod selector;
pub mod slab;
pub mod types;
#[cfg(any(test, feature = "alloc"))]
pub mod v3;
#[cfg(test)]
mod tests;

pub use codec::{align_up, checked_mul, checked_range, crc32_ieee, crc32_ieee_update, to_usize, SliceWriter, WireError, WireReader, WireWriter};
pub use selector::{GenTuple, SelectorV2, SELECTOR_LEN, SELECTOR_VERSION};
pub use types::{read_dir, Digest32, FileHeader, FileId16, FrameLocator, LoweringMode, PoolFeatureFlags, RelocField, RelocRole, SectionDirRow,
    SectionEncoding, TierRank, TierVerdict, WireReloc, MAGIC_INDEX, MAGIC_PACK, MAGIC_SELECTOR};

use core::fmt;

impl PoolFeatureFlags {
    /// Schema-2 image pages with a separately authenticated launch plan.
    pub const FAST_LINK: Self = Self(1 << 0);
    /// Complete desktop images derive cold columns from their launch projection.
    pub const PROJECTED: Self = Self(1 << 1);
    /// Offered by a FAST_LINK page whose O1 bodies are all cold decisions of the precompile's
    /// walk: a streamed install states it, and a live delta that adds no body below O3 keeps it.
    pub const SETTLED: Self = Self(1 << 2);
}

// ------------------------------------------------------------ storage contract

/// The kinds of immutable pool file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PoolFileKind {
    /// `pack-<id>.bin`: frames of unlinked objects.
    Pack,
    /// `code_index-<id>.bin`: a generation's index root or one of its child pages.
    Index,
}

impl PoolFileKind {
    pub const fn magic(self) -> [u8; 8] {
        match self {
            PoolFileKind::Pack => MAGIC_PACK,
            PoolFileKind::Index => MAGIC_INDEX,
        }
    }
}

/// One immutable pool file: its kind and its create-exclusive identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PoolFile {
    pub kind: PoolFileKind,
    pub id: FileId16,
}

/// Why a storage operation failed. Every variant means the selected generation is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// Bytes were refused.
    Wire(WireError),
    /// The file is not in the store.
    NotFound,
    /// The file exists with other bytes (an identity is never rewritten).
    Exists,
    /// Not enough space (or no contiguous run) for the write; nothing selected changed.
    NoSpace,
    /// The backend is read-only (a verify or read-only cache, a reader-only process).
    ReadOnly,
    /// The device or OS refused the operation.
    Io,
    /// The caller's cancellation was observed before the operation completed.
    Cancelled,
}

impl From<WireError> for PoolError {
    fn from(e: WireError) -> Self {
        PoolError::Wire(e)
    }
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolError::Wire(e) => write!(f, "pool bytes refused: {e}"),
            PoolError::NotFound => write!(f, "pool file not found"),
            PoolError::Exists => write!(f, "pool file exists with other bytes"),
            PoolError::NoSpace => write!(f, "no space for the pool write"),
            PoolError::ReadOnly => write!(f, "pool is read-only"),
            PoolError::Io => write!(f, "pool i/o failed"),
            PoolError::Cancelled => write!(f, "pool operation cancelled"),
        }
    }
}

/// A cancellation flag a long operation polls between steps.
pub trait Cancel {
    fn cancelled(&self) -> bool;

    /// Called as a long operation advances, so a caller can show it is alive (feed a watchdog,
    /// yield) without being asked whether to stop.
    fn progress(&self) {}
}

impl Cancel for core::sync::atomic::AtomicBool {
    fn cancelled(&self) -> bool {
        self.load(core::sync::atomic::Ordering::Acquire)
    }
}

/// Never cancelled.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeverCancel;

impl Cancel for NeverCancel {
    fn cancelled(&self) -> bool {
        false
    }
}

/// What a publisher checks besides the selector: the source the candidate was certified against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct SourceFence {
    /// The backend's source mutation sequence read when the candidate's sources were pinned
    /// (MakepadOS: the Store's source generation). The publish is refused once it moved.
    pub sequence: u64,
    /// The effective source seal the candidate's bindings were proved against.
    pub seal: Digest32,
}

/// The outcome of one compare-and-publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The candidate is durably selected.
    Committed { generation: u64 },
    /// Nothing changed: the store held another selector (`observed`; None: none) or the source
    /// fence moved. The writer re-reads, rebases and revalidates; it never replays a stale root.
    Unchanged { observed: Option<SelectorV2> },
    /// The write's durability is unknown (a flush failed after the write began): either selector
    /// may be the durable one. Both closures stay; no further mutation or collection until a
    /// remount reads and verifies the selection.
    Unknown,
}

/// Whether a stage wrote a file or found it already present with identical bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageOutcome {
    Written,
    Present,
}

/// A pinned generation. While it lives, every file the selector it read names (both tuples'
/// closures, cold packs not opened yet included) stays readable.
pub trait PoolLease {
    fn selector(&self) -> &SelectorV2;
}

/// A read-only mapping whose bytes stay immutable for the lifetime of the owner.
pub trait MappedBytes: AsRef<[u8]> + Send + Sync {
    /// Every launch reads `range` again: its pages stay when the process drops the others.
    fn keep_resident(&self, _range: core::ops::Range<usize>) {}
}

/// Reads a pool through pinned generations.
pub trait PoolReader {
    type Lease: PoolLease;

    /// Reads the selector and pins what it names. Ok(None): no selector, a cold store. A selector
    /// that fails to decode is an error, never a cold store: it authorizes no collection.
    fn pin_generation(&self) -> Result<Option<Self::Lease>, PoolError>;

    /// `pin_generation` for a caller that holds a lock of the store which a repair would take: an
    /// error where the store has to be checked first.
    fn pin_unrepaired(&self) -> Result<Option<Self::Lease>, PoolError> { self.pin_generation() }

    /// The length of `file`, which the lease's generations must reach.
    fn file_len(&self, lease: &Self::Lease, file: PoolFile) -> Result<u64, PoolError>;

    /// Backends without file mappings serve the requested ranges through `read_at`.
    #[cfg(any(test, feature = "alloc"))]
    fn map_file(&self, _lease: &Self::Lease, _file: PoolFile) -> Result<Option<alloc::sync::Arc<dyn MappedBytes>>, PoolError> {
        Ok(None)
    }

    /// Fills `out` with the bytes of `file` at `offset`: all of them, or an error.
    fn read_at(&self, lease: &Self::Lease, file: PoolFile, offset: u64, out: &mut [u8]) -> Result<(), PoolError>;
}

/// Writes immutable files for a later publication.
pub trait PoolStager {
    /// A staging transaction. Files it wrote are invisible to collection while it lives; dropping
    /// it releases them, and any no published root reaches become collectable.
    type Stage;

    /// Whether the store keeps its index as a catalog and one page per app ([`page`]), or in one
    /// file ([`index::encode_index`]).
    fn paged_index(&self) -> bool { false }

    fn begin_stage(&self) -> Result<Self::Stage, PoolError>;

    /// Writes `bytes` as the immutable `file`, flushed and verified. A file already present with
    /// identical bytes is `Present`; with other bytes `PoolError::Exists`. Never truncates or
    /// replaces a file.
    fn stage_immutable(&self, stage: &mut Self::Stage, file: PoolFile, bytes: &[u8], cancel: &dyn Cancel) -> Result<StageOutcome, PoolError>;
}

/// Selects generations. One linearization point per store, shared by every writer of it
/// (promotion, imports, upgrades, collection).
pub trait PoolPublisher {
    /// Replaces the selector with `candidate` if the store still holds `expected` (None: no
    /// selector) and `source` is still current. Err: refused before any write, nothing changed.
    fn compare_publish(&self, expected: Option<&SelectorV2>, source: &SourceFence, candidate: &SelectorV2) -> Result<PublishOutcome, PoolError>;
}

// ------------------------------------------------------------ launch vocabulary

/// Why a launch did not run from the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MissReason {
    /// The legacy backend is selected.
    Disabled,
    /// No selector: a cold store.
    ColdStore,
    /// The selector's bytes were refused.
    SelectorInvalid,
    /// The selected index root was refused.
    RootInvalid,
    /// The index requires a feature this build does not read.
    UnknownFeature,
    /// No binding page for this app.
    NoApp,
    /// The app seal differs from the receiver's (source, binary, imports or launch mode).
    SealMismatch,
    /// Built for another target or ABI.
    TargetMismatch,
    /// A required root, data object or import is absent.
    MissingRequired,
    /// A read failed.
    Io,
    Cancelled,
}

impl MissReason {
    const ALL: [MissReason; 11] = [MissReason::Disabled, MissReason::ColdStore, MissReason::SelectorInvalid, MissReason::RootInvalid,
        MissReason::UnknownFeature, MissReason::NoApp, MissReason::SealMismatch, MissReason::TargetMismatch, MissReason::MissingRequired,
        MissReason::Io, MissReason::Cancelled];

    pub const fn as_str(self) -> &'static str {
        match self {
            MissReason::Disabled => "disabled",
            MissReason::ColdStore => "cold-store",
            MissReason::SelectorInvalid => "selector-invalid",
            MissReason::RootInvalid => "root-invalid",
            MissReason::UnknownFeature => "unknown-feature",
            MissReason::NoApp => "no-app",
            MissReason::SealMismatch => "seal-mismatch",
            MissReason::TargetMismatch => "target-mismatch",
            MissReason::MissingRequired => "missing-required",
            MissReason::Io => "io",
            MissReason::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<MissReason> {
        MissReason::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// What probing the pool at launch found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolProbeResult {
    /// No selector: launch from source.
    Cold,
    /// A generation whose root verified. `from_previous`: the current tuple failed and the
    /// advertised previous one matched this app, target and source.
    Selected { selector: SelectorV2, from_previous: bool },
    /// Nothing from the pool runs.
    Refused { reason: MissReason },
}

/// The state of the reflection data (the front) when a launch ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrontStatus {
    /// The launch never needed it.
    NotNeeded,
    Pending,
    Ready,
    Failed,
}

impl FrontStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            FrontStatus::NotNeeded => "not-needed",
            FrontStatus::Pending => "pending",
            FrontStatus::Ready => "ready",
            FrontStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<FrontStatus> {
        [FrontStatus::NotNeeded, FrontStatus::Pending, FrontStatus::Ready, FrontStatus::Failed].into_iter().find(|f| f.as_str() == s)
    }
}

/// One launch's pool verdict, as the JIT host logs it and VM runners, installers and tests parse
/// it (one line, [`LaunchVerdict::LOG_TAG`] first, fields in this order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchVerdict {
    pub version: u32,
    /// None: a hit.
    pub miss: Option<MissReason>,
    /// The generation linked from (0: none).
    pub generation: u64,
    /// Startup roots the app required, linked from the pool, and missing from it.
    pub required: u64,
    pub linked: u64,
    pub missing: u64,
    /// Bodies compiled, demand installs and urgent hydrations before the first present.
    pub compiled: u64,
    pub demand: u64,
    pub urgent: u64,
    pub front: FrontStatus,
    pub first_present_us: Option<u64>,
    pub elapsed_us: u64,
}

impl LaunchVerdict {
    pub const VERSION: u32 = 1;
    pub const LOG_TAG: &'static str = "relax-pool-launch";

    /// A strict warm launch: a hit that linked every required root, compiled, demanded and
    /// hydrated nothing, and whose front did not fail. A zero elapsed time is a valid success.
    pub fn strict_warm(&self) -> bool {
        self.miss.is_none() && self.generation > 0 && self.missing == 0 && self.linked == self.required && self.compiled == 0
            && self.demand == 0 && self.urgent == 0 && self.front != FrontStatus::Failed
    }

    /// The verdict in `line`: [`LaunchVerdict::LOG_TAG`] and the fields `Display` writes, in its
    /// order; anything before the tag (a log prefix) is skipped. A missing, extra, reordered or
    /// unreadable field is refused.
    pub fn parse(line: &str) -> Result<LaunchVerdict, WireError> {
        let bad = |field| WireError::Invalid { field };
        let at = line.find(LaunchVerdict::LOG_TAG).ok_or(bad("launch tag"))?;
        let mut it = line[at + LaunchVerdict::LOG_TAG.len()..].split_ascii_whitespace();
        let version = it.next().and_then(|v| v.strip_prefix('v')).and_then(|v| v.parse().ok()).ok_or(bad("launch version"))?;
        if version != LaunchVerdict::VERSION {
            return Err(WireError::BadVersion { found: version });
        }
        let miss = match it.next().ok_or(bad("launch outcome"))? {
            "hit" => None,
            m => Some(m.strip_prefix("miss=").and_then(MissReason::parse).ok_or(bad("launch outcome"))?),
        };
        let mut field = |name: &'static str| it.next().and_then(|t| t.strip_prefix(name)).and_then(|t| t.strip_prefix('=')).ok_or(bad(name));
        let num = |v: &str, name| v.parse::<u64>().map_err(|_| bad(name));
        let generation = num(field("gen")?, "gen")?;
        let required = num(field("required")?, "required")?;
        let linked = num(field("linked")?, "linked")?;
        let missing = num(field("missing")?, "missing")?;
        let compiled = num(field("compiled")?, "compiled")?;
        let demand = num(field("demand")?, "demand")?;
        let urgent = num(field("urgent")?, "urgent")?;
        let front = FrontStatus::parse(field("front")?).ok_or(bad("front"))?;
        let first_present_us = match field("first_present_us")? {
            "-" => None,
            v => Some(num(v, "first_present_us")?),
        };
        let elapsed_us = num(field("elapsed_us")?, "elapsed_us")?;
        if it.next().is_some() {
            return Err(bad("launch trailing field"));
        }
        Ok(LaunchVerdict { version, miss, generation, required, linked, missing, compiled, demand, urgent, front, first_present_us, elapsed_us })
    }
}

impl fmt::Display for LaunchVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} v{} ", LaunchVerdict::LOG_TAG, self.version)?;
        match self.miss {
            None => write!(f, "hit")?,
            Some(m) => write!(f, "miss={}", m.as_str())?,
        }
        write!(f, " gen={} required={} linked={} missing={} compiled={} demand={} urgent={} front={} first_present_us=",
            self.generation, self.required, self.linked, self.missing, self.compiled, self.demand, self.urgent, self.front.as_str())?;
        match self.first_present_us {
            None => write!(f, "-")?,
            Some(us) => write!(f, "{us}")?,
        }
        write!(f, " elapsed_us={}", self.elapsed_us)
    }
}
