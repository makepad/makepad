//! MKPIDX01 schema 4: an app image page (`PageKind::Image`) whose canonical fast sections are its
//! only form. Schema-2 catalogs list these pages beside schema-2 store pages; a schema-2 page
//! reader refuses them by their schema.
//!
//! ```text
//! head             FileHeader (schema 4, kind 2) | generation | required 0 | optional | directory
//! FastLaunch       raw     seal, roots, stamps, tier counts, pack heads, profile generations,
//!                          digests of the tables and blocks of all ten lazy sections
//! Packs            raw     PackEntry rows, one per FastLaunch pack head
//! FastStartupFns   raw     FastStartupFn rows
//! FastBootPlan     blocks  sparse aliases, imports and runtime setup
//! FastDataImage    blocks  RO, initialized RW and pointer relocations
//! FastDataMap      raw*    data identity -> slab, offset, size, alignment and provenance
//! FastSlotLookup   raw*    symbol -> slot: prefix table and (fingerprint, slot) rows
//! FastDescLookup   raw*    symbol -> descriptor: prefix table and (symbol, target) rows
//! FastDescPool     blocks  descriptor payloads
//! FastColdDigests  raw*    ColdDigest rows (128 B) by slot
//! FastColdMeta     blocks  ColdMeta rows by slot, 1024 to a block, stored by column
//! FastDict         raw*    the symbol dictionary
//! FastProofs       blocks  compact certificates ([`crate::proofs`])
//! FastNames        blocks  UTF-8 names
//! ```
//!
//! Every section is present, in this order, stored as is (`encoding` 0): a "blocks" section is a
//! [`crate::blocks`] table. Sections marked `*` start on a [`FAST_ALIGN`] boundary, the others
//! right after their predecessor; padding is zero. A directory row's `count` is its row count
//! for the three row tables (Packs, FastStartupFns, FastColdDigests) and its byte count
//! otherwise, so the head alone fixes every section's place and length.
//!
//! The catalog row's digest covers the head and each directory row's digest its section.
//! FastLaunch carries a digest per 64 KiB of each raw lazy section and per stored block
//! (after one for the block table itself) of each blocked lazy section.

use crate::blocks::STREAM_BLOCK;
use crate::fast::{row, FastRows, FastStartupFn, FastTarget};
use crate::frame::Sha256;
use crate::index::{require, PackEntry};
use crate::page::{PageEntry, PageKind, FAST_ALIGN};
use crate::recipe::AppSeal;
use crate::record::{BodyFeatureStamp, TableItem, TargetArch};
use crate::{align_up, checked_range, read_dir, Digest32, FileHeader, SectionDirRow, SectionEncoding, TierVerdict, WireError,
    WireReader, WireWriter, MAGIC_INDEX};
use core::ops::Range;

#[cfg(any(test, feature = "alloc"))]
mod build;
#[cfg(any(test, feature = "alloc"))]
mod verify;
#[cfg(any(test, feature = "alloc"))]
pub use build::{encode_image, FastDataImage, ImageInput, Slot};
#[cfg(any(test, feature = "alloc"))]
pub use verify::{check_image, verify_image, ImageReport, ImageSource, Placement, SliceSource};
#[cfg(test)]
mod tests;

/// The schema of image pages.
pub const IMAGE_SCHEMA: u16 = 4;
/// All functions eligible for baseline optimization have a baseline O3 or PGO body.
/// Deliberately cold functions may still be O1.
pub const OPT_BASELINE_O3_COMPLETE: u64 = 1 << 0;
const KNOWN_OPTIONAL: u64 = OPT_BASELINE_O3_COMPLETE;
const APP_PAGE: u16 = 2;
const DIR_OFF: u64 = FileHeader::LEN as u64 + 24;
pub const IMAGE_SECTIONS: usize = 14;
/// The head: header, generation, features and directory.
pub const HEAD_LEN: usize = DIR_OFF as usize + IMAGE_SECTIONS * SectionDirRow::LEN;
/// A chunk of a raw lazy section.
pub const DIGEST_CHUNK: usize = crate::fast::BLOCK_SIZE;
/// Rows of one FastColdMeta block.
pub const META_ROWS: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ImageSection {
    Packs = 1,
    FastLaunch = 12,
    FastStartupFns = 13,
    FastDataImage = 14,
    FastNames = 17,
    FastSlotLookup = 20,
    FastDescLookup = 21,
    FastBootPlan = 22,
    FastColdDigests = 23,
    FastColdMeta = 24,
    FastDict = 25,
    FastProofs = 26,
    FastDescPool = 27,
    FastDataMap = 28,
}

impl ImageSection {
    /// File order: what a launch reads first comes first.
    pub const ORDER: [Self; IMAGE_SECTIONS] = [Self::FastLaunch, Self::Packs, Self::FastStartupFns, Self::FastBootPlan,
        Self::FastDataImage, Self::FastDataMap, Self::FastSlotLookup, Self::FastDescLookup, Self::FastDescPool, Self::FastColdDigests, Self::FastColdMeta,
        Self::FastDict, Self::FastProofs, Self::FastNames];

    pub fn position(self) -> usize {
        Self::ORDER.iter().position(|s| *s == self).unwrap_or(0)
    }

    /// Randomly accessed by row from a mapping: kept apart from its neighbours' VM pages.
    fn aligned(self) -> bool {
        matches!(self, Self::FastDataMap | Self::FastSlotLookup | Self::FastDescLookup | Self::FastColdDigests | Self::FastDict)
    }

    /// The row width of a row table; None for a section counted in bytes.
    fn width(self) -> Option<u64> {
        match self {
            Self::Packs => Some(PackEntry::LEN as u64),
            Self::FastStartupFns => Some(FastStartupFn::LEN as u64),
            Self::FastColdDigests => Some(ColdDigest::LEN as u64),
            _ => None,
        }
    }

    /// The block size of a block-table section.
    pub fn block_raw(self) -> Option<u32> {
        match self {
            Self::FastColdMeta => Some(META_ROWS * ColdMeta::LEN as u32),
            Self::FastBootPlan | Self::FastDescPool | Self::FastDataImage | Self::FastProofs | Self::FastNames => Some(STREAM_BLOCK),
            _ => None,
        }
    }

    fn offset(self, end: u64) -> Result<u64, WireError> {
        if self.aligned() { align_up(end, FAST_ALIGN, "image section") } else { Ok(end) }
    }
}

