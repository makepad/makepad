//! MKPIDX01. A root is the common header, generation and feature masks, directory,
//! then consecutive raw pages ordered by section. Pages split tables only between
//! rows. All offsets in rows are relative to the start of the named logical table.
//! The selector authenticates the whole root, including the directory and cold pages.
//!
//! Catalogs are sorted by full logical keys. App-local slots stay in insertion order.
//! A permutation of those slots in symbol order supports binary search even after an
//! upgrade appends a previously unseen target. Only the binding owns the winner.

use crate::recipe::{AppKey, AppRecipe, AppSeal};
use crate::frame::Sha256;
use crate::{checked_mul, checked_range, read_dir, to_usize, Cancel, Digest32, FileHeader,
    FileId16, FrameLocator, GenTuple, LoweringMode, PoolError, PoolFeatureFlags,
    PoolFile, PoolFileKind, PoolLease, PoolReader, SectionDirRow, SectionEncoding, SelectorV2,
    TierVerdict, WireError, WireReader, WireWriter, MAGIC_INDEX};
use core::cmp::Ordering;

pub(crate) fn require(ok: bool, field: &'static str) -> Result<(), WireError> {
    if ok { Ok(()) } else { Err(WireError::Invalid { field }) }
}

pub(crate) fn check_cancel(cancel: &dyn Cancel) -> Result<(), WireError> {
    cancel.progress();
    require(!cancel.cancelled(), "cancelled")
}

fn storage(err: PoolError) -> WireError {
    match err {
        PoolError::Wire(e) => e,
        PoolError::Cancelled => WireError::Invalid { field: "cancelled" },
        PoolError::NotFound => WireError::Invalid { field: "missing pool file" },
        _ => WireError::Invalid { field: "pool read" },
    }
}

// FIPS 180-4 compression shared in form with Relax base's sha256.rs. This crate
// has neither the base crate's allocator nor its std dependency. Hash in bounded
// chunks so pack verification is cancellable and independent of file size.
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn block(h: &mut [u32; 8], b: &[u8]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut bb, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & bb) ^ (a & c) ^ (bb & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = bb;
        bb = a;
        a = t1.wrapping_add(t2);
    }
    for (x, y) in h.iter_mut().zip([a, bb, c, d, e, f, g, hh]) {
        *x = x.wrapping_add(y);
    }
}

struct Hash([u32; 8]);

impl Hash {
    fn new() -> Self {
        Self([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19])
    }

    fn blocks<'a>(&mut self, bytes: &'a [u8]) -> &'a [u8] {
        let mut chunks = bytes.chunks_exact(64);
        for chunk in &mut chunks {
            block(&mut self.0, chunk);
        }
        chunks.remainder()
    }

    fn finish(mut self, rest: &[u8], len: u64) -> Result<Digest32, WireError> {
        let mut tail = [0; 128];
        let n = if rest.len() < 56 { 64 } else { 128 };
        tail[..rest.len()].copy_from_slice(rest);
        tail[rest.len()] = 0x80;
        tail[n - 8..n].copy_from_slice(&checked_mul(len, 8, "sha256 bits")?.to_be_bytes());
        self.blocks(&tail[..n]);
        let mut out = Digest32::ZERO;
        for (dst, word) in out.0.chunks_exact_mut(4).zip(self.0) {
            dst.copy_from_slice(&word.to_be_bytes());
        }
        Ok(out)
    }
}

pub fn sha256(bytes: &[u8], cancel: &dyn Cancel) -> Result<Digest32, WireError> {
    let mut hash = Hash::new();
    let mut rest = &[][..];
    for chunk in bytes.chunks(16384) {
        check_cancel(cancel)?;
        rest = hash.blocks(chunk);
    }
    hash.finish(rest, bytes.len() as u64)
}

fn span<'a>(bytes: &'a [u8], off: u64, len: u64) -> Result<&'a [u8], WireError> {
    let end = checked_range(off, len, bytes.len() as u64, "index span")?;
    Ok(&bytes[to_usize(off, "index offset")?..to_usize(end, "index end")?])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackEntry {
    pub pack_id: FileId16,
    pub file_len: u64,
    pub sha256: Digest32,
    pub pack_flags: u32,
}

impl PackEntry {
    /// An image-local, sealed projection of winners in ordinary function packs.
    /// Only ordinal zero of an image may supply these startup records.
    pub const STARTUP: u32 = 0x3150_5453; // STP1
    pub const LEN: usize = 60;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.pack_id.0)?;
        w.put_u64(self.file_len)?;
        w.put(&self.sha256.0)?;
        w.put_u32(self.pack_flags)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let pack = Self { pack_id: FileId16(r.array()?), file_len: r.u64()?, sha256: Digest32(r.array()?), pack_flags: r.u32()? };
        require(!pack.pack_id.is_zero() && pack.file_len >= FileHeader::LEN as u64, "pack entry")?;
        require(matches!(pack.pack_flags, 0 | Self::STARTUP), "pack flags")?;
        Ok(pack)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FunctionEntry {
    pub fn_code_key: Digest32,
    pub cert_digest: Digest32,
    pub object_id: Digest32,
    pub verdict: TierVerdict,
    pub locator: FrameLocator,
    pub cert_locator: Option<FrameLocator>,
    pub dep_summary_digest: Digest32,
}

impl FunctionEntry {
    pub const LEN: usize = 4 * Digest32::LEN + TierVerdict::LEN + 2 * FrameLocator::LEN + 1;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.fn_code_key.0)?;
        w.put(&self.cert_digest.0)?;
        w.put(&self.object_id.0)?;
        self.verdict.encode(w)?;
        self.locator.encode(w)?;
        w.put_u8(self.cert_locator.is_some() as u8)?;
        self.cert_locator.unwrap_or_default().encode(w)?;
        w.put(&self.dep_summary_digest.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let fn_code_key = Digest32(r.array()?);
        let cert_digest = Digest32(r.array()?);
        let object_id = Digest32(r.array()?);
        let verdict = TierVerdict::decode(r)?;
        let locator = FrameLocator::decode(r)?;
        let cert_locator = match r.u8()? {
            0 => { r.zeros(FrameLocator::LEN, "absent certificate")?; None }
            1 => Some(FrameLocator::decode(r)?),
            tag => return Err(WireError::UnknownTag { field: "certificate", tag: tag.into() }),
        };
        Ok(Self { fn_code_key, cert_digest, object_id, verdict, locator, cert_locator, dep_summary_digest: Digest32(r.array()?) })
    }

    fn key(&self) -> (Digest32, Digest32) {
        (self.fn_code_key, self.cert_digest)
    }

    pub fn selection(&self) -> Selection {
        Selection { cert_digest: self.cert_digest, object_id: self.object_id }
    }

    pub fn eligible(&self, family: Digest32, mode: LoweringMode) -> bool {
        self.fn_code_key == family && self.verdict.mode == mode && self.verdict.eligible()
            && !self.verdict.provisional && !self.cert_digest.is_zero() && !self.dep_summary_digest.is_zero()
    }
}

/// Publisher election in one app environment. Supply the incumbent too. The proof
/// must cover actual reads (including inline-only facts), imports and the expanded
/// closure of this candidate. An unavailable proof is a miss. Errors abort election.
pub fn select_candidate<'a>(
    family: Digest32, mode: LoweringMode, candidates: impl IntoIterator<Item = &'a FunctionEntry>,
    mut prove: impl FnMut(&FunctionEntry) -> Result<bool, WireError>, cancel: &dyn Cancel,
) -> Result<Option<&'a FunctionEntry>, WireError> {
    let mut winner: Option<&FunctionEntry> = None;
    for candidate in candidates {
        check_cancel(cancel)?;
        if !candidate.eligible(family, mode) || !prove(candidate)? {
            continue;
        }
        if let Some(old) = winner {
            match candidate.verdict.preference(&old.verdict) {
                Some(Ordering::Greater) => {}
                Some(Ordering::Equal) if candidate.object_id < old.object_id => {}
                _ => continue,
            }
        }
        winner = Some(candidate);
    }
    Ok(winner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DataKind {
    Immutable, Mutable, Bss, Tls, Vtable, Static,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataEntry {
    pub data_id: Digest32,
    pub locator: FrameLocator,
    pub size: u64,
    pub align: u64,
    pub kind: DataKind,
}

impl DataEntry {
    pub const LEN: usize = Digest32::LEN + FrameLocator::LEN + 17;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.data_id.0)?;
        self.locator.encode(w)?;
        w.put_u64(self.size)?;
        w.put_u64(self.align)?;
        w.put_u8(self.kind as u8)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let data_id = Digest32(r.array()?);
        let locator = FrameLocator::decode(r)?;
        let size = r.u64()?;
        let align = r.u64()?;
        require(align.is_power_of_two(), "data alignment")?;
        let kind = match r.u8()? {
            0 => DataKind::Immutable, 1 => DataKind::Mutable, 2 => DataKind::Bss,
            3 => DataKind::Tls, 4 => DataKind::Vtable, 5 => DataKind::Static,
            tag => return Err(WireError::UnknownTag { field: "data kind", tag: tag.into() }),
        };
        Ok(Self { data_id, locator, size, align, kind })
    }
}

