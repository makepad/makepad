#![forbid(unsafe_code)]
//! `jit-cache.pack`: a warm Relax JIT cache for a release, so the first boot after an install
//! starts from code compiled ahead instead of compiling for minutes. Relax stays the developer
//! JIT it is: the cache holds only the two persistent caches its own `/cache` holds after a boot
//! (the code pool and its sealed CodeDB generations, [`is_warm_key`]), each checked by the JIT
//! against the sources, the JIT build and the host ABI before any of it is used, so live editing
//! works as after any warm boot.
//!
//! ```text
//! entry  = MKPLZ401 container (block CRCs, payload SHA-256) around the table
//! table  = "MKPJCP01" | version: u32 LE | count: u32 LE | record * count
//! record = key_len: u16 LE | value_len: u32 LE | key (ASCII) | value
//! ```
//!
//! The table is canonical: keys in strictly ascending byte order (so no duplicates), every key a
//! store path under `/cache/` (see [`check_key`]), and nothing after the last record. Reading
//! trusts nothing: the container's checks first, then every length against what is left.
//!
//! `MKPJCP02` carries a v2 code pool generation (`/cache/code/`). It streams, so neither side
//! holds the archive or a whole pack, and its totals are u64. An `MKPJCP01` installer table carries
//! only CodeDB files as store keys ([`JitCache`]). Neither decoder accepts the other's bytes.
//!
//! ```text
//! head    "MKPJCP02" | version: u32 = 2 | flags: u32 = 0 | entries: u64 | total_len: u64
//!         | chunk_len: u64 | root: GenTuple (64) | zero: u32 | crc32 of the head before it
//! table   entry * entries | crc32 of the table
//! entry   kind: u16 (1 index root, 2 pack, 3 meta, 4 image) | flags: u16 = 0 | zero: u32 | id: [16]
//!         | len: u64 | sha256: [32]
//! body    per entry, in table order: chunks of min(chunk_len, left) bytes, each
//!         len: u32 | crc32: u32 | bytes
//! trailer "MKPJCPZ2" | sha256 of every byte before the trailer
//! ```
//!
//! The root comes first, followed by packs in strictly ascending id order.
//! A paged root then carries a file per image in catalog order. Both forms
//! end with optional release qualifications. Each entry is independently
//! bounded and authenticated. The receiver derives its next selector.

use alloc::{format, string::{String, ToString}, vec::Vec};
use crate::hal::HalError;
use crate::lz4_boot;
use crate::jit_manifest::{fits_store_put, release_closure_digest, warm_pairing_digest, PoolKey, PoolTarget, ReleaseQualification, VecWriter,
    POOL_SELECTOR_KEY};
use crate::ota::{Sha256, STORE_PUT_MAX_BYTES};
use crate::pool_wire::fast::FastColdRow;
use crate::pool_wire::frame::{lz4_decode, FrameDirEntry, PackLayout, PackSection, PackTables, RecordEntry};
use crate::pool_wire::index::{encode_index, sha256 as index_sha256, AppEntry, Binding, DataEntry, FunctionEntry, Index, PackEntry, Page, Section};
use crate::pool_wire::page::{encode_catalog, encode_page, index_schema, page_head_len, seal_digest, Catalog, PageEntry, PageKind, PageTables,
    StoredSection, PAGED_SCHEMA};
use crate::pool_wire::recipe::{AppKey, AppRecipe, Ordinals};
use crate::pool_wire::record::{startup, DataRecord, Record, RecordKind, StampedFnRecord, TargetArch};
use crate::pool_wire::{crc32_ieee, crc32_ieee_update, to_usize, Cancel, Digest32, FileHeader, FileId16, FrameLocator, GenTuple, NeverCancel,
    PoolError, PoolFeatureFlags, PoolFile, PoolFileKind, PoolLease, PoolReader, PublishOutcome, SectionEncoding, SelectorV2, SourceFence,
    WireError, WireReader, WireWriter, SELECTOR_LEN};
use crate::store::{BlockDevice, KvChunk, KvSnapshot, Store, STORE_MAX_KEY_LEN};
use core::ops::Range;

mod launch;
mod images;
pub(crate) use images::{inspect_stored_image, EntryBytes, Imported, Transfer};
use images::PageStore;

pub const MAGIC: &[u8; 8] = b"MKPJCP01";
pub const VERSION: u32 = 1;
/// Every key lives under this store prefix.
pub const PREFIX: &str = "/cache/";
/// The code pool's files: `selector.bin`, and what it selects in `indices/` and `packs/`.
pub const POOL_DIR: &str = "/cache/code/";
/// The sealed CodeDB generations: `<seal hex>/root` and its `<hex>.meta` segments.
pub const CODEDB_DIR: &str = "/cache/codedb/";
/// Reject oversized table declarations before allocating the decompression buffer.
pub const MAX_TABLE_BYTES: u64 = 4 << 30;
const HEAD: usize = 16;
const RECORD_HEAD: usize = 6;

/// A store key the cache may carry: at most `STORE_MAX_KEY_LEN` bytes of printable ASCII under
/// `/cache/`, with no `..` anywhere, no backslash and no empty path segment.
pub fn check_key(key: &str) -> Result<(), String> {
    let ok = key.len() > PREFIX.len()
        && key.len() <= STORE_MAX_KEY_LEN
        && key.starts_with(PREFIX)
        && !key.contains("..")
        && key.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
        && key[1..].split('/').all(|seg| !seg.is_empty() && seg != ".");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "unsafe cache key {key:?}: use up to {STORE_MAX_KEY_LEN} printable ASCII bytes under {PREFIX} (no .., no \\, no empty segment)"
        ))
    }
}

/// A release carries exactly the two persistent JIT caches: the code pool ([`POOL_DIR`]) and
/// its sealed CodeDB generations ([`CODEDB_DIR`]). Everything else under `/cache/` (the time
/// zone, retired boot files, Relax stores) stays on the scope it was made on, and so do
/// half-written `.tmp` files.
pub fn is_warm_key(key: &str) -> bool {
    if key == POOL_SELECTOR_KEY || crate::jit_manifest::parse_pool_key(key).is_some() { return true; }
    let Some((seal, file)) = key.strip_prefix(CODEDB_DIR).and_then(|path| path.split_once('/')) else { return false };
    let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    digest(seal) && (file == "root" || file.strip_suffix(".meta").is_some_and(digest))
}

/// Builds a table: keys go in strictly ascending order, each value written in place.
pub struct TableWriter {
    buf: Vec<u8>,
    count: u32,
    last: Option<String>,
}

impl Default for TableWriter {
    fn default() -> Self {
        let mut buf = MAGIC.to_vec();
        buf.extend(VERSION.to_le_bytes());
        buf.extend(0u32.to_le_bytes());
        Self { buf, count: 0, last: None }
    }
}

impl TableWriter {
    /// Appends `key` with a `len`-byte value that `fill` writes (a store read lands in place).
    pub fn push_with(&mut self, key: &str, len: usize, fill: impl FnOnce(&mut [u8]) -> Result<(), String>) -> Result<(), String> {
        check_key(key)?;
        if let Some(last) = &self.last {
            if key.as_bytes() <= last.as_bytes() {
                return Err(format!("cache key {key:?} after {last:?}: keys go in strictly ascending order, once each"));
            }
        }
        let value_len = u32::try_from(len).map_err(|_| format!("{key}: {len} bytes is more than a store value holds"))?;
        self.count = self.count.checked_add(1).ok_or("too many cache keys")?;
        self.buf.extend((key.len() as u16).to_le_bytes());
        self.buf.extend(value_len.to_le_bytes());
        self.buf.extend(key.as_bytes());
        let at = self.buf.len();
        self.buf.resize(at + len, 0);
        fill(&mut self.buf[at..]).map_err(|e| format!("{key}: {e}"))?;
        self.last = Some(key.to_string());
        Ok(())
    }

    pub fn push(&mut self, key: &str, value: &[u8]) -> Result<(), String> {
        self.push_with(key, value.len(), |out| {
            out.copy_from_slice(value);
            Ok(())
        })
    }

    /// The table bytes: at least one key.
    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        if self.count == 0 {
            return Err("a JIT cache holds at least one key".into());
        }
        self.buf[12..HEAD].copy_from_slice(&self.count.to_le_bytes());
        Ok(self.buf)
    }
}

/// A checked table: its bytes and where each key and value sits in them.
pub struct JitCache {
    table: Vec<u8>,
    records: Vec<(Range<usize>, Range<usize>)>,
}

impl core::fmt::Debug for JitCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("JitCache").field("keys", &self.len()).field("value_bytes", &self.value_bytes()).finish()
    }
}

impl JitCache {
    /// The table inside an `MKPLZ401` container (its block CRCs and payload SHA-256 checked).
    pub fn unpack(container: &[u8]) -> Result<Self, String> {
        let bad = |e| format!("invalid MKPLZ401 container: {e:?}");
        let header = lz4_boot::parse_header(container, MAX_TABLE_BYTES).map_err(bad)?;
        let len = usize::try_from(header.uncompressed_len).map_err(|_| "MKPLZ401 container too large")?;
        let mut table = Vec::new();
        table.try_reserve_exact(len).map_err(|_| "cannot allocate JIT cache table")?;
        table.resize(len, 0);
        lz4_boot::decompress_image(container, &mut table, MAX_TABLE_BYTES).map_err(bad)?;
        Self::decode(table)
    }

    /// A CodeDB-only installer table cannot bypass the pool archive's admission checks.
    pub fn unpack_codedb(container: &[u8]) -> Result<Self, String> {
        let cache = Self::unpack(container)?;
        if let Some((key, _)) = cache.iter().find(|(k, _)| !k.starts_with(CODEDB_DIR) || !is_warm_key(k)) {
            return Err(format!("{key} is not a JIT cache key for MKPJCP01: expected only {CODEDB_DIR}"));
        }
        Ok(cache)
    }

    /// Checks a table: magic and version, every length against what is left, every key, the
    /// order, and nothing after the last record.
    pub fn decode(table: Vec<u8>) -> Result<Self, String> {
        let u32_at = |at: usize| u32::from_le_bytes(table[at..at + 4].try_into().unwrap());
        if table.len() < HEAD || &table[..8] != MAGIC {
            return Err("not a JIT cache table (missing MKPJCP01 magic)".into());
        }
        if u32_at(8) != VERSION {
            return Err(format!("JIT cache table version {} (this tool reads {VERSION})", u32_at(8)));
        }
        let count = u32_at(12) as usize;
        if count == 0 {
            return Err("a JIT cache holds at least one key".into());
        }
        // Each record takes at least its head and a key: a count past that is refused unallocated.
        if count > (table.len() - HEAD) / (RECORD_HEAD + PREFIX.len() + 1) {
            return Err(format!("{count} keys cannot fit in a {} byte table", table.len()));
        }
        let mut records: Vec<(Range<usize>, Range<usize>)> = Vec::with_capacity(count);
        let mut at = HEAD;
        for i in 0..count {
            let head = table.get(at..at + RECORD_HEAD).ok_or_else(|| format!("record {i} is truncated"))?;
            let key_len = u16::from_le_bytes([head[0], head[1]]) as usize;
            let value_len = u32::from_le_bytes(head[2..6].try_into().unwrap()) as usize;
            let key = at + RECORD_HEAD..at + RECORD_HEAD + key_len;
            let value = key.end..key.end.checked_add(value_len).ok_or_else(|| format!("record {i}: length overflows"))?;
            if value.end > table.len() {
                return Err(format!("record {i} runs past the end of the table"));
            }
            let name = core::str::from_utf8(&table[key.clone()]).map_err(|_| format!("record {i}: key is not text"))?;
            check_key(name)?;
            if let Some((prev, _)) = records.last() {
                let prev = &table[prev.clone()];
                if prev == name.as_bytes() {
                    return Err(format!("duplicate cache key {name:?}"));
                }
                if prev > name.as_bytes() {
                    return Err(format!("cache key {name:?} is out of order: keys go in ascending order"));
                }
            }
            at = value.end;
            records.push((key, value));
        }
        if at != table.len() {
            return Err(format!("{} bytes after the last record", table.len() - at));
        }
        Ok(Self { table, records })
    }

    /// The table bytes, as `TableWriter::finish` writes them.
    pub fn table(&self) -> &[u8] {
        &self.table
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The bytes of every value together.
    pub fn value_bytes(&self) -> u64 {
        self.records.iter().map(|(_, v)| v.len() as u64).sum()
    }

    /// Every key and its value, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.records.iter().map(|(k, v)| (core::str::from_utf8(&self.table[k.clone()]).unwrap(), &self.table[v.clone()]))
    }

    /// Publish the pool selector only after every other write succeeds: a torn install
    /// selects nothing. Callers replacing an existing cache must drop the previous selector first.
    pub fn unpack_selector_last<E>(&self, mut write: impl FnMut(&str, &[u8]) -> Result<(), E>) -> Result<(), E> {
        let mut selector = None;
        for (key, value) in self.iter() {
            if key == POOL_SELECTOR_KEY {
                selector = Some(value);
            } else {
                write(key, value)?;
            }
        }
        if let Some(value) = selector {
            write(POOL_SELECTOR_KEY, value)?;
        }
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

// ------------------------------------------------------------ MKPJCP02: the v2 pool transport

pub const V2_MAGIC: [u8; 8] = *b"MKPJCP02";
pub const V2_VERSION: u32 = 2;
/// The trailer's magic.
pub const V2_END: [u8; 8] = *b"MKPJCPZ2";
pub const V2_HEAD_LEN: usize = 112;
pub const V2_ENTRY_LEN: usize = 64;
pub const V2_TRAILER_LEN: usize = 8 + Digest32::LEN;
const V2_CHUNK_HEAD_LEN: usize = 8;
/// Physical chunk sizes: a power of two in this range. This bounds the receiver's buffering,
/// never an entry's or the archive's size.
pub const V2_MIN_CHUNK: u64 = 4 << 10;
pub const V2_MAX_CHUNK: u64 = 16 << 20;
pub const V2_DEFAULT_CHUNK: u64 = 1 << 20;
const STREAM_PIECE: usize = 64 << 10;

/// Why a v2 archive, export or import was refused. A refusal never changes the receiver's
/// selected generation. An import stages inside one store transaction and commits only after
/// the whole archive has checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveError {
    /// Malformed bytes: a magic, version, flag, length, order or table rule.
    Wire(WireError),
    /// The stream ended before its trailer.
    Truncated,
    /// Bytes after the trailer.
    Trailing,
    /// A chunk checksum or an entry or archive digest differs from what was declared.
    Digest(&'static str),
    /// An entry the exported root does not reference.
    Extra(&'static str),
    /// A pack the root references is not in the archive.
    MissingPack(FileId16),
    /// An entry exceeds its table, file or StorePut limit.
    TooLarge { len: u64 },
    /// An app the receiver's target does not boot warm (another target or app).
    AppRefused(AppKey),
    /// The receiver holds another selector than the one expected.
    Stale,
    /// Two definitions of one identity disagree (a pack, a function or a data object).
    Conflict(&'static str),
    /// A pool file exists in the store with other bytes. Ids are never rewritten.
    Exists(PoolKey),
    Store(HalError),
    Pool(PoolError),
    /// The source or sink failed.
    Io,
    Cancelled,
}

impl From<WireError> for ArchiveError {
    fn from(e: WireError) -> Self {
        ArchiveError::Wire(e)
    }
}

impl From<HalError> for ArchiveError {
    fn from(e: HalError) -> Self {
        ArchiveError::Store(e)
    }
}

impl From<PoolError> for ArchiveError {
    fn from(e: PoolError) -> Self {
        match e {
            PoolError::Wire(w) => ArchiveError::Wire(w),
            PoolError::Cancelled => ArchiveError::Cancelled,
            other => ArchiveError::Pool(other),
        }
    }
}

impl core::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ArchiveError::Wire(e) => write!(f, "malformed pool archive: {e}"),
            ArchiveError::Truncated => write!(f, "the pool archive ends early"),
            ArchiveError::Trailing => write!(f, "bytes after the pool archive's trailer"),
            ArchiveError::Digest(what) => write!(f, "{what} digest mismatch"),
            ArchiveError::Extra(what) => write!(f, "extra entry: {what}"),
            ArchiveError::MissingPack(id) => write!(f, "the root references pack {id:?}, which is missing"),
            ArchiveError::TooLarge { len } => write!(f, "a {len}-byte entry exceeds its storage limit"),
            ArchiveError::AppRefused(key) => write!(f, "this receiver does not boot app {:?} warm", key.app_id_digest),
            ArchiveError::Stale => write!(f, "the receiver holds another generation than expected"),
            ArchiveError::Conflict(what) => write!(f, "conflicting definitions of a {what}"),
            ArchiveError::Exists(key) => write!(f, "{key} exists with other bytes"),
            ArchiveError::Store(e) => write!(f, "store: {e:?}"),
            ArchiveError::Pool(e) => write!(f, "{e}"),
            ArchiveError::Io => write!(f, "pool archive i/o failed"),
            ArchiveError::Cancelled => write!(f, "cancelled"),
        }
    }
}

fn invalid(field: &'static str) -> ArchiveError {
    ArchiveError::Wire(WireError::Invalid { field })
}

fn check_cancel(cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    cancel.progress();
    if cancel.cancelled() { Err(ArchiveError::Cancelled) } else { Ok(()) }
}

pub(crate) fn wire_sha(bytes: &[u8]) -> Digest32 {
    Digest32(Sha256::digest(bytes))
}

pub(crate) struct WireSha;

struct StreamSha(Sha256);

impl crate::pool_wire::frame::Sha256Hasher for StreamSha {
    fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    fn finalize(self: alloc::boxed::Box<Self>) -> Digest32 {
        Digest32(self.0.finalize())
    }
}

impl crate::pool_wire::frame::Sha256 for WireSha {
    fn sha256(&self, bytes: &[u8]) -> Digest32 {
        wire_sha(bytes)
    }
    fn hasher(&self) -> Option<alloc::boxed::Box<dyn crate::pool_wire::frame::Sha256Hasher>> {
        Some(alloc::boxed::Box::new(StreamSha(Sha256::new())))
    }
}

fn wire_sha_parts(parts: &[&[u8]]) -> Digest32 {
    let mut sha = Sha256::new();
    for part in parts { sha.update(part); }
    Digest32(sha.finalize())
}

fn alloc_bytes(len: u64) -> Result<Vec<u8>, ArchiveError> {
    let len = to_usize(len, "allocation")?;
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
    v.resize(len, 0);
    Ok(v)
}

fn push<T>(v: &mut Vec<T>, item: T) -> Result<(), ArchiveError> {
    v.try_reserve(1).map_err(|_| WireError::NoRoom { at: v.len(), need: 1 })?;
    v.push(item);
    Ok(())
}

/// A v2 archive's head: how many entries, their total length (u64), the physical chunk size,
/// and the exported generation's root. A receiver never selects that root as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V2Head {
    pub entries: u64,
    pub total_len: u64,
    pub chunk_len: u64,
    pub root: GenTuple,
}