const NO_ROW: SectionDirRow = SectionDirRow { section: 0, encoding: 0, flags: 0, offset: 0, stored_len: 0, raw_len: 0, count: 0, sha256: Digest32::ZERO };

/// A checked head: where each section is, its length and its digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHead {
    pub generation: u64,
    pub optional: u64,
    pub file_len: u64,
    rows: [SectionDirRow; IMAGE_SECTIONS],
}

impl ImageHead {
    /// The head of a schema-4 page of `file_len` bytes from its first [`HEAD_LEN`] bytes.
    pub fn parse(head: &[u8], file_len: u64) -> Result<Self, WireError> {
        let head = head.get(..HEAD_LEN).ok_or(WireError::Truncated { at: head.len(), need: HEAD_LEN })?;
        let h = FileHeader::parse(head, MAGIC_INDEX, IMAGE_SCHEMA, 0, file_len)?;
        require(h.kind == APP_PAGE && h.dir_off == DIR_OFF && h.dir_count == IMAGE_SECTIONS as u64, "image header")?;
        let mut r = WireReader::new(&head[FileHeader::LEN..DIR_OFF as usize]);
        let generation = r.u64()?;
        let required = r.u64()?;
        require(generation > 0, "generation")?;
        if required != 0 { return Err(WireError::UnknownFeatures { bits: required }); }
        let optional = r.u64()?;
        check_optional(optional)?;
        let mut rows = [NO_ROW; IMAGE_SECTIONS];
        let mut end = HEAD_LEN as u64;
        read_dir(&h, &head[DIR_OFF as usize..], 0, |i, row| {
            let section = ImageSection::ORDER[i as usize];
            require(row.section == section as u16, "image section order")?;
            require(row.encoding == SectionEncoding::Raw as u16, "image section encoding")?;
            require(row.offset == section.offset(end)?, "image layout")?;
            let count = match section.width() {
                Some(width) => {
                    require(row.stored_len % width == 0, "image rows")?;
                    row.stored_len / width
                }
                None => row.stored_len,
            };
            require(row.count == count, "image section count")?;
            end = row.stored_end()?;
            rows[i as usize] = *row;
            Ok(())
        })?;
        require(end == file_len, "unclaimed index bytes")?;
        let head = Self { generation, optional, file_len, rows };
        require(head.row(ImageSection::FastColdDigests).count <= u64::from(u32::MAX), "symbol count")?;
        Ok(head)
    }

    /// The head `entry` names, checked against it: its kind, generation, length and digest.
    pub fn open(head: &[u8], entry: &PageEntry, sha: &dyn Sha256) -> Result<Self, WireError> {
        require(entry.kind == PageKind::Image, "image page kind")?;
        let h = Self::parse(head, entry.file_len)?;
        require(h.generation == entry.written, "page entry")?;
        require(sha.sha256(&head[..HEAD_LEN]) == entry.head_sha256, "page sha256")?;
        Ok(h)
    }

    /// The head of a page with these stored sections (in [`ImageSection::ORDER`]).
    pub fn layout(generation: u64, sections: [&[u8]; IMAGE_SECTIONS], sha: &dyn Sha256) -> Result<Self, WireError> {
        require(generation > 0, "generation")?;
        let mut rows = [NO_ROW; IMAGE_SECTIONS];
        let mut end = HEAD_LEN as u64;
        for ((row, section), bytes) in rows.iter_mut().zip(ImageSection::ORDER).zip(sections) {
            let len = bytes.len() as u64;
            let count = match section.width() {
                Some(width) => {
                    require(len % width == 0, "image rows")?;
                    len / width
                }
                None => len,
            };
            let offset = section.offset(end)?;
            *row = SectionDirRow { section: section as u16, encoding: SectionEncoding::Raw as u16, flags: 0, offset, stored_len: len,
                raw_len: len, count, sha256: sha.sha256(bytes) };
            end = checked_range(offset, len, u64::MAX, "image size")?;
        }
        Ok(Self { generation, optional: 0, file_len: end, rows })
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        check_optional(self.optional)?;
        FileHeader { magic: MAGIC_INDEX, schema: IMAGE_SCHEMA, kind: APP_PAGE, flags: 0, file_len: self.file_len, dir_off: DIR_OFF,
            dir_count: IMAGE_SECTIONS as u64 }.encode(w)?;
        w.put_u64(self.generation)?;
        w.put_u64(0)?;
        w.put_u64(self.optional)?;
        for row in &self.rows { row.encode(w)?; }
        Ok(())
    }

    pub fn row(&self, section: ImageSection) -> SectionDirRow { self.rows[section.position()] }

    /// The section's stored bytes in the file.
    pub fn range(&self, section: ImageSection) -> Range<u64> {
        let row = self.row(section);
        row.offset..row.offset + row.stored_len
    }

    pub fn rows(&self) -> impl Iterator<Item = (ImageSection, SectionDirRow)> + '_ {
        ImageSection::ORDER.into_iter().zip(self.rows)
    }

    /// The zero padding before each section.
    pub fn gaps(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        let ends = core::iter::once(HEAD_LEN as u64).chain(self.rows.iter().map(|r| r.offset + r.stored_len));
        ends.zip(self.rows.iter()).map(|(end, row)| end..row.offset).filter(|gap| !gap.is_empty())
    }

    pub fn total_syms(&self) -> u32 { self.row(ImageSection::FastColdDigests).count as u32 }
    pub fn pack_count(&self) -> u64 { self.row(ImageSection::Packs).count }
    pub fn startup_count(&self) -> u64 { self.row(ImageSection::FastStartupFns).count }
}

fn check_optional(optional: u64) -> Result<(), WireError> {
    if optional & !KNOWN_OPTIONAL != 0 { return Err(WireError::Reserved { field: "image features" }); }
    Ok(())
}

#[cfg(any(test, feature = "alloc"))]
impl ImageInput<'_> {
    /// Set producer attestations before the catalog authenticates the head.
    pub fn encode_with_options(&self, optional: u64, sha: &dyn Sha256) -> Result<alloc::vec::Vec<u8>, WireError> {
        check_optional(optional)?;
        let mut bytes = encode_image(self, sha)?;
        let end = DIR_OFF as usize;
        bytes[end - 8..end].copy_from_slice(&optional.to_le_bytes());
        Ok(bytes)
    }
}

/// Whether a page head states schema 4 (an image page) rather than schema 2.
pub fn is_image(head: &[u8]) -> bool {
    crate::page::index_schema(head) == Some(IMAGE_SCHEMA)
}