/// The complete, expanded canonical identity. Nested parents are embedded by the
/// producer, never pointers or local slot numbers. Namespace includes the revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity<'a> {
    pub namespace: Digest32,
    pub tag: u16,
    pub payload: &'a [u8],
}

impl<'a> Identity<'a> {
    /// The callable symbol forwards to another binding.
    pub const ALIAS: u16 = 18;
    /// Non-executable dictionary row keyed by a selected function's certificate digest.
    pub const CERT: u16 = 0x8001;
    /// Local symbol identity and its relocation descriptor.
    pub const SYMBOL: u16 = 0x8002;
    /// Data identity, with the content digest followed by placement metadata.
    pub const DATA: u16 = 0x8003;
    /// Diagnostic names of symbols in the image.
    pub const NAME: u16 = 0x8005;
    /// Domain separator of the compiler's input certificate.
    pub const CERT_DOMAIN: &'static [u8] = b"relax-inputs-v1\0";

    pub const HEAD_LEN: usize = Digest32::LEN + 2 + 8;

    pub fn encoded_len(&self) -> usize { Self::HEAD_LEN + self.payload.len() }

    /// The caller appends exactly `len` payload bytes, possibly in several pieces.
    pub fn encode_header(namespace: Digest32, tag: u16, len: usize, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&namespace.0)?;
        w.put_u16(tag)?;
        w.put_u64(len as u64)
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        Self::encode_header(self.namespace, self.tag, self.payload.len(), w)?;
        w.put(self.payload)
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let value = Self::read(&mut r)?;
        r.finish()?;
        Ok(value)
    }

    /// One complete identity in a contiguous dictionary.
    pub fn read(r: &mut WireReader<'a>) -> Result<Self, WireError> {
        let namespace = Digest32(r.array()?);
        let tag = r.u16()?;
        let len = to_usize(r.u64()?, "identity length")?;
        let payload = r.take(len)?;
        require(!payload.is_empty() && tag != 0, "identity")?;
        Ok(Self { namespace, tag, payload })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub cert_digest: Digest32,
    pub object_id: Digest32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    /// SHA-256 of the entire encoded identity, including namespace and discriminator.
    pub symbol: Digest32,
    pub identity_off: u64,
    pub identity_len: u64,
    pub fn_code_key: Digest32,
    pub mode: LoweringMode,
    /// None is an explicit compile-only slot.
    pub selected: Option<Selection>,
}

impl Binding {
    pub const LEN: usize = Digest32::LEN * 4 + 18;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.symbol.0)?;
        w.put_u64(self.identity_off)?;
        w.put_u64(self.identity_len)?;
        w.put(&self.fn_code_key.0)?;
        w.put_u8(self.mode as u8)?;
        w.put_u8(self.selected.is_some() as u8)?;
        match self.selected {
            Some(s) => { w.put(&s.cert_digest.0)?; w.put(&s.object_id.0) }
            None => w.put_zeros(2 * Digest32::LEN),
        }
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let symbol = Digest32(r.array()?);
        let identity_off = r.u64()?;
        let identity_len = r.u64()?;
        let fn_code_key = Digest32(r.array()?);
        let mode = LoweringMode::from_u8(r.u8()?)?;
        let selected = match r.u8()? {
            0 => { r.zeros(2 * Digest32::LEN, "compile-only slot")?; None }
            1 => Some(Selection { cert_digest: Digest32(r.array()?), object_id: Digest32(r.array()?) }),
            tag => return Err(WireError::UnknownTag { field: "selection", tag: tag.into() }),
        };
        Ok(Self { symbol, identity_off, identity_len, fn_code_key, mode, selected })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub key: AppKey,
    pub first_binding: u64,
    pub binding_count: u64,
    pub recipe_off: u64,
    pub recipe_len: u64,
}

impl AppEntry {
    pub const LEN: usize = 3 * Digest32::LEN + 32;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.key.encode(w)?;
        w.put_u64(self.first_binding)?;
        w.put_u64(self.binding_count)?;
        w.put_u64(self.recipe_off)?;
        w.put_u64(self.recipe_len)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self { key: AppKey::decode(r)?, first_binding: r.u64()?, binding_count: r.u64()?,
            recipe_off: r.u64()?, recipe_len: r.u64()? })
    }

    fn global(&self, slot: u64) -> Result<u64, WireError> {
        require(slot < self.binding_count, "slot ordinal")?;
        self.first_binding.checked_add(slot).ok_or(WireError::Overflow { field: "binding ordinal" })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u16)]
pub enum Section {
    Packs = 1, Functions, Data, Bindings, Symbols, Identities, Apps, Recipes, Diagnostics,
    /// [`LiveRow`]s by key and record, and the LE u32 positions of the rows each one needs.
    Live, LiveRefs,
    /// Schema-2 FAST_LINK image pages only.
    FastLaunch = 12, FastStartupFns, FastDataPlan, FastBindings, FastColdIndex, FastNames, ColdHydration,
    /// Ordered proof and launch plan references of a projected image.
    FastMetadata,
}

impl Section {
    pub(crate) fn decode(tag: u16) -> Result<Self, WireError> {
        match tag {
            1 => Ok(Self::Packs), 2 => Ok(Self::Functions), 3 => Ok(Self::Data),
            4 => Ok(Self::Bindings), 5 => Ok(Self::Symbols), 6 => Ok(Self::Identities),
            7 => Ok(Self::Apps), 8 => Ok(Self::Recipes), 9 => Ok(Self::Diagnostics),
            10 => Ok(Self::Live), 11 => Ok(Self::LiveRefs),
            12 => Ok(Self::FastLaunch), 13 => Ok(Self::FastStartupFns), 14 => Ok(Self::FastDataPlan),
            15 => Ok(Self::FastBindings), 16 => Ok(Self::FastColdIndex), 17 => Ok(Self::FastNames),
            18 => Ok(Self::ColdHydration),
            19 => Ok(Self::FastMetadata),
            _ => Err(WireError::UnknownTag { field: "index section", tag: tag.into() }),
        }
    }

    pub(crate) fn width(self) -> usize {
        match self {
            Self::Packs => PackEntry::LEN,
            Self::Functions => FunctionEntry::LEN,
            Self::Data => DataEntry::LEN,
            Self::Bindings => Binding::LEN,
            Self::Symbols => 8,
            Self::Apps => AppEntry::LEN,
            Self::Identities | Self::Recipes | Self::Diagnostics => 1,
            Self::Live => LiveRow::LEN,
            Self::LiveRefs => 4,
            Self::FastStartupFns => crate::fast::FastStartupFn::LEN,
            Self::FastDataPlan => crate::fast::FastDataItem::LEN,
            Self::FastColdIndex => crate::fast::FastColdRow::LEN,
            Self::FastLaunch | Self::FastBindings | Self::FastNames | Self::ColdHydration | Self::FastMetadata => 1,
        }
    }
}

/// The sections an index can have, as slots of a table by their numbers.
pub const SECTIONS: usize = Section::FastMetadata as usize + 1;

/// What a live row's record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LiveKind {
    /// a function's code and the proof its reader checks it by
    Code = 1,
    /// an object that code or another object names
    Data,
    /// the files and variables macros read for the code that needs it, and what they held
    Ledger,
}

/// A record found by the key its producer gives its inputs. One key can have several: each states
/// in itself what else must hold for it, so a reader takes the first that does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveRow {
    pub key: u128,
    /// the record's number in the data table
    pub record: u32,
    pub kind: LiveKind,
    /// the producer's tier byte of code, else 0
    pub tier: u8,
    /// the starts since one last used it
    pub age: u8,
    /// the rows it needs: this span of the references
    pub first_ref: u32,
    pub ref_count: u32,
}