impl V2Head {
    pub fn encode(&self) -> [u8; V2_HEAD_LEN] {
        let mut b = [0; V2_HEAD_LEN];
        b[0..8].copy_from_slice(&V2_MAGIC);
        b[8..12].copy_from_slice(&V2_VERSION.to_le_bytes());
        b[16..24].copy_from_slice(&self.entries.to_le_bytes());
        b[24..32].copy_from_slice(&self.total_len.to_le_bytes());
        b[32..40].copy_from_slice(&self.chunk_len.to_le_bytes());
        b[40..48].copy_from_slice(&self.root.generation.to_le_bytes());
        b[48..64].copy_from_slice(&self.root.index_id.0);
        b[64..72].copy_from_slice(&self.root.root_len.to_le_bytes());
        b[72..104].copy_from_slice(&self.root.root_sha256.0);
        let crc = crc32_ieee(&b[..108]);
        b[108..112].copy_from_slice(&crc.to_le_bytes());
        b
    }

    /// Checks in this order: magic, version, checksum, flags, reserved bytes, then the fields.
    pub fn decode(b: &[u8; V2_HEAD_LEN]) -> Result<Self, WireError> {
        let mut r = WireReader::new(b);
        let magic = r.array::<8>()?;
        if magic != V2_MAGIC {
            return Err(WireError::BadMagic { found: magic });
        }
        let version = r.u32()?;
        if version != V2_VERSION {
            return Err(WireError::BadVersion { found: version });
        }
        let stored = u32::from_le_bytes([b[108], b[109], b[110], b[111]]);
        let computed = crc32_ieee(&b[..108]);
        if stored != computed {
            return Err(WireError::BadChecksum { stored, computed });
        }
        if r.u32()? != 0 {
            return Err(WireError::Reserved { field: "archive flags" });
        }
        let head = V2Head {
            entries: r.u64()?, total_len: r.u64()?, chunk_len: r.u64()?,
            root: GenTuple { generation: r.u64()?, index_id: FileId16(r.array()?), root_len: r.u64()?, root_sha256: Digest32(r.array()?) },
        };
        r.zeros(4, "archive reserved")?;
        r.u32()?;
        r.finish()?;
        head.validate()?;
        Ok(head)
    }

    fn validate(&self) -> Result<(), WireError> {
        if self.entries == 0 {
            return Err(WireError::Invalid { field: "archive entries" });
        }
        if !self.chunk_len.is_power_of_two() || !(V2_MIN_CHUNK..=V2_MAX_CHUNK).contains(&self.chunk_len) {
            return Err(WireError::Invalid { field: "archive chunk" });
        }
        SelectorV2::new(self.root, None)?;
        Ok(())
    }
}

/// What an entry carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum V2Kind {
    /// The exported generation's index root (exactly one, first).
    Index,
    /// A pack the root references.
    Pack,
    /// One packed image, in the order of the catalog, after all packs.
    Page,
    /// Release qualifications for the root's apps (at most one, last).
    Meta,
}

impl V2Kind {
    const fn tag(self) -> u16 {
        match self {
            V2Kind::Index => 1,
            V2Kind::Pack => 2,
            V2Kind::Meta => 3,
            V2Kind::Page => 4,
        }
    }

    fn from_tag(tag: u16) -> Result<Self, WireError> {
        match tag {
            1 => Ok(V2Kind::Index),
            2 => Ok(V2Kind::Pack),
            3 => Ok(V2Kind::Meta),
            4 => Ok(V2Kind::Page),
            tag => Err(WireError::UnknownTag { field: "archive entry kind", tag: tag.into() }),
        }
    }
}

/// One table row: `kind: u16, flags: u16 = 0, reserved: u32 = 0, id: [16], len: u64, sha256: [32]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V2Entry {
    pub kind: V2Kind,
    /// The pool file's id (zero for meta).
    pub id: FileId16,
    pub len: u64,
    pub sha256: Digest32,
}

impl V2Entry {
    pub fn encode(&self) -> [u8; V2_ENTRY_LEN] {
        let mut b = [0; V2_ENTRY_LEN];
        b[0..2].copy_from_slice(&self.kind.tag().to_le_bytes());
        b[8..24].copy_from_slice(&self.id.0);
        b[24..32].copy_from_slice(&self.len.to_le_bytes());
        b[32..64].copy_from_slice(&self.sha256.0);
        b
    }

    pub fn decode(b: &[u8; V2_ENTRY_LEN]) -> Result<Self, WireError> {
        let mut r = WireReader::new(b);
        let kind = V2Kind::from_tag(r.u16()?)?;
        if r.u16()? != 0 {
            return Err(WireError::Reserved { field: "archive entry flags" });
        }
        r.zeros(4, "archive entry reserved")?;
        let entry = V2Entry { kind, id: FileId16(r.array()?), len: r.u64()?, sha256: Digest32(r.array()?) };
        r.finish()?;
        Ok(entry)
    }

    /// The pool file an index or pack entry installs as. A meta entry installs nothing.
    pub fn pool_file(&self) -> Option<PoolFile> {
        match self.kind {
            V2Kind::Index | V2Kind::Page => Some(PoolFile { kind: PoolFileKind::Index, id: self.id }),
            V2Kind::Pack => Some(PoolFile { kind: PoolFileKind::Pack, id: self.id }),
            V2Kind::Meta => None,
        }
    }

    pub fn key(&self) -> Option<PoolKey> {
        self.pool_file().map(PoolKey::of)
    }
}

/// The table rules. There is exactly one index root, first, matching the head's root. Packs
/// follow in strictly ascending id order, then any image pages, and
/// an optional meta entry with a zero id. Every entry is nonempty and
/// the lengths sum to the head's total.
pub fn check_v2_table(head: &V2Head, entries: &[V2Entry]) -> Result<(), ArchiveError> {
    head.validate()?;
    if entries.len() as u64 != head.entries {
        return Err(invalid("archive entries"));
    }
    let root = &head.root;
    match entries.first() {
        Some(e) if e.kind == V2Kind::Index => {
            if (e.id, e.len, e.sha256) != (root.index_id, root.root_len, root.root_sha256) {
                return Err(invalid("root entry"));
            }
        }
        _ => return Err(invalid("first entry")),
    }
    let mut total = 0u64;
    let mut last_pack: Option<FileId16> = None;
    let mut pages = false;
    for (i, e) in entries.iter().enumerate() {
        if e.len == 0 {
            return Err(invalid("empty entry"));
        }
        total = total.checked_add(e.len).ok_or(WireError::Overflow { field: "archive total" })?;
        match e.kind {
            V2Kind::Index if i > 0 => return Err(ArchiveError::Extra("second index root")),
            V2Kind::Index => {}
            V2Kind::Page => {
                if e.id.is_zero() || e.id == root.index_id { return Err(invalid("page id")); }
                pages = true;
            }
            V2Kind::Pack => {
                if pages { return Err(invalid("entry order")); }
                if e.id.is_zero() {
                    return Err(invalid("pack id"));
                }
                match last_pack {
                    Some(prev) if prev == e.id => return Err(invalid("duplicate entry")),
                    Some(prev) if prev > e.id => return Err(invalid("unsorted entry")),
                    _ => last_pack = Some(e.id),
                }
            }
            V2Kind::Meta => {
                if i + 1 != entries.len() {
                    return Err(invalid("entry order"));
                }
                if !e.id.is_zero() {
                    return Err(invalid("meta id"));
                }
            }
        }
        let fits = match e.key() {
            // Index and page chunks travel directly in the archive stream.
            // A staged file has a u32 length in the Store.
            Some(_) if e.kind == V2Kind::Index => e.len <= MAX_TABLE_BYTES,
            Some(_) if e.kind == V2Kind::Page => e.len <= MAX_TABLE_BYTES && u32::try_from(e.len).is_ok(),
            Some(key) => fits_store_put(key.as_bytes(), e.len),
            None => e.len <= STORE_PUT_MAX_BYTES as u64,
        };
        if !fits {
            return Err(ArchiveError::TooLarge { len: e.len });
        }
    }
    if total != head.total_len {
        return Err(invalid("archive total"));
    }
    Ok(())
}

/// A byte stream an archive is read from.
pub trait ArchiveSource {
    /// Reads up to `buf.len()` bytes into `buf` and returns how many. It returns 0 only at the end.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ArchiveError>;

    /// An independent view of the remaining immutable input, for preflight
    /// readback after consuming a page. Forward-only sources need no view.
    fn preflight_bytes<'a>(&self) -> Option<&'a [u8]> where Self: 'a { None }
}

impl ArchiveSource for &[u8] {
    fn preflight_bytes<'a>(&self) -> Option<&'a [u8]> where Self: 'a { Some(*self) }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ArchiveError> {
        let n = buf.len().min(self.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

/// A byte sink an archive is written to.
pub trait ArchiveSink {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ArchiveError>;
}

impl ArchiveSink for Vec<u8> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
        self.try_reserve(bytes.len()).map_err(|_| WireError::NoRoom { at: self.len(), need: bytes.len() })?;
        self.extend_from_slice(bytes);
        Ok(())
    }
}

fn take(src: &mut impl ArchiveSource, sha: &mut Sha256, out: &mut [u8]) -> Result<(), ArchiveError> {
    let mut at = 0;
    while at < out.len() {
        let n = src.read(&mut out[at..])?;
        if n == 0 {
            return Err(ArchiveError::Truncated);
        }
        at = at.checked_add(n).filter(|&end| end <= out.len()).ok_or(ArchiveError::Io)?;
    }
    sha.update(out);
    Ok(())
}

fn put(sink: &mut impl ArchiveSink, sha: &mut Sha256, bytes: &[u8]) -> Result<(), ArchiveError> {
    sha.update(bytes);
    sink.write(bytes)
}

/// Reads a v2 archive as a stream, holding one table and no entry. The head, the table and its
/// checksum are checked on open. Each entry's bytes come in order through [`V2Reader::read`];
/// [`V2Reader::end_entry`] checks its digest. [`V2Reader::finish`] checks the trailer's digest
/// of every byte before it, and the end of the stream.
pub struct V2Reader<S> {
    src: S,
    head: V2Head,
    entries: Vec<V2Entry>,
    at: usize,
    left: u64,
    chunk_left: usize,
    chunk_crc: u32,
    chunk_run: u32,
    entry_sha: Sha256,
    archive_sha: Sha256,
}

impl<S: ArchiveSource> V2Reader<S> {
    pub fn open(mut src: S) -> Result<Self, ArchiveError> {
        let mut archive_sha = Sha256::new();
        let mut raw = [0; V2_HEAD_LEN];
        take(&mut src, &mut archive_sha, &mut raw)?;
        let head = V2Head::decode(&raw)?;
        let mut entries = Vec::new();
        let mut crc = 0;
        for _ in 0..head.entries {
            let mut row = [0; V2_ENTRY_LEN];
            take(&mut src, &mut archive_sha, &mut row)?;
            crc = crc32_ieee_update(crc, &row);
            push(&mut entries, V2Entry::decode(&row)?)?;
        }
        let mut stored = [0; 4];
        take(&mut src, &mut archive_sha, &mut stored)?;
        let stored = u32::from_le_bytes(stored);
        if stored != crc {
            return Err(WireError::BadChecksum { stored, computed: crc }.into());
        }
        check_v2_table(&head, &entries)?;
        let left = entries[0].len;
        Ok(V2Reader { src, head, entries, at: 0, left, chunk_left: 0, chunk_crc: 0, chunk_run: 0, entry_sha: Sha256::new(), archive_sha })
    }

    pub fn head(&self) -> &V2Head {
        &self.head
    }

    pub fn entries(&self) -> &[V2Entry] {
        &self.entries
    }

    /// The entry [`V2Reader::read`] reads from (None after the last).
    pub fn current(&self) -> Option<&V2Entry> {
        self.entries.get(self.at)
    }

    /// Fills `out` with the current entry's next bytes. It never reads past the entry's end.
    pub fn read(&mut self, mut out: &mut [u8]) -> Result<(), ArchiveError> {
        if self.at >= self.entries.len() || out.len() as u64 > self.left {
            return Err(invalid("entry read"));
        }
        while !out.is_empty() {
            if self.chunk_left == 0 {
                let mut h = [0; V2_CHUNK_HEAD_LEN];
                take(&mut self.src, &mut self.archive_sha, &mut h)?;
                let len = u64::from(u32::from_le_bytes([h[0], h[1], h[2], h[3]]));
                if len != self.left.min(self.head.chunk_len) {
                    return Err(invalid("chunk length"));
                }
                self.chunk_left = to_usize(len, "chunk length")?;
                self.chunk_crc = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
                self.chunk_run = 0;
            }
            let n = out.len().min(self.chunk_left);
            let (now, rest) = core::mem::take(&mut out).split_at_mut(n);
            take(&mut self.src, &mut self.archive_sha, now)?;
            self.chunk_run = crc32_ieee_update(self.chunk_run, now);
            self.entry_sha.update(now);
            self.chunk_left -= n;
            self.left -= n as u64;
            if self.chunk_left == 0 && self.chunk_run != self.chunk_crc {
                return Err(ArchiveError::Digest("chunk"));
            }
            out = rest;
        }
        Ok(())
    }

    /// Reads the rest of the current entry through `buf`, handing each piece to `each`.
    pub fn read_with(&mut self, buf: &mut [u8], mut each: impl FnMut(&[u8]) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
        if buf.is_empty() {
            return Err(invalid("entry buffer"));
        }
        while self.left > 0 {
            let n = buf.len().min(to_usize(self.left, "entry length").unwrap_or(usize::MAX));
            self.read(&mut buf[..n])?;
            each(&buf[..n])?;
        }
        Ok(())
    }

    /// Reads the whole current entry and ends it.
    pub fn read_vec(&mut self) -> Result<Vec<u8>, ArchiveError> {
        // Reserve once but only touch memory as the chunks arrive. A truncated
        // archive cannot force the whole declared table to be zero-filled.
        let len = to_usize(self.left, "entry length")?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
        while bytes.len() < len {
            let at = bytes.len();
            bytes.resize(at + (len - at).min(STREAM_PIECE), 0);
            self.read(&mut bytes[at..])?;
        }
        self.end_entry()?;
        Ok(bytes)
    }

    /// Ends the current entry: every byte read, and its SHA-256 the table's. Returns the entry.
    pub fn end_entry(&mut self) -> Result<V2Entry, ArchiveError> {
        let e = *self.entries.get(self.at).ok_or(invalid("entry end"))?;
        if self.left != 0 {
            return Err(invalid("entry end"));
        }
        if Digest32(core::mem::replace(&mut self.entry_sha, Sha256::new()).finalize()) != e.sha256 {
            return Err(ArchiveError::Digest("entry"));
        }
        self.at += 1;
        self.left = self.entries.get(self.at).map_or(0, |next| next.len);
        Ok(e)
    }

    /// After the last entry: the trailer (magic and the SHA-256 of every byte before it), then
    /// the end of the stream. Returns that digest.
    pub fn finish(mut self) -> Result<Digest32, ArchiveError> {
        if self.at != self.entries.len() {
            return Err(invalid("archive end"));
        }
        let digest = Digest32(self.archive_sha.clone().finalize());
        let mut trailer = [0; V2_TRAILER_LEN];
        take(&mut self.src, &mut Sha256::new(), &mut trailer)?;
        if trailer[..8] != V2_END {
            return Err(invalid("archive trailer"));
        }
        if trailer[8..] != digest.0 {
            return Err(ArchiveError::Digest("archive"));
        }
        if self.src.read(&mut [0])? != 0 {
            return Err(ArchiveError::Trailing);
        }
        Ok(digest)
    }
}

/// Writes a v2 archive as a stream: the table up front from declared lengths and digests,
/// then each entry's bytes in chunks. One chunk is buffered for its checksum.
pub struct V2Writer<W> {
    sink: W,
    chunk_len: u64,
    entries: Vec<V2Entry>,
    at: usize,
    left: u64,
    chunk: Vec<u8>,
    chunk_target: usize,
    entry_sha: Sha256,
    archive_sha: Sha256,
}