// ------------------------------------------------------------ FastLaunch

/// What a launch needs before any table: the seal it was built under and its layout totals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchHead {
    pub seal: AppSeal,
    /// The measured inputs the replay guards of the image's certificates commit to.
    pub sealed_inputs: Digest32,
    pub root_crate: Digest32,
    pub ro_len: u64,
    pub rw_len: u64,
    pub exec_len: u64,
    pub mapped_o1: u32,
    pub mapped_o3_baseline: u32,
    pub mapped_o3_pgo: u32,
    /// Zero if the startup rows do not describe a dense prefix of slots.
    pub startup_slot_count: u32,
}

impl LaunchHead {
    pub const LEN: usize = AppSeal::LEN + 2 * Digest32::LEN + 40;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.seal.encode(w)?;
        w.put(&self.sealed_inputs.0)?;
        w.put(&self.root_crate.0)?;
        w.put_u64(self.ro_len)?;
        w.put_u64(self.rw_len)?;
        w.put_u64(self.exec_len)?;
        w.put_u32(self.mapped_o1)?;
        w.put_u32(self.mapped_o3_baseline)?;
        w.put_u32(self.mapped_o3_pgo)?;
        w.put_u32(self.startup_slot_count)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self { seal: AppSeal::decode(r)?, sealed_inputs: Digest32(r.array()?), root_crate: Digest32(r.array()?), ro_len: r.u64()?,
            rw_len: r.u64()?, exec_len: r.u64()?, mapped_o1: r.u32()?, mapped_o3_baseline: r.u32()?, mapped_o3_pgo: r.u32()?,
            startup_slot_count: r.u32()? })
    }
}

row! {
    /// The measured profile generation of one O3 PGO winner; every other slot has none.
    ProfileGen { slot_id: u32, generation: u64 } pad 0
}

/// The variable tables of FastLaunch, as a writer supplies them.
#[derive(Clone, Copy, Debug, Default)]
pub struct LaunchTables<'a> {
    /// Entry, main and the optional lang item, in that order.
    pub roots: &'a [u32],
    /// In order, with repeats.
    pub ctors: &'a [u32],
    pub callbacks: &'a [u32],
    pub feature_stamps: &'a [(TargetArch, BodyFeatureStamp)],
    /// The head digest of each pack in Packs order.
    pub pack_heads: &'a [Digest32],
    /// Ascending by slot.
    pub profile_gens: &'a [ProfileGen],
    /// The inputs certificates were proved against beside the image's own, ascending.
    pub cert_scopes: &'a [Digest32],
    pub digest_hashes: &'a [Digest32],
    pub dict_hashes: &'a [Digest32],
    pub proof_hashes: &'a [Digest32],
    pub name_hashes: &'a [Digest32],
    pub meta_hashes: &'a [Digest32],
    pub slot_lookup_hashes: &'a [Digest32],
    pub desc_lookup_hashes: &'a [Digest32],
    pub desc_pool_hashes: &'a [Digest32],
    pub data_image_hashes: &'a [Digest32],
    pub data_map_hashes: &'a [Digest32],
}

/// A decoded FastLaunch: views over its tables.
#[derive(Clone, Copy, Debug)]
pub struct ImageLaunch<'a> {
    pub head: LaunchHead,
    pub roots: FastRows<'a, u32>,
    pub ctors: FastRows<'a, u32>,
    pub callbacks: FastRows<'a, u32>,
    pub feature_stamps: FastRows<'a, (TargetArch, BodyFeatureStamp)>,
    pub pack_heads: FastRows<'a, Digest32>,
    pub profile_gens: FastRows<'a, ProfileGen>,
    pub cert_scopes: FastRows<'a, Digest32>,
    pub digest_hashes: FastRows<'a, Digest32>,
    pub dict_hashes: FastRows<'a, Digest32>,
    pub proof_hashes: FastRows<'a, Digest32>,
    pub name_hashes: FastRows<'a, Digest32>,
    pub meta_hashes: FastRows<'a, Digest32>,
    pub slot_lookup_hashes: FastRows<'a, Digest32>,
    pub desc_lookup_hashes: FastRows<'a, Digest32>,
    pub desc_pool_hashes: FastRows<'a, Digest32>,
    pub data_image_hashes: FastRows<'a, Digest32>,
    pub data_map_hashes: FastRows<'a, Digest32>,
}

fn count32(n: usize) -> Result<u32, WireError> {
    u32::try_from(n).map_err(|_| WireError::Overflow { field: "launch table" })
}

impl<'a> ImageLaunch<'a> {
    pub fn encode(head: &LaunchHead, t: &LaunchTables<'_>, w: &mut impl WireWriter) -> Result<(), WireError> {
        head.encode(w)?;
        let hashes = [t.digest_hashes, t.dict_hashes, t.proof_hashes, t.name_hashes, t.meta_hashes, t.slot_lookup_hashes,
            t.desc_lookup_hashes, t.desc_pool_hashes, t.data_image_hashes, t.data_map_hashes];
        for n in [t.roots.len(), t.ctors.len(), t.callbacks.len(), t.feature_stamps.len(), t.pack_heads.len(), t.profile_gens.len(), t.cert_scopes.len()]
            .into_iter().chain(hashes.iter().map(|h| h.len())) {
            w.put_u32(count32(n)?)?;
        }
        for id in t.roots.iter().chain(t.ctors).chain(t.callbacks) { w.put_u32(*id)?; }
        for stamp in t.feature_stamps { stamp.put(w)?; }
        for head in t.pack_heads { head.put(w)?; }
        for gen in t.profile_gens { gen.put(w)?; }
        for scope in t.cert_scopes { scope.put(w)?; }
        for digest in hashes.into_iter().flatten() { digest.put(w)?; }
        Ok(())
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let head = LaunchHead::decode(&mut r)?;
        let mut n = [0u32; 17];
        for n in &mut n { *n = r.u32()?; }
        let launch = Self {
            head, roots: FastRows::take(&mut r, n[0])?, ctors: FastRows::take(&mut r, n[1])?, callbacks: FastRows::take(&mut r, n[2])?,
            feature_stamps: FastRows::take(&mut r, n[3])?, pack_heads: FastRows::take(&mut r, n[4])?, profile_gens: FastRows::take(&mut r, n[5])?,
            cert_scopes: FastRows::take(&mut r, n[6])?,
            digest_hashes: FastRows::take(&mut r, n[7])?, dict_hashes: FastRows::take(&mut r, n[8])?, proof_hashes: FastRows::take(&mut r, n[9])?,
            name_hashes: FastRows::take(&mut r, n[10])?, meta_hashes: FastRows::take(&mut r, n[11])?,
            slot_lookup_hashes: FastRows::take(&mut r, n[12])?, desc_lookup_hashes: FastRows::take(&mut r, n[13])?,
            desc_pool_hashes: FastRows::take(&mut r, n[14])?, data_image_hashes: FastRows::take(&mut r, n[15])?,
            data_map_hashes: FastRows::take(&mut r, n[16])?,
        };
        r.finish()?;
        Ok(launch)
    }