impl LiveRow {
    pub const LEN: usize = 32;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.key.to_le_bytes())?;
        w.put_u32(self.record)?;
        w.put(&[self.kind as u8, self.tier, self.age, 0])?;
        w.put_u32(self.first_ref)?;
        w.put_u32(self.ref_count)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let (key, record) = (u128::from_le_bytes(r.array()?), r.u32()?);
        let [kind, tier, age, zero] = r.array()?;
        require(zero == 0, "live row")?;
        let kind = match kind {
            1 => LiveKind::Code, 2 => LiveKind::Data, 3 => LiveKind::Ledger,
            _ => return Err(WireError::UnknownTag { field: "live row", tag: kind.into() }),
        };
        Ok(Self { key, record, kind, tier, age, first_ref: r.u32()?, ref_count: r.u32()? })
    }
}

/// Encode variable byte streams as pages of bytes. Symbols are LE u64 local slots,
/// one per binding, sorted by full symbol within each app.
#[derive(Clone, Copy, Debug)]
pub struct Page<'a> {
    pub section: Section,
    pub bytes: &'a [u8],
}

const DIR_OFF: u64 = FileHeader::LEN as u64 + 24;
const SCHEMA: u16 = 1;
const ROOT: u16 = 1;

/// Return the byte length before allocating a flat index or transport root.
pub fn index_len(pages: &[Page<'_>], cancel: &dyn Cancel) -> Result<u64, WireError> {
    Ok(index_layout(pages, cancel)?.1)
}

fn index_layout(pages: &[Page<'_>], cancel: &dyn Cancel) -> Result<(u64, u64), WireError> {
    let dir_count = pages.len() as u64;
    let dir_len = checked_mul(dir_count, SectionDirRow::LEN as u64, "index directory")?;
    let offset = checked_range(DIR_OFF, dir_len, u64::MAX, "index directory")?;
    let mut file_len = offset;
    let mut prev = 0;
    for page in pages {
        check_cancel(cancel)?;
        require(page.section < Section::FastLaunch && page.section as u16 >= prev && !page.bytes.is_empty()
            && page.bytes.len() % page.section.width() == 0, "index page")?;
        prev = page.section as u16;
        file_len = checked_range(file_len, page.bytes.len() as u64, u64::MAX, "index size")?;
    }
    Ok((offset, file_len))
}

pub fn encode_index(
    generation: u64, required: PoolFeatureFlags, optional: PoolFeatureFlags,
    pages: &[Page<'_>], w: &mut impl WireWriter, cancel: &dyn Cancel,
) -> Result<(), WireError> {
    require(generation > 0, "generation")?;
    PoolFeatureFlags::negotiate(required, optional, PoolFeatureFlags::SUPPORTED)?;
    let dir_count = pages.len() as u64;
    let (mut offset, file_len) = index_layout(pages, cancel)?;
    FileHeader { magic: MAGIC_INDEX, schema: SCHEMA, kind: ROOT, flags: 0, file_len, dir_off: DIR_OFF, dir_count }.encode(w)?;
    w.put_u64(generation)?;
    w.put_u64(required.0)?;
    w.put_u64(optional.0)?;
    for page in pages {
        let len = page.bytes.len() as u64;
        SectionDirRow {
            section: page.section as u16, encoding: SectionEncoding::Raw as u16, flags: 0,
            offset, stored_len: len, raw_len: len, count: (page.bytes.len() / page.section.width()) as u64,
            sha256: sha256(page.bytes, cancel)?,
        }.encode(w)?;
        offset += len;
    }
    for page in pages {
        check_cancel(cancel)?;
        w.put(page.bytes)?;
    }
    Ok(())
}

type Hasher<'h> = &'h dyn Fn(&[u8]) -> Result<Digest32, WireError>;

#[derive(Clone, Copy)]
pub struct Index<'a> {
    sections: [&'a [u8]; SECTIONS],
    features: PoolFeatureFlags,
}

fn ordered<K: Ord>(count: u64, cancel: &dyn Cancel, mut key: impl FnMut(u64) -> Result<K, WireError>) -> Result<(), WireError> {
    let mut prev = None;
    for i in 0..count {
        check_cancel(cancel)?;
        let next = key(i)?;
        if let Some(old) = prev {
            require(old < next, "duplicate or unordered key")?;
        }
        prev = Some(next);
    }
    Ok(())
}

fn find<K: Ord>(mut end: u64, wanted: K, mut key: impl FnMut(u64) -> Result<K, WireError>) -> Result<u64, WireError> {
    let mut start = 0;
    while start < end {
        let mid = start + (end - start) / 2;
        match key(mid)?.cmp(&wanted) {
            Ordering::Less => start = mid + 1,
            Ordering::Greater => end = mid,
            Ordering::Equal => return Ok(mid),
        }
    }
    Err(WireError::Invalid { field: "missing index key" })
}

impl<'a> Index<'a> {
    pub fn decode(bytes: &'a [u8], tuple: GenTuple, cancel: &dyn Cancel) -> Result<Self, WireError> {
        Self::decode_by(bytes, tuple, &|b: &[u8]| sha256(b, cancel), cancel)
    }

    /// `decode` with the caller's SHA-256.
    pub fn decode_with(bytes: &'a [u8], tuple: GenTuple, sha: &dyn Sha256, cancel: &dyn Cancel) -> Result<Self, WireError> {
        Self::decode_by(bytes, tuple, &|b: &[u8]| Ok(sha.sha256(b)), cancel)
    }

    fn decode_by(bytes: &'a [u8], tuple: GenTuple, hash: Hasher<'_>, cancel: &dyn Cancel) -> Result<Self, WireError> {
        check_cancel(cancel)?;
        SelectorV2::new(tuple, None)?;
        require(bytes.len() as u64 == tuple.root_len, "root length")?;
        require(hash(bytes)? == tuple.root_sha256, "root sha256")?;
        let header = FileHeader::parse(bytes, MAGIC_INDEX, SCHEMA, 0, tuple.root_len)?;
        require(header.kind == ROOT && header.dir_off == DIR_OFF, "index header")?;
        let mut r = WireReader::new(&bytes[FileHeader::LEN..]);
        require(r.u64()? == tuple.generation, "index generation")?;
        let features = PoolFeatureFlags::negotiate(PoolFeatureFlags(r.u64()?), PoolFeatureFlags(r.u64()?), PoolFeatureFlags::SUPPORTED)?;
        let mut index = Self { sections: [&[]; SECTIONS], features };
        let mut end = header.dir_end()?;
        let dir = span(bytes, DIR_OFF, end - DIR_OFF)?;
        let mut prev = 0;
        let mut start = end;
        read_dir(&header, dir, 0, |_, row| {
            check_cancel(cancel)?;
            let section = Section::decode(row.section)?;
            require(section < Section::FastLaunch, "index section")?;
            require(row.encoding == SectionEncoding::Raw as u16 && row.section >= prev && row.offset == end, "page layout")?;
            require(row.count > 0 && checked_mul(row.count, section.width() as u64, "page size")? == row.stored_len, "page count")?;
            let page = span(bytes, row.offset, row.stored_len)?;
            require(hash(page)? == row.sha256, "page sha256")?;
            if row.section != prev {
                start = end;
                prev = row.section;
            }
            end = row.stored_end()?;
            index.sections[section as usize] = span(bytes, start, end - start)?;
            Ok(())
        })?;
        require(end == tuple.root_len, "unclaimed index bytes")?;
        index.check_tables(hash, cancel)?;
        Ok(index)
    }

    /// Borrow freshly produced canonical tables for a merge. These have
    /// no file header or selector. Stored roots must go through decode.
    pub fn from_tables(pages: impl IntoIterator<Item = Page<'a>>, sha: &dyn Sha256, cancel: &dyn Cancel)
        -> Result<Self, WireError> {
        let mut sections: [&'a [u8]; SECTIONS] = [&[]; SECTIONS];
        let mut previous = 0;
        check_cancel(cancel)?;
        for Page { section, bytes } in pages {
            require(section < Section::FastLaunch && section as usize > previous, "table order")?;
            require(!bytes.is_empty() && bytes.len() % section.width() == 0, "table size")?;
            previous = section as usize;
            sections[previous] = bytes;
        }
        let index = Self::over(sections, PoolFeatureFlags::NONE);
        index.check(sha, cancel)?;
        Ok(index)
    }

    /// Tables another layout holds (page.rs).
    pub(crate) fn over(sections: [&'a [u8]; SECTIONS], features: PoolFeatureFlags) -> Self {
        Self { sections, features }
    }

    /// Everything a reader that did not write these tables relies on: their order, every locator
    /// and range, each symbol's identity and each binding's winner.
    pub fn check(&self, sha: &dyn Sha256, cancel: &dyn Cancel) -> Result<(), WireError> {
        self.check_tables(&|b: &[u8]| Ok(sha.sha256(b)), cancel)
    }

    pub fn features(&self) -> PoolFeatureFlags { self.features }

    /// Complete a projected page with the ordinary columns derived from its
    /// authenticated launch rows. The usual index checks still apply.
    pub fn with_projection(mut self, functions: &'a [u8], bindings: &'a [u8], identities: &'a [u8]) -> Result<Self, WireError> {
        require(!self.bytes(Section::FastMetadata).is_empty(), "missing projection")?;
        for (s, bytes) in [(Section::Functions, functions), (Section::Bindings, bindings), (Section::Identities, identities)] {
            require(self.bytes(s).is_empty() && !bytes.is_empty() && bytes.len() % s.width() == 0, "projected column")?;
            self.sections[s as usize] = bytes;
        }
        self.sections[Section::FastMetadata as usize] = &[];
        Ok(self)
    }

    pub fn bytes(&self, section: Section) -> &'a [u8] {
        self.sections[section as usize]
    }

    pub fn count(&self, section: Section) -> u64 {
        (self.bytes(section).len() / section.width()) as u64
    }

    fn row(&self, section: Section, ordinal: u64) -> Result<WireReader<'a>, WireError> {
        let width = section.width() as u64;
        let off = checked_mul(ordinal, width, "row offset")?;
        Ok(WireReader::new(span(self.bytes(section), off, width)?))
    }

    pub fn pack(&self, i: u64) -> Result<PackEntry, WireError> {
        let entry = PackEntry::decode(&mut self.row(Section::Packs, i)?)?;
        require(entry.pack_flags == 0, "ordinary index pack")?;
        Ok(entry)
    }

    fn pack_number(&self, id: FileId16) -> Result<u64, WireError> {
        find(self.count(Section::Packs), id, |i| Ok(self.pack(i)?.pack_id))
    }

    pub fn function(&self, i: u64) -> Result<FunctionEntry, WireError> {
        FunctionEntry::decode(&mut self.row(Section::Functions, i)?)
    }

    pub fn lookup_function(&self, family: Digest32, cert: Digest32) -> Result<FunctionEntry, WireError> {
        self.function(find(self.count(Section::Functions), (family, cert), |i| Ok(self.function(i)?.key()))?)
    }

    pub fn data(&self, i: u64) -> Result<DataEntry, WireError> {
        DataEntry::decode(&mut self.row(Section::Data, i)?)
    }

    pub fn data_number(&self, id: Digest32) -> Result<u64, WireError> {
        find(self.count(Section::Data), id, |i| Ok(self.data(i)?.data_id))
    }

    pub fn binding(&self, app: &AppEntry, slot: u64) -> Result<Binding, WireError> {
        Binding::decode(&mut self.row(Section::Bindings, app.global(slot)?)?)
    }

    pub fn identity_bytes(&self, binding: &Binding) -> Result<&'a [u8], WireError> {
        span(self.bytes(Section::Identities), binding.identity_off, binding.identity_len)
    }

    pub fn identity(&self, binding: &Binding) -> Result<Identity<'a>, WireError> {
        Identity::decode(self.identity_bytes(binding)?)
    }

    fn symbol_slot(&self, app: &AppEntry, i: u64) -> Result<u64, WireError> {
        self.row(Section::Symbols, app.global(i)?)?.u64()
    }

    pub fn lookup_slot(&self, app: &AppEntry, symbol: Digest32) -> Result<u64, WireError> {
        let pos = find(app.binding_count, symbol, |i| Ok(self.binding(app, self.symbol_slot(app, i)?)?.symbol))?;
        self.symbol_slot(app, pos)
    }

    fn app_at(&self, i: u64) -> Result<AppEntry, WireError> {
        AppEntry::decode(&mut self.row(Section::Apps, i)?)
    }

    pub fn app(&self, key: AppKey) -> Result<AppEntry, WireError> {
        self.app_at(find(self.count(Section::Apps), key, |i| Ok(self.app_at(i)?.key))?)
    }

    pub fn recipe(&self, app: &AppEntry) -> Result<AppRecipe<'a>, WireError> {
        AppRecipe::decode(span(self.bytes(Section::Recipes), app.recipe_off, app.recipe_len)?)
    }

    pub fn live(&self, i: u64) -> Result<LiveRow, WireError> {
        LiveRow::decode(&mut self.row(Section::Live, i)?)
    }

    /// The number of the first row at or after `key`'s. Keys are hashes, so the search starts at
    /// `key`'s share of the table and goes from there in growing steps.
    pub fn live_at(&self, key: u128) -> Result<u64, WireError> {
        let (mut lo, mut hi) = (0, self.count(Section::Live));
        let guess = ((key >> 64) * u128::from(hi) >> 64) as u64;
        let mut step = 32;
        if guess < hi && self.live(guess)?.key < key {
            lo = guess + 1;
            while hi - lo > step {
                if self.live(lo + step)?.key >= key { hi = lo + step; break; }
                lo += step + 1;
                step *= 2;
            }
        } else if guess < hi {
            hi = guess;
            while hi - lo > step {
                if self.live(hi - step)?.key < key { lo = hi - step + 1; break; }
                hi -= step;
                step *= 2;
            }
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.live(mid)?.key < key { lo = mid + 1; } else { hi = mid; }
        }
        Ok(lo)
    }

    /// The numbers of the rows `row` needs.
    pub fn live_refs(&self, row: &LiveRow) -> Result<impl Iterator<Item = u64> + 'a, WireError> {
        let refs = span(self.bytes(Section::LiveRefs), u64::from(row.first_ref) * 4, u64::from(row.ref_count) * 4)?;
        Ok(refs.chunks_exact(4).map(|r| u64::from(u32::from_le_bytes([r[0], r[1], r[2], r[3]]))))
    }

    fn check_live(&self, cancel: &dyn Cancel) -> Result<(), WireError> {
        let (rows, refs) = (self.count(Section::Live), self.count(Section::LiveRefs));
        let mut first = 0;
        ordered(rows, cancel, |i| {
            let row = self.live(i)?;
            require(u64::from(row.record) < self.count(Section::Data) && u64::from(row.first_ref) == first, "live row")?;
            first = checked_range(first, row.ref_count.into(), refs, "live references")?;
            for need in self.live_refs(&row)? {
                let need = self.live(need)?.kind;
                require(need == LiveKind::Data || need == LiveKind::Ledger && row.kind == LiveKind::Code, "live reference")?;
            }
            Ok((row.key, row.record))
        })?;
        require(first == refs, "unclaimed live references")
    }

    fn check_locator(&self, loc: FrameLocator) -> Result<(), WireError> {
        self.pack_number(loc.pack_id)?;
        require(loc.raw_len != 0, "empty record")?;
        // Raw frame coordinates may exceed the compressed file length.
        loc.raw_end(u64::MAX)?;
        Ok(())
    }

    fn selected(&self, binding: &Binding) -> Result<FunctionEntry, WireError> {
        let selection = binding.selected.ok_or(WireError::Invalid { field: "missing required slot" })?;
        let f = self.lookup_function(binding.fn_code_key, selection.cert_digest)?;
        require(f.object_id == selection.object_id && f.eligible(binding.fn_code_key, binding.mode), "binding winner")?;
        Ok(f)
    }

    fn check_tables(&self, hash: Hasher<'_>, cancel: &dyn Cancel) -> Result<(), WireError> {
        require(self.bytes(Section::FastMetadata).is_empty(), "unexpanded projection")?;
        ordered(self.count(Section::Packs), cancel, |i| Ok(self.pack(i)?.pack_id))?;
        ordered(self.count(Section::Functions), cancel, |i| {
            let f = self.function(i)?;
            self.check_locator(f.locator)?;
            if let Some(loc) = f.cert_locator { self.check_locator(loc)?; }
            Ok(f.key())
        })?;
        ordered(self.count(Section::Data), cancel, |i| {
            let data = self.data(i)?;
            self.check_locator(data.locator)?;
            Ok(data.data_id)
        })?;
        self.check_live(cancel)?;
        let mut first = 0;
        let mut recipe_off = 0;
        let slots = self.count(Section::Bindings);
        require(self.count(Section::Symbols) == slots, "symbol count")?;
        ordered(self.count(Section::Apps), cancel, |i| {
            let app = self.app_at(i)?;
            require(app.first_binding == first && app.recipe_off == recipe_off, "app layout")?;
            first = checked_range(first, app.binding_count, slots, "app slots")?;
            recipe_off = checked_range(recipe_off, app.recipe_len, self.count(Section::Recipes), "app recipe")?;
            require(self.recipe(&app)?.seal.key == app.key, "recipe key")?;
            // Strict ordering of N valid slot references proves a bijection.
            ordered(app.binding_count, cancel, |j| {
                let b = self.binding(&app, self.symbol_slot(&app, j)?)?;
                let bytes = self.identity_bytes(&b)?;
                Identity::decode(bytes)?;
                require(hash(bytes)? == b.symbol, "symbol identity")?;
                if b.selected.is_some() { self.selected(&b)?; }
                Ok(b.symbol)
            })?;
            Ok(app.key)
        })?;
        require(first == slots && recipe_off == self.count(Section::Recipes), "unclaimed app rows")
    }
}