impl<W: ArchiveSink> V2Writer<W> {
    pub fn new(mut sink: W, chunk_len: u64, root: GenTuple, entries: Vec<V2Entry>) -> Result<Self, ArchiveError> {
        let total_len = entries.iter().try_fold(0u64, |sum, e| sum.checked_add(e.len)).ok_or(WireError::Overflow { field: "archive total" })?;
        let head = V2Head { entries: entries.len() as u64, total_len, chunk_len, root };
        check_v2_table(&head, &entries)?;
        let mut archive_sha = Sha256::new();
        put(&mut sink, &mut archive_sha, &head.encode())?;
        let mut crc = 0;
        for e in &entries {
            let row = e.encode();
            crc = crc32_ieee_update(crc, &row);
            put(&mut sink, &mut archive_sha, &row)?;
        }
        put(&mut sink, &mut archive_sha, &crc.to_le_bytes())?;
        let left = entries[0].len;
        Ok(V2Writer { sink, chunk_len, entries, at: 0, left, chunk: Vec::new(), chunk_target: 0, entry_sha: Sha256::new(), archive_sha })
    }

    /// Appends `bytes` to the current entry. It never writes past the entry's declared length.
    pub fn write(&mut self, mut bytes: &[u8]) -> Result<(), ArchiveError> {
        if self.at >= self.entries.len() || bytes.len() as u64 > self.left {
            return Err(invalid("entry write"));
        }
        self.entry_sha.update(bytes);
        while !bytes.is_empty() {
            if self.chunk.is_empty() {
                self.chunk_target = to_usize(self.left.min(self.chunk_len), "chunk length")?;
                self.chunk.try_reserve_exact(self.chunk_target).map_err(|_| WireError::NoRoom { at: 0, need: self.chunk_target })?;
            }
            let n = bytes.len().min(self.chunk_target - self.chunk.len());
            self.chunk.extend_from_slice(&bytes[..n]);
            self.left -= n as u64;
            bytes = &bytes[n..];
            if self.chunk.len() == self.chunk_target {
                let mut h = [0; V2_CHUNK_HEAD_LEN];
                h[..4].copy_from_slice(&(self.chunk_target as u32).to_le_bytes());
                h[4..].copy_from_slice(&crc32_ieee(&self.chunk).to_le_bytes());
                put(&mut self.sink, &mut self.archive_sha, &h)?;
                put(&mut self.sink, &mut self.archive_sha, &self.chunk)?;
                self.chunk.clear();
            }
        }
        Ok(())
    }

    /// Ends the current entry: its declared length written, and its digest the declared one.
    pub fn end_entry(&mut self) -> Result<(), ArchiveError> {
        let e = *self.entries.get(self.at).ok_or(invalid("entry end"))?;
        if self.left != 0 || !self.chunk.is_empty() {
            return Err(invalid("entry end"));
        }
        if Digest32(core::mem::replace(&mut self.entry_sha, Sha256::new()).finalize()) != e.sha256 {
            return Err(ArchiveError::Digest("entry"));
        }
        self.at += 1;
        self.left = self.entries.get(self.at).map_or(0, |next| next.len);
        Ok(())
    }

    /// Writes the trailer after the last entry and returns the sink.
    pub fn finish(mut self) -> Result<W, ArchiveError> {
        if self.at != self.entries.len() {
            return Err(invalid("archive end"));
        }
        let digest = core::mem::replace(&mut self.archive_sha, Sha256::new()).finalize();
        self.sink.write(&V2_END)?;
        self.sink.write(&digest)?;
        Ok(self.sink)
    }
}

/// The catalog chooses the record grammar before any pack bytes arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackMode {
    Standard,
    Startup { arch: TargetArch },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StartupPackSummary {
    arch: TargetArch,
    inputs: Digest32,
    count: u32,
    max_slot: Option<u32>,
    rows_sha256: Digest32,
}

struct StartupStream {
    arch: TargetArch,
    inputs: Digest32,
    max_slot: Option<u32>,
    rows: Sha256,
}

/// The same fixed-width commitment on both sides of the transfer. Placements
/// are those of the canonical objects, not their sealed startup copies.
fn hash_startup_winner(sha: &mut Sha256, slot: u32, row: &FastColdRow) {
    sha.update(&slot.to_le_bytes());
    for d in [&row.object_id, &row.sym, &row.family, &row.cert_digest, &row.dep_summary_digest] { sha.update(&d.0); }
    for v in [row.pack_idx, row.frame_id, row.raw_off] { sha.update(&v.to_le_bytes()); }
    sha.update(&row.raw_len.to_le_bytes());
    sha.update(&row.code_len.to_le_bytes());
    sha.update(&row.unwind_len.to_le_bytes());
    sha.update(&row.verdict_packed.to_le_bytes());
}

impl StartupStream {
    fn record(&mut self, ordinal: usize, e: &RecordEntry, span: &[u8]) -> Result<u32, WireError> {
        use startup::Target;
        if e.kind != RecordKind::Fn { return Err(WireError::Invalid { field: "startup record kind" }); }
        let slot = u32::try_from(ordinal).map_err(|_| WireError::Overflow { field: "startup slot" })?;
        if slot == 0 {
            let mut r = WireReader::new(span);
            if r.take(8)? != b"RLXSTP01" { return Err(WireError::Invalid { field: "startup magic" }); }
            self.inputs = Digest32(r.array()?);
        }
        let body = startup::Body::decode(span, slot, e.id, self.inputs, self.arch, u32::MAX)?;
        let targets = body.targets.iter().filter_map(|t| match *t {
            Target::Slot(s) | Target::Callable(s) | Target::TierRec(s, _) => Some(s),
            _ => None,
        });
        self.max_slot = self.max_slot.max(targets.chain(body.edges.iter().flatten().copied()).max());
        hash_startup_winner(&mut self.rows, slot, &body.row);
        Ok(body.abi)
    }
}

/// The authenticated record directory and decoded frame boundaries. The
/// record bytes themselves are discarded as soon as they have been checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackFrames {
    head_sha: Digest32,
    pub(crate) startup: Option<StartupPackSummary>,
    /// Union of the instruction sets and extensions actually emitted.
    architectures: u32,
    required: u32,
    ends: Vec<u64>,
    records: Vec<RecordEntry>,
    initializers: Vec<(u64, Digest32)>,
}

pub(crate) enum LocatorTarget {
    Record { id: Digest32, kind: Option<RecordKind> },
    Initializer { id: Digest32, digest: Digest32 },
    DetachedCertificate,
}

impl PackFrames {
    fn bounds(&self, loc: &FrameLocator) -> Result<(u64, u64), WireError> {
        let frame = to_usize(loc.frame_id, "locator frame")?;
        let end = *self.ends.get(frame).ok_or(WireError::OutOfBounds { field: "locator frame" })?;
        let start = if frame == 0 { 0 } else { self.ends[frame - 1] };
        Ok((start, end))
    }

    /// Only the first byte must lie in the named frame. The directory
    /// tiles the decoded stream, including records spanning several frames.
    fn record(&self, loc: &FrameLocator) -> Result<&RecordEntry, WireError> {
        let (start, end) = self.bounds(loc)?;
        let invalid = WireError::Invalid { field: "record locator" };
        if loc.pack_id.is_zero() || loc.raw_offset >= end - start { return Err(invalid); }
        let at = start + loc.raw_offset;
        let i = self.records.binary_search_by_key(&at, |r| r.stream_off).map_err(|_| invalid)?;
        let row = &self.records[i];
        if loc.raw_len != row.len { return Err(invalid); }
        Ok(row)
    }

    /// The locator names an entire record in this pack.
    pub fn check_locator(&self, loc: &FrameLocator) -> Result<(), WireError> {
        self.record(loc).map(|_| ())
    }

    pub(crate) fn check_target(&self, loc: &FrameLocator, target: LocatorTarget) -> Result<(), WireError> {
        match target {
            LocatorTarget::Record { id, kind } => {
                let row = self.record(loc)?;
                if row.id != id || kind.is_some_and(|k| k != row.kind) {
                    return Err(WireError::Invalid { field: "record identity" });
                }
            }
            LocatorTarget::Initializer { id, digest } => {
                let row = self.record(loc)?;
                let at = self.initializers.binary_search_by_key(&row.stream_off, |&(off, _)| off);
                if row.id != id || at.ok().map(|i| self.initializers[i].1) != Some(digest) {
                    return Err(WireError::Invalid { field: "initializer digest" });
                }
            }
            LocatorTarget::DetachedCertificate => {
                // A detached proof is a frame span. Its digest is checked by
                // the certificate reader, not a Fn or Data record identifier.
                let (start, end) = self.bounds(loc)?;
                loc.raw_end(end - start)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackPhase {
    Head,
    Tables,
    Frames,
    Done,
}

/// Checks a pack's bytes as they stream past, holding its tables, one frame and the record it is
/// decoding. These are `pool_wire::frame::check_pack`'s checks: the head and tables, the frame
/// data digest, every frame's digest and exact decode (cold frames too), and every record
/// decoding to its entry.
pub struct PackCheck {
    file_len: u64,
    seen: u64,
    phase: PackPhase,
    head_sha: Digest32,
    architectures: u32,
    required: u32,
    buf: Vec<u8>,
    want: usize,
    layout: Option<PackLayout>,
    frames: Vec<FrameDirEntry>,
    records: Vec<RecordEntry>,
    initializers: Vec<(u64, Digest32)>,
    dicts: Vec<(FileId16, Vec<u8>)>,
    frame: usize,
    data_sha: Sha256,
    window: Vec<u8>,
    next_record: usize,
    startup: Option<StartupStream>,
}

impl PackCheck {
    pub fn new(file_len: u64) -> Result<Self, WireError> {
        Self::new_with_mode(file_len, PackMode::Standard)
    }

    pub fn new_with_mode(file_len: u64, mode: PackMode) -> Result<Self, WireError> {
        if file_len < PackLayout::HEAD_LEN as u64 {
            return Err(WireError::Truncated { at: 0, need: PackLayout::HEAD_LEN });
        }
        Ok(PackCheck {
            startup: match mode {
                PackMode::Standard => None,
                PackMode::Startup { arch } => Some(StartupStream { arch, inputs: Digest32::ZERO, max_slot: None, rows: Sha256::new() }),
            },
            architectures: 0, required: 0,
            file_len, seen: 0, phase: PackPhase::Head, head_sha: Digest32::ZERO, buf: Vec::new(), want: PackLayout::HEAD_LEN, layout: None, frames: Vec::new(),
            records: Vec::new(), initializers: Vec::new(), dicts: Vec::new(), frame: 0, data_sha: Sha256::new(), window: Vec::new(), next_record: 0,
        })
    }

    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<(), WireError> {
        self.seen = self.seen.checked_add(bytes.len() as u64).filter(|&n| n <= self.file_len)
            .ok_or(WireError::Trailing { at: 0, left: bytes.len() })?;
        while !bytes.is_empty() {
            if self.phase == PackPhase::Done {
                return Err(WireError::Trailing { at: 0, left: bytes.len() });
            }
            let n = bytes.len().min(self.want - self.buf.len());
            self.buf.try_reserve(n).map_err(|_| WireError::NoRoom { at: self.buf.len(), need: n })?;
            self.buf.extend_from_slice(&bytes[..n]);
            if self.phase == PackPhase::Frames {
                self.data_sha.update(&bytes[..n]);
            }
            bytes = &bytes[n..];
            if self.buf.len() == self.want {
                self.step()?;
            }
        }
        Ok(())
    }

    fn step(&mut self) -> Result<(), WireError> {
        match self.phase {
            PackPhase::Head => {
                let layout = PackLayout::parse(&self.buf, self.file_len)?;
                self.head_sha = wire_sha(&self.buf);
                let (start, end) = layout.tables_range();
                self.layout = Some(layout);
                self.phase = PackPhase::Tables;
                self.want = to_usize(end - start, "pack tables")?;
            }
            PackPhase::Tables => {
                let layout = self.layout.as_ref().ok_or(WireError::Invalid { field: "pack layout" })?;
                let tables = PackTables::parse(layout, &self.buf, &wire_sha)?;
                for f in tables.frames() {
                    if let Some(id) = f.dict_id {
                        if !self.dicts.iter().any(|(d, _)| *d == id) {
                            let dict = tables.dict(id).ok_or(WireError::Invalid { field: "frame dictionary" })?;
                            let mut bytes = Vec::new();
                            bytes.try_reserve_exact(dict.bytes.len()).map_err(|_| WireError::NoRoom { at: 0, need: dict.bytes.len() })?;
                            bytes.extend_from_slice(dict.bytes);
                            self.dicts.push((id, bytes));
                        }
                    }
                    self.frames.try_reserve(1).map_err(|_| WireError::NoRoom { at: 0, need: 1 })?;
                    self.frames.push(f);
                }
                let records = to_usize(tables.record_count(), "record count")?;
                self.records.try_reserve_exact(records).map_err(|_| WireError::NoRoom { at: 0, need: records })?;
                self.records.extend(tables.records());
                self.phase = PackPhase::Frames;
                self.want = to_usize(self.frames[0].stored_len, "frame stored length")?;
            }
            PackPhase::Frames => {
                let f = self.frames[self.frame];
                if wire_sha(&self.buf) != f.sha256 {
                    return Err(WireError::Invalid { field: "frame digest" });
                }
                let raw = to_usize(f.raw_len, "frame raw length")?;
                let at = self.window.len();
                self.window.try_reserve(raw).map_err(|_| WireError::NoRoom { at, need: raw })?;
                self.window.resize(at + raw, 0);
                match f.encoding {
                    SectionEncoding::Raw => self.window[at..].copy_from_slice(&self.buf),
                    SectionEncoding::Lz4Block => {
                        let dict = match f.dict_id {
                            Some(id) => self.dicts.iter().find(|(d, _)| *d == id).map(|(_, b)| b.as_slice())
                                .ok_or(WireError::Invalid { field: "frame dictionary" })?,
                            None => &[],
                        };
                        lz4_decode(&self.buf, dict, &mut self.window[at..])?;
                    }
                }
                let mut start = 0;
                while let Some(e) = self.records.get(self.next_record) {
                    let len = to_usize(e.len, "record length")?;
                    if self.window.len() - start < len {
                        break;
                    }
                    let span = &self.window[start..start + len];
                    if let Some(startup) = &mut self.startup {
                        self.required |= startup.record(self.next_record, e, span)?;
                        self.architectures |= 1 << (startup.arch as u16);
                    } else if e.kind == RecordKind::Fn {
                        let body = match StampedFnRecord::decode_verified_parts(span, e.id, wire_sha_parts) {
                            Ok(rec) => {
                                // The object digest covers the diagnostic tail. Check
                                // its grammar and CRC before accepting the record too.
                                let _ = rec.body.diag_entries()?;
                                if rec.encoded_len()? != e.len {
                                    return Err(WireError::Invalid { field: "record length mismatch" });
                                }
                                rec.body
                            }
                            Err(WireError::BadVersion { found: 1 }) => {
                                let record = Record::decode(span)?;
                                e.check_record(&record)?;
                                let Record::Fn(body) = record else { return Err(WireError::Invalid { field: "function record" }) };
                                body
                            }
                            Err(err) => return Err(err),
                        };
                        self.architectures |= 1 << (body.target_arch as u16);
                        self.required |= body.abi_flags;
                    } else {
                        let (data, digest) = DataRecord::decode_with_digest(span, wire_sha_parts)?;
                        e.check_record(&Record::Data(data))?;
                        self.initializers.try_reserve(1).map_err(|_| WireError::NoRoom { at: self.initializers.len(), need: 1 })?;
                        self.initializers.push((e.stream_off, digest));
                    }
                    start += len;
                    self.next_record += 1;
                }
                self.window.drain(..start);
                self.frame += 1;
                match self.frames.get(self.frame) {
                    Some(next) => self.want = to_usize(next.stored_len, "frame stored length")?,
                    None => self.phase = PackPhase::Done,
                }
            }
            PackPhase::Done => return Err(WireError::Invalid { field: "pack end" }),
        }
        self.buf.clear();
        Ok(())
    }

    /// Ends the pack: every byte seen, the frame data digest matched, and every record decoded.
    pub fn finish(self) -> Result<PackFrames, WireError> {
        let layout = self.layout.as_ref().ok_or(WireError::Truncated { at: 0, need: PackLayout::HEAD_LEN })?;
        if self.phase != PackPhase::Done || self.seen != self.file_len {
            return Err(WireError::Truncated { at: 0, need: 1 });
        }
        if Digest32(self.data_sha.finalize()) != layout.row(PackSection::FrameData).sha256 {
            return Err(WireError::Invalid { field: "frame data digest" });
        }
        if self.next_record != self.records.len() || !self.window.is_empty() {
            return Err(WireError::Invalid { field: "record stream" });
        }
        let mut ends = Vec::new();
        ends.try_reserve_exact(self.frames.len()).map_err(|_| WireError::NoRoom { at: 0, need: self.frames.len() })?;
        let mut end = 0u64;
        for frame in self.frames {
            end = end.checked_add(frame.raw_len).ok_or(WireError::Overflow { field: "frame stream" })?;
            ends.push(end);
        }
        let startup = match self.startup {
            None => None,
            Some(stream) => {
                let count = u32::try_from(self.next_record).map_err(|_| WireError::Overflow { field: "startup count" })?;
                if count == 0 { return Err(WireError::Invalid { field: "empty startup pack" }); }
                Some(StartupPackSummary { arch: stream.arch, inputs: stream.inputs, count, max_slot: stream.max_slot,
                    rows_sha256: Digest32(stream.rows.finalize()) })
            }
        };
        Ok(PackFrames { head_sha: self.head_sha, architectures: self.architectures, required: self.required, ends,
            records: self.records, initializers: self.initializers, startup })
    }
}

fn app_rows<'a>(index: &Index<'a>) -> impl Iterator<Item = Result<AppEntry, WireError>> + 'a {
    index.bytes(Section::Apps).chunks_exact(AppEntry::LEN).map(|row| AppEntry::decode(&mut WireReader::new(row)))
}

fn for_each_initializer(index: &Index<'_>, mut each: impl FnMut(Digest32, Digest32) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
    if index.features().contains(PoolFeatureFlags::FAST_LINK) && index.count(Section::Data) != 0 {
        for row in index.bytes(Section::Bindings).chunks_exact(Binding::LEN) {
            let b = Binding::decode(&mut WireReader::new(row))?;
            if !b.fn_code_key.is_zero() { continue; }
            let item = index.identity(&b)?;
            if item.tag != crate::pool_wire::index::Identity::DATA { continue; }
            let digest = Digest32(*item.payload.first_chunk().ok_or(invalid("data digest"))?);
            each(item.namespace, digest)?;
        }
    }
    Ok(())
}

/// Every locator in `index`: function bodies, detached certificates and data objects.
pub(crate) fn for_each_locator(index: &Index<'_>, mut each: impl FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
    // Legacy transport can carry an opaque body under its object id.
    // Fast link requires a function record at the selected location.
    let fast = index.features().contains(PoolFeatureFlags::FAST_LINK);
    for i in 0..index.count(Section::Functions) {
        let f = index.function(i)?;
        each(f.locator, LocatorTarget::Record { id: f.object_id, kind: fast.then_some(RecordKind::Fn) })?;
        if let Some(loc) = f.cert_locator { each(loc, LocatorTarget::DetachedCertificate)?; }
    }
    // A mutable allocation or a member of a pointer cycle can share its
    // locator with another app only if their initial images agree.
    let mut initializers = alloc::collections::BTreeMap::new();
    for_each_initializer(index, |id, digest| {
        if initializers.insert(id, digest).is_some_and(|old| old != digest) { return Err(ArchiveError::Conflict("data initializer")); }
        Ok(())
    })?;
    for i in 0..index.count(Section::Data) {
        let d = index.data(i)?;
        let target = match initializers.get(&d.data_id) {
            Some(&digest) => LocatorTarget::Initializer { id: d.data_id, digest },
            None => LocatorTarget::Record { id: d.data_id, kind: Some(RecordKind::Data) },
        };
        each(d.locator, target)?;
    }
    Ok(())
}

/// A closed root: at least one app, and every pack it lists referenced by one of its locators.
fn check_closed_root(index: &Index<'_>) -> Result<(), ArchiveError> {
    if index.count(Section::Apps) == 0 {
        return Err(invalid("no app"));
    }
    let packs = to_usize(index.count(Section::Packs), "pack count")?;
    let mut used = Vec::new();
    used.try_reserve_exact(packs).map_err(|_| WireError::NoRoom { at: 0, need: packs })?;
    used.resize(packs, false);
    for_each_locator(index, |loc, _| {
        let i = pack_number(Transfer::Flat(*index), loc.pack_id).ok_or(ArchiveError::MissingPack(loc.pack_id))?;
        used[i] = true;
        Ok(())
    })?;
    if used.contains(&false) {
        return Err(ArchiveError::Extra("unreferenced pack"));
    }
    Ok(())
}

fn pack_number(index: Transfer<'_>, id: FileId16) -> Option<usize> {
    let (mut lo, mut hi) = (0, index.pack_count());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match index.pack(mid).ok()?.pack_id.cmp(&id) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return usize::try_from(mid).ok(),
        }
    }
    None
}

