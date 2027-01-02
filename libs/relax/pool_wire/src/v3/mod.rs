//! Pool archive v3: one self-contained file of compiled code for one build domain (target,
//! compiler and codegen version, panic mode, profile, ABI). Functions, data, descriptors,
//! identity nodes and strings are global to the archive; an app is a small list that refers to
//! them.
//!
//! ```text
//! header        magic, epoch, architecture, build domain, block size, directory, root hash
//! STRINGS       items    paths and names; the position is the string's id
//! DICT          items    identity nodes: children (earlier nodes) and opaque bytes
//! STAMPS        raw      receiver features and body feature epochs bodies were built under
//! FN_KEYS       raw      ascending 16-byte symbol prefixes; the position is the function ordinal
//! FNS           rows     per function columns, 1,024 rows to a block ([`FnRow`])
//! DESC_KEYS     raw      as FN_KEYS, for descriptors
//! DESCS         items    what a receiver resolves itself: imports, runtime entries, thread locals
//! DATA_KEYS     raw      as FN_KEYS, for data
//! DATA          items    placement, relocations and image offset of each data object
//! DATA_IMAGE    stream   initial images, in ordinal order
//! EDGES         stream   per function what its build read, by kind
//! APPS          items    per app: seal, roots, startup order, boot plan, slot list
//! FRAMES        stream   per body a 12-byte head, code, unwind and relocations
//! LINES         stream   per function PC to file, line and inline chain ([`Lines`])
//! block hashes  SHA-256 of each 32 KiB of the file before them
//! ```
//!
//! There is one kind of archive. LINES is part of it but nothing a linker reads points into it,
//! so a link never decodes it, and a function without rows links like any other.
//!
//! **References are ordinals.** Rows of one symbol with different bodies (variants) are adjacent.
//! A reference from code, data, descriptors or edges names the symbol by its first row; each
//! app's slot list picks the variant ([`Archive::pick`]). Bodies equal in every byte are stored
//! once and keep their own rows, edges and lines.
//!
//! **Startup first.** A launch reads the names, identities, bodies and edges of its startup
//! functions. Those lead their sections, so it decodes blocks in proportion to the startup set
//! and not to the archive. Within each part, names and identities ascend by content.
//!
//! **Integrity.** The root hash covers the header before it and the block hashes, and those cover
//! every other byte, so one trusted root (signed, or written by the receiver itself) covers the
//! file. [`Archive::open`] checks the root, and each block is hashed before its first use.
//!
//! **Encodings.** Every number outside a fixed-width field is a shortest-form LEB128, signed ones
//! zigzag. "Stream", "items" and "rows" sections are independently decodable blocks behind a table
//! of their stored ends, each stored raw or, when shorter, as one LZ4 block. An archive's content
//! has one encoding below that compression: [`Model::encode`] writes it whatever order its input
//! came in, and [`Archive::check`] refuses any other.

use crate::codec::{align_up, checked_mul, checked_range, to_usize, WireError, WireReader, WireWriter};
use crate::index::require;
use crate::record::TargetArch;
use crate::Digest32;
use alloc::vec::Vec;
use core::ops::Range;

mod intake;
mod lines;
mod model;
mod read;
mod row;
#[cfg(test)]
mod tests;
mod write;

#[cfg(test)]
pub(crate) use tests::sample_archive;

pub use intake::{Intake, Received};
pub use lines::{Lines, LineRow, Site, SourceFrame};
pub use model::{App, Body, BootItem, Code, Data, DataItem, Desc, Edge, EdgeFact, Function, Key, Model, Node, Part, Ref, Reloc, Stamp, Subject, Tier, Verdict};
pub use read::{Archive, Block, Blocks, Cursor, LinkBody};
pub use row::{FnPlace, FnRow};
pub use write::{Lz4Encoder, GREEDY};

pub const MAGIC: [u8; 8] = *b"MKPPOOL3";
/// The one format this build reads. Another epoch is rebuilt, never converted.
pub const EPOCH: u32 = 3;
/// The span one block hash covers, and the decoded length of a stream's blocks. A demand checks
/// and decodes whole blocks: twice the size makes an archive 5% smaller and a demand 70% slower.
pub const BLOCK: u32 = 32 << 10;
/// The rows of one FNS block.
pub const FN_ROWS: u32 = 1024;
/// The items of one block of STRINGS, DICT, DESCS and DATA.
pub const GROUP: u32 = 512;
pub const SECTIONS: usize = 14;
const ROOT_AT: usize = 56 + SECTIONS * 16;
pub const HEAD_LEN: usize = ROOT_AT + Digest32::LEN;
const KEY_LEN: usize = 16;
/// The fixed start of a body in FRAMES: text length, the outlined part's offset and the length of
/// its unwind bytes.
pub(crate) const RECORD_HEAD: u64 = 12;