/// Direct dependencies of an unlinked record, expressed entirely in logical IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Call(Digest32),
    Data(Digest32),
}

/// Independent projection of the record at a frame locator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    Function {
        symbol: Digest32, fn_code_key: Digest32, cert_digest: Digest32, object_id: Digest32,
        verdict: TierVerdict, dep_summary_digest: Digest32,
    },
    Data { data_id: Digest32, size: u64, align: u64, kind: DataKind },
    Certificate(Digest32),
}

/// Adapter to the pack codec. Inspect the specified immutable frame, validate its
/// stored extent, decoded raw span and record integrity, then visit all direct
/// executable/data edges, propagating visitor errors. Never synthesize a record
/// from its expected catalog row. A detached certificate has no executable edges.
pub trait RecordReader: PoolReader {
    fn inspect(
        &self, lease: &Self::Lease, locator: FrameLocator,
        edge: &mut dyn FnMut(Edge) -> Result<(), WireError>, cancel: &dyn Cancel,
    ) -> Result<Record, WireError>;

    /// Verify the actual read set and import contract for this exact environment,
    /// including dependencies that left no relocation. Unknown inputs must miss.
    fn accepts(&self, lease: &Self::Lease, seal: &AppSeal, candidate: &FunctionEntry, cancel: &dyn Cancel) -> Result<bool, WireError>;
}