    /// Block-table digest first for blocked sections. Eager sections have no block digests.
    pub fn hashes(&self, section: ImageSection) -> Option<FastRows<'a, Digest32>> {
        use ImageSection::*;
        Some(match section {
            FastColdDigests => self.digest_hashes,
            FastColdMeta => self.meta_hashes,
            FastSlotLookup => self.slot_lookup_hashes,
            FastDescLookup => self.desc_lookup_hashes,
            FastDescPool => self.desc_pool_hashes,
            FastDataImage => self.data_image_hashes,
            FastDataMap => self.data_map_hashes,
            FastDict => self.dict_hashes,
            FastProofs => self.proof_hashes,
            FastNames => self.name_hashes,
            FastLaunch | Packs | FastStartupFns | FastBootPlan => return None,
        })
    }

    /// Check the launch tables using only the image head. A lazy block table's digest
    /// count is checked against that table when it is first opened.
    pub fn check(&self, head: &ImageHead) -> Result<(), WireError> {
        let total = head.total_syms();
        require(matches!(self.roots.len(), 2 | 3), "entry points")?;
        let mapped = u64::from(self.head.mapped_o1) + u64::from(self.head.mapped_o3_baseline) + u64::from(self.head.mapped_o3_pgo);
        require(mapped <= u64::from(total) && self.head.mapped_o3_pgo as usize == self.profile_gens.len(), "mapped tiers")?;
        require(head.startup_count() <= u64::from(total)
            && (self.head.startup_slot_count == 0 || u64::from(self.head.startup_slot_count) == head.startup_count()), "startup slot count")?;
        for id in self.roots.iter().chain(self.ctors.iter()).chain(self.callbacks.iter()) {
            require(id? < total, "launch slot")?;
        }
        for (i, stamp) in self.feature_stamps.iter().enumerate() {
            let stamp = stamp?;
            require(stamp.0 == self.feature_stamps.get(0)?.0, "image architecture")?;
            for prior in self.feature_stamps.iter().take(i) { require(prior? != stamp, "duplicate feature stamp")?; }
        }
        require(self.pack_heads.len() as u64 == head.pack_count(), "launch pack heads")?;
        for digest in self.pack_heads.iter() { require(!digest?.is_zero(), "pack head")?; }
        let mut last = None;
        for gen in self.profile_gens.iter() {
            let gen = gen?;
            require(gen.slot_id < total && gen.generation != 0 && last.is_none_or(|l| l < gen.slot_id), "profile generation")?;
            last = Some(gen.slot_id);
        }
        let mut last = self.head.sealed_inputs;
        for (i, scope) in self.cert_scopes.iter().enumerate() {
            let scope = scope?;
            require(!scope.is_zero() && scope != self.head.sealed_inputs && (i == 0 || last < scope), "certificate scope")?;
            last = scope;
        }
        for (section, row) in head.rows() {
            if let Some(hashes) = self.hashes(section) {
                if section.block_raw().is_some() {
                    require(!hashes.is_empty(), "block table digest")?;
                } else {
                    require(hashes.len() as u64 == row.stored_len.div_ceil(DIGEST_CHUNK as u64), "launch chunk digests")?;
                }
            }
        }
        Ok(())
    }

    /// The profile generation of `slot` (0: none).
    pub fn profile_gen(&self, slot: u32) -> Result<u64, WireError> {
        let (mut lo, mut hi) = (0, self.profile_gens.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let gen = self.profile_gens.get(mid)?;
            if gen.slot_id == slot { return Ok(gen.generation); }
            if gen.slot_id < slot { lo = mid + 1; } else { hi = mid; }
        }
        Ok(0)
    }
}

// ------------------------------------------------------------ cold rows

row! {
    /// A slot's identity digests. Unselected and alias slots have zero object and certificate.
    ColdDigest { sym: Digest32, family: Digest32, object_id: Digest32, cert_digest: Digest32 } pad 0
}
const _: () = assert!(ColdDigest::LEN == 128 && DIGEST_CHUNK % ColdDigest::LEN == 0);

/// A slot's other cold fields. Stored in [`META_ROWS`]-row blocks column by column, with
/// `name_off` and `proof_off` as differences from the row before (from zero in a block's first
/// row), so the columns compress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColdMeta {
    pub pack_idx: u32,
    /// The slot's row in FastDict.
    pub dict_ord: u32,
    pub frame_id: u32,
    pub raw_off: u32,
    pub raw_len: u64,
    /// The low three bytes of the TierVerdict wire form (rank, mode, flags) and log2 of the code
    /// alignment in the high byte ([`ColdMeta::pack_verdict`]).
    pub verdict: u32,
    /// The physical slot an alias forwards to; `u32::MAX`: none.
    pub alias_target: u32,
    pub name_off: u64,
    pub name_len: u32,
    pub proof_off: u64,
    pub proof_len: u32,
    pub code_len: u32,
    pub unwind_len: u32,
    pub reloc_count: u32,
    /// A shared slot's record length, `raw_len` being zero: the record at its place is stored
    /// under another function's identity (see [`SlotClass::Shared`]).
    pub shared_len: u32,
}

/// Column widths, in stored order.
const META_COLUMNS: [usize; 15] = [4, 4, 4, 4, 8, 4, 4, 8, 4, 8, 4, 4, 4, 4, 4];

/// What a slot is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotClass {
    /// A selected winner with its code in a pack.
    Physical,
    /// A selected winner whose record is another function's but for the identity digests, and
    /// stored once, under that one's. The slot keeps its own object id, certificate and code: a
    /// reader authenticates the bytes under the slot's identity
    /// ([`crate::record::StampedFnRecord::decode_as`]). Baseline O3 only, a body no later
    /// promotion replaces. The launch's tier counts leave these slots out.
    Shared,
    /// Forwards to the slot with code it names.
    Alias(u32),
    /// Nothing selected: compiled on demand.
    Unselected,
}