/// The archive's sections, in file order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    Strings,
    Dict,
    Stamps,
    FnKeys,
    Fns,
    DescKeys,
    Descs,
    DataKeys,
    Data,
    DataImage,
    Edges,
    Apps,
    Frames,
    Lines,
}

/// How a section is stored and what its directory count means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// `count` fixed-width rows, stored as they are.
    Raw(u32),
    /// `count` variable-length items, this many to a block. A block's stored bytes follow its
    /// decoded length (u32).
    Items(u32),
    /// `count` function rows by column.
    Rows,
    /// `count` decoded bytes in [`BLOCK`]-sized blocks.
    Stream,
}

impl Section {
    pub const ALL: [Section; SECTIONS] = [Section::Strings, Section::Dict, Section::Stamps, Section::FnKeys, Section::Fns, Section::DescKeys,
        Section::Descs, Section::DataKeys, Section::Data, Section::DataImage, Section::Edges, Section::Apps, Section::Frames, Section::Lines];

    pub const fn name(self) -> &'static str {
        match self {
            Section::Strings => "STRINGS",
            Section::Dict => "DICT",
            Section::Stamps => "STAMPS",
            Section::FnKeys => "FN_KEYS",
            Section::Fns => "FNS",
            Section::DescKeys => "DESC_KEYS",
            Section::Descs => "DESCS",
            Section::DataKeys => "DATA_KEYS",
            Section::Data => "DATA",
            Section::DataImage => "DATA_IMAGE",
            Section::Edges => "EDGES",
            Section::Apps => "APPS",
            Section::Frames => "FRAMES",
            Section::Lines => "LINES",
        }
    }

    pub const fn shape(self) -> Shape {
        match self {
            Section::Stamps => Shape::Raw(Stamp::LEN as u32),
            Section::FnKeys | Section::DescKeys | Section::DataKeys => Shape::Raw(KEY_LEN as u32),
            Section::Strings | Section::Dict | Section::Descs | Section::Data => Shape::Items(GROUP),
            Section::Apps => Shape::Items(1),
            Section::Fns => Shape::Rows,
            Section::DataImage | Section::Edges | Section::Frames | Section::Lines => Shape::Stream,
        }
    }

    /// The blocks `count` takes: none for a raw section.
    pub fn blocks(self, count: u64) -> u64 {
        match self.shape() {
            Shape::Raw(_) => 0,
            Shape::Items(n) => count.div_ceil(n.into()),
            Shape::Rows => count.div_ceil(FN_ROWS.into()),
            Shape::Stream => count.div_ceil(BLOCK.into()),
        }
    }
}

/// One directory row. A section starts where the one before it ends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SectionRow {
    /// Stored bytes.
    pub len: u64,
    /// What [`Shape`] counts.
    pub count: u64,
}

/// The fixed head of an archive: everything needed to place its sections and hash its blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub arch: TargetArch,
    /// The digest of target, compiler and codegen version, panic mode, profile and ABI.
    pub domain: Digest32,
    pub rows: [SectionRow; SECTIONS],
    pub root: Digest32,
}