/// Validation lifetime is bounded by the generation lease. One scratch bit per
/// pack (a bool here) avoids hashing the same immutable file on every graph edge.
pub struct PinnedIndex<'a, R: PoolReader> {
    index: Index<'a>,
    reader: &'a R,
    lease: &'a R::Lease,
    verified: &'a mut [bool],
}

impl<'a, R: PoolReader> PinnedIndex<'a, R> {
    /// Pass an exact root-sized buffer and at least one bool per declared pack.
    pub fn open(
        reader: &'a R, lease: &'a R::Lease, tuple: GenTuple, root: &'a mut [u8],
        verified: &'a mut [bool], cancel: &dyn Cancel,
    ) -> Result<Self, WireError> {
        check_cancel(cancel)?;
        let selector = lease.selector();
        selector.validate()?;
        require(tuple == selector.current || Some(tuple) == selector.previous, "unpinned root")?;
        let file = PoolFile { kind: PoolFileKind::Index, id: tuple.index_id };
        require(tuple.root_len == root.len() as u64 && reader.file_len(lease, file).map_err(storage)? == tuple.root_len, "root length")?;
        let mut off = 0;
        for chunk in root.chunks_mut(65536) {
            check_cancel(cancel)?;
            reader.read_at(lease, file, off, chunk).map_err(storage)?;
            off += chunk.len() as u64;
        }
        let index = Index::decode(root, tuple, cancel)?;
        let count = to_usize(index.count(Section::Packs), "pack count")?;
        let verified = verified.get_mut(..count).ok_or(WireError::NoRoom { at: 0, need: count })?;
        verified.fill(false);
        Ok(Self { index, reader, lease, verified })
    }

    pub fn index(&self) -> &Index<'a> { &self.index }

    fn verify_pack(&mut self, id: FileId16, cancel: &dyn Cancel) -> Result<(), WireError> {
        check_cancel(cancel)?;
        let i = self.index.pack_number(id)?;
        let verified = &mut self.verified[to_usize(i, "pack number")?];
        if *verified { return Ok(()); }
        let pack = self.index.pack(i)?;
        let file = PoolFile { kind: PoolFileKind::Pack, id };
        require(self.reader.file_len(self.lease, file).map_err(storage)? == pack.file_len, "pack length")?;
        let mut buf = [0; 4096];
        let mut hash = Hash::new();
        let mut off = 0;
        let mut rest = &[][..];
        while off < pack.file_len {
            check_cancel(cancel)?;
            let n = to_usize((pack.file_len - off).min(buf.len() as u64), "pack chunk")?;
            self.reader.read_at(self.lease, file, off, &mut buf[..n]).map_err(storage)?;
            rest = hash.blocks(&buf[..n]);
            off += n as u64;
        }
        require(hash.finish(rest, off)? == pack.sha256, "pack sha256")?;
        *verified = true;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidatedBinding<'a> {
    pub identity: Identity<'a>,
    pub function: FunctionEntry,
}

/// Validate one cold hit without front-end state. The caller supplies the receiver's
/// current seal. Validate the complete graph before admitting a startup closure.
pub fn validate_binding<'a, R: RecordReader>(
    pinned: &mut PinnedIndex<'a, R>, seal: &AppSeal, slot: u64, cancel: &dyn Cancel,
) -> Result<ValidatedBinding<'a>, WireError> {
    let app = pinned.checked_app(seal, cancel)?;
    pinned.visit_binding(&app, seal, slot, &mut |_| Ok(()), cancel)
}

impl<'a, R: RecordReader> PinnedIndex<'a, R> {
    pub(crate) fn checked_app(&self, seal: &AppSeal, cancel: &dyn Cancel) -> Result<AppEntry, WireError> {
        check_cancel(cancel)?;
        let app = self.index.app(seal.key)?;
        require(self.index.recipe(&app)?.seal == *seal, "app seal")?;
        Ok(app)
    }