/// The bounds a slot's references must lie in.
#[derive(Clone, Copy, Debug)]
pub struct SlotLimits {
    pub total_syms: u32,
    pub packs: u64,
    pub names_len: u64,
    pub proofs_len: u64,
}

impl ColdMeta {
    pub const LEN: usize = 72;
    pub const NO_ALIAS: u32 = u32::MAX;

    /// Whether the slot has a record, its own or a shared one.
    pub fn placed(&self) -> bool { self.record_len() != 0 }

    /// The length of the slot's record, its own or a shared one.
    pub fn record_len(&self) -> u64 { if self.raw_len != 0 { self.raw_len } else { self.shared_len.into() } }

    /// The row with a shared record's length in `raw_len`, for readers of the record itself.
    pub fn resolved(self) -> Self { Self { raw_len: self.record_len(), shared_len: 0, ..self } }

    fn columns(&self) -> [u64; META_COLUMNS.len()] {
        [self.pack_idx.into(), self.dict_ord.into(), self.frame_id.into(), self.raw_off.into(), self.raw_len, self.verdict.into(),
            self.alias_target.into(), self.name_off, self.name_len.into(), self.proof_off, self.proof_len.into(), self.code_len.into(),
            self.unwind_len.into(), self.reloc_count.into(), self.shared_len.into()]
    }

    fn from_columns(c: [u64; META_COLUMNS.len()]) -> Self {
        Self { pack_idx: c[0] as u32, dict_ord: c[1] as u32, frame_id: c[2] as u32, raw_off: c[3] as u32, raw_len: c[4], verdict: c[5] as u32,
            alias_target: c[6] as u32, name_off: c[7], name_len: c[8] as u32, proof_off: c[9], proof_len: c[10] as u32, code_len: c[11] as u32,
            unwind_len: c[12] as u32, reloc_count: c[13] as u32, shared_len: c[14] as u32 }
    }

    /// The verdict word: `verdict`'s rank, mode and flags, and `log2(code_align)`.
    pub fn pack_verdict(verdict: &TierVerdict, code_align: u32) -> Result<u32, WireError> {
        require(code_align.is_power_of_two(), "code alignment")?;
        let mut bytes = [0; TierVerdict::LEN];
        verdict.encode(&mut crate::SliceWriter::new(&mut bytes))?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], code_align.trailing_zeros() as u8]))
    }

    /// The low three bytes of the verdict, as FastStartupFn rows carry them.
    pub fn verdict_packed(&self) -> u64 { u64::from(self.verdict & 0x00ff_ffff) }

    pub fn code_align(&self) -> Result<u32, WireError> {
        let log2 = self.verdict >> 24;
        require(log2 < 32, "code alignment")?;
        Ok(1 << log2)
    }

    /// The verdict with the slot's profile generation from FastLaunch.
    pub fn tier(&self, profile_gen: u64) -> Result<TierVerdict, WireError> {
        let mut bytes = [0; TierVerdict::LEN];
        bytes[..3].copy_from_slice(&self.verdict.to_le_bytes()[..3]);
        bytes[3..].copy_from_slice(&profile_gen.to_le_bytes());
        TierVerdict::decode(&mut WireReader::new(&bytes))
    }

    /// The slot's class and its local checks. A physical or shared slot is an eligible verdict (with its
    /// profile generation, 0 when it has none) at a nonempty place in a pack, with code and a
    /// certificate; alias and unselected slots carry only their dictionary row, name and target.
    pub fn class(&self, slot: u32, digest: &ColdDigest, profile_gen: u64, limits: &SlotLimits) -> Result<SlotClass, WireError> {
        require(!digest.sym.is_zero() && !digest.family.is_zero(), "slot identity")?;
        checked_range(self.name_off, self.name_len.into(), limits.names_len, "slot name")?;
        if self.placed() {
            require((self.raw_len == 0 || self.shared_len == 0) && self.alias_target == Self::NO_ALIAS && u64::from(self.pack_idx) < limits.packs && self.code_len > 0 && self.proof_len > 0
                && !digest.object_id.is_zero() && !digest.cert_digest.is_zero(), "physical slot")?;
            checked_range(self.proof_off, self.proof_len.into(), limits.proofs_len, "slot proof")?;
            self.code_align()?;
            let tier = self.tier(profile_gen)?;
            require(tier.eligible(), "slot verdict")?;
            if self.raw_len != 0 { return Ok(SlotClass::Physical); }
            require(tier.rank.is_baseline_o3(), "shared slot verdict")?;
            return Ok(SlotClass::Shared);
        }
        require(profile_gen == 0 && digest.object_id.is_zero() && digest.cert_digest.is_zero(), "unplaced slot")?;
        require((self.pack_idx, self.frame_id, self.raw_off, self.verdict, self.proof_off, self.proof_len, self.code_len, self.unwind_len,
            self.reloc_count) == (0, 0, 0, 0, 0, 0, 0, 0, 0), "unplaced slot")?;
        if self.alias_target == Self::NO_ALIAS { return Ok(SlotClass::Unselected); }
        require(self.alias_target < limits.total_syms && self.alias_target != slot, "alias target")?;
        Ok(SlotClass::Alias(self.alias_target))
    }

    /// Appends `rows` (one block) to `w` column by column.
    pub fn encode_block(rows: &[ColdMeta], w: &mut impl WireWriter) -> Result<(), WireError> {
        require(!rows.is_empty() && rows.len() <= META_ROWS as usize, "meta block rows")?;
        for (c, width) in META_COLUMNS.iter().enumerate() {
            let mut prev = 0u64;
            for row in rows {
                let mut v = row.columns()[c];
                if c == 7 || c == 9 {
                    (v, prev) = (v.wrapping_sub(prev), v);
                }
                w.put(&v.to_le_bytes()[..*width])?;
            }
        }
        Ok(())
    }
}

/// One decoded FastColdMeta block.
#[derive(Clone, Copy, Debug)]
pub struct MetaBlock<'a> {
    bytes: &'a [u8],
    rows: usize,
}