impl Header {
    /// Reads and checks the first [`HEAD_LEN`] bytes; the root is compared by [`Archive::open`].
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes.get(..HEAD_LEN).ok_or(WireError::Truncated { at: bytes.len(), need: HEAD_LEN - bytes.len().min(HEAD_LEN) })?);
        let magic = r.array()?;
        if magic != MAGIC { return Err(WireError::BadMagic { found: magic }); }
        let epoch = r.u32()?;
        if epoch != EPOCH { return Err(WireError::BadVersion { found: epoch }); }
        let arch = TargetArch::from_u16(r.u16()?)?;
        r.zeros(2, "archive flags")?;
        let domain = Digest32(r.array()?);
        require(r.u32()? == BLOCK && r.u32()? == SECTIONS as u32, "archive geometry")?;
        let mut rows = [SectionRow::default(); SECTIONS];
        for row in &mut rows { *row = SectionRow { len: r.u64()?, count: r.u64()? }; }
        let header = Self { arch, domain, rows, root: Digest32(r.array()?) };
        r.finish()?;
        header.validate()?;
        Ok(header)
    }

    fn encode(&self, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        w.put(&MAGIC)?;
        w.put_u32(EPOCH)?;
        w.put_u16(self.arch as u16)?;
        w.put_u16(0)?;
        w.put(&self.domain.0)?;
        w.put_u32(BLOCK)?;
        w.put_u32(SECTIONS as u32)?;
        for row in &self.rows {
            w.put_u64(row.len)?;
            w.put_u64(row.count)?;
        }
        w.put(&self.root.0)
    }

    /// The counts agree with the stored lengths, so no count can ask for more than a small
    /// multiple of the file's own size.
    fn validate(&self) -> Result<(), WireError> {
        require(!self.domain.is_zero(), "build domain")?;
        for section in Section::ALL {
            let row = self.row(section);
            match section.shape() {
                Shape::Raw(width) => require(checked_mul(row.count, width.into(), "section rows")? == row.len, "section rows")?,
                _ => {
                    let table = checked_mul(section.blocks(row.count), 8, "block table")?;
                    require(if row.count == 0 { row.len == 0 } else { table < row.len }, "block table")?;
                }
            }
            // The end of a table is `u32::MAX`, so no ordinal reaches it.
            require(section.shape() == Shape::Stream || row.count < u64::from(u32::MAX), "section count")?;
        }
        for (keys, rows) in [(Section::FnKeys, Section::Fns), (Section::DescKeys, Section::Descs), (Section::DataKeys, Section::Data)] {
            require(self.row(keys).count == self.row(rows).count, "key count")?;
        }
        self.file_len().map(|_| ())
    }

    pub fn row(&self, section: Section) -> SectionRow { self.rows[section as usize] }

    /// The rows or items of a section, which [`Header::validate`] bounds below `u32::MAX`.
    pub fn count(&self, section: Section) -> u32 { self.row(section).count as u32 }

    /// The section's stored bytes in the file.
    pub fn range(&self, section: Section) -> Range<u64> {
        let start = HEAD_LEN as u64 + self.rows[..section as usize].iter().map(|r| r.len).sum::<u64>();
        start..start + self.row(section).len
    }

    /// Where the block hashes start.
    pub fn hashes_at(&self) -> Result<u64, WireError> {
        self.rows.iter().try_fold(HEAD_LEN as u64, |end, r| checked_range(end, r.len, u64::MAX, "archive length"))
    }

    pub fn block_count(&self) -> Result<u64, WireError> { Ok(self.hashes_at()?.div_ceil(BLOCK.into())) }

    pub fn file_len(&self) -> Result<u64, WireError> {
        let at = self.hashes_at()?;
        checked_range(at, checked_mul(self.block_count()?, Digest32::LEN as u64, "archive length")?, u64::MAX, "archive length")
    }

    /// The file bytes block hash `i` covers: a 32 KiB span of the file, less the header.
    fn block(&self, i: u64) -> Result<Range<u64>, WireError> {
        let end = align_up(checked_mul(i, BLOCK.into(), "block index")?.saturating_add(1), BLOCK.into(), "block index")?;
        Ok((end - u64::from(BLOCK)).max(HEAD_LEN as u64)..end.min(self.hashes_at()?))
    }
}

/// What the root digest hashes: a domain, the header before the root, and the block hashes.
fn root_input(head: &[u8], hashes: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut v = Vec::new();
    v.put(b"relax-pool-v3-root\0")?;
    v.put(&head[..ROOT_AT])?;
    v.put(hashes)?;
    Ok(v)
}

// ------------------------------------------------------------ numbers

pub(crate) fn put_uint(w: &mut Vec<u8>, mut v: u64) -> Result<(), WireError> {
    while v >= 0x80 {
        w.put_u8(v as u8 | 0x80)?;
        v >>= 7;
    }
    w.put_u8(v as u8)
}

#[inline]
pub(crate) fn uint(r: &mut WireReader<'_>) -> Result<u64, WireError> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = r.u8()?;
        if shift == 63 && b > 1 { return Err(WireError::Overflow { field: "number" }); }
        v |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            require(shift == 0 || b != 0, "overlong number")?;
            return Ok(v);
        }
    }
    Err(WireError::Overflow { field: "number" })
}

pub(crate) fn uint32(r: &mut WireReader<'_>, field: &'static str) -> Result<u32, WireError> {
    u32::try_from(uint(r)?).map_err(|_| WireError::Overflow { field })
}

fn put_int(w: &mut Vec<u8>, v: i64) -> Result<(), WireError> { put_uint(w, ((v << 1) ^ (v >> 63)) as u64) }

fn int(r: &mut WireReader<'_>) -> Result<i64, WireError> {
    let v = uint(r)?;
    Ok((v >> 1) as i64 ^ -((v & 1) as i64))
}

/// A count of elements that each take at least one of the bytes left.
pub(crate) fn count_of(r: &mut WireReader<'_>, field: &'static str) -> Result<usize, WireError> {
    let n = uint(r)?;
    if n > r.remaining() as u64 { return Err(WireError::OutOfBounds { field }); }
    to_usize(n, field)
}

/// An index below `limit`.
fn below(v: u64, limit: u32, field: &'static str) -> Result<u32, WireError> {
    if v >= limit.into() { return Err(WireError::OutOfBounds { field }); }
    Ok(v as u32)
}

fn len32(n: usize, field: &'static str) -> Result<u32, WireError> { u32::try_from(n).map_err(|_| WireError::Overflow { field }) }