/// Every locator names the expected record or certificate in its pack.
pub(crate) fn check_locators(index: &Index<'_>, frames: &[(FileId16, PackFrames)]) -> Result<(), ArchiveError> {
    for_each_locator(index, |loc, target| {
        let i = frames.binary_search_by(|(id, _)| id.cmp(&loc.pack_id)).map_err(|_| ArchiveError::MissingPack(loc.pack_id))?;
        if frames[i].1.startup.is_some() { return Err(invalid("ordinary index pack")); }
        frames[i].1.check_target(&loc, target)?;
        Ok(())
    })
}

fn index_tuple(root: &[u8], generation: u64, cancel: &dyn Cancel) -> Result<GenTuple, ArchiveError> {
    let root_sha256 = index_sha256(root, cancel)?;
    let mut index_id = FileId16::ZERO;
    index_id.0.copy_from_slice(&domain_id(&root_sha256)[..FileId16::LEN]);
    Ok(GenTuple { generation, index_id, root_len: root.len() as u64, root_sha256 })
}

fn read_index<R: PoolReader>(reader: &R, lease: &R::Lease, id: FileId16, len: u64, cancel: &dyn Cancel)
    -> Result<Vec<u8>, ArchiveError> {
    let file = PoolFile { kind: PoolFileKind::Index, id };
    if len > MAX_TABLE_BYTES { return Err(ArchiveError::TooLarge { len }); }
    if reader.file_len(lease, file)? != len { return Err(invalid("index length")); }
    let mut bytes = alloc_bytes(len)?;
    for (i, piece) in bytes.chunks_mut(STREAM_PIECE).enumerate() {
        check_cancel(cancel)?;
        reader.read_at(lease, file, (i * STREAM_PIECE) as u64, piece)?;
    }
    Ok(bytes)
}

/// Bind the catalog's key, seal and pack references to the authenticated image page.
pub(crate) fn check_catalog_image(catalog: &Catalog<'_>, page: &PageEntry, index: &Index<'_>) -> Result<(), ArchiveError> {
    let app = index.app(page.key)?;
    if index.count(Section::Apps) != 1 || seal_digest(&index.recipe(&app)?.seal, &wire_sha)? != page.seal
        || index.count(Section::Packs) != page.ref_count {
        return Err(invalid("catalog image"));
    }
    for (i, pack) in catalog.page_packs(page).enumerate() {
        if index.pack(i as u64)? != pack? { return Err(invalid("catalog pack")); }
    }
    Ok(())
}

/// Export the pinned root or its newest image per key, omitting private
/// build pages and older revisions. Check each pack as it streams and
/// bind the optional release qualifications to the selected apps.
pub fn export_v2<R: PoolReader, W: ArchiveSink>(
    reader: &R, lease: &R::Lease, tuple: GenTuple, qualifications: &[ReleaseQualification], chunk_len: u64, sink: W, cancel: &dyn Cancel,
) -> Result<W, ArchiveError> {
    let selector = lease.selector();
    if tuple != selector.current && Some(tuple) != selector.previous {
        return Err(invalid("unpinned root"));
    }
    let root = read_index(reader, lease, tuple.index_id, tuple.root_len, cancel)?;
    let mut archive = images::Export::select(reader, lease, tuple, root, qualifications, cancel)?;
    let tuple = archive.tuple;
    let transfer = Transfer::decode(&archive.root, tuple, cancel)?;
    let mut entries = Vec::new();
    push(&mut entries, V2Entry { kind: V2Kind::Index, id: tuple.index_id, len: tuple.root_len, sha256: tuple.root_sha256 })?;
    let mut packs = Vec::new();
    for i in 0..transfer.pack_count() {
        let p = transfer.pack(i)?;
        let entry = V2Entry { kind: V2Kind::Pack, id: p.pack_id, len: p.file_len, sha256: p.sha256 };
        push(&mut packs, (entry, transfer.pack_mode(p.pack_id)?))?;
        push(&mut entries, entry)?;
    }
    for &page in &archive.pages { push(&mut entries, page)?; }
    if !archive.meta.is_empty() {
        push(&mut entries, V2Entry { kind: V2Kind::Meta, id: FileId16::ZERO, len: archive.meta.len() as u64, sha256: wire_sha(&archive.meta) })?;
    }
    let mut w = V2Writer::new(sink, chunk_len, tuple, entries)?;
    w.write(&archive.root)?;
    w.end_entry()?;
    let mut buf = alloc_bytes(STREAM_PIECE as u64)?;
    for (e, mode) in packs {
        let file = PoolFile { kind: PoolFileKind::Pack, id: e.id };
        if reader.file_len(lease, file)? != e.len {
            return Err(invalid("pack length"));
        }
        let mut check = PackCheck::new_with_mode(e.len, mode)?;
        let mut off = 0;
        while off < e.len {
            check_cancel(cancel)?;
            let n = buf.len().min(to_usize(e.len - off, "pack length").unwrap_or(usize::MAX));
            reader.read_at(lease, file, off, &mut buf[..n])?;
            check.feed(&buf[..n])?;
            w.write(&buf[..n])?;
            off += n as u64;
        }
        w.end_entry()?;
        archive.check_pack(e.id, check.finish()?)?;
    }
    archive.write_pages(reader, lease, &mut w, &mut buf, cancel)?;
    if !archive.meta.is_empty() {
        w.write(&archive.meta)?;
        w.end_entry()?;
    }
    w.finish()
}

/// How an import treats the receiver's apps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    /// Keep the receiver's apps the archive does not carry. An archive app replaces the
    /// receiver's app with the same key.
    Merge,
    /// The new generation holds exactly the archive's apps, and only if the receiver holds
    /// `expected` (None: a cold store).
    Replace { expected: Option<SelectorV2> },
}

/// The receiver's pool as an import found it: its selector (None: a cold store), the current
/// generation's index root, and the source sequence they were read at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receiver {
    pub selector: Option<SelectorV2>,
    pub root: Vec<u8>,
    pub source_sequence: u64,
}

pub(crate) fn read_pool_file<D: BlockDevice>(store: &mut Store<'_, D>, file: PoolFile, len: u64) -> Result<Vec<u8>, ArchiveError> {
    let key = PoolKey::of(file);
    let rec = store.stat_kv(key.as_bytes())?.ok_or(ArchiveError::Store(HalError::NotFound))?;
    if u64::from(rec.byte_len) != len {
        return Err(invalid("pool file length"));
    }
    let mut bytes = alloc_bytes(len)?;
    store.get_kv(key.as_bytes(), &mut bytes)?;
    Ok(bytes)
}

/// Reads the receiver's selector and current root. A selector or root that fails to decode is
/// refused, never taken for a cold store. Paged receivers retain their private build pages.
pub fn read_receiver<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Receiver, ArchiveError> {
    let receiver = read_selected(store)?;
    if let Some(selector) = receiver.selector {
        if index_schema(&receiver.root) == Some(PAGED_SCHEMA) { Catalog::decode(&receiver.root, selector.current, &wire_sha)?; }
        else { Index::decode(&receiver.root, selector.current, &NeverCancel)?; }
    }
    Ok(receiver)
}

/// The store's selector and the bytes of the root it selects, which no decoder has seen yet.
pub(crate) fn read_selected<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Receiver, ArchiveError> {
    let source_sequence = store.source_generation();
    let key = POOL_SELECTOR_KEY.as_bytes();
    let Some(rec) = store.stat_kv(key)? else {
        return Ok(Receiver { selector: None, root: Vec::new(), source_sequence });
    };
    if rec.byte_len as usize != SELECTOR_LEN {
        return Err(invalid("selector length"));
    }
    let mut bytes = [0; SELECTOR_LEN];
    store.get_kv(key, &mut bytes)?;
    let selector = SelectorV2::decode(&bytes)?;
    let root = read_pool_file(store, PoolFile { kind: PoolFileKind::Index, id: selector.current.index_id }, selector.current.root_len)?;
    Ok(Receiver { selector: Some(selector), root, source_sequence })
}

/// What an import publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportPlan {
    /// The selector the receiver must still hold at publication.
    pub expected: Option<SelectorV2>,
    /// The receiver's next selector. Its generation follows the receiver's current one, and its
    /// previous tuple is the receiver's current one. The sender's counter is never copied.
    pub candidate: SelectorV2,
    /// The receiver's new index root.
    pub root: Vec<u8>,
    /// Imported app pages to stage before publishing the new catalog.
    pages: Vec<(PoolKey, Vec<u8>)>,
    pub fence: SourceFence,
    /// Per archive pack, in table order: the receiver's current generation already holds it.
    pub held: Vec<bool>,
    pub retained_apps: u64,
    pub imported_apps: u64,
}

impl ImportPlan {
    /// Cold-store payload, rounded per file. The transfer index and receipts
    /// stay off disk. The receiver writes its own root and any app pages.
    pub(crate) fn payload_blocks(&self, entries: &[V2Entry]) -> Result<u64, ArchiveError> {
        let files = [SELECTOR_LEN as u64, self.root.len() as u64].into_iter()
            .chain(self.pages.iter().map(|(_, bytes)| bytes.len() as u64))
            .chain(entries.iter().filter(|e| matches!(e.kind, V2Kind::Pack | V2Kind::Page)).map(|e| e.len));
        let mut blocks = 0u64;
        for len in files {
            blocks = blocks.checked_add(len.div_ceil(crate::store::STORE_BLOCK_SIZE as u64))
                .ok_or(WireError::Overflow { field: "pool payload blocks" })?;
        }
        Ok(blocks)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportStep {
    Publish(ImportPlan),
    /// The receiver already selects exactly this content.
    AlreadySelected(SelectorV2),
}

fn same_logical_root(a: &[u8], b: &[u8]) -> bool {
    const GEN: core::ops::Range<usize> = FileHeader::LEN..FileHeader::LEN + 8;
    a.len() == b.len() && a.len() > GEN.end && a[..GEN.start] == b[..GEN.start] && a[GEN.end..] == b[GEN.end..]
}

/// The common receiver import plan. It checks everything that needs no pack bytes before
/// anything is written:
/// - the table and the exported root, with exactly its packs and nothing else;
/// - every app is a warm pairing of `target`;
/// - the receiver's expected selector;
/// - every index and pack length against a Store put.
///
/// It then derives the receiver's next generation locally. On a cold store that is a
/// current-only selector at generation 1. Otherwise it is the receiver's generation + 1, with
/// the receiver's current tuple as previous, over a root that merges the retained apps.
pub fn plan_v2_import(
    receiver: &Receiver, head: &V2Head, entries: &[V2Entry], imported: &Index<'_>, target: PoolTarget, mode: ImportMode, cancel: &dyn Cancel,
) -> Result<ImportStep, ArchiveError> {
    plan_import(receiver, head, entries, Transfer::Flat(*imported), target, mode, cancel)
}

pub(crate) fn plan_import(
    receiver: &Receiver, head: &V2Head, entries: &[V2Entry], imported: Transfer<'_>, target: PoolTarget, mode: ImportMode, cancel: &dyn Cancel,
) -> Result<ImportStep, ArchiveError> {
    check_v2_table(head, entries)?;
    let imported_apps = imported.check(entries, target, cancel)?;
    let packs: Vec<&V2Entry> = entries.iter().filter(|e| e.kind == V2Kind::Pack).collect();
    let count = imported.pack_count();
    for i in 0..count.max(packs.len() as u64) {
        let row = (i < count).then(|| imported.pack(i)).transpose()?;
        match (row, packs.get(i as usize)) {
            (Some(row), Some(e)) if row.pack_id == e.id => {
                if (row.file_len, row.sha256) != (e.len, e.sha256) {
                    return Err(ArchiveError::Digest("pack entry"));
                }
            }
            (Some(row), Some(e)) if row.pack_id < e.id => return Err(ArchiveError::MissingPack(row.pack_id)),
            (Some(row), None) => return Err(ArchiveError::MissingPack(row.pack_id)),
            _ => return Err(ArchiveError::Extra("unreferenced pack")),
        }
    }
    if let ImportMode::Replace { expected } = mode {
        if receiver.selector != expected {
            return Err(ArchiveError::Stale);
        }
    }
    let current = receiver.selector.map(|s| s.current);
    let catalog = current.filter(|_| index_schema(&receiver.root) == Some(PAGED_SCHEMA))
        .map(|tuple| Catalog::decode(&receiver.root, tuple, &wire_sha)).transpose()?;
    let held_root = current.filter(|_| catalog.is_none()).map(|tuple| Index::decode(&receiver.root, tuple, cancel)).transpose()?;
    let retained = match mode {
        ImportMode::Merge => held_root.as_slice(),
        ImportMode::Replace { .. } => &[],
    };
    let generation = current.map_or(Some(1), |c| c.generation.checked_add(1)).ok_or(WireError::Overflow { field: "generation" })?;
    // The JIT keeps each launch dictionary (bindings with no code family) on
    // its own page so a later promotion can update that app independently.
    let mut flat = None;
    if let Transfer::Flat(index) = imported {
        if catalog.is_none() {
            flat = Some(index);
            for row in index.bytes(Section::Bindings).chunks_exact(Binding::LEN) {
                if Binding::decode(&mut WireReader::new(row))?.fn_code_key.is_zero() { flat = None; break; }
            }
        }
    }
    let mut pages = Vec::new();
    let (root, retained_apps) = match flat {
        Some(index) => merge_roots(generation, &index, retained, cancel)?,
        None => import_catalog(generation, imported, retained.first(), catalog, mode, &mut pages, cancel)?,
    };
    let tuple = index_tuple(&root, generation, cancel)?;
    let merged = Transfer::decode(&root, tuple, cancel)?;
    if catalog.is_some() && mode == ImportMode::Merge {
        // A retained page cannot share an incoming image's local namespace.
        for i in 0..imported.pack_count() {
            let pack = imported.pack(i)?;
            if pack.pack_flags == PackEntry::STARTUP { merged.pack_mode(pack.pack_id)?; }
        }
    }
    if !fits_store_put(PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: tuple.index_id }).as_bytes(), tuple.root_len) {
        return Err(ArchiveError::TooLarge { len: tuple.root_len });
    }
    if let (Some(selector), true) = (receiver.selector, same_logical_root(&root, &receiver.root)) {
        return Ok(ImportStep::AlreadySelected(selector));
    }
    let candidate = SelectorV2::new(tuple, current)?;
    SelectorV2::validate_advance(receiver.selector.as_ref(), &candidate)?;
    let mut held = Vec::new();
    for e in &packs {
        let present = match held_root.as_ref().and_then(|r| pack_number(Transfer::Flat(*r), e.id).map(|i| r.pack(i as u64))).transpose()? {
            Some(row) if (row.file_len, row.sha256) == (e.len, e.sha256) => true,
            Some(_) => return Err(ArchiveError::Conflict("pack id")),
            None => false,
        };
        push(&mut held, present)?;
    }
    Ok(ImportStep::Publish(ImportPlan {
        expected: receiver.selector, candidate, root, pages, fence: SourceFence { sequence: receiver.source_sequence, seal: Digest32::ZERO },
        held, retained_apps, imported_apps,
    }))
}