impl<'a> MetaBlock<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, WireError> {
        require(bytes.len() % ColdMeta::LEN == 0 && bytes.len() <= META_ROWS as usize * ColdMeta::LEN, "meta block")?;
        Ok(Self { bytes, rows: bytes.len() / ColdMeta::LEN })
    }

    pub fn len(&self) -> usize { self.rows }
    pub fn is_empty(&self) -> bool { self.rows == 0 }

    fn column(&self, c: usize, i: usize) -> u64 {
        let start: usize = META_COLUMNS[..c].iter().sum::<usize>() * self.rows;
        let width = META_COLUMNS[c];
        let at = start + i * width;
        let mut word = [0; 8];
        word[..width].copy_from_slice(&self.bytes[at..at + width]);
        u64::from_le_bytes(word)
    }

    fn stored(&self, i: usize) -> [u64; META_COLUMNS.len()] {
        core::array::from_fn(|c| self.column(c, i))
    }

    /// Row `i` (its offsets summed from the block's start).
    pub fn row(&self, i: usize) -> Result<ColdMeta, WireError> {
        require(i < self.rows, "meta row")?;
        let (mut name, mut proof) = (0u64, 0u64);
        for j in 0..=i {
            name = name.wrapping_add(self.column(7, j));
            proof = proof.wrapping_add(self.column(9, j));
        }
        let mut c = self.stored(i);
        (c[7], c[9]) = (name, proof);
        Ok(ColdMeta::from_columns(c))
    }

    pub fn rows(&self) -> impl Iterator<Item = ColdMeta> + '_ {
        let (mut name, mut proof) = (0u64, 0u64);
        (0..self.rows).map(move |i| {
            let mut c = self.stored(i);
            name = name.wrapping_add(c[7]);
            proof = proof.wrapping_add(c[9]);
            (c[7], c[9]) = (name, proof);
            ColdMeta::from_columns(c)
        })
    }
}

// ------------------------------------------------------------ boot plan

row! {
    /// An alias and the physical slot it forwards to.
    Alias { slot_id: u32, target: u32 } pad 0
}

/// Eager setup. The compiler owns the import and declaration payloads. The wire owns
/// their framing and the slot lists. Counted arrays use a little-endian u32 count.
#[derive(Clone, Copy, Debug)]
pub struct FastBootPlan<'a> {
    pub aliases: FastRows<'a, Alias>,
    pub import_count: u32,
    /// Descriptors of symbols, excluding file and definition rows.
    pub symbol_count: u32,
    pub plan: &'a [u8],
    pub payload: &'a [u8],
    /// One packed lower-mode, function-pointer and O3 flag byte per slot.
    pub traits: &'a [u8],
    pub startup: FastRows<'a, u32>,
    pub order: FastRows<'a, u32>,
    pub statics: FastRows<'a, Digest32>,
    declarations: &'a [u8],
    declaration_count: u32,
    vtables: &'a [u8],
    vtable_count: u32,
}

impl<'a> FastBootPlan<'a> {
    pub const MODE: u8 = 3;
    pub const FN_PTR: u8 = 4;
    pub const O3: u8 = 8;
    pub const DEF: u16 = 0x8004;

    pub fn decode(bytes: &'a [u8], total_syms: u32) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let count = r.u32()?;
        let import_count = r.u32()?;
        let symbol_count = r.u32()?;
        let aliases = FastRows::<Alias>::take(&mut r, count)?;
        let mut last = None;
        for alias in aliases.iter() {
            let alias = alias?;
            require(last < Some(alias.slot_id) && alias.slot_id < total_syms && alias.target < total_syms
                && alias.target != alias.slot_id, "boot alias")?;
            last = Some(alias.slot_id);
        }
        let plan = &bytes[r.position()..];
        let mut prior = Digest32::ZERO;
        for _ in 0..import_count {
            let (key, _) = Self::descriptor(&mut r)?;
            require(prior < key, "boot import order")?;
            prior = key;
        }
        let payload = &bytes[r.position()..];
        let traits = r.take(total_syms as usize)?;
        let startup = Self::slots(&mut r)?;
        let order = Self::slots(&mut r)?;
        for slot in startup.iter().chain(order.iter()) { require(slot? < total_syms, "boot slot")?; }
        let declaration_count = r.u32()?;
        let start = r.position();
        for _ in 0..declaration_count { Self::declaration(&mut r)?; }
        let declarations = &bytes[start..r.position()];
        let n = r.u32()?;
        let statics = FastRows::<Digest32>::take(&mut r, n)?;
        for id in statics.iter() { require(!id?.is_zero(), "static identity")?; }
        let vtable_count = r.u32()?;
        let vtables = &bytes[r.position()..];
        for _ in 0..vtable_count {
            let (_, _, makers) = Self::vtable(&mut r)?;
            for slot in makers.iter() { require(slot? < total_syms, "vtable maker")?; }
        }
        r.finish()?;
        Ok(Self { aliases, import_count, symbol_count, plan, payload, traits, startup, order, statics, declarations, declaration_count, vtables, vtable_count })
    }