    pub(crate) fn visit_binding(
        &mut self, app: &AppEntry, seal: &AppSeal, slot: u64,
        edge: &mut dyn FnMut(Edge) -> Result<(), WireError>, cancel: &dyn Cancel,
    ) -> Result<ValidatedBinding<'a>, WireError> {
        check_cancel(cancel)?;
        let b = self.index.binding(app, slot)?;
        let f = self.index.selected(&b)?;
        self.verify_pack(f.locator.pack_id, cancel)?;
        if let Some(loc) = f.cert_locator {
            self.verify_pack(loc.pack_id, cancel)?;
            let record = self.reader.inspect(self.lease, loc, &mut |_| Err(WireError::Invalid { field: "certificate edge" }), cancel)?;
            require(record == Record::Certificate(f.cert_digest), "certificate pairing")?;
        }
        let record = self.reader.inspect(self.lease, f.locator, edge, cancel)?;
        require(record == Record::Function {
            symbol: b.symbol, fn_code_key: f.fn_code_key, cert_digest: f.cert_digest,
            object_id: f.object_id, verdict: f.verdict, dep_summary_digest: f.dep_summary_digest,
        }, "function pairing")?;
        require(self.reader.accepts(self.lease, seal, &f, cancel)?, "certificate proof")?;
        check_cancel(cancel)?;
        Ok(ValidatedBinding { identity: self.index.identity(&b)?, function: f })
    }

    pub(crate) fn visit_data(
        &mut self, i: u64, edge: &mut dyn FnMut(Edge) -> Result<(), WireError>, cancel: &dyn Cancel,
    ) -> Result<(), WireError> {
        let d = self.index.data(i)?;
        self.verify_pack(d.locator.pack_id, cancel)?;
        let record = self.reader.inspect(self.lease, d.locator, edge, cancel)?;
        require(record == Record::Data { data_id: d.data_id, size: d.size, align: d.align, kind: d.kind }, "data pairing")?;
        check_cancel(cancel)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{NeverCancel, TierRank};
    use crate::recipe::{validate_app_closure, Ordinals, Visit};
    use alloc::{vec, vec::Vec};
    use core::cell::Cell;

    pub(crate) fn id(last: u8) -> Digest32 {
        let mut d = Digest32([7; 32]);
        d.0[31] = last;
        d
    }

    fn digest(bytes: &[u8]) -> Digest32 { sha256(bytes, &NeverCancel).unwrap() }

    pub(crate) fn recipe() -> AppRecipe<'static> {
        AppRecipe {
            seal: AppSeal {
                key: AppKey { app_id_digest: id(1), target_triple_digest: id(2), profile_digest: id(3) },
                source_seal: id(4), std_digest: id(5), abi: id(6), codegen_id: id(7), host_provided_abi: id(8),
                feature_flags: 0x0102, profile_flags: 0x0304, build_env_digest: id(9),
            },
            entry: 0, main: 0, lang_item: Some(0), startup: Ordinals::new(&[0]), cold: Ordinals::new(&[1]),
            data: Ordinals::new(&[]), statics: Ordinals::new(&[0]), vtables: Ordinals::new(&[1]),
            ctors: Ordinals::new(&[0]), order: Ordinals::new(&[1, 0]),
        }
    }

    fn verdict(rank: TierRank) -> TierVerdict {
        let pgo = rank == TierRank::O3Pgo;
        TierVerdict {
            rank, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: !pgo,
            capped: false, profile_present: pgo, profile_gen: u64::from(pgo),
        }
    }

    const PACK: FileId16 = FileId16([1; 16]);

    fn loc(offset: u64) -> FrameLocator {
        FrameLocator { pack_id: PACK, frame_id: 0, raw_offset: offset, raw_len: 1 }
    }

    fn tuple(bytes: &[u8]) -> GenTuple {
        GenTuple { generation: 42, index_id: FileId16([2; 16]), root_len: bytes.len() as u64, root_sha256: digest(bytes) }
    }

    pub(crate) struct Fixture {
        pub functions: Vec<FunctionEntry>,
        pub bindings: Vec<Binding>,
        pub data: Vec<DataEntry>,
        pub identities: Vec<u8>,
        pub records: Vec<(Record, Vec<Edge>)>,
    }

    impl Fixture {
        pub fn new() -> Self {
            let mut identities = Vec::new();
            let mut bindings = Vec::new();
            let mut functions = Vec::new();
            let mut records = Vec::new();
            for n in 0..3u8 {
                let start = identities.len();
                Identity { namespace: id(n), tag: 1, payload: &[n, 9] }.encode(&mut identities).unwrap();
                let symbol = digest(&identities[start..]);
                let f = FunctionEntry {
                    fn_code_key: id(n), cert_digest: id(10), object_id: id(n + 11), verdict: verdict(TierRank::O3Baseline),
                    locator: loc(n.into()), cert_locator: None, dep_summary_digest: id(n + 20),
                };
                bindings.push(Binding {
                    symbol, identity_off: start as u64, identity_len: (identities.len() - start) as u64,
                    fn_code_key: f.fn_code_key, mode: f.verdict.mode, selected: Some(f.selection()),
                });
                functions.push(f);
                records.push((Self::projection(symbol, f), vec![]));
            }
            let mut data = Vec::new();
            for (i, kind) in [DataKind::Static, DataKind::Vtable, DataKind::Immutable].into_iter().enumerate() {
                let entry = DataEntry { data_id: id(30 + i as u8), locator: loc(3 + i as u64), size: 12, align: 4, kind };
                records.push((Record::Data { data_id: entry.data_id, size: entry.size, align: entry.align, kind }, vec![]));
                data.push(entry);
            }
            Self { functions, bindings, data, identities, records }
        }

        fn projection(symbol: Digest32, f: FunctionEntry) -> Record {
            Record::Function { symbol, fn_code_key: f.fn_code_key, cert_digest: f.cert_digest,
                object_id: f.object_id, verdict: f.verdict, dep_summary_digest: f.dep_summary_digest }
        }

        pub fn pool(&self, recipe: AppRecipe<'_>) -> Memory {
            self.apps(&[(recipe, &self.bindings)])
        }

        fn apps(&self, apps: &[(AppRecipe<'_>, &[Binding])]) -> Memory {
            let mut pack = vec![0; 4112];
            for i in 0..self.records.len() { pack[i] = i as u8; }
            let mut packs = Vec::new();
            PackEntry { pack_id: PACK, file_len: pack.len() as u64, sha256: digest(&pack), pack_flags: 0 }.encode(&mut packs).unwrap();
            let mut functions = Vec::new();
            for f in &self.functions { f.encode(&mut functions).unwrap(); }
            let mut data = Vec::new();
            for d in &self.data { d.encode(&mut data).unwrap(); }
            let mut bindings = Vec::new();
            let mut symbols = Vec::new();
            let mut table = Vec::new();
            let mut recipes = Vec::new();
            for (recipe, rows) in apps {
                let offset = recipes.len();
                recipe.encode(&mut recipes).unwrap();
                AppEntry {
                    key: recipe.seal.key, first_binding: (bindings.len() / Binding::LEN) as u64,
                    binding_count: rows.len() as u64, recipe_off: offset as u64, recipe_len: (recipes.len() - offset) as u64,
                }.encode(&mut table).unwrap();
                for b in *rows { b.encode(&mut bindings).unwrap(); }
                let mut slots: Vec<_> = (0..rows.len()).collect();
                slots.sort_by_key(|&i| rows[i].symbol);
                for i in slots { symbols.put_u64(i as u64).unwrap(); }
            }
            let pages = [
                Page { section: Section::Packs, bytes: &packs },
                Page { section: Section::Functions, bytes: &functions[..FunctionEntry::LEN] },
                Page { section: Section::Functions, bytes: &functions[FunctionEntry::LEN..] },
                Page { section: Section::Data, bytes: &data },
                Page { section: Section::Bindings, bytes: &bindings },
                Page { section: Section::Symbols, bytes: &symbols },
                Page { section: Section::Identities, bytes: &self.identities },
                Page { section: Section::Apps, bytes: &table },
                Page { section: Section::Recipes, bytes: &recipes },
                Page { section: Section::Diagnostics, bytes: b"cold diagnostic" },
            ];
            let mut root = Vec::new();
            encode_index(42, PoolFeatureFlags::NONE, PoolFeatureFlags(8), &pages, &mut root, &NeverCancel).unwrap();
            Memory { selector: SelectorV2::new(tuple(&root), None).unwrap(), root, pack, records: self.records.clone(), reads: Cell::new(0) }
        }
    }

    pub(crate) struct Memory {
        selector: SelectorV2,
        pub root: Vec<u8>,
        pack: Vec<u8>,
        records: Vec<(Record, Vec<Edge>)>,
        pub reads: Cell<usize>,
    }

    impl PoolLease for SelectorV2 {
        fn selector(&self) -> &SelectorV2 { self }
    }

    impl PoolReader for Memory {
        type Lease = SelectorV2;

        fn pin_generation(&self) -> Result<Option<Self::Lease>, PoolError> { Ok(Some(self.selector)) }

        fn file_len(&self, lease: &Self::Lease, file: PoolFile) -> Result<u64, PoolError> {
            match file.kind {
                PoolFileKind::Pack if file.id == PACK => Ok(self.pack.len() as u64),
                PoolFileKind::Index if file.id == lease.current.index_id => Ok(self.root.len() as u64),
                _ => Err(PoolError::NotFound),
            }
        }

        fn read_at(&self, lease: &Self::Lease, file: PoolFile, off: u64, out: &mut [u8]) -> Result<(), PoolError> {
            self.file_len(lease, file)?;
            let bytes = if file.kind == PoolFileKind::Index { &self.root } else { &self.pack };
            out.copy_from_slice(span(bytes, off, out.len() as u64)?);
            Ok(())
        }
    }

    impl RecordReader for Memory {
        fn inspect(
            &self, lease: &Self::Lease, locator: FrameLocator,
            edge: &mut dyn FnMut(Edge) -> Result<(), WireError>, cancel: &dyn Cancel,
        ) -> Result<Record, WireError> {
            check_cancel(cancel)?;
            require(locator.frame_id == 0 && locator.raw_len == 1, "fake frame")?;
            locator.raw_end(self.records.len() as u64)?;
            let mut tag = [0];
            self.read_at(lease, PoolFile { kind: PoolFileKind::Pack, id: locator.pack_id }, locator.raw_offset, &mut tag).map_err(storage)?;
            let (record, edges) = self.records.get(usize::from(tag[0])).ok_or(WireError::Invalid { field: "fake record" })?;
            self.reads.set(self.reads.get() + 1);
            for &e in edges { edge(e)?; }
            Ok(*record)
        }

        fn accepts(&self, _: &Self::Lease, seal: &AppSeal, candidate: &FunctionEntry, _: &dyn Cancel) -> Result<bool, WireError> {
            Ok(candidate.cert_digest == id(10) || (candidate.cert_digest == id(40) && seal.source_seal == id(4)))
        }
    }

    impl Memory {
        pub fn open<'a>(&'a self, root: &'a mut [u8], packs: &'a mut [bool]) -> Result<PinnedIndex<'a, Self>, WireError> {
            PinnedIndex::open(self, &self.selector, self.selector.current, root, packs, &NeverCancel)
        }

        pub fn decode(&self) -> Result<Index<'_>, WireError> {
            Index::decode(&self.root, self.selector.current, &NeverCancel)
        }
    }

    #[test]
    fn canonical_root_and_cold_stream() {
        assert_eq!(digest(b"abc").0, [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
            0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
        ]);
        let f = Fixture::new();
        let m = f.pool(recipe());
        let index = m.decode().unwrap();
        assert_eq!(&m.root[..12], b"MKPIDX01\x01\0\x01\0");
        assert_eq!(&m.root[40..48], &42u64.to_le_bytes());
        assert_eq!(index.features(), PoolFeatureFlags::NONE);
        let app = index.app(recipe().seal.key).unwrap();
        let mut rows = Vec::new();
        for (i, b) in f.bindings.iter().enumerate() {
            let slot = index.lookup_slot(&app, b.symbol).unwrap();
            assert_eq!(slot, i as u64);
            let restored = index.binding(&app, slot).unwrap();
            assert_eq!(*b, restored);
            assert_eq!(index.identity(&restored).unwrap().payload, &[i as u8, 9]);
            rows.push(restored);
            assert_eq!(index.function(slot).unwrap(), f.functions[i]);
            assert_eq!(index.data(slot).unwrap(), f.data[i]);
        }
        let rebuilt = f.apps(&[(index.recipe(&app).unwrap(), &rows)]);
        assert_eq!(rebuilt.root, m.root);
        assert!(index.lookup_function(id(0), id(9)).is_err());
        assert_eq!(index.lookup_function(id(1), id(10)).unwrap(), f.functions[1]);
        assert!(index.data_number(id(33)).is_err());
        assert!(index.app(AppKey { profile_digest: id(99), ..app.key }).is_err());
    }

    #[test]
    fn wide_paged_catalog_and_diagnostic_tail() {
        let mut bytes = Vec::new();
        for n in 0..65537u64 {
            let mut key = id(0);
            key.0[24..].copy_from_slice(&n.to_be_bytes());
            PackEntry { pack_id: FileId16(key.0[16..].try_into().unwrap()), file_len: 100 + n,
                sha256: key, pack_flags: 0 }.encode(&mut bytes).unwrap();
        }
        let split = 65535 * PackEntry::LEN;
        let diag = vec![9; 65537];
        let pages = [
            Page { section: Section::Packs, bytes: &bytes[..split] },
            Page { section: Section::Packs, bytes: &bytes[split..] },
            Page { section: Section::Diagnostics, bytes: &diag },
        ];
        let mut root = Vec::new();
        encode_index(42, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, &pages, &mut root, &NeverCancel).unwrap();
        let index = Index::decode(&root, tuple(&root), &NeverCancel).unwrap();
        assert_eq!(index.count(Section::Packs), 65537);
        assert_eq!(index.bytes(Section::Packs), bytes);
        assert_eq!(index.pack(65536).unwrap().file_len, 65636);
        assert_eq!(index.bytes(Section::Diagnostics), diag);
    }

    #[test]
    fn in_memory_tables_check_structure_and_election() {
        let pool = Fixture::new().pool(recipe());
        let index = pool.decode().unwrap();
        let sha = |bytes: &[u8]| sha256(bytes, &NeverCancel).unwrap();
        let mut pages: Vec<_> = (1..Section::FastLaunch as u16).map(|id| {
            let section = Section::decode(id).unwrap();
            Page { section, bytes: index.bytes(section) }
        }).filter(|p| !p.bytes.is_empty()).collect();
        let open = |pages: &[Page<'_>]| Index::from_tables(pages.iter().copied(), &sha, &NeverCancel).is_ok();
        assert!(open(&pages));
        let last = *pages.last().unwrap();
        pages.push(last);
        assert!(!open(&pages));
        *pages.last_mut().unwrap() = Page { section: Section::FastBindings, bytes: &[0] };
        assert!(!open(&pages));
        pages.pop();
        let mut damaged = index.bytes(Section::Bindings).to_vec();
        let row = pages.iter().position(|p| p.section == Section::Bindings).unwrap();
        damaged[0] ^= 1;
        pages[row].bytes = &damaged;
        assert!(!open(&pages));
        pages[row].bytes = &damaged[1..];
        assert!(!open(&pages));
    }

    #[test]
    fn independent_page_integrity_and_exact_framing() {
        let m = Fixture::new().pool(recipe());
        let h = FileHeader::decode(&mut WireReader::new(&m.root)).unwrap();
        let mut r = WireReader::new(&m.root[DIR_OFF as usize..]);
        for _ in 0..h.dir_count {
            let row = SectionDirRow::decode(&mut r).unwrap();
            let mut damaged = m.root.clone();
            damaged[row.stored_end().unwrap() as usize - 1] ^= 1;
            assert_eq!(Index::decode(&damaged, tuple(&damaged), &NeverCancel).err(), Some(WireError::Invalid { field: "page sha256" }));
        }
        let reject = |bytes: &[u8]| Index::decode(bytes, tuple(bytes), &NeverCancel).err().unwrap();
        let mut bytes = m.root.clone();
        let dir = DIR_OFF as usize;
        bytes[dir + SectionDirRow::LEN + 8..dir + SectionDirRow::LEN + 16].copy_from_slice(&m.root[dir + 8..dir + 16]);
        assert!(matches!(reject(&bytes), WireError::Overlap { .. }));
        for pos in [0, 8, 10, 12, 24, 40, dir, dir + 2, dir + 4, dir + 8, dir + 32] {
            let mut bytes = m.root.clone();
            bytes[pos] ^= 128;
            reject(&bytes);
        }
        let mut bytes = m.root.clone();
        bytes[48] = 4;
        assert_eq!(reject(&bytes), WireError::UnknownFeatures { bits: 4 });
        reject(&m.root[..m.root.len() - 1]);
        bytes = m.root.clone();
        bytes.push(0);
        let len = bytes.len() as u64;
        bytes[16..24].copy_from_slice(&len.to_le_bytes());
        assert_eq!(reject(&bytes), WireError::Invalid { field: "unclaimed index bytes" });
    }

    #[test]
    fn pinned_root_and_pack_integrity() {
        let mut m = Fixture::new().pool(recipe());
        let mut root = vec![0; m.root.len()];
        let lease = m.pin_generation().unwrap().unwrap();
        let mut wrong = lease.current;
        wrong.generation += 1;
        assert!(PinnedIndex::open(&m, &lease, wrong, &mut root, &mut [false], &NeverCancel).is_err());
        m.selector.current.root_len += 1;
        assert!(m.open(&mut root, &mut [false]).is_err());
        m.selector = lease;
        m.selector.current.root_sha256.0[31] ^= 1;
        assert_eq!(m.open(&mut root, &mut [false]).err(), Some(WireError::Invalid { field: "root sha256" }));
        m.selector = lease;
        m.pack[4100] ^= 1;
        let probe = |m: &Memory| {
            let mut root = vec![0; m.root.len()];
            let mut scratch = [true];
            let mut pin = m.open(&mut root, &mut scratch).unwrap();
            validate_binding(&mut pin, &recipe().seal, 1, &NeverCancel).err()
        };
        assert_eq!(probe(&m), Some(WireError::Invalid { field: "pack sha256" }));
        m.pack.pop();
        assert_eq!(probe(&m), Some(WireError::Invalid { field: "pack length" }));
    }

    #[test]
    fn catalog_uniqueness_and_physical_bounds() {
        let mut f = Fixture::new();
        f.functions[1] = f.functions[0];
        assert_eq!(f.pool(recipe()).decode().err(), Some(WireError::Invalid { field: "duplicate or unordered key" }));
        let mut f = Fixture::new();
        f.data[2].data_id = f.data[1].data_id;
        assert!(f.pool(recipe()).decode().is_err());
        let mut f = Fixture::new();
        f.bindings[1] = f.bindings[0];
        assert!(f.pool(recipe()).decode().is_err());
        let mut f = Fixture::new();
        f.bindings[1].selected = f.bindings[0].selected;
        assert_eq!(f.pool(recipe()).decode().err(), Some(WireError::Invalid { field: "binding winner" }));
        let mut f = Fixture::new();
        f.identities[43] ^= 1;
        assert_eq!(f.pool(recipe()).decode().err(), Some(WireError::Invalid { field: "symbol identity" }));
        let mut f = Fixture::new();
        f.data[1].locator.pack_id = FileId16([9; 16]);
        assert!(f.pool(recipe()).decode().is_err());
        let mut f = Fixture::new();
        f.functions[0].locator.raw_offset = u64::MAX;
        assert!(matches!(f.pool(recipe()).decode().err(), Some(WireError::Overflow { .. })));
        f.functions[0].locator = loc(999);
        let m = f.pool(recipe());
        let mut root = vec![0; m.root.len()];
        let mut packs = [false];
        let mut pin = m.open(&mut root, &mut packs).unwrap();
        assert!(matches!(validate_binding(&mut pin, &recipe().seal, 0, &NeverCancel), Err(WireError::OutOfBounds { .. })));
    }

    #[test]
    fn detached_certificate_and_wrong_record_pairing() {
        let mut f = Fixture::new();
        f.functions[1].cert_locator = Some(loc(6));
        f.records.push((Record::Certificate(id(10)), vec![]));
        let probe = |f: &Fixture| {
            let m = f.pool(recipe());
            let mut root = vec![0; m.root.len()];
            let mut packs = [false];
            let mut pin = m.open(&mut root, &mut packs).unwrap();
            validate_binding(&mut pin, &recipe().seal, 1, &NeverCancel).map(|v| v.function)
        };
        assert_eq!(probe(&f), Ok(f.functions[1]));
        f.records[6].0 = Record::Certificate(id(11));
        assert_eq!(probe(&f), Err(WireError::Invalid { field: "certificate pairing" }));
        f.functions[1].cert_locator = None;
        f.functions[1].locator = loc(0);
        assert_eq!(probe(&f), Err(WireError::Invalid { field: "function pairing" }));
    }

    #[test]
    fn upgrades_expand_only_the_proved_app_without_reordering() {
        let mut f = Fixture::new();
        let a = recipe();
        let mut b = a;
        b.seal.key.app_id_digest = id(2);
        b.seal.source_seal = id(99);
        let baseline = f.functions[0];
        let mut pgo = baseline;
        pgo.verdict = verdict(TierRank::O3Pgo);
        pgo.cert_digest = id(40);
        pgo.dep_summary_digest = id(41);
        pgo.object_id = id(42);
        pgo.locator = loc(6);
        let guard = f.bindings[2].symbol;
        let inline_rev = id(66);
        let candidates = [
            FunctionEntry { verdict: verdict(TierRank::O1), object_id: id(50), ..baseline },
            FunctionEntry { verdict: verdict(TierRank::O2), object_id: id(51), ..baseline },
            baseline, pgo,
        ];
        let choose = |inputs: &[FunctionEntry], inline: Digest32, slots: &[Binding]| {
            select_candidate(id(0), LoweringMode::Normal, inputs, |c| {
                Ok(c.cert_digest == id(10) || (c.cert_digest == id(40) && c.dep_summary_digest == id(41)
                    && inline == inline_rev && slots.iter().any(|b| b.symbol == guard && b.selected.is_some())))
            }, &NeverCancel).unwrap().copied().unwrap()
        };
        let mut original = Vec::new();
        a.encode(&mut original).unwrap();
        for n in 1..=4 {
            let elected = choose(&candidates[..n], inline_rev, &f.bindings);
            assert_eq!(elected, candidates[n - 1]);
            let mut stage = Fixture::new();
            stage.functions[0] = elected;
            stage.bindings[0].selected = Some(elected.selection());
            let record = Fixture::projection(stage.bindings[0].symbol, elected);
            if n == 4 {
                stage.records.push((record, vec![Edge::Call(guard)]));
            } else {
                stage.records[0].0 = record;
            }
            let m = stage.pool(a);
            let mut root = vec![0; m.root.len()];
            let mut packs = [false];
            let mut pin = m.open(&mut root, &mut packs).unwrap();
            assert_eq!(pin.index().bytes(Section::Recipes), original);
            assert_eq!(validate_binding(&mut pin, &a.seal, 0, &NeverCancel).unwrap().function, elected);
        }
        assert_eq!(choose(&candidates, id(67), &f.bindings), baseline);
        let other = f.bindings[..2].to_vec();
        assert_eq!(choose(&candidates, inline_rev, &other), baseline);
        f.functions.insert(1, pgo);
        f.records.push((Fixture::projection(f.bindings[0].symbol, pgo), vec![Edge::Call(guard)]));
        f.bindings[0].selected = Some(pgo.selection());
        let m = f.apps(&[(a, &f.bindings), (b, &other)]);
        let mut root = vec![0; m.root.len()];
        let mut packs = [false];
        let mut pin = m.open(&mut root, &mut packs).unwrap();
        for (app, winner, required) in [(a, pgo, 2), (b, baseline, 1)] {
            let validated = validate_binding(&mut pin, &app.seal, 0, &NeverCancel).unwrap();
            assert_eq!(validated.function, winner);
            let closure = validate_app_closure(&mut pin, &app.seal, &mut [Visit::default(); 6], &NeverCancel).unwrap();
            assert_eq!(closure.required_slots, required);
            assert_eq!(pin.index().recipe(&pin.index().app(app.seal.key).unwrap()).unwrap().order, a.order);
        }
        let m = f.pool(b);
        let mut root = vec![0; m.root.len()];
        let mut packs = [false];
        let mut pin = m.open(&mut root, &mut packs).unwrap();
        assert_eq!(validate_binding(&mut pin, &b.seal, 0, &NeverCancel).err(), Some(WireError::Invalid { field: "certificate proof" }));
    }

    #[test]
    fn reject_late_failed_provisional_and_incompatible_candidates() {
        let base = Fixture::new().functions[0];
        let elect = |candidates: &[FunctionEntry]| {
            select_candidate(id(0), LoweringMode::Normal, candidates, |_| Ok(true), &NeverCancel).unwrap().copied()
        };
        let mut good = FunctionEntry { verdict: verdict(TierRank::O3Pgo), ..base };
        for bad in [
            TierVerdict { provisional: true, ..good.verdict },
            TierVerdict { verified: false, ..good.verdict },
            TierVerdict { profile_gen: 0, ..good.verdict },
            TierVerdict { mode: LoweringMode::Plain, ..good.verdict },
        ] {
            let failed = FunctionEntry { verdict: bad, ..base };
            assert_eq!(elect(&[base, failed]), Some(base));
            assert_eq!(elect(&[failed]), None);
        }
        let late = FunctionEntry { verdict: verdict(TierRank::O2), ..base };
        assert_eq!(elect(&[base, late]), Some(base));
        assert_eq!(elect(&[good, late]), Some(good));
        let old = good;
        good.verdict.profile_gen = 2;
        assert_eq!(elect(&[good, old]), Some(good));
        let tie = FunctionEntry { object_id: id(1), cert_digest: id(98), ..good };
        assert_eq!(elect(&[tie, good]), Some(tie));
        assert_eq!(elect(&[good, tie]), Some(tie));
        let capped = FunctionEntry { verdict: TierVerdict { capped: true, ..verdict(TierRank::O1) }, ..base };
        assert_eq!(elect(&[capped]), Some(capped));
        assert!(base.verdict.counting_eligible);
    }
}