fn domain_id(root_sha256: &Digest32) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"MKPIDXID");
    h.update(&root_sha256.0);
    h.finalize()
}

fn same_function(a: &FunctionEntry, b: &FunctionEntry) -> bool {
    (a.fn_code_key, a.cert_digest, a.object_id, a.verdict, a.dep_summary_digest, a.cert_locator.is_some())
        == (b.fn_code_key, b.cert_digest, b.object_id, b.verdict, b.dep_summary_digest, b.cert_locator.is_some())
}

/// Builds the receiver's root at `generation`. It holds every app of `imported` and, when
/// merging, every `retained` app the archive does not replace. Functions are those the final
/// bindings select. Every data object of both roots is kept, since code reaches data by
/// identity. Packs are those the kept locators name. For an identity both roots define
/// identically, the imported locator wins; any other disagreement is refused. Identities,
/// symbols and recipes are rebuilt per app, with data ordinals remapped.
fn merge_roots(generation: u64, imported: &Index<'_>, retained: &[Index<'_>],
    cancel: &dyn Cancel) -> Result<(Vec<u8>, u64), ArchiveError> {
    let mut apps: Vec<(AppEntry, &Index<'_>)> = Vec::new();
    for app in app_rows(imported) {
        push(&mut apps, (app?, imported))?;
    }
    let mut retained_apps = 0;
    for r in retained {
        for app in app_rows(r) {
            let app = app?;
            if imported.app(app.key).is_err() {
                push(&mut apps, (app, r))?;
                retained_apps += 1;
            }
        }
    }
    let sections = app_tables(&mut apps, imported, retained, false, cancel)?;
    let mut pages: Vec<Page<'_>> = sections.iter().filter(|(_, b)| !b.is_empty()).map(|(section, bytes)| Page { section: *section, bytes }).collect();
    let diagnostics = imported.bytes(Section::Diagnostics);
    if !diagnostics.is_empty() { pages.push(Page { section: Section::Diagnostics, bytes: diagnostics }); }
    let required = PoolFeatureFlags(retained.iter().fold(imported.features().0, |flags, r| flags | r.features().0));
    let len = crate::pool_wire::index::index_len(&pages, cancel)?;
    if len > MAX_TABLE_BYTES { return Err(ArchiveError::TooLarge { len }); }
    let need = to_usize(len, "index length")?;
    let mut root = Vec::new();
    root.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
    encode_index(generation, required, PoolFeatureFlags::NONE, &pages, &mut VecWriter(&mut root), cancel)?;
    Ok((root, retained_apps))
}

/// Remap ordinals and identity offsets for either a single image page or a merged archive.
fn app_tables(apps: &mut [(AppEntry, &Index<'_>)], imported: &Index<'_>, retained: &[Index<'_>], single: bool,
    cancel: &dyn Cancel) -> Result<[(Section, Vec<u8>); 8], ArchiveError> {
    let mut functions: Vec<FunctionEntry> = Vec::new();
    for (app, src) in apps.iter() {
        for slot in 0..app.binding_count {
            check_cancel(cancel)?;
            let b = src.binding(app, slot)?;
            if let Some(selection) = b.selected {
                push(&mut functions, src.lookup_function(b.fn_code_key, selection.cert_digest)?)?;
            }
        }
    }
    functions.sort_by(|a, b| (a.fn_code_key, a.cert_digest).cmp(&(b.fn_code_key, b.cert_digest)));
    let mut conflict = false;
    functions.dedup_by(|later, first| {
        let same_key = (later.fn_code_key, later.cert_digest) == (first.fn_code_key, first.cert_digest);
        conflict |= same_key && !same_function(later, first);
        same_key
    });
    if conflict {
        return Err(ArchiveError::Conflict("function"));
    }
    let mut data: Vec<DataEntry> = Vec::new();
    if single {
        let recipe = imported.recipe(&apps[0].0)?;
        for stream in [recipe.data, recipe.statics, recipe.vtables] {
            for ordinal in stream.iter() { push(&mut data, imported.data(ordinal)?)?; }
        }
    } else {
        for src in core::iter::once(imported).chain(retained) {
            for i in 0..src.count(Section::Data) {
                push(&mut data, src.data(i)?)?;
            }
        }
    }
    data.sort_by_key(|d| d.data_id);
    data.dedup_by(|later, first| {
        let same_id = later.data_id == first.data_id;
        conflict |= same_id && (later.size, later.align, later.kind) != (first.size, first.align, first.kind);
        same_id
    });
    if conflict {
        return Err(ArchiveError::Conflict("data object"));
    }
    let mut pack_ids: Vec<FileId16> = Vec::new();
    for f in &functions {
        push(&mut pack_ids, f.locator.pack_id)?;
        if let Some(loc) = f.cert_locator { push(&mut pack_ids, loc.pack_id)?; }
    }
    for d in &data {
        push(&mut pack_ids, d.locator.pack_id)?;
    }
    pack_ids.sort_unstable();
    pack_ids.dedup();
    let mut packs = Vec::new();
    for id in pack_ids {
        let mut found: Option<PackEntry> = None;
        for src in core::iter::once(imported).chain(retained) {
            if let Some(i) = pack_number(Transfer::Flat(*src), id) {
                let row = src.pack(i as u64)?;
                match found {
                    Some(prev) if (prev.file_len, prev.sha256) != (row.file_len, row.sha256) => return Err(ArchiveError::Conflict("pack id")),
                    Some(_) => {}
                    None => found = Some(row),
                }
            }
        }
        found.ok_or(ArchiveError::MissingPack(id))?.encode(&mut VecWriter(&mut packs))?;
    }
    apps.sort_by_key(|(app, _)| app.key);
    let (mut bindings, mut symbols, mut identities, mut recipes, mut table) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut rows: Vec<Binding> = Vec::new();
    // A symbol authenticates its complete identity. Apps from the same
    // checkout share many of these, including large certificate payloads.
    let mut offsets = (apps.len() > 1).then(alloc::collections::BTreeMap::new);
    for (app, src) in apps.iter() {
        check_cancel(cancel)?;
        rows.clear();
        let first_binding = (bindings.len() / Binding::LEN) as u64;
        let all_identities = src.bytes(Section::Identities);
        for slot in 0..app.binding_count {
            let mut b = src.binding(app, slot)?;
            let start = to_usize(b.identity_off, "identity offset")?;
            let bytes = start.checked_add(to_usize(b.identity_len, "identity length")?)
                .and_then(|end| all_identities.get(start..end)).ok_or(WireError::OutOfBounds { field: "identity" })?;
            let at = (identities.len(), bytes.len());
            let (off, len) = offsets.as_mut().map_or(at, |m| *m.entry(b.symbol).or_insert(at));
            if off == identities.len() {
                VecWriter(&mut identities).put(bytes)?;
            } else if identities.get(off..off + len) != Some(bytes) {
                return Err(ArchiveError::Conflict("symbol identity"));
            }
            b.identity_off = off as u64;
            b.encode(&mut VecWriter(&mut bindings))?;
            push(&mut rows, b)?;
        }
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by_key(|&i| rows[i].symbol);
        for i in order { VecWriter(&mut symbols).put_u64(i as u64)?; }
        let recipe = src.recipe(app)?;
        let remap = |stream: Ordinals<'_>| -> Result<Vec<u64>, ArchiveError> {
            let mut out = Vec::new();
            for ordinal in stream.iter() {
                let id = src.data(ordinal)?.data_id;
                let at = data.binary_search_by_key(&id, |d| d.data_id).map_err(|_| invalid("data ordinal"))?;
                push(&mut out, at as u64)?;
            }
            Ok(out)
        };
        let (d, s, v) = (remap(recipe.data)?, remap(recipe.statics)?, remap(recipe.vtables)?);
        let recipe = AppRecipe { data: Ordinals::new(&d), statics: Ordinals::new(&s), vtables: Ordinals::new(&v), ..recipe };
        let recipe_off = recipes.len() as u64;
        recipe.encode(&mut VecWriter(&mut recipes))?;
        AppEntry { key: app.key, first_binding, binding_count: app.binding_count, recipe_off, recipe_len: recipes.len() as u64 - recipe_off }
            .encode(&mut VecWriter(&mut table))?;
    }
    let mut function_rows = Vec::new();
    for f in &functions { f.encode(&mut VecWriter(&mut function_rows))?; }
    let mut data_rows = Vec::new();
    for d in &data { d.encode(&mut VecWriter(&mut data_rows))?; }
    Ok([
        (Section::Packs, packs), (Section::Functions, function_rows), (Section::Data, data_rows),
        (Section::Bindings, bindings), (Section::Symbols, symbols), (Section::Identities, identities),
        (Section::Apps, table), (Section::Recipes, recipes),
    ])
}

/// Rebuild the per-app index pages from the transported tables. Code and data
/// stay in their original immutable packs. Retain the receiver's build pages
/// and images of other apps across a merge.
fn import_catalog(generation: u64, imported: Transfer<'_>, retained: Option<&Index<'_>>, catalog: Option<Catalog<'_>>,
    mode: ImportMode, files: &mut Vec<(PoolKey, Vec<u8>)>, cancel: &dyn Cancel) -> Result<(Vec<u8>, u64), ArchiveError> {
    let mut images: Vec<(PageEntry, Vec<PackEntry>)> = Vec::new();
    let mut retained_apps = 0;
    if let Some(old) = catalog.filter(|_| mode == ImportMode::Merge) {
        let mut last = None;
        for page in old.pages() {
            check_cancel(cancel)?;
            let page = page?;
            if page.kind == PageKind::Image {
                if imported.contains(page.key)? { continue; }
                retained_apps += u64::from(last.replace(page.key) != Some(page.key));
            }
            push(&mut images, (page, old.page_packs(&page).collect::<Result<_, _>>()?))?;
        }
    }
    let flat = match imported {
        Transfer::Flat(index) => Some(index),
        Transfer::Paged(pages) => {
            for page in pages.pages() {
                let page = page?;
                push(&mut images, (page, pages.page_packs(&page).collect::<Result<_, _>>()?))?;
            }
            None
        }
    };
    for (keep, source) in flat.as_ref().map(|f| (false, f)).into_iter().chain(retained.map(|r| (true, r))) {
        for entry in app_rows(source) {
            check_cancel(cancel)?;
            let app = entry?;
            if keep {
                if imported.contains(app.key)? { continue; }
                retained_apps += 1;
            }
            let tables = app_tables(&mut [(app, source)], source, &[], true, cancel)?;
            let compress = tables.iter().map(|(_, b)| b.len() as u64).sum::<u64>() >= STORE_PUT_MAX_BYTES as u64;
            let mut packed = Vec::new();
            let mut sections = Vec::new();
            for (section, bytes) in tables.iter().map(|(s, b)| (*s, b.as_slice())) {
                if bytes.is_empty() { continue; }
                let raw_len = bytes.len() as u64;
                if compress {
                    let mut block = Vec::new();
                    crate::pool_wire::frame::lz4_encode(bytes, &[], &mut VecWriter(&mut block))?;
                    if block.len() < bytes.len() {
                        packed.push((section, raw_len, block));
                        continue;
                    }
                }
                sections.push(StoredSection { section, raw_len, encoding: SectionEncoding::Raw, bytes });
            }
            for (section, raw_len, bytes) in &packed {
                sections.push(StoredSection { section: *section, raw_len: *raw_len, encoding: SectionEncoding::Lz4Block, bytes });
            }
            sections.sort_by_key(|s| s.section);
            let packs = tables[0].1.chunks_exact(PackEntry::LEN).map(|row| PackEntry::decode(&mut WireReader::new(row)))
                .collect::<Result<Vec<_>, _>>()?;
            let seal = seal_digest(&source.recipe(&app)?.seal, &wire_sha)?;
            // stage_put_kv stores a u32 byte length. Check the actual
            // padded page before allocating it, independent of OTA limits.
            let file_len = crate::pool_wire::page::page_layout(&sections)?.file_len();
            if u32::try_from(file_len).is_err() { return Err(ArchiveError::TooLarge { len: file_len }); }
            let len = to_usize(file_len, "page length")?;
            let encode = |written| -> Result<_, ArchiveError> {
                let mut file = Vec::new();
                file.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
                encode_page(written, &sections, &wire_sha, &mut VecWriter(&mut file))?;
                let tuple = index_tuple(&file, written, cancel)?;
                let head_sha256 = wire_sha(&file[..page_head_len(&file)?]);
                let page = PageEntry { key: app.key, kind: PageKind::Image, seal, written, file: tuple.index_id,
                    file_len: tuple.root_len, head_sha256, first_ref: 0, ref_count: packs.len() as u64 };
                Ok((page, file))
            };
            // A retry reuses the first publication's exact page and generation.
            let prior = catalog.as_ref().map(|old| old.pages_of(app.key, PageKind::Image)?.next().transpose()).transpose()?.flatten();
            if let Some(old) = prior.filter(|old| old.seal == seal) {
                let (page, _) = encode(old.written)?;
                if page.file == old.file && page.head_sha256 == old.head_sha256 && page.file_len == old.file_len {
                    push(&mut images, (page, packs))?;
                    continue;
                }
            }
            let (page, bytes) = encode(generation)?;
            let key = PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: page.file });
            push(files, (key, bytes))?;
            push(&mut images, (page, packs))?;
        }
    }
    Ok((catalog_root(generation, images)?, retained_apps))
}

fn catalog_root(generation: u64, mut images: Vec<(PageEntry, Vec<PackEntry>)>) -> Result<Vec<u8>, ArchiveError> {
    images.sort_by_key(|(p, _)| (p.key, p.kind, core::cmp::Reverse(p.written)));
    let mut packs: Vec<_> = images.iter().flat_map(|(_, p)| p.iter().copied()).collect();
    packs.sort_by_key(|p| p.pack_id);
    packs.dedup();
    if packs.windows(2).any(|p| p[0].pack_id == p[1].pack_id) { return Err(ArchiveError::Conflict("pack id")); }
    let (mut rows, mut pages, mut refs) = (Vec::new(), Vec::new(), Vec::new());
    for pack in &packs { pack.encode(&mut VecWriter(&mut rows))?; }
    for (mut page, used) in images {
        page.first_ref = (refs.len() / 4) as u64;
        page.encode(&mut VecWriter(&mut pages))?;
        for p in used {
            let i = packs.binary_search_by_key(&p.pack_id, |p| p.pack_id).map_err(|_| ArchiveError::MissingPack(p.pack_id))?;
            VecWriter(&mut refs).put_u32(u32::try_from(i).map_err(|_| invalid("pack ordinal"))?)?;
        }
    }
    let mut root = Vec::new();
    encode_catalog(generation, &rows, &pages, &refs, &mut VecWriter(&mut root))?;
    Ok(root)
}

/// Whether the store holds `key` with exactly `e`'s bytes. A key with other bytes is refused.
fn held_identically<D: BlockDevice>(store: &mut Store<'_, D>, key: &PoolKey, e: &V2Entry, bounce: &mut [u8], cancel: &dyn Cancel)
    -> Result<bool, ArchiveError> {
    let Some(rec) = store.stat_kv(key.as_bytes())? else { return Ok(false) };
    if u64::from(rec.byte_len) != e.len {
        return Err(ArchiveError::Exists(*key));
    }
    let mut cursor = store.open_kv_read(key.as_bytes())?;
    let mut sha = Sha256::new();
    loop {
        check_cancel(cancel)?;
        match store.read_kv_chunk(&mut cursor, bounce)? {
            KvChunk::Data { n, .. } => sha.update(&bounce[..n]),
            KvChunk::Done => break,
            KvChunk::Changed => return Err(ArchiveError::Store(HalError::Corrupt)),
        }
    }
    if Digest32(sha.finalize()) != e.sha256 {
        return Err(ArchiveError::Exists(*key));
    }
    Ok(true)
}

/// An index file of the plan can be large, so it is hashed and written a bounce at a time with
/// `cancel` polled between the steps.
fn stage_index<D: BlockDevice>(store: &mut Store<'_, D>, key: &PoolKey, bytes: &[u8], bounce: &mut [u8], cancel: &dyn Cancel)
    -> Result<(), ArchiveError> {
    let mut sha = Sha256::new();
    for chunk in bytes.chunks(bounce.len()) {
        check_cancel(cancel)?;
        sha.update(chunk);
    }
    let entry = V2Entry { kind: V2Kind::Index, id: FileId16::ZERO, len: bytes.len() as u64, sha256: Digest32(sha.finalize()) };
    if held_identically(store, key, &entry, bounce, cancel)? { return Ok(()); }
    let mut at = 0;
    stage_stream(store, key, bytes.len() as u64, bounce, cancel, &mut |buf: &mut [u8]| {
        buf.copy_from_slice(&bytes[at..at + buf.len()]);
        at += buf.len();
        Ok(())
    })
}

/// Stages `len` bytes that `next` fills, a bounce at a time, under `key` in the open
/// transaction. `cancel` is polled before each bounce and told of progress after its write.
fn stage_stream<D: BlockDevice>(store: &mut Store<'_, D>, key: &PoolKey, len: u64, bounce: &mut [u8], cancel: &dyn Cancel,
    next: &mut EntryBytes<'_>) -> Result<(), ArchiveError> {
    let len = to_usize(len, "entry length")?;
    let mut failure = None;
    store.stage_put_kv_stream_with(key.as_bytes(), len, bounce, |_, buf| {
        check_cancel(cancel).and_then(|()| next(buf)).map_err(|err| {
            failure = Some(err);
            HalError::Corrupt
        })
    }, || cancel.progress()).map_err(|err| failure.unwrap_or(ArchiveError::Store(err)))
}

/// Reads `len` bytes that `next` fills past, a bounce at a time, without staging them.
pub(crate) fn skip_stream(len: u64, bounce: &mut [u8], cancel: &dyn Cancel, next: &mut EntryBytes<'_>) -> Result<(), ArchiveError> {
    if bounce.is_empty() { return Err(invalid("bounce buffer")); }
    let mut left = len;
    while left != 0 {
        check_cancel(cancel)?;
        let n = left.min(bounce.len() as u64) as usize;
        next(&mut bounce[..n])?;
        left -= n as u64;
    }
    Ok(())
}

/// Stream and verify the packs, pages, release receipts and trailer. A retry
/// has no staging plan and verifies the entire transfer without writing.
fn stage_archive<D: BlockDevice, S: ArchiveSource>(
    store: &mut Store<'_, D>, mut reader: V2Reader<S>, held: Option<&[bool]>, imported: Transfer<'_>,
    bounce: &mut [u8], cancel: &dyn Cancel, each: impl FnMut(Imported<'_, '_>) -> Result<(), ArchiveError>,
) -> Result<Vec<ReleaseQualification>, ArchiveError> {
    if bounce.is_empty() || bounce.len() % crate::store::STORE_BLOCK_SIZE != 0 {
        return Err(invalid("bounce buffer"));
    }
    let mut frames: Vec<(FileId16, PackFrames)> = Vec::new();
    while reader.current().is_some_and(|e| e.kind == V2Kind::Pack) {
        let was_held = match held {
            Some(flags) => *flags.get(frames.len()).ok_or(invalid("pack entry"))?,
            None => true,
        };
        check_cancel(cancel)?;
        let e = *reader.current().filter(|e| e.kind == V2Kind::Pack).ok_or(invalid("pack entry"))?;
        let key = e.key().ok_or(invalid("pack entry"))?;
        let mut check = PackCheck::new_with_mode(e.len, imported.pack_mode(e.id)?)?;
        if was_held || held_identically(store, &key, &e, bounce, cancel)? {
            reader.read_with(bounce, |bytes| check.feed(bytes).map_err(ArchiveError::from))?;
        } else {
            stage_stream(store, &key, e.len, bounce, cancel, &mut |buf: &mut [u8]| {
                reader.read(buf)?;
                check.feed(buf).map_err(ArchiveError::from)
            })?;
        }
        reader.end_entry()?;
        push(&mut frames, (e.id, check.finish()?))?;
    }
    if held.is_some_and(|flags| flags.len() != frames.len()) { return Err(invalid("pack entry")); }
    let mut pages = StorePages { store, bounce, cancel, write: held.is_some(), snapshot: None };
    imported.finish_with(reader, &frames, cancel, &mut pages, each)
}

/// Image pages on their way into the store: an import writes each page it does not hold
/// identically yet, a retry only reads them past. A schema-3 page's second pass reads the
/// stored page back, so a page a retry read past must be held with the archive's bytes.
struct StorePages<'a, 'd, D: BlockDevice> {
    store: &'a mut Store<'d, D>,
    bounce: &'a mut [u8],
    cancel: &'a dyn Cancel,
    write: bool,
    /// The page being read back, and where its bytes are.
    snapshot: Option<(PoolKey, KvSnapshot)>,
}

impl<D: BlockDevice> PageStore for StorePages<'_, '_, D> {
    fn stage(&mut self, key: &PoolKey, e: &V2Entry, next: &mut EntryBytes<'_>) -> Result<(), ArchiveError> {
        self.snapshot = None;
        if self.write && !held_identically(self.store, key, e, self.bounce, self.cancel)? {
            stage_stream(self.store, key, e.len, self.bounce, self.cancel, next)
        } else {
            skip_stream(e.len, self.bounce, self.cancel, next)
        }
    }

    fn read(&mut self, key: &PoolKey, e: &V2Entry, offset: u64, out: &mut [u8]) -> Result<(), ArchiveError> {
        let snapshot = match self.snapshot {
            Some((held, snapshot)) if held == *key => snapshot,
            _ => {
                if !self.write && !held_identically(self.store, key, e, self.bounce, self.cancel)? {
                    return Err(invalid("image page not held"));
                }
                let snapshot = self.store.snapshot_kv(key.as_bytes())?;
                if u64::from(snapshot.byte_len) != e.len { return Err(invalid("image page length")); }
                self.snapshot = Some((*key, snapshot));
                snapshot
            }
        };
        // A bounce at a time, so a large section read from slow media still feeds the watchdog.
        let mut done = 0;
        while done < out.len() {
            check_cancel(self.cancel)?;
            let end = out.len().min(done + self.bounce.len());
            let n = self.store.read_snapshot(&snapshot, offset + done as u64, &mut out[done..end])?;
            if n == 0 { return Err(invalid("image page length")); }
            done += n;
        }
        Ok(())
    }
}

/// What an import did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The receiver selects the new generation. Also returns the archive's release
    /// qualifications, bound to its apps.
    Committed { selector: SelectorV2, qualifications: Vec<ReleaseQualification> },
    /// The receiver already selects exactly this content. Nothing was written.
    AlreadySelected { selector: SelectorV2 },
    /// Another writer moved the selector, or the sources changed, first. Nothing selected changed.
    /// Read the receiver again and plan again.
    Unchanged { observed: Option<SelectorV2> },
    /// A flush failed while the selector was being written, so either generation may be
    /// durable. Remount before writing again.
    Unknown,
}

/// Stages the rest of `reader`'s archive and the plan's root in one store transaction. It
/// commits only after every pack, the meta entry and the trailer have checked out, so a
/// refusal or a power cut before then leaves the committed store as it was. It then publishes
/// the plan's candidate through [`Store::compare_publish_selector`].
pub fn apply_v2_import<D: BlockDevice, S: ArchiveSource>(
    store: &mut Store<'_, D>, reader: V2Reader<S>, plan: &ImportPlan, imported: &Index<'_>, bounce: &mut [u8], cancel: &dyn Cancel,
) -> Result<ImportOutcome, ArchiveError> {
    apply_import(store, reader, plan, Transfer::Flat(*imported), bounce, cancel, |_| Ok(()))
}

fn apply_import<D: BlockDevice, S: ArchiveSource>(
    store: &mut Store<'_, D>, reader: V2Reader<S>, plan: &ImportPlan, imported: Transfer<'_>, bounce: &mut [u8], cancel: &dyn Cancel,
    each: impl FnMut(Imported<'_, '_>) -> Result<(), ArchiveError>,
) -> Result<ImportOutcome, ArchiveError> {
    if store.in_transaction() {
        return Err(ArchiveError::Pool(PoolError::Io));
    }
    let key = PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: plan.candidate.current.index_id });
    let staged = stage_archive(store, reader, Some(&plan.held), imported, bounce, cancel, each).and_then(|q| {
        for (page, bytes) in &plan.pages {
            check_cancel(cancel)?;
            stage_index(store, page, bytes, bounce, cancel)?;
        }
        stage_index(store, &key, &plan.root, bounce, cancel)?;
        Ok(q)
    });
    let qualifications = match staged {
        Ok(q) => q,
        Err(e) => {
            if store.in_transaction() { store.abort(); }
            return Err(e);
        }
    };
    if store.in_transaction() {
        store.commit()?;
    }
    match store.compare_publish_selector(POOL_SELECTOR_KEY.as_bytes(), plan.expected.as_ref(), &plan.fence, &plan.candidate)? {
        PublishOutcome::Committed { .. } => Ok(ImportOutcome::Committed { selector: plan.candidate, qualifications }),
        PublishOutcome::Unchanged { observed } => Ok(ImportOutcome::Unchanged { observed }),
        PublishOutcome::Unknown => Ok(ImportOutcome::Unknown),
    }
}