    fn slots(r: &mut WireReader<'a>) -> Result<FastRows<'a, u32>, WireError> {
        let n = r.u32()?;
        FastRows::take(r, n)
    }

    fn descriptor(r: &mut WireReader<'a>) -> Result<(Digest32, &'a [u8]), WireError> {
        let key = Digest32(r.array()?);
        let len = r.u32()?;
        require(!key.is_zero() && len != 0, "boot descriptor")?;
        Ok((key, r.take(len as usize)?))
    }

    fn declaration(r: &mut WireReader<'a>) -> Result<(u16, Digest32, &'a [u8]), WireError> {
        let tag = r.u16()?;
        require(matches!(tag, crate::index::Identity::SYMBOL | Self::DEF), "boot declaration tag")?;
        let (key, bytes) = Self::descriptor(r)?;
        Ok((tag, key, bytes))
    }

    fn vtable(r: &mut WireReader<'a>) -> Result<(Digest32, &'a str, FastRows<'a, u32>), WireError> {
        let key = Digest32(r.array()?);
        require(!key.is_zero(), "vtable identity")?;
        let len = r.u32()?;
        let name = core::str::from_utf8(r.take(len as usize)?).map_err(|_| WireError::Invalid { field: "vtable name" })?;
        Ok((key, name, Self::slots(r)?))
    }

    pub fn imports(&self) -> impl ExactSizeIterator<Item = Result<(Digest32, &'a [u8]), WireError>> + 'a {
        let mut r = WireReader::new(self.plan);
        (0..self.import_count).map(move |_| Self::descriptor(&mut r))
    }

    pub fn declarations(&self) -> impl ExactSizeIterator<Item = Result<(u16, Digest32, &'a [u8]), WireError>> + 'a {
        let mut r = WireReader::new(self.declarations);
        (0..self.declaration_count).map(move |_| Self::declaration(&mut r))
    }

    pub fn vtables(&self) -> impl ExactSizeIterator<Item = Result<(Digest32, &'a str, FastRows<'a, u32>), WireError>> + 'a {
        let mut r = WireReader::new(self.vtables);
        (0..self.vtable_count).map(move |_| Self::vtable(&mut r))
    }
}

// ------------------------------------------------------------ baked data

row! {
    /// Followed by contiguous RO and initialized RW bytes, zero padding to a 16-byte
    /// boundary, then the flat relocation table. The remaining RW bytes are implicit zeros.
    DataHead {
        ro_len: u64, rw_init_len: u64, rw_total_len: u64, align: u32, reloc_count: u32, data_map_count: u32,
    } pad 12
}

impl DataHead {
    fn init_end(&self) -> Result<u64, WireError> {
        let ro = checked_range(Self::LEN as u64, self.ro_len, u64::MAX, "data image")?;
        checked_range(ro, self.rw_init_len, u64::MAX, "data image")
    }

    pub fn relocs_off(&self) -> Result<u64, WireError> {
        align_up(self.init_end()?, FastDataReloc::LEN as u64, "data relocations")
    }

    pub fn validate(&self, ro_len: u64, rw_len: u64, raw_len: u64, map_len: u64) -> Result<(), WireError> {
        require(self.align.is_power_of_two() && self.rw_init_len <= self.rw_total_len
            && (self.ro_len, self.rw_total_len) == (ro_len, rw_len), "data extent")?;
        let end = checked_range(self.relocs_off()?, u64::from(self.reloc_count) * FastDataReloc::LEN as u64, raw_len, "data relocations")?;
        require(end == raw_len && map_len == u64::from(self.data_map_count) * FastDataMap::LEN as u64, "data image size")
    }

    fn slab_len(&self, slab: u32) -> Result<u64, WireError> {
        match slab {
            FastDataReloc::RO => Ok(self.ro_len),
            FastDataReloc::RW => Ok(self.rw_total_len),
            _ => Err(WireError::UnknownTag { field: "data slab", tag: slab.into() }),
        }
    }
}

row! {
    /// An eight-byte pointer patch. A slab target is a final byte offset, including any
    /// data addend. Slot and import targets are indexes in their respective tables.
    FastDataReloc { dst_slab: u32, dst_off: u32, target_kind: u32, target_idx: u32 } pad 0
}
const _: () = assert!(FastDataReloc::LEN == 16 && STREAM_BLOCK as usize % FastDataReloc::LEN == 0);

impl FastDataReloc {
    pub const RO: u32 = 0;
    pub const RW: u32 = 1;
    pub const SLOT: u32 = 2;
    pub const IMPORT: u32 = 3;

    pub fn validate(&self, data: &DataHead, slots: u32, imports: u32) -> Result<(), WireError> {
        // Shared RO data cannot depend on the receiver's private RW domain.
        require(self.dst_slab != Self::RO || self.target_kind != Self::RW, "private data target")?;
        let dst_len = if self.dst_slab == Self::RW { data.rw_init_len } else { data.slab_len(self.dst_slab)? };
        checked_range(self.dst_off.into(), 8, dst_len, "data relocation destination")?;
        let bound = match self.target_kind {
            Self::SLOT => u64::from(slots),
            Self::IMPORT => u64::from(imports),
            slab => data.slab_len(slab)?,
        };
        require(u64::from(self.target_idx) < bound, "data relocation target")
    }
}

row! {
    /// Sorted by data identity. The initializer digest binds the source record identity
    /// across pages even though only its baked bytes are stored in the image.
    FastDataMap {
        data_id: Digest32, init_digest: Digest32, slab: u32, offset: u32, size: u64, align: u32, provenance: u32,
    } pad 0
}

impl FastDataMap {
    pub fn validate(&self, data: &DataHead) -> Result<(), WireError> {
        require(!self.data_id.is_zero() && !self.init_digest.is_zero() && (1..=4).contains(&self.provenance), "data identity")?;
        require(self.align.is_power_of_two() && self.align <= data.align && self.offset % self.align == 0, "data alignment")?;
        checked_range(self.offset.into(), self.size.max(1), data.slab_len(self.slab)?, "data map")?;
        Ok(())
    }
}

// ------------------------------------------------------------ lookups

/// Prefix bits of a lookup over `rows` rows: one bucket per row or so, at most 65,536 buckets.
pub fn prefix_bits(rows: u64) -> u32 {
    if rows < 2 { 0 } else { (63 - rows.leading_zeros()).min(16) }
}

fn sym_word(sym: &Digest32) -> u64 { u64::from_be_bytes(*sym.0.first_chunk().unwrap()) }

/// A symbol's bucket under `bits` prefix bits.
pub fn bucket_of(sym: &Digest32, bits: u32) -> u32 {
    if bits == 0 { 0 } else { (sym_word(sym) >> (64 - bits)) as u32 }
}

/// A symbol's slot-lookup key: its bucket and the 32 bits after the prefix.
pub fn slot_key(sym: &Digest32, bits: u32) -> (u32, u32) {
    (bucket_of(sym, bits), (sym_word(sym) << bits >> 32) as u32)
}

pub(crate) fn lookup_head(bytes: &[u8], width: usize, rows: Option<u64>) -> Result<(u32, usize, u64), WireError> {
    let bits = u32::from_le_bytes(*bytes.first_chunk().ok_or(WireError::Truncated { at: 0, need: 4 })?);
    require(bits <= 16, "lookup prefix")?;
    let table = 4 + (4usize << bits);
    let body = (bytes.len() as u64).checked_sub(table as u64).ok_or(WireError::Truncated { at: bytes.len(), need: table })?;
    require(body % width as u64 == 0, "lookup rows")?;
    let n = body / width as u64;
    require(rows.is_none_or(|r| r == n) && bits == prefix_bits(n), "lookup prefix")?;
    Ok((bits, table, n))
}

/// The bucket starts of a lookup and where a bucket's rows are.
#[derive(Clone, Copy, Debug)]
struct Buckets<'a> {
    bits: u32,
    starts: &'a [u8],
    rows: usize,
}

impl Buckets<'_> {
    fn start(&self, b: usize) -> usize {
        u32::from_le_bytes(self.starts[b * 4..b * 4 + 4].try_into().unwrap()) as usize
    }

    fn range(&self, sym: &Digest32) -> Result<Range<usize>, WireError> {
        let b = bucket_of(sym, self.bits) as usize;
        let lo = self.start(b);
        let hi = if b + 1 == 1 << self.bits { self.rows } else { self.start(b + 1) };
        require(lo <= hi && hi <= self.rows, "lookup bucket")?;
        Ok(lo..hi)
    }
}