/// Imports a v2 archive into `store` for a `target` receiver: read the head and root, read the
/// receiver, [`plan_v2_import`], then [`apply_v2_import`]. `bounce` is a whole number of store
/// blocks.
pub fn import_v2<D: BlockDevice, S: ArchiveSource>(
    store: &mut Store<'_, D>, src: S, target: PoolTarget, mode: ImportMode, bounce: &mut [u8], cancel: &dyn Cancel,
) -> Result<ImportOutcome, ArchiveError> {
    import_with(store, V2Reader::open(src)?, target, mode, bounce, cancel, |_| Ok(()))
}

pub(crate) use import_with as import_open;

/// Imports an opened archive, passing each image that checked out to `each` before anything
/// commits.
pub(crate) fn import_with<D: BlockDevice, S: ArchiveSource>(
    store: &mut Store<'_, D>, mut reader: V2Reader<S>, target: PoolTarget, mode: ImportMode, bounce: &mut [u8], cancel: &dyn Cancel,
    each: impl FnMut(Imported<'_, '_>) -> Result<(), ArchiveError>,
) -> Result<ImportOutcome, ArchiveError> {
    let root = reader.read_vec()?;
    let head = *reader.head();
    let imported = Transfer::decode(&root, head.root, cancel)?;
    let receiver = read_receiver(store)?;
    match plan_import(&receiver, &head, reader.entries(), imported, target, mode, cancel)? {
        ImportStep::AlreadySelected(selector) => {
            stage_archive(store, reader, None, imported, bounce, cancel, each)?;
            Ok(ImportOutcome::AlreadySelected { selector })
        }
        ImportStep::Publish(plan) => apply_import(store, reader, &plan, imported, bounce, cancel, each),
    }
}