/// FastSlotLookup: `bits: u32 | starts: 2^bits x u32 | (fingerprint: u32, slot: u32) x total_syms`,
/// rows ascending by bucket, fingerprint and slot. A hit is confirmed against the slot's symbol.
#[derive(Clone, Copy, Debug)]
pub struct SlotLookup<'a> {
    buckets: Buckets<'a>,
    rows: &'a [u8],
}

impl<'a> SlotLookup<'a> {
    pub const ROW: usize = 8;

    pub fn decode(bytes: &'a [u8], total_syms: u32) -> Result<Self, WireError> {
        let (bits, table, n) = lookup_head(bytes, Self::ROW, Some(total_syms.into()))?;
        Ok(Self { buckets: Buckets { bits, starts: &bytes[4..table], rows: n as usize }, rows: &bytes[table..] })
    }

    pub fn bits(&self) -> u32 { self.buckets.bits }

    fn row(&self, i: usize) -> (u32, u32) {
        let r = &self.rows[i * Self::ROW..][..Self::ROW];
        (u32::from_le_bytes(r[..4].try_into().unwrap()), u32::from_le_bytes(r[4..].try_into().unwrap()))
    }

    /// The slot of `sym`; `sym_of` gives a slot's symbol (FastColdDigests).
    pub fn lookup(&self, sym: &Digest32, mut sym_of: impl FnMut(u32) -> Result<Digest32, WireError>) -> Result<Option<u32>, WireError> {
        let range = self.buckets.range(sym)?;
        let (_, fp) = slot_key(sym, self.buckets.bits);
        let (mut lo, mut hi) = (range.start, range.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.row(mid).0 < fp { lo = mid + 1; } else { hi = mid; }
        }
        while lo < range.end && self.row(lo).0 == fp {
            let slot = self.row(lo).1;
            if sym_of(slot)? == *sym { return Ok(Some(slot)); }
            lo += 1;
        }
        Ok(None)
    }

    /// Writes the lookup of `syms` (by slot).
    #[cfg(any(test, feature = "alloc"))]
    pub fn encode(syms: &[Digest32], w: &mut impl WireWriter) -> Result<(), WireError> {
        let bits = prefix_bits(syms.len() as u64);
        let mut keys = alloc::vec::Vec::new();
        keys.try_reserve_exact(syms.len()).map_err(|_| WireError::NoRoom { at: 0, need: syms.len() })?;
        for (slot, sym) in syms.iter().enumerate() { keys.push((slot_key(sym, bits), count32(slot)?)); }
        keys.sort_unstable();
        w.put_u32(bits)?;
        put_starts(bits, keys.len(), keys.iter().map(|k| k.0 .0), w)?;
        for ((_, fp), slot) in keys {
            w.put_u32(fp)?;
            w.put_u32(slot)?;
        }
        Ok(())
    }
}

/// The start of each bucket of `rows` rows whose buckets ascend: the first row in it or after it.
fn put_starts(bits: u32, rows: usize, buckets: impl Iterator<Item = u32>, w: &mut impl WireWriter) -> Result<(), WireError> {
    let mut next = 0u64;
    for (i, b) in buckets.enumerate() {
        while next <= u64::from(b) {
            w.put_u32(count32(i)?)?;
            next += 1;
        }
    }
    for _ in next..1u64 << bits { w.put_u32(count32(rows)?)?; }
    Ok(())
}

#[cfg(any(test, feature = "alloc"))]
fn is_symbol(t: &FastTarget) -> bool {
    !matches!(t.tag, crate::fast::FastTag::StaticDef | crate::fast::FastTag::TlsSpec)
}

/// FastDescLookup: `bits: u32 | starts: 2^bits x u32 | (sym, FastTarget) x n`, rows strictly
/// ascending by symbol. Descriptors only: a slot's own symbol is in FastSlotLookup.
#[derive(Clone, Copy, Debug)]
pub struct DescLookup<'a> {
    buckets: Buckets<'a>,
    rows: &'a [u8],
}

impl<'a> DescLookup<'a> {
    pub const ROW: usize = Digest32::LEN + FastTarget::LEN;

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let (bits, table, n) = lookup_head(bytes, Self::ROW, None)?;
        Ok(Self { buckets: Buckets { bits, starts: &bytes[4..table], rows: to_rows(n)? }, rows: &bytes[table..] })
    }

    pub fn len(&self) -> usize { self.buckets.rows }
    pub fn is_empty(&self) -> bool { self.buckets.rows == 0 }

    pub fn row(&self, i: usize) -> Result<(Digest32, FastTarget), WireError> {
        require(i < self.len(), "descriptor row")?;
        let r = &self.rows[i * Self::ROW..][..Self::ROW];
        Ok((Digest32(r[..32].try_into().unwrap()), FastTarget::decode(r[32..].try_into().unwrap())?))
    }

    pub fn lookup(&self, sym: &Digest32) -> Result<Option<FastTarget>, WireError> {
        let range = self.buckets.range(sym)?;
        let (mut lo, mut hi) = (range.start, range.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let key = &self.rows[mid * Self::ROW..][..Digest32::LEN];
            match key.cmp(&sym.0[..]) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return Ok(Some(self.row(mid)?.1)),
            }
        }
        Ok(None)
    }

    /// Writes the lookup of `rows`, strictly ascending by symbol.
    pub fn encode(rows: &[(Digest32, FastTarget)], w: &mut impl WireWriter) -> Result<(), WireError> {
        let bits = prefix_bits(rows.len() as u64);
        for pair in rows.windows(2) { require(pair[0].0 < pair[1].0, "descriptor order")?; }
        w.put_u32(bits)?;
        put_starts(bits, rows.len(), rows.iter().map(|r| bucket_of(&r.0, bits)), w)?;
        for (sym, target) in rows {
            w.put(&sym.0)?;
            target.put(w)?;
        }
        Ok(())
    }
}

fn to_rows(n: u64) -> Result<usize, WireError> { crate::to_usize(n, "lookup rows") }

/// The digest of each `DIGEST_CHUNK` of `bytes`.
pub fn chunk_digests<'a>(bytes: &'a [u8], sha: &'a dyn Sha256) -> impl Iterator<Item = Digest32> + 'a {
    bytes.chunks(DIGEST_CHUNK).map(move |chunk| sha.sha256(chunk))
}