#[cfg(test)]
pub(crate) use tests::fast_images::ota_archives;

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn test_mkplz4(bytes: &[u8]) -> Vec<u8> {
        lz4_boot::tests::test_encode_container(bytes, lz4_boot::MKPLZ4_MIN_BLOCK_SIZE)
    }

    #[test]
    fn selector_is_published_last_or_not_at_all() {
        let pack = "/cache/code/packs/00112233445566778899aabbccddeeff.pack";
        let root = "/cache/codedb/00/root";
        let cache = JitCache::decode(table(&[(pack, b"pack"), (POOL_SELECTOR_KEY, b"selector"), (root, b"last")])).unwrap();
        for fail in [true, false] {
            let mut attempts = Vec::new();
            let result = cache.unpack_selector_last(|key, _| {
                attempts.push(key.to_string());
                if fail && key == root { Err(()) } else { Ok(()) }
            });
            assert_eq!(result.is_err(), fail);
            assert_eq!(attempts[..2], [pack, root]);
            assert_eq!(attempts.get(2).map(String::as_str), (!fail).then_some(POOL_SELECTOR_KEY));
        }
    }

    fn table(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = TableWriter::default();
        for (k, v) in entries {
            w.push(k, v).unwrap();
        }
        w.finish().unwrap()
    }

    /// A raw record, for tables the writer refuses to make.
    fn record(key: &str, value: &[u8]) -> Vec<u8> {
        let mut r = (key.len() as u16).to_le_bytes().to_vec();
        r.extend((value.len() as u32).to_le_bytes());
        r.extend(key.as_bytes());
        r.extend(value);
        r
    }

    fn raw(count: u32, records: &[Vec<u8>]) -> Vec<u8> {
        let mut t = MAGIC.to_vec();
        t.extend(VERSION.to_le_bytes());
        t.extend(count.to_le_bytes());
        records.iter().for_each(|r| t.extend(r));
        t
    }

    #[test]
    fn tables_round_trip_through_the_container_and_refuse_bad_keys_and_layouts() {
        let snap = vec![0x5a; 70_000];
        let entries: [(&str, &[u8]); 3] =
            [("/cache/jit_boot_manifest.bin", b"MKPJIT01"), ("/cache/jit_code_snap.bin", &snap), ("/cache/relax/app-0123456789abcdef.rcs", b"")];
        let bytes = table(&entries);
        let cache = JitCache::unpack(&test_mkplz4(&bytes)).unwrap();
        assert_eq!((cache.len(), cache.value_bytes()), (3, 8 + 70_000));
        assert_eq!(cache.iter().collect::<Vec<_>>(), entries.to_vec());
        assert_eq!(cache.get("/cache/jit_code_snap.bin"), Some(&snap[..]));
        assert!(JitCache::unpack(&bytes).unwrap_err().contains("MKPLZ401"), "the table travels compressed");
        let mut flipped = test_mkplz4(&bytes);
        *flipped.last_mut().unwrap() ^= 1;
        assert!(JitCache::unpack(&flipped).is_err(), "a flipped byte fails the container's CRC");

        for evil in ["/cache/../sys/ota_key", "/cache/relax/../../boot/kernel.Image", "/sys/makepad-jit.elf", "/cache/", "/cache//x",
            "/cache/./x", "/cache/a/", "/cache/nul\0", "/cache/sp ace", "/cache/a\\b", "/cache/é", "cache/x"] {
            assert!(check_key(evil).is_err(), "{evil:?} accepted");
            assert!(JitCache::decode(raw(1, &[record(evil, b"v")])).unwrap_err().contains("unsafe cache key"), "{evil:?}");
            assert!(TableWriter::default().push(evil, b"v").is_err(), "{evil:?}");
        }
        assert!(check_key(&format!("/cache/{}", "k".repeat(STORE_MAX_KEY_LEN))).is_err(), "longer than a store key");
        let (a, b) = (record("/cache/a", b"1"), record("/cache/b", b"2"));
        let refused = [
            (raw(2, &[a.clone(), a.clone()]), "duplicate"),
            (raw(2, &[b.clone(), a.clone()]), "out of order"),
            (raw(0, &[]), "at least one key"),
            (raw(2, &[record("/cache/a-long-enough-key-name", b"")]), "truncated"),
            (raw(u32::MAX, &[a.clone()]), "cannot fit"),
            (raw(1, &[a.clone(), vec![0]]), "after the last record"),
            (raw(1, &[a[..a.len() - 1].to_vec()]), "past the end"),
            (b"MKPJCP02\x01\0\0\0\x01\0\0\0".to_vec(), "magic"),
            (raw(1, &[a.clone()]).iter().enumerate().map(|(i, &x)| if i == 8 { 2 } else { x }).collect(), "version"),
        ];
        for (bytes, want) in refused {
            let err = JitCache::decode(bytes).unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
        }
        let mut w = TableWriter::default();
        w.push("/cache/b", b"").unwrap();
        assert!(w.push("/cache/a", b"").unwrap_err().contains("ascending"));
        assert!(w.push("/cache/b", b"").unwrap_err().contains("once each"));
        assert!(TableWriter::default().finish().is_err(), "an empty cache is refused");
    }

    #[test]
    fn only_the_pool_and_codedb_are_warm() {
        let seal = "0123456789abcdef".repeat(4);
        for key in [POOL_SELECTOR_KEY.to_string(), "/cache/code/packs/00112233445566778899aabbccddeeff.pack".into(),
            "/cache/code/indices/00112233445566778899aabbccddeeff.idx".into(), format!("{CODEDB_DIR}{seal}/root"),
            format!("{CODEDB_DIR}{seal}/{seal}.meta")] {
            assert!(is_warm_key(&key), "{key}");
        }
        for key in ["/cache/jit_boot_manifest.bin", "/cache/jit_code_snap.bin", "/cache/jit_provided.bin", "/cache/jit_baseline.seed",
            "/cache/o3_prewarm_state", "/cache/relax/dso-0123456789abcdef.rcs", "/cache/relax/cache/unit-graph-0123456789abcdef.bin",
            "/cache/relax/kernels-0123456789abcdef.rcs", "/cache/agx_shaders.bin", "/cache/midgard_shaders.bin", "/cache/nv_sass_shaders.bin",
            "/cache/jit_boot_manifest.bin.tmp", "/cache/relax/x.rcs.tmp", "/cache/etc/tz", "/cache/relaxed", "/cache/relax", "/cache/code",
            "/cache/code/x.rcs", "/cache/code/packs/invalid.pack", "/cache/codedb/short/root", "/cache/codedb/short/file.meta",
            "/cache/codedb", "/cache/code/selector.tmp", "/cache/codedb/x/root.tmp", "/cache/codedbx/root", "/src/main.rs"] {
            assert!(!is_warm_key(key), "{key}");
        }
    }

    // ------------------------------------------------------------ MKPJCP02

    use crate::jit_manifest::pool_fixture::{data_record, digest, hit, inputs, pack as fixture_pack, pool, pool_with, seal, sha, AppSpec, MemPool, TestPool};
    use crate::jit_manifest::{pristine_pool_source_seal, ReleaseSpec};
    use crate::pool_wire::{SectionDirRow, TierRank};
    use crate::store::{workspace_len, STORE_BLOCK_SIZE};

    pub(super) mod fast_images;

    const BLOCKS: u64 = 256;

    fn export(p: &TestPool, qualifications: &[ReleaseQualification]) -> Result<Vec<u8>, ArchiveError> {
        let mem = MemPool::new(p);
        let lease = mem.pin_generation().unwrap().unwrap();
        export_v2(&mem, &lease, p.tuple, qualifications, V2_MIN_CHUNK, Vec::new(), &NeverCancel)
    }

    fn import<D: BlockDevice>(store: &mut Store<'_, D>, archive: &[u8], target: PoolTarget, mode: ImportMode) -> Result<ImportOutcome, ArchiveError> {
        import_v2(store, archive, target, mode, &mut [0; 2 * STORE_BLOCK_SIZE], &NeverCancel)
    }

    /// The index root and packs of `p` as archive entries, in table order.
    fn entries(p: &TestPool) -> Vec<(V2Entry, Vec<u8>)> {
        let mut out = vec![(V2Entry { kind: V2Kind::Index, id: p.tuple.index_id, len: p.root.len() as u64, sha256: p.tuple.root_sha256 }, p.root.clone())];
        for (id, bytes) in &p.packs {
            out.push((V2Entry { kind: V2Kind::Pack, id: *id, len: bytes.len() as u64, sha256: sha(bytes) }, bytes.clone()));
        }
        out
    }

    /// An archive of `entries` and their bytes, written without the writer's checks.
    fn raw_archive(root: GenTuple, entries: &[(V2Entry, Vec<u8>)]) -> Vec<u8> {
        let total_len = entries.iter().map(|(e, _)| e.len).sum();
        let mut out = V2Head { entries: entries.len() as u64, total_len, chunk_len: V2_MIN_CHUNK, root }.encode().to_vec();
        let mut crc = 0;
        for (e, _) in entries {
            crc = crc32_ieee_update(crc, &e.encode());
            out.extend(e.encode());
        }
        out.extend(crc.to_le_bytes());
        for (_, bytes) in entries {
            for chunk in bytes.chunks(V2_MIN_CHUNK as usize) {
                out.extend((chunk.len() as u32).to_le_bytes());
                out.extend(crc32_ieee(chunk).to_le_bytes());
                out.extend(chunk);
            }
        }
        let digest = Sha256::digest(&out);
        out.extend(V2_END);
        out.extend(digest);
        out
    }

    /// Installs `p` as the receiver's selected generation, as an earlier import would have.
    fn install<D: BlockDevice>(store: &mut Store<'_, D>, p: &TestPool) -> SelectorV2 {
        for (id, bytes) in &p.packs {
            store.put_kv(PoolKey::of(PoolFile { kind: PoolFileKind::Pack, id: *id }).as_bytes(), bytes).unwrap();
        }
        store.put_kv(PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: p.tuple.index_id }).as_bytes(), &p.root).unwrap();
        let selector = SelectorV2::new(p.tuple, None).unwrap();
        let fence = SourceFence { sequence: store.source_generation(), seal: Digest32::ZERO };
        let published = store.compare_publish_selector(POOL_SELECTOR_KEY.as_bytes(), None, &fence, &selector);
        assert_eq!(published, Ok(PublishOutcome::Committed { generation: p.tuple.generation }));
        selector
    }

    fn stored<D: BlockDevice>(store: &mut Store<'_, D>, file: PoolFile) -> Option<Vec<u8>> {
        let key = PoolKey::of(file);
        let len = store.stat_kv(key.as_bytes()).unwrap()?.byte_len as usize;
        let mut out = vec![0; len];
        store.get_kv(key.as_bytes(), &mut out).unwrap();
        Some(out)
    }

    fn pack_file(id: FileId16) -> PoolFile {
        PoolFile { kind: PoolFileKind::Pack, id }
    }

    /// `pack` with `edit` applied to its last frame's stored bytes and every digest recomputed,
    /// so only decoding the frame can tell.
    fn edit_last_frame(mut pack: Vec<u8>, edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let layout = PackLayout::parse(&pack[..PackLayout::HEAD_LEN], pack.len() as u64).unwrap();
        let table = *layout.row(PackSection::FrameTable);
        let at = (table.offset + (table.count - 1) * FrameDirEntry::LEN as u64) as usize;
        let mut frame = FrameDirEntry::decode(&mut WireReader::new(&pack[at..at + FrameDirEntry::LEN])).unwrap();
        assert_eq!(frame.encoding, SectionEncoding::Lz4Block);
        let stored = frame.stored_off as usize..frame.stored_end().unwrap() as usize;
        edit(&mut pack[stored.clone()]);
        frame.sha256 = wire_sha(&pack[stored]);
        let mut row = Vec::new();
        frame.encode(&mut VecWriter(&mut row)).unwrap();
        pack[at..at + FrameDirEntry::LEN].copy_from_slice(&row);
        for (i, section) in [(0, PackSection::FrameTable), (4, PackSection::FrameData)] {
            let mut r = *layout.row(section);
            r.sha256 = wire_sha(&pack[r.offset as usize..r.stored_end().unwrap() as usize]);
            let mut row = Vec::new();
            r.encode(&mut VecWriter(&mut row)).unwrap();
            let dir = FileHeader::LEN + i * SectionDirRow::LEN;
            pack[dir..dir + SectionDirRow::LEN].copy_from_slice(&row);
        }
        pack
    }

    /// A refused import: no open transaction, the same selected generation, no staged pack left.
    fn assert_refused<D: BlockDevice>(store: &mut Store<'_, D>, what: &str, result: Result<ImportOutcome, ArchiveError>, before: &Receiver, p: &TestPool) {
        assert!(result.is_err(), "{what}: {result:?}");
        assert!(!store.in_transaction(), "{what}");
        assert_eq!(&read_receiver(store).unwrap(), before, "{what}: the selected generation never changes");
        for (id, _) in &p.packs {
            assert_eq!(stored(store, pack_file(*id)), None, "{what}: nothing staged survives");
        }
    }

    struct Stop;

    impl Cancel for Stop {
        fn cancelled(&self) -> bool {
            true
        }
    }

    #[test]
    fn index_pages_are_hashed_and_staged_one_bounce_at_a_time() {
        struct Polls(core::cell::Cell<usize>, usize, core::cell::Cell<usize>);
        impl Cancel for Polls {
            fn cancelled(&self) -> bool {
                self.0.set(self.0.get() + 1);
                self.0.get() > self.1
            }
            fn progress(&self) {
                self.2.set(self.2.get() + 1);
            }
        }
        let file = PoolFile { kind: PoolFileKind::Index, id: FileId16([3; 16]) };
        let page: Vec<u8> = (0..5 * STORE_BLOCK_SIZE + 9).map(|i| i as u8).collect();
        let mut bounce = vec![0; STORE_BLOCK_SIZE];
        let (mut disk, mut ws) = (vec![0; BLOCKS as usize * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS)]);
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        let polls = |stop| Polls(core::cell::Cell::new(0), stop, core::cell::Cell::new(0));
        // Six bounces: six polls while hashing, then six while writing.
        let stop = polls(9);
        assert_eq!(stage_index(&mut store, &PoolKey::of(file), &page, &mut bounce, &stop), Err(ArchiveError::Cancelled));
        store.abort();
        assert_eq!(stored(&mut store, file), None);
        let all = polls(usize::MAX);
        stage_index(&mut store, &PoolKey::of(file), &page, &mut bounce, &all).unwrap();
        store.commit().unwrap();
        assert_eq!(all.0.get(), 12);
        // Progress at every poll, and again after each bounce reached the store.
        assert_eq!(all.2.get(), 18);
        assert_eq!(stored(&mut store, file), Some(page));
    }

    #[test]
    fn image_pages_are_checked_as_they_stream_past_in_any_chunking() {
        use crate::pool_wire::frame::lz4_encode;
        use images::PageIngest;
        let key = AppKey { app_id_digest: Digest32([1; 32]), target_triple_digest: Digest32([2; 32]), profile_digest: Digest32([3; 32]) };
        let pages: [&[(Section, bool)]; 2] = [
            &[(Section::Identities, false), (Section::Recipes, true), (Section::Diagnostics, false)],
            // Fast pages put alignment between their sections.
            &[(Section::FastLaunch, false), (Section::FastBindings, false), (Section::Identities, true), (Section::Recipes, true)],
        ];
        for picks in pages {
            let raw: Vec<Vec<u8>> = picks.iter().enumerate().map(|(i, _)| (0..3000 + 977 * i).map(|b| (b % 13 + i) as u8).collect()).collect();
            let stored: Vec<Vec<u8>> = picks.iter().zip(&raw).map(|(&(_, packed), raw)| {
                let mut out = Vec::new();
                if packed { lz4_encode(raw, &[], &mut VecWriter(&mut out)).unwrap(); } else { out.clone_from(raw); }
                out
            }).collect();
            let sections: Vec<StoredSection<'_>> = picks.iter().zip(&raw).zip(&stored).map(|((&(section, packed), raw), bytes)| StoredSection {
                section, encoding: if packed { SectionEncoding::Lz4Block } else { SectionEncoding::Raw }, raw_len: raw.len() as u64, bytes,
            }).collect();
            let mut file = Vec::new();
            encode_page(1, &sections, &wire_sha, &mut VecWriter(&mut file)).unwrap();
            let page = PageEntry { key, kind: PageKind::Image, seal: Digest32::ZERO, written: 1, file: FileId16([4; 16]),
                file_len: file.len() as u64, head_sha256: wire_sha(&file[..page_head_len(&file).unwrap()]), first_ref: 0, ref_count: 0 };
            let ingest = |file: &[u8], chunk: usize| -> Result<Vec<Vec<u8>>, ArchiveError> {
                let mut ingest = PageIngest::new(&page);
                for part in file.chunks(chunk) { ingest.feed(part)?; }
                let index = ingest.index()?;
                Ok(picks.iter().map(|&(section, _)| index.bytes(section).to_vec()).collect())
            };
            for chunk in [3, STORE_BLOCK_SIZE + 1, file.len()] {
                assert_eq!(ingest(&file, chunk).unwrap(), raw, "chunks of {chunk}");
            }
            assert_eq!(ingest(&file[..file.len() - 1], 4096).unwrap_err(), invalid("page length"));
            // A changed byte fails the digest of its section, however it arrives.
            let tables = PageTables::open(&file, &page, &wire_sha).unwrap();
            for &(section, _) in picks {
                let row = tables.row(section).unwrap();
                let mut bad = file.clone();
                bad[(row.offset + row.stored_len / 2) as usize] ^= 1;
                for chunk in [5, file.len()] {
                    assert_eq!(ingest(&bad, chunk).unwrap_err(), invalid("section sha256"), "{section:?}");
                }
            }
            let mut bad = file.clone();
            bad[FileHeader::LEN + 1] ^= 1;
            assert!(ingest(&bad, 64).is_err(), "the head is checked against the catalog row");
        }
    }

    #[test]
    fn v2_record_locators_can_cross_frames_but_must_match_the_directory() {
        let target = PoolTarget::Aarch64LinuxLlsc;
        let app = AppSpec::new(seal(&inputs("dso", target)), &[1], &[2]);
        let pool = pool_with(4, &[app], &[1], 2, |_, _| {
            let first = data_record(digest(0x30 + TierRank::O3Baseline as u8, 1));
            let second = data_record(digest(0x50, 2));
            let mut builder = crate::pool_wire::frame::PackBuilder::new(first.len() as u64 + 13).unwrap();
            for bytes in [&first, &second] { builder.push(&Record::decode(bytes).unwrap()).unwrap(); }
            builder.finish(&wire_sha).unwrap()
        });
        let archive = export(&pool, &[]).unwrap();
        let (mut disk, mut ws) = (vec![0; BLOCKS as usize * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS)]);
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        assert!(matches!(import(&mut store, &archive, target, ImportMode::Merge), Ok(ImportOutcome::Committed { .. })));

        let pack = &pool.packs[0].1;
        let mut check = PackCheck::new(pack.len() as u64).unwrap();
        for bytes in pack.chunks(37) { check.feed(bytes).unwrap(); }
        let frames = check.finish().unwrap();
        let data = Index::decode(&pool.root, pool.tuple, &NeverCancel).unwrap().data(0).unwrap();
        let loc = data.locator;
        assert_eq!(frames.ends[0], loc.raw_offset + 13);
        assert!(loc.raw_len > 13);
        assert_eq!(frames.check_locator(&loc), Ok(()));
        for wrong in [FrameLocator { raw_offset: loc.raw_offset + 1, ..loc }, FrameLocator { raw_len: 13, ..loc },
            FrameLocator { raw_offset: frames.ends[0], ..loc }, FrameLocator { raw_len: u64::MAX, ..loc }] {
            assert!(frames.check_locator(&wrong).is_err());
        }
        let wrong_kind = LocatorTarget::Record { id: data.data_id, kind: Some(RecordKind::Fn) };
        assert_eq!(frames.check_target(&loc, wrong_kind), Err(WireError::Invalid { field: "record identity" }));
        let digest = DataRecord::decode(&data_record(data.data_id)).unwrap().digest(&wire_sha).unwrap();
        assert_eq!(frames.check_target(&loc, LocatorTarget::Initializer { id: data.data_id, digest }), Ok(()));
        assert_eq!(frames.check_target(&loc, LocatorTarget::Initializer { id: data.data_id, digest: Digest32::ZERO }),
            Err(WireError::Invalid { field: "initializer digest" }));
        let proof = FrameLocator { raw_len: 13, ..loc };
        assert_eq!(frames.check_target(&proof, LocatorTarget::DetachedCertificate), Ok(()));
        assert!(frames.check_target(&loc, LocatorTarget::DetachedCertificate).is_err());
    }

    #[test]
    fn v2_round_trips_into_fresh_and_existing_stores() {
        let target = PoolTarget::Aarch64LinuxLlsc;
        let dso_in = inputs("dso", target);
        let dso = AppSpec::new(seal(&dso_in), &(1..=40).collect::<Vec<u8>>(), &(1..=20).collect::<Vec<u8>>());
        let p = pool(3, &[dso.clone()], &[9], 1);
        let spec = ReleaseSpec { target, app: "dso" };
        let source = pristine_pool_source_seal(&dso_in).unwrap();
        let index = Index::decode(&p.root, p.tuple, &NeverCancel).unwrap();
        let q = ReleaseQualification::qualify(&spec, &dso_in, &source, &index, p.tuple, &hit(3), &NeverCancel).unwrap();
        let archive = export(&p, &[q]).unwrap();
        assert!(archive.len() > 3 * V2_MIN_CHUNK as usize, "the pack streams in several chunks");
        let mut meta = Vec::new();
        q.encode(&mut VecWriter(&mut meta)).unwrap();
        let mut table = entries(&p);
        table.push((V2Entry { kind: V2Kind::Meta, id: FileId16::ZERO, len: meta.len() as u64, sha256: sha(&meta) }, meta));
        assert_eq!(archive, raw_archive(p.tuple, &table), "head, table, checked chunks, then the trailer");
        assert_eq!(export(&p, &[]).unwrap(), raw_archive(p.tuple, &table[..2]));

        let (mut disk, mut ws) = (vec![0; BLOCKS as usize * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS)]);
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        let out = import(&mut store, &archive, target, ImportMode::Merge).unwrap();
        let ImportOutcome::Committed { selector, qualifications } = out else { panic!("{out:?}") };
        assert_eq!((selector.current.generation, selector.previous), (1, None));
        assert_ne!(selector.current.index_id, p.tuple.index_id, "the receiver names its own root");
        assert_eq!(qualifications, [q]);
        let receiver = read_receiver(&mut store).unwrap();
        assert_eq!(receiver.selector, Some(selector));
        let held = Index::decode(&receiver.root, selector.current, &NeverCancel).unwrap();
        assert_eq!(q.holds(&spec, &dso_in, &source, &held, &NeverCancel), Ok(()));
        assert_eq!(stored(&mut store, pack_file(p.packs[0].0)).as_ref(), Some(&p.packs[0].1));
        assert_eq!(import(&mut store, &archive, target, ImportMode::Merge), Ok(ImportOutcome::AlreadySelected { selector }));
        assert_eq!(read_receiver(&mut store).unwrap(), receiver, "a retry writes nothing");

        // An existing store: a WM generation sharing a function and a data object with the scope.
        let wm = AppSpec::new(seal(&inputs("wm", target)), &[3, 50, 51], &[2, 30]);
        let wm_archive = export(&pool(8, &[wm.clone()], &[11, 12], 2), &[]).unwrap();
        let out = import(&mut store, &wm_archive, target, ImportMode::Merge).unwrap();
        let ImportOutcome::Committed { selector: second, qualifications } = out else { panic!("{out:?}") };
        assert_eq!((second.current.generation, second.previous), (2, Some(selector.current)));
        assert!(qualifications.is_empty());
        let receiver = read_receiver(&mut store).unwrap();
        let merged = Index::decode(&receiver.root, second.current, &NeverCancel).unwrap();
        assert!(merged.app(dso.seal.key).is_ok() && merged.app(wm.seal.key).is_ok());
        assert_eq!(merged.count(Section::Packs), 3);
        assert_eq!(q.holds(&spec, &dso_in, &source, &merged, &NeverCancel), Ok(()), "the merge keeps the scope's closure");

        // Replace holds exactly the archive's apps, and only over the expected selector.
        assert_eq!(import(&mut store, &wm_archive, target, ImportMode::Replace { expected: Some(selector) }), Err(ArchiveError::Stale));
        assert_eq!(read_receiver(&mut store).unwrap(), receiver);
        let out = import(&mut store, &wm_archive, target, ImportMode::Replace { expected: Some(second) }).unwrap();
        let ImportOutcome::Committed { selector: third, .. } = out else { panic!("{out:?}") };
        assert_eq!((third.current.generation, third.previous), (3, Some(second.current)));
        let replaced = read_receiver(&mut store).unwrap();
        let only = Index::decode(&replaced.root, third.current, &NeverCancel).unwrap();
        assert!(only.app(dso.seal.key).is_err() && only.app(wm.seal.key).is_ok());
        assert_eq!(only.count(Section::Packs), 2);
    }

    #[test]
    fn receiver_derives_its_generation_and_keeps_its_roots() {
        let target = PoolTarget::Aarch64LinuxLlsc;
        let dso = AppSpec::new(seal(&inputs("dso", target)), &[1, 2, 3], &[1]);
        let wm = AppSpec::new(seal(&inputs("wm", target)), &[4, 5], &[2]);
        let (mut disk, mut ws) = (vec![0; BLOCKS as usize * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS)]);
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        let at5 = pool(5, &[dso.clone()], &[1], 2);
        let five = install(&mut store, &at5);
        let archive = export(&pool(42, &[wm.clone()], &[2], 2), &[]).unwrap();

        let mut reader = V2Reader::open(&archive[..]).unwrap();
        let root = reader.read_vec().unwrap();
        let imported = Index::decode(&root, reader.head().root, &NeverCancel).unwrap();
        assert_eq!(reader.head().root.generation, 42);
        let receiver = read_receiver(&mut store).unwrap();
        let step = plan_v2_import(&receiver, reader.head(), reader.entries(), &imported, target, ImportMode::Merge, &NeverCancel).unwrap();
        let ImportStep::Publish(plan) = step else { panic!("{step:?}") };
        assert_eq!((plan.candidate.current.generation, plan.candidate.previous, plan.expected), (6, Some(five.current), Some(five)));
        assert_eq!((plan.retained_apps, plan.imported_apps, plan.held.as_slice()), (1, 1, &[false][..]));
        assert_eq!(read_receiver(&mut store).unwrap(), receiver, "planning writes nothing");
        let out = apply_v2_import(&mut store, reader, &plan, &imported, &mut [0; STORE_BLOCK_SIZE], &NeverCancel);
        assert_eq!(out, Ok(ImportOutcome::Committed { selector: plan.candidate, qualifications: Vec::new() }));
        let after = read_receiver(&mut store).unwrap();
        let index = Index::decode(&after.root, plan.candidate.current, &NeverCancel).unwrap();
        assert!(index.app(dso.seal.key).is_ok() && index.app(wm.seal.key).is_ok(), "the receiver's roots are kept");
        assert_eq!(stored(&mut store, PoolFile { kind: PoolFileKind::Index, id: five.current.index_id }), Some(at5.root.clone()));

        // A source edit between planning and publishing: nothing selected changes.
        let next = AppSpec::new(seal(&inputs("wm", target)), &[4, 5, 6], &[2]);
        let archive = export(&pool(43, &[next], &[3], 2), &[]).unwrap();
        let mut reader = V2Reader::open(&archive[..]).unwrap();
        let root = reader.read_vec().unwrap();
        let imported = Index::decode(&root, reader.head().root, &NeverCancel).unwrap();
        let receiver = read_receiver(&mut store).unwrap();
        let step = plan_v2_import(&receiver, reader.head(), reader.entries(), &imported, target, ImportMode::Merge, &NeverCancel).unwrap();
        let ImportStep::Publish(plan) = step else { panic!("{step:?}") };
        assert_eq!(plan.candidate.current.generation, 7);
        store.put_kv(b"/src/main.rs", b"fn main() {}").unwrap();
        let out = apply_v2_import(&mut store, reader, &plan, &imported, &mut [0; STORE_BLOCK_SIZE], &NeverCancel);
        assert_eq!(out, Ok(ImportOutcome::Unchanged { observed: receiver.selector }));
        assert_eq!(read_receiver(&mut store).unwrap().selector, receiver.selector);
    }

    #[test]
    fn v2_import_refuses_malformed_archives_without_writing() {
        let target = PoolTarget::Aarch64LinuxLlsc;
        let dso = AppSpec { slots: vec![(1, Some(TierRank::O3Baseline)), (2, Some(TierRank::O3Baseline)), (3, Some(TierRank::O3Pgo))],
            ..AppSpec::new(seal(&inputs("dso", target)), &[], &[]) };
        let p = pool(4, &[dso.clone()], &[1, 2], 2);
        let archive = export(&p, &[]).unwrap();
        let good = entries(&p);
        let [root, pack1, pack2] = [good[0].clone(), good[1].clone(), good[2].clone()];
        let stray = entries(&pool(4, &[AppSpec::new(seal(&inputs("wm", target)), &[9], &[])], &[3], 2))[1].clone();
        let mut bad_sha = pack2.clone();
        bad_sha.0.sha256.0[0] ^= 1;
        let mut altered = pack2.clone();
        altered.1 = edit_last_frame(altered.1, |b| *b.last_mut().unwrap() ^= 1);
        assert_ne!(sha(&altered.1), pack2.0.sha256);
        // The cold frame (the slot-2 body, last in id order) never decodes; every digest agrees.
        let broken = pool_with(4, &[dso.clone()], &[1, 2], 2, |id, bytes| if id == pack2.0.id { edit_last_frame(bytes, |b| b.fill(0xff)) } else { bytes });
        assert_eq!(export(&broken, &[]).err(), Some(invalid("lz4 output length")), "export checks every frame");
        // Locators name one frame per body; the pack holds both bodies in one frame.
        let one_frame = AppSpec::new(seal(&inputs("dso", target)), &[1, 2], &[]);
        let bodies: Vec<Vec<u8>> = [1, 2].map(|k| data_record(digest(0x30 + TierRank::O3Baseline as u8, k))).into();
        let swapped = pool_with(4, &[one_frame.clone()], &[1], 1, |id, _| fixture_pack(id, &[bodies[1].clone(), bodies[0].clone()], 1).0);
        assert_eq!(export(&swapped, &[]).err(), Some(invalid("record identity")));
        let out_of_bounds = pool_with(4, &[one_frame], &[1], 1, |id, _| fixture_pack(id, &bodies, 2).0);
        assert_eq!(export(&out_of_bounds, &[]).err(), Some(ArchiveError::Wire(WireError::OutOfBounds { field: "locator frame" })));
        let meta = (V2Entry { kind: V2Kind::Meta, id: FileId16::ZERO, len: 1, sha256: sha(&[0]) }, vec![0]);
        let other_root = entries(&pool(4, &[AppSpec::new(seal(&inputs("wm", target)), &[7], &[])], &[1], 2))[0].clone();
        let mut unknown_kind = archive.clone();
        unknown_kind[V2_HEAD_LEN + V2_ENTRY_LEN] = 9;
        let crc = crc32_ieee(&unknown_kind[V2_HEAD_LEN..V2_HEAD_LEN + 3 * V2_ENTRY_LEN]);
        unknown_kind[V2_HEAD_LEN + 3 * V2_ENTRY_LEN..][..4].copy_from_slice(&crc.to_le_bytes());
        let mut trailing = archive.clone();
        trailing.push(0);
        let lse = export(&pool(4, &[AppSpec::new(seal(&inputs("wm", PoolTarget::Aarch64LinuxLse)), &[1], &[])], &[1], 2), &[]).unwrap();
        let cases: Vec<(&str, Vec<u8>, ArchiveError)> = vec![
            ("duplicate", raw_archive(p.tuple, &[root.clone(), pack1.clone(), pack1.clone()]), invalid("duplicate entry")),
            ("unsorted", raw_archive(p.tuple, &[root.clone(), pack2.clone(), pack1.clone()]), invalid("unsorted entry")),
            ("extra unreferenced pack", raw_archive(p.tuple, &[root.clone(), pack1.clone(), pack2.clone(), stray.clone()]), ArchiveError::Extra("unreferenced pack")),
            ("missing cold pack", raw_archive(p.tuple, &[root.clone(), pack1.clone()]), ArchiveError::MissingPack(pack2.0.id)),
            ("bad table sha", raw_archive(p.tuple, &[root.clone(), pack1.clone(), bad_sha]), ArchiveError::Digest("pack entry")),
            ("bad pack sha", raw_archive(p.tuple, &[root.clone(), pack1.clone(), altered]), ArchiveError::Digest("entry")),
            ("malformed cold frame", raw_archive(broken.tuple, &entries(&broken)), invalid("lz4 output length")),
            ("wrong object at valid locator", raw_archive(swapped.tuple, &entries(&swapped)), invalid("record identity")),
            ("out-of-bounds locator", raw_archive(out_of_bounds.tuple, &entries(&out_of_bounds)), ArchiveError::Wire(WireError::OutOfBounds { field: "locator frame" })),
            ("meta first", raw_archive(p.tuple, &[root.clone(), meta.clone(), pack1.clone(), pack2.clone()]), invalid("entry order")),
            ("second root", raw_archive(p.tuple, &[root.clone(), pack1.clone(), pack2.clone(), other_root.clone()]), ArchiveError::Extra("second index root")),
            ("root mismatch", raw_archive(p.tuple, &[other_root, pack1.clone(), pack2.clone()]), invalid("root entry")),
            ("unknown entry kind", unknown_kind, ArchiveError::Wire(WireError::UnknownTag { field: "archive entry kind", tag: 9 })),
            ("trailing", trailing, ArchiveError::Trailing),
            ("truncated", archive[..archive.len() - 1].to_vec(), ArchiveError::Truncated),
            ("other partition", lse, ArchiveError::AppRefused(seal(&inputs("wm", PoolTarget::Aarch64LinuxLse)).key)),
        ];
        let wm = AppSpec::new(seal(&inputs("wm", target)), &[20, 21], &[5]);
        for existing in [false, true] {
            let (mut disk, mut ws) = (vec![0; BLOCKS as usize * STORE_BLOCK_SIZE], vec![0; workspace_len(BLOCKS)]);
            let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
            if existing {
                install(&mut store, &pool(5, &[wm.clone()], &[8], 2));
            }
            let before = read_receiver(&mut store).unwrap();
            for (what, bytes, want) in &cases {
                let result = import(&mut store, bytes, target, ImportMode::Merge);
                assert_eq!(result.as_ref().err(), Some(want), "{what}");
                assert_refused(&mut store, what, result, &before, &p);
            }
            if existing {
                for cut in (0..archive.len()).step_by(37) {
                    let result = import(&mut store, &archive[..cut], target, ImportMode::Merge);
                    assert_refused(&mut store, "cut", result, &before, &p);
                }
                for at in (0..archive.len()).step_by(29).chain([archive.len() - 1]) {
                    let mut flipped = archive.clone();
                    flipped[at] ^= 0x10;
                    let result = import(&mut store, &flipped, target, ImportMode::Merge);
                    assert_refused(&mut store, "flip", result, &before, &p);
                }
            }
            assert!(matches!(import(&mut store, &archive, target, ImportMode::Merge), Ok(ImportOutcome::Committed { .. })), "the intact archive imports");
        }
    }

    #[test]
    fn v2_table_bounds_packs_by_one_store_put_and_index_by_table_size() {
        let p = pool(4, &[AppSpec::new(seal(&inputs("wm", PoolTarget::X86_64Linux)), &[1, 2], &[])], &[1], 2);
        let id = FileId16([0xee; 16]);
        let max = (STORE_PUT_MAX_BYTES - 4 - PoolKey::of(pack_file(id)).as_bytes().len()) as u64;
        let table_only = |len: u64| {
            let rows = [entries(&p)[0].0, V2Entry { kind: V2Kind::Pack, id, len, sha256: Digest32([1; 32]) }];
            let mut out = V2Head { entries: 2, total_len: rows[0].len.wrapping_add(len), chunk_len: V2_MIN_CHUNK, root: p.tuple }.encode().to_vec();
            let mut crc = 0;
            for e in &rows {
                crc = crc32_ieee_update(crc, &e.encode());
                out.extend(e.encode());
            }
            out.extend(crc.to_le_bytes());
            out
        };
        assert!(V2Reader::open(&table_only(max)[..]).is_ok(), "128 MiB - 4 - key fits");
        assert_eq!(V2Reader::open(&table_only(max + 1)[..]).err(), Some(ArchiveError::TooLarge { len: max + 1 }));
        assert_eq!(V2Reader::open(&table_only(u64::MAX - 1)[..]).err(), Some(ArchiveError::Wire(WireError::Overflow { field: "archive total" })));
        for len in [STORE_PUT_MAX_BYTES as u64 + 1, MAX_TABLE_BYTES, MAX_TABLE_BYTES + 1] {
            let root = GenTuple { root_len: len, ..p.tuple };
            let head = V2Head { entries: 1, total_len: len, chunk_len: V2_MIN_CHUNK, root };
            let entry = V2Entry { len, ..entries(&p)[0].0 }.encode();
            let table = [head.encode().as_slice(), &entry, &crc32_ieee(&entry).to_le_bytes()].concat();
            let reader = V2Reader::open(table.as_slice());
            if len > MAX_TABLE_BYTES {
                assert_eq!(reader.err(), Some(ArchiveError::TooLarge { len }));
            } else {
                assert!(reader.is_ok());
            }
        }
        let mut head = V2Head { entries: 1, total_len: p.root.len() as u64, chunk_len: V2_MIN_CHUNK, root: p.tuple };
        for chunk_len in [0, 1000, V2_MIN_CHUNK / 2, V2_MAX_CHUNK * 2] {
            head.chunk_len = chunk_len;
            assert_eq!(V2Head::decode(&head.encode()), Err(WireError::Invalid { field: "archive chunk" }));
        }
    }

    #[test]
    fn v2_table_keeps_image_pages_between_packs_and_meta_and_within_store_lengths() {
        let p = pool(4, &[AppSpec::new(seal(&inputs("wm", PoolTarget::X86_64Linux)), &[1, 2], &[])], &[1], 2);
        let root = entries(&p)[0].0;
        let pack = V2Entry { kind: V2Kind::Pack, id: FileId16([1; 16]), len: 8, sha256: Digest32([1; 32]) };
        let page = V2Entry { kind: V2Kind::Page, id: FileId16([2; 16]), len: u32::MAX as u64, sha256: Digest32([2; 32]) };
        let meta = V2Entry { kind: V2Kind::Meta, id: FileId16([0; 16]), len: 9, sha256: Digest32([3; 32]) };
        let check = |rows: &[V2Entry]| {
            let head = V2Head { entries: rows.len() as u64, total_len: rows.iter().map(|e| e.len).sum(), chunk_len: V2_MIN_CHUNK, root: p.tuple };
            check_v2_table(&head, rows)
        };
        check(&[root, pack, page, meta]).unwrap();
        let len = page.len + 1;
        assert_eq!(check(&[root, pack, V2Entry { len, ..page }]), Err(ArchiveError::TooLarge { len }));
        assert_eq!(check(&[root, page, pack]), Err(invalid("entry order")));
        assert_eq!(check(&[root, meta, page]), Err(invalid("entry order")));
        for id in [root.id, meta.id] {
            assert_eq!(check(&[root, pack, V2Entry { id, ..page }]), Err(invalid("page id")));
        }
    }

    #[test]
    fn v2_export_needs_a_pinned_closed_root_and_bound_qualifications() {
        let target = PoolTarget::Aarch64LinuxLlsc;
        let wm_in = inputs("wm", target);
        let p = pool(4, &[AppSpec::new(seal(&wm_in), &[1, 2, 3], &[1])], &[1], 2);
        let mem = MemPool::new(&p);
        let lease = mem.pin_generation().unwrap().unwrap();
        let other = pool(5, &[AppSpec::new(seal(&wm_in), &[1, 2], &[1])], &[1], 2);
        assert_eq!(export_v2(&mem, &lease, other.tuple, &[], V2_MIN_CHUNK, Vec::new(), &NeverCancel).err(), Some(invalid("unpinned root")));
        assert_eq!(export_v2(&mem, &lease, p.tuple, &[], V2_MIN_CHUNK, Vec::new(), &Stop).err(), Some(ArchiveError::Cancelled));
        let index = Index::decode(&other.root, other.tuple, &NeverCancel).unwrap();
        let spec = ReleaseSpec { target, app: "wm" };
        let q = ReleaseQualification::qualify(&spec, &wm_in, &pristine_pool_source_seal(&wm_in).unwrap(), &index, other.tuple, &hit(5), &NeverCancel).unwrap();
        assert_eq!(export(&p, &[q]).err(), Some(ArchiveError::Conflict("release qualification")), "a qualification of another closure");
        let dso_in = inputs("dso", target);
        let dso = pool(5, &[AppSpec::new(seal(&dso_in), &[1, 2], &[])], &[1], 2);
        let index = Index::decode(&dso.root, dso.tuple, &NeverCancel).unwrap();
        let q = ReleaseQualification::qualify(&ReleaseSpec { target, app: "dso" }, &dso_in, &pristine_pool_source_seal(&dso_in).unwrap(), &index,
            dso.tuple, &hit(5), &NeverCancel).unwrap();
        assert_eq!(export(&p, &[q]).err(), Some(ArchiveError::Extra("qualification without its app")));
    }

    #[test]
    fn v1_and_v2_never_read_each_other() {
        let p = pool(4, &[AppSpec::new(seal(&inputs("wm", PoolTarget::X86_64Linux)), &[1, 2], &[])], &[1], 2);
        let archive = export(&p, &[]).unwrap();
        assert!(JitCache::decode(archive.clone()).unwrap_err().contains("magic"));
        let mut relabeled = archive.clone();
        relabeled[..8].copy_from_slice(MAGIC);
        assert!(JitCache::decode(relabeled).unwrap_err().contains("version"));
        let v1 = table(&[(POOL_SELECTOR_KEY, &[0x11; 200][..])]);
        assert_eq!(V2Reader::open(&v1[..]).err(), Some(ArchiveError::Wire(WireError::BadMagic { found: *MAGIC })));
        let mut relabeled = v1.clone();
        relabeled[..8].copy_from_slice(&V2_MAGIC);
        assert_eq!(V2Reader::open(&relabeled[..]).err(), Some(ArchiveError::Wire(WireError::BadVersion { found: VERSION })));
        assert!(JitCache::decode(raw(1, &[record("/cache/../src/main.rs", b"x")])).is_err(), "v1 refuses a traversal");
        let mut ws = vec![0; workspace_len(BLOCKS)];
        let mut disk = vec![0; BLOCKS as usize * STORE_BLOCK_SIZE];
        let mut store = Store::format(disk.as_mut_slice(), &mut ws).unwrap();
        assert_eq!(import(&mut store, &v1, PoolTarget::X86_64Linux, ImportMode::Merge), Err(ArchiveError::Wire(WireError::BadMagic { found: *MAGIC })));
        assert_eq!(read_receiver(&mut store).unwrap().selector, None);
    }
}
