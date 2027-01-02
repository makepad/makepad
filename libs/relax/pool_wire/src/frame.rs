//! Pack files (`pack-<id>.bin`, magic [`MAGIC_PACK`]): the pool's immutable containers of
//! records, and the LZ4 block codec of their frames.
//!
//! A pack's records ([`crate::record`]) form one byte stream, cut into frames. Each frame is
//! stored raw or as one LZ4 block, optionally against one of the pack's dictionaries, so a reader
//! decodes only the frames it reads. A record may span frames: no frame has to outgrow its
//! packing goal to hold a large object. The sections follow the directory back to back:
//!
//! ```text
//! [0, 40)       FileHeader: MAGIC_PACK, schema 2, kind 1, flags 0, dir_off 40, dir_count 6
//! [40, 472)     directory: six Raw rows, sections 1..=6 in this order
//! 1 FRAME_TABLE FrameDirEntry (84 B) per frame; frame_id is its index
//! 2 DICT_POOL   DictEntry (64 B) per dictionary, ascending dict_id; then their bytes in order
//! 3 RECORDS     RecordEntry (50 B) per record, in stream order: they tile the stream
//! 4 RECORD_IDS  u32 per record: indexes into RECORDS, in ascending id order
//! 5 FRAME_DATA  the frames' stored bytes, in frame order: they tile the section
//! 6 LINES       the functions' line tables (crate::lines), or nothing
//! ```
//!
//! A function record is stored without its line table, which only LINES holds. Nothing that links
//! code reads that section: a pack whose LINES is empty or damaged serves its records all the same.
//!
//! Integrity is a chain of SHA-256 digests below the head (the first 472 bytes, which an index
//! names by digest): each directory row's digest covers its section's stored bytes, and each
//! frame's covers its stored bytes, so a range reader checks exactly what it reads. A frame
//! decodes exactly: its declared size, nothing left over. This crate stores and compares digests;
//! the caller computes them ([`Sha256`]).

use crate::codec::{checked_mul, checked_range, to_usize, WireError, WireReader, WireWriter};
use crate::record::{Record, RecordKind};
use crate::types::{read_dir, Digest32, FileHeader, FileId16, FrameLocator, SectionDirRow, SectionEncoding, MAGIC_PACK};
#[cfg(any(test, feature = "alloc"))]
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::cmp::Ordering;
use core::fmt;

/// Streaming SHA-256 accumulator for large sections verified without buffering them whole.
#[cfg(any(test, feature = "alloc"))]
pub trait Sha256Hasher {
    fn update(&mut self, bytes: &[u8]);
    fn finalize(self: alloc::boxed::Box<Self>) -> Digest32;
}

/// SHA-256 (FIPS 180-4) as the caller computes it. The wire crate stores and compares digests but
/// brings no hasher: each consumer passes the one it has (a hardware one where the CPU has it).
pub trait Sha256 {
    fn sha256(&self, bytes: &[u8]) -> Digest32;

    /// Optional streaming hasher so large sections (such as a prelinked child's `FastStartupFns`)
    /// can be authenticated in fixed-size chunks instead of loaded whole into scratch memory.
    #[cfg(any(test, feature = "alloc"))]
    fn hasher(&self) -> Option<alloc::boxed::Box<dyn Sha256Hasher>> {
        None
    }
}

impl<F: Fn(&[u8]) -> Digest32> Sha256 for F {
    fn sha256(&self, bytes: &[u8]) -> Digest32 {
        self(bytes)
    }
}

/// The pack schema ([`FileHeader::schema`]).
pub const PACK_SCHEMA: u16 = 2;
/// The pack file kind ([`FileHeader::kind`]): the only one.
pub const PACK_KIND: u16 = 1;
/// The header flags a pack may set: none yet.
pub const PACK_FLAGS: u32 = 0;
/// The directory-row flags a pack may set: none yet.
pub const SECTION_FLAGS: u32 = 0;
/// The most decoded bytes one frame holds: the bound on a reader's scratch for one frame. A
/// longer run of records is split over frames (records span them).
pub const MAX_FRAME_RAW_LEN: u64 = 4 << 20;
/// The most an LZ4 block can expand: each of its bytes decodes to at most 255.
pub const LZ4_MAX_EXPANSION: u64 = 255;
/// The longest dictionary: an LZ4 offset reaches 65,535 bytes back, so no further byte of a
/// dictionary could ever be referenced.
pub const MAX_DICT_LEN: u64 = 65_535;

/// The sections of a pack, in file order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum PackSection {
    FrameTable = 1,
    DictPool = 2,
    Records = 3,
    RecordIds = 4,
    FrameData = 5,
    Lines = 6,
}

impl PackSection {
    pub const ALL: [PackSection; 6] = [PackSection::FrameTable, PackSection::DictPool, PackSection::Records, PackSection::RecordIds, PackSection::FrameData,
        PackSection::Lines];

    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        PackSection::ALL.into_iter().find(|s| *s as u16 == v).ok_or(WireError::UnknownTag { field: "pack section", tag: v as u64 })
    }

    const fn digest_field(self) -> &'static str {
        match self {
            PackSection::FrameTable => "frame table digest",
            PackSection::DictPool => "dictionary pool digest",
            PackSection::Records => "record table digest",
            PackSection::RecordIds => "record id table digest",
            PackSection::FrameData => "frame data digest",
            PackSection::Lines => "line section digest",
        }
    }
}

/// One frame of a pack (84 bytes): where its stored bytes are, how they decode, to how many
/// bytes, their digest, and the dictionary an LZ4 frame was compressed against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDirEntry {
    pub frame_id: u64,
    pub encoding: SectionEncoding,
    /// File offset of the stored bytes.
    pub stored_off: u64,
    pub stored_len: u64,
    /// The exact decoded length.
    pub raw_len: u64,
    /// SHA-256 of the stored bytes.
    pub sha256: Digest32,
    /// An LZ4 frame's dictionary in this pack (on the wire: zero for none).
    pub dict_id: Option<FileId16>,
}

impl FrameDirEntry {
    pub const LEN: usize = 84;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u64(self.frame_id)?;
        w.put_u16(self.encoding as u16)?;
        w.put_u16(0)?;
        w.put_u64(self.stored_off)?;
        w.put_u64(self.stored_len)?;
        w.put_u64(self.raw_len)?;
        w.put(&self.sha256.0)?;
        w.put(&self.dict_id.unwrap_or(FileId16::ZERO).0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let frame_id = r.u64()?;
        let encoding = SectionEncoding::from_u16(r.u16()?)?;
        if r.u16()? != 0 {
            return Err(WireError::Reserved { field: "frame flags" });
        }
        let (stored_off, stored_len, raw_len) = (r.u64()?, r.u64()?, r.u64()?);
        let sha256 = Digest32(r.array()?);
        let dict = FileId16(r.array()?);
        Ok(FrameDirEntry { frame_id, encoding, stored_off, stored_len, raw_len, sha256, dict_id: (!dict.is_zero()).then_some(dict) })
    }

    pub fn stored_end(&self) -> Result<u64, WireError> {
        self.stored_off.checked_add(self.stored_len).ok_or(WireError::Overflow { field: "frame range" })
    }

    /// Checks the entry alone: a decoded length in `1..=MAX_FRAME_RAW_LEN` its stored bytes can
    /// produce. Raw: stored and decoded lengths equal, no dictionary. LZ4: a block shorter than
    /// what it decodes to (a block that does not shrink is stored raw), expanding at most
    /// [`LZ4_MAX_EXPANSION`] times. So no frame asks for scratch its bytes cannot fill.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.raw_len == 0 || self.raw_len > MAX_FRAME_RAW_LEN {
            return Err(WireError::Invalid { field: "frame raw length" });
        }
        match self.encoding {
            SectionEncoding::Raw => {
                if self.stored_len != self.raw_len {
                    return Err(WireError::Invalid { field: "raw frame length" });
                }
                if self.dict_id.is_some() {
                    return Err(WireError::Invalid { field: "raw frame dictionary" });
                }
            }
            SectionEncoding::Lz4Block => {
                if self.stored_len == 0 || self.stored_len >= self.raw_len {
                    return Err(WireError::Invalid { field: "lz4 frame length" });
                }
                if self.raw_len > checked_mul(self.stored_len, LZ4_MAX_EXPANSION, "lz4 frame length")? {
                    return Err(WireError::Invalid { field: "impossible lz4 raw length" });
                }
            }
        }
        self.stored_end().map(|_| ())
    }
}

/// One dictionary of a pack (64 bytes); its bytes are at `offset` past the entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictEntry {
    pub dict_id: FileId16,
    pub offset: u64,
    pub len: u64,
    /// SHA-256 of the dictionary's bytes: one id names one content in every pack that holds it.
    pub sha256: Digest32,
}

impl DictEntry {
    pub const LEN: usize = 64;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.dict_id.0)?;
        w.put_u64(self.offset)?;
        w.put_u64(self.len)?;
        w.put(&self.sha256.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(DictEntry { dict_id: FileId16(r.array()?), offset: r.u64()?, len: r.u64()?, sha256: Digest32(r.array()?) })
    }
}

/// A dictionary: the bytes LZ4 matches of its frames may reach into, as if they preceded each
/// frame's output. Shared constants, strings and relocation patterns of many records go here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictRef<'a> {
    pub dict_id: FileId16,
    pub bytes: &'a [u8],
}

/// One record of a pack (50 bytes): its identity, kind and span of the record stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordEntry {
    pub id: Digest32,
    pub kind: RecordKind,
    pub stream_off: u64,
    pub len: u64,
}

impl RecordEntry {
    pub const LEN: usize = 50;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.id.0)?;
        w.put_u16(self.kind as u16)?;
        w.put_u64(self.stream_off)?;
        w.put_u64(self.len)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(RecordEntry { id: Digest32(r.array()?), kind: RecordKind::from_u16(r.u16()?)?, stream_off: r.u64()?, len: r.u64()? })
    }

    /// Checks that `record`, decoded from this entry's span, is the record the entry names.
    pub fn check_record(&self, record: &Record<'_>) -> Result<(), WireError> {
        if record.kind() != self.kind {
            return Err(WireError::Invalid { field: "record kind mismatch" });
        }
        if record.id() != self.id {
            return Err(WireError::Invalid { field: "record id mismatch" });
        }
        if record.encoded_len()? != self.len {
            return Err(WireError::Invalid { field: "record length mismatch" });
        }
        Ok(())
    }
}

/// The `i`-th of the `len`-byte entries `bytes` holds.
fn entry_at<T>(bytes: &[u8], i: u64, len: usize, decode: fn(&mut WireReader<'_>) -> Result<T, WireError>) -> Result<T, WireError> {
    let at = to_usize(checked_mul(i, len as u64, "table index")?, "table index")?;
    let item = bytes.get(at..).and_then(|b| b.get(..len)).ok_or(WireError::OutOfBounds { field: "table index" })?;
    decode(&mut WireReader::new(item))
}

/// A pack's checked head: its header and six section rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackLayout {
    header: FileHeader,
    rows: [SectionDirRow; 6],
}

impl PackLayout {
    /// The head's length: header and directory. An index names a pack by this prefix's digest.
    pub const HEAD_LEN: usize = FileHeader::LEN + PackSection::ALL.len() * SectionDirRow::LEN;

    /// The layout of a `file_len`-byte pack whose first [`PackLayout::HEAD_LEN`] bytes are `head`:
    /// the header ([`FileHeader::validate`] with the pack's magic, schema and flags; its kind;
    /// a directory of exactly the six rows right after it), then the rows: [`read_dir`], each
    /// the expected section, stored raw, starting where the previous one ends, the last ending
    /// the file; and the row counts agree with the section lengths. Digests are checked as the
    /// sections are read ([`PackTables::parse`]).
    pub fn parse(head: &[u8], file_len: u64) -> Result<Self, WireError> {
        let mut r = WireReader::new(head);
        let header = FileHeader::parse(r.take(FileHeader::LEN)?, MAGIC_PACK, PACK_SCHEMA, PACK_FLAGS, file_len)?;
        if header.kind != PACK_KIND {
            return Err(WireError::UnknownTag { field: "pack kind", tag: header.kind as u64 });
        }
        if header.dir_off != FileHeader::LEN as u64 || header.dir_count != PackSection::ALL.len() as u64 {
            return Err(WireError::Invalid { field: "pack directory" });
        }
        let dir = r.take(PackSection::ALL.len() * SectionDirRow::LEN)?;
        r.finish()?;
        let none = SectionDirRow { section: 0, encoding: 0, flags: 0, offset: 0, stored_len: 0, raw_len: 0, count: 0, sha256: Digest32::ZERO };
        let mut rows = [none; 6];
        let mut end = PackLayout::HEAD_LEN as u64;
        read_dir(&header, dir, SECTION_FLAGS, |i, row| {
            let slot = rows.get_mut(to_usize(i, "pack directory")?).ok_or(WireError::Invalid { field: "pack directory" })?;
            if PackSection::from_u16(row.section)? != PackSection::ALL[i as usize] {
                return Err(WireError::Invalid { field: "pack section order" });
            }
            if row.encoding != SectionEncoding::Raw as u16 {
                return Err(WireError::Invalid { field: "pack section encoding" });
            }
            if row.offset != end {
                return Err(WireError::Invalid { field: "pack section placement" });
            }
            end = row.stored_end()?;
            *slot = *row;
            Ok(())
        })?;
        if end != file_len {
            return Err(WireError::Invalid { field: "pack length" });
        }
        let layout = PackLayout { header, rows };
        layout.check_counts()?;
        Ok(layout)
    }

    fn check_counts(&self) -> Result<(), WireError> {
        let exact = |s: PackSection, item: usize, field: &'static str| -> Result<(), WireError> {
            let row = self.row(s);
            if checked_mul(row.count, item as u64, field)? != row.stored_len {
                return Err(WireError::Invalid { field });
            }
            Ok(())
        };
        exact(PackSection::FrameTable, FrameDirEntry::LEN, "frame table length")?;
        exact(PackSection::Records, RecordEntry::LEN, "record table length")?;
        exact(PackSection::RecordIds, 4, "record id table length")?;
        let (frames, dicts, records) = (self.row(PackSection::FrameTable).count, self.row(PackSection::DictPool), self.row(PackSection::Records).count);
        if checked_mul(dicts.count, DictEntry::LEN as u64, "dictionary table length")? > dicts.stored_len {
            return Err(WireError::Invalid { field: "dictionary table length" });
        }
        if frames == 0 || self.row(PackSection::FrameData).count != frames {
            return Err(WireError::Invalid { field: "frame count" });
        }
        if records == 0 || self.row(PackSection::RecordIds).count != records {
            return Err(WireError::Invalid { field: "record count" });
        }
        if records > u32::MAX as u64 {
            return Err(WireError::Overflow { field: "record count" });
        }
        let lines = self.row(PackSection::Lines);
        if lines.count != if lines.stored_len == 0 { 0 } else { records } {
            return Err(WireError::Invalid { field: "line table count" });
        }
        Ok(())
    }

    pub fn header(&self) -> &FileHeader {
        &self.header
    }

    pub fn row(&self, section: PackSection) -> &SectionDirRow {
        &self.rows[section as usize - 1]
    }

    /// The pack's line tables from the stored bytes of its LINES section, which nothing before
    /// this has checked.
    #[cfg(any(test, feature = "alloc"))]
    pub fn lines(&self, section: &[u8], sha: &impl Sha256) -> Result<crate::lines::PackLines, WireError> {
        let row = self.row(PackSection::Lines);
        if section.len() as u64 != row.stored_len || sha.sha256(section) != row.sha256 {
            return Err(WireError::Invalid { field: PackSection::Lines.digest_field() });
        }
        crate::lines::PackLines::decode(section, self.row(PackSection::Records).count)
    }

    /// The file range of the four table sections, between the head and the frame data: one read.
    pub fn tables_range(&self) -> (u64, u64) {
        (PackLayout::HEAD_LEN as u64, self.row(PackSection::FrameData).offset)
    }
}

/// A pack's checked tables, read in place: frames, dictionaries and records.
#[derive(Clone, Copy)]
pub struct PackTables<'a> {
    frames: &'a [u8],
    dict_entries: &'a [u8],
    dict_bytes: &'a [u8],
    records: &'a [u8],
    ids: &'a [u8],
    raw_len: u64,
}

impl<'a> PackTables<'a> {
    /// Checks the tables `tables` holds (the bytes of [`PackLayout::tables_range`]): each
    /// section's digest, then
    /// - dictionaries: nonzero ids strictly ascending, lengths in `1..=MAX_DICT_LEN` tiling the
    ///   bytes after the entries in entry order, each matching its digest;
    /// - frames: each valid alone ([`FrameDirEntry::validate`]), `frame_id` its index, stored
    ///   bytes tiling the frame data section in order, each dictionary present;
    /// - records: nonzero ids, at least their kind's fixed length, tiling the stream (the frames'
    ///   decoded bytes in order) in order;
    /// - record ids: each an index into the records, their ids strictly ascending in this order,
    ///   so no id appears twice.
    ///
    /// O(frames + dictionaries + records), no allocation.
    pub fn parse(layout: &PackLayout, tables: &'a [u8], sha: &impl Sha256) -> Result<Self, WireError> {
        let (start, end) = layout.tables_range();
        if tables.len() as u64 != end - start {
            return Err(WireError::Invalid { field: "pack tables length" });
        }
        let section = |s: PackSection| -> Result<&'a [u8], WireError> {
            let row = layout.row(s);
            let at = to_usize(row.offset - start, "pack tables")?;
            let bytes = tables.get(at..).and_then(|b| b.get(..to_usize(row.stored_len, "pack tables").ok()?)).ok_or(WireError::OutOfBounds { field: "pack tables" })?;
            if sha.sha256(bytes) != row.sha256 {
                return Err(WireError::Invalid { field: s.digest_field() });
            }
            Ok(bytes)
        };
        let frames = section(PackSection::FrameTable)?;
        let pool = section(PackSection::DictPool)?;
        let records = section(PackSection::Records)?;
        let ids = section(PackSection::RecordIds)?;
        let split = to_usize(checked_mul(layout.row(PackSection::DictPool).count, DictEntry::LEN as u64, "dictionary table length")?, "dictionary table length")?;
        let (dict_entries, dict_bytes) = (pool.get(..split), pool.get(split..));
        let (Some(dict_entries), Some(dict_bytes)) = (dict_entries, dict_bytes) else {
            return Err(WireError::Invalid { field: "dictionary table length" });
        };
        let mut t = PackTables { frames, dict_entries, dict_bytes, records, ids, raw_len: 0 };
        t.check_dicts(sha)?;
        t.raw_len = t.check_frames(layout.row(PackSection::FrameData))?;
        t.check_records()?;
        Ok(t)
    }

    fn dict_entry(&self, i: u64) -> Result<DictEntry, WireError> {
        entry_at(self.dict_entries, i, DictEntry::LEN, DictEntry::decode)
    }

    fn frame_entry(&self, i: u64) -> Result<FrameDirEntry, WireError> {
        entry_at(self.frames, i, FrameDirEntry::LEN, FrameDirEntry::decode)
    }

    fn record_entry(&self, i: u64) -> Result<RecordEntry, WireError> {
        entry_at(self.records, i, RecordEntry::LEN, RecordEntry::decode)
    }

    fn id_index(&self, k: u64) -> Result<u32, WireError> {
        entry_at(self.ids, k, 4, |r| r.u32())
    }

    fn check_dicts(&self, sha: &impl Sha256) -> Result<(), WireError> {
        let mut prev = None;
        let mut at = 0;
        for i in 0..self.dict_count() {
            let e = self.dict_entry(i)?;
            if e.dict_id.is_zero() {
                return Err(WireError::Invalid { field: "dictionary id" });
            }
            match prev.map(|p: FileId16| p.cmp(&e.dict_id)) {
                Some(Ordering::Equal) => return Err(WireError::Invalid { field: "duplicate dictionary" }),
                Some(Ordering::Greater) => return Err(WireError::Invalid { field: "dictionary order" }),
                _ => {}
            }
            prev = Some(e.dict_id);
            if e.len == 0 || e.len > MAX_DICT_LEN {
                return Err(WireError::Invalid { field: "dictionary length" });
            }
            if e.offset != at {
                return Err(WireError::Invalid { field: "dictionary placement" });
            }
            at = checked_range(at, e.len, self.dict_bytes.len() as u64, "dictionary bytes")?;
            if sha.sha256(&self.dict_bytes[e.offset as usize..at as usize]) != e.sha256 {
                return Err(WireError::Invalid { field: "dictionary digest" });
            }
        }
        if at != self.dict_bytes.len() as u64 {
            return Err(WireError::Invalid { field: "dictionary bytes" });
        }
        Ok(())
    }

    /// Checks the frame table against the frame data section's row; the stream's length.
    fn check_frames(&self, data: &SectionDirRow) -> Result<u64, WireError> {
        let mut at = data.offset;
        let mut raw = 0u64;
        for i in 0..self.frame_count() {
            let f = self.frame_entry(i)?;
            f.validate()?;
            if f.frame_id != i {
                return Err(WireError::Invalid { field: "frame id" });
            }
            match f.stored_off.cmp(&at) {
                Ordering::Less if i > 0 => return Err(WireError::Overlap { first: i - 1, second: i }),
                Ordering::Less => return Err(WireError::OutOfBounds { field: "frame placement" }),
                Ordering::Greater => return Err(WireError::Invalid { field: "frame gap" }),
                Ordering::Equal => {}
            }
            at = f.stored_end()?;
            if f.dict_id.is_some_and(|d| self.dict(d).is_none()) {
                return Err(WireError::Invalid { field: "frame dictionary" });
            }
            raw = raw.checked_add(f.raw_len).ok_or(WireError::Overflow { field: "pack raw length" })?;
        }
        if at != data.stored_end()? {
            return Err(WireError::Invalid { field: "frame data length" });
        }
        Ok(raw)
    }

    fn check_records(&self) -> Result<(), WireError> {
        let n = self.record_count();
        let mut at = 0u64;
        for i in 0..n {
            let e = self.record_entry(i)?;
            if e.id.is_zero() {
                return Err(WireError::Invalid { field: "record id" });
            }
            if e.len < e.kind.fixed_len() {
                return Err(WireError::Invalid { field: "record length" });
            }
            match e.stream_off.cmp(&at) {
                Ordering::Less => return Err(WireError::Overlap { first: i.saturating_sub(1), second: i }),
                Ordering::Greater => return Err(WireError::Invalid { field: "record gap" }),
                Ordering::Equal => {}
            }
            at = checked_range(at, e.len, self.raw_len, "record span")?;
        }
        if at != self.raw_len {
            return Err(WireError::Invalid { field: "record stream length" });
        }
        let mut prev = None;
        for k in 0..n {
            let i = self.id_index(k)? as u64;
            if i >= n {
                return Err(WireError::OutOfBounds { field: "record id index" });
            }
            let id = self.record_entry(i)?.id;
            match prev.map(|p: Digest32| p.cmp(&id)) {
                Some(Ordering::Equal) => return Err(WireError::Invalid { field: "duplicate record id" }),
                Some(Ordering::Greater) => return Err(WireError::Invalid { field: "record id order" }),
                _ => {}
            }
            prev = Some(id);
        }
        Ok(())
    }

    pub fn frame_count(&self) -> u64 {
        (self.frames.len() / FrameDirEntry::LEN) as u64
    }

    pub fn frame(&self, frame_id: u64) -> Option<FrameDirEntry> {
        self.frame_entry(frame_id).ok()
    }

    pub fn frames(&self) -> impl Iterator<Item = FrameDirEntry> + 'a {
        let t = *self;
        (0..t.frame_count()).map_while(move |i| t.frame(i))
    }

    pub fn dict_count(&self) -> u64 {
        (self.dict_entries.len() / DictEntry::LEN) as u64
    }

    /// The dictionary `dict_id` names (binary search).
    pub fn dict(&self, dict_id: FileId16) -> Option<DictRef<'a>> {
        let (mut lo, mut hi) = (0, self.dict_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.dict_entry(mid).ok()?;
            match e.dict_id.cmp(&dict_id) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => {
                    let bytes = self.dict_bytes.get(to_usize(e.offset, "dictionary").ok()?..)?.get(..to_usize(e.len, "dictionary").ok()?)?;
                    return Some(DictRef { dict_id, bytes });
                }
            }
        }
        None
    }

    pub fn record_count(&self) -> u64 {
        (self.records.len() / RecordEntry::LEN) as u64
    }

    /// The `i`-th record in stream order.
    pub fn record(&self, i: u64) -> Option<RecordEntry> {
        self.record_entry(i).ok()
    }

    pub fn records(&self) -> impl Iterator<Item = RecordEntry> + 'a {
        let t = *self;
        (0..t.record_count()).map_while(move |i| t.record(i))
    }

    /// The record `id` names (binary search over the id order).
    pub fn find(&self, id: &Digest32) -> Option<RecordEntry> {
        let (mut lo, mut hi) = (0, self.record_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.record(self.id_index(mid).ok()? as u64)?;
            match e.id.cmp(id) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(e),
            }
        }
        None
    }

    /// The record stream's length: the sum of the frames' decoded lengths.
    pub fn raw_len(&self) -> u64 {
        self.raw_len
    }

    /// The frame spans that hold `len` bytes of the stream at `stream_off` (a record's span), in
    /// order, as locators into the pack `pack_id`: one per frame the bytes touch. Walks the
    /// frame table from the start: O(frames).
    pub fn locate(&self, pack_id: FileId16, stream_off: u64, len: u64) -> Result<FrameSpans<'a>, WireError> {
        if pack_id.is_zero() {
            return Err(WireError::Invalid { field: "locator pack" });
        }
        if len == 0 {
            return Err(WireError::Invalid { field: "empty span" });
        }
        let end = checked_range(stream_off, len, self.raw_len, "stream span")?;
        Ok(FrameSpans { frames: FrameBounds::Wire(self.frames), pack_id, frame: 0, frame_start: 0, at: stream_off, end })
    }

    /// The frame a locator names, with the locator checked against it: a nonzero pack, and a
    /// span inside the frame's decoded bytes. (Whether `pack_id` is this pack is the caller's.)
    pub fn check_locator(&self, loc: &FrameLocator) -> Result<FrameDirEntry, WireError> {
        let f = self.frame(loc.frame_id).ok_or(WireError::OutOfBounds { field: "locator frame" })?;
        loc.raw_end(f.raw_len)?;
        Ok(f)
    }

    /// Decodes frame `frame_id` from its `stored` bytes into exactly `out`: the stored length and
    /// digest checked first, then an exact decode (an LZ4 frame against its dictionary).
    pub fn decode_frame(&self, frame_id: u64, stored: &[u8], sha: &impl Sha256, out: &mut [u8]) -> Result<(), WireError> {
        let f = self.frame(frame_id).ok_or(WireError::OutOfBounds { field: "frame id" })?;
        if stored.len() as u64 != f.stored_len {
            return Err(WireError::Invalid { field: "frame stored length" });
        }
        if out.len() as u64 != f.raw_len {
            return Err(WireError::Invalid { field: "frame output length" });
        }
        if sha.sha256(stored) != f.sha256 {
            return Err(WireError::Invalid { field: "frame digest" });
        }
        match f.encoding {
            SectionEncoding::Raw => out.copy_from_slice(stored),
            SectionEncoding::Lz4Block => {
                let dict = match f.dict_id {
                    Some(id) => self.dict(id).ok_or(WireError::Invalid { field: "frame dictionary" })?.bytes,
                    None => &[],
                };
                lz4_decode(stored, dict, out)?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for PackTables<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackTables")
            .field("frames", &self.frame_count())
            .field("dicts", &self.dict_count())
            .field("records", &self.record_count())
            .field("raw_len", &self.raw_len)
            .finish()
    }
}

#[cfg(any(test, feature = "alloc"))]
enum TableBytes {
    Owned(Vec<u8>),
    Mapped(Arc<dyn crate::MappedBytes>, core::ops::Range<usize>),
}

#[cfg(any(test, feature = "alloc"))]
impl TableBytes {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Mapped(file, range) => &file.as_ref().as_ref()[range.clone()],
        }
    }
}

/// A persistent pack directory. Only the head and the four tables are read
/// when opening it. Offsets into immutable bytes avoid self-references and
/// rechecking every row for every cold call.
#[cfg(any(test, feature = "alloc"))]
pub struct PackDirectory {
    bytes: TableBytes,
    ends: [usize; 4],
    starts: Vec<u64>,
    raw_len: u64,
}

#[cfg(any(test, feature = "alloc"))]
impl PackDirectory {
    /// The caller authenticates the head before passing its layout here.
    pub fn open(layout: &PackLayout, bytes: Vec<u8>, sha: &impl Sha256) -> Result<Self, WireError> {
        Self::checked(layout, TableBytes::Owned(bytes), sha)
    }

    /// Borrow the four tables directly from the same pinned pack as its
    /// frames. The caller authenticates the head, as for `open`.
    pub fn mapped(layout: &PackLayout, file: Arc<dyn crate::MappedBytes>, sha: &impl Sha256) -> Result<Self, WireError> {
        if layout.header().file_len != file.as_ref().as_ref().len() as u64 {
            return Err(WireError::Invalid { field: "mapped pack length" });
        }
        let (start, end) = layout.tables_range();
        let range = to_usize(start, "table offset")?..to_usize(end, "table end")?;
        Self::checked(layout, TableBytes::Mapped(file, range), sha)
    }

    fn checked(layout: &PackLayout, bytes: TableBytes, sha: &impl Sha256) -> Result<Self, WireError> {
        let t = PackTables::parse(layout, bytes.bytes(), sha)?;
        let mut ends = [0; 4];
        let mut end = 0;
        for (slot, part) in ends.iter_mut().zip([t.frames, t.dict_entries, t.dict_bytes, t.records]) {
            end = checked_range(end, part.len() as u64, bytes.bytes().len() as u64, "pack tables")?;
            *slot = to_usize(end, "pack tables")?;
        }
        let mut starts = Vec::new();
        let count = to_usize(t.frame_count(), "pack frames")?;
        starts.try_reserve_exact(count).map_err(|_| WireError::NoRoom { at: 0, need: count })?;
        let mut raw_len = 0;
        for f in t.frames() {
            starts.push(raw_len);
            raw_len = checked_range(raw_len, f.raw_len, t.raw_len, "frame start")?;
        }
        Ok(Self { bytes, ends, starts, raw_len })
    }

    pub fn tables(&self) -> PackTables<'_> {
        let [a, b, c, d] = self.ends;
        let bytes = self.bytes.bytes();
        PackTables { frames: &bytes[..a], dict_entries: &bytes[a..b], dict_bytes: &bytes[b..c],
            records: &bytes[c..d], ids: &bytes[d..], raw_len: self.raw_len }
    }

    /// Check the entire record extent before any read or allocation. Starting
    /// directly at the named frame also works for a record spanning frames.
    pub fn record_spans(&self, id: Digest32, kind: RecordKind, loc: &FrameLocator) -> Result<FrameSpans<'_>, WireError> {
        let row = self.tables().find(&id).ok_or(WireError::Invalid { field: "record id" })?;
        self.spans(row, kind, loc)
    }

    /// The function record `loc` names: `id`'s own, or the one it shares, stored under another
    /// identity. Authenticate its bytes with [`crate::record::StampedFnRecord::decode_as`].
    pub fn function_spans(&self, id: Digest32, loc: &FrameLocator) -> Result<FrameSpans<'_>, WireError> {
        let t = self.tables();
        let row = match t.find(&id) {
            Some(row) => row,
            None => t.record(self.ordinal(loc)?).ok_or(WireError::Invalid { field: "record locator" })?,
        };
        self.spans(row, RecordKind::Fn, loc)
    }

    /// The place in stream order of the record `loc` names.
    pub fn ordinal(&self, loc: &FrameLocator) -> Result<u64, WireError> {
        let t = self.tables();
        let start = *self.starts.get(to_usize(loc.frame_id, "record frame")?).ok_or(WireError::OutOfBounds { field: "record frame" })?;
        let at = checked_range(start, loc.raw_offset, self.raw_len, "record offset")?;
        // Records lie in stream order.
        let (mut lo, mut hi) = (0, t.record_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if t.record_entry(mid)?.stream_off < at { lo = mid + 1; } else { hi = mid; }
        }
        Ok(lo)
    }

    /// Ordered packs supply the record ordinal. The checked directory
    /// guarantees a unique id, so no second search by digest is needed.
    pub fn record_spans_at(&self, ordinal: u64, id: Digest32, kind: RecordKind, loc: &FrameLocator) -> Result<FrameSpans<'_>, WireError> {
        let row = self.tables().record(ordinal).filter(|r| r.id == id).ok_or(WireError::Invalid { field: "record id" })?;
        self.spans(row, kind, loc)
    }

    fn spans(&self, row: RecordEntry, kind: RecordKind, loc: &FrameLocator) -> Result<FrameSpans<'_>, WireError> {
        let i = to_usize(loc.frame_id, "record frame")?;
        let start = *self.starts.get(i).ok_or(WireError::OutOfBounds { field: "record frame" })?;
        let limit = self.starts.get(i + 1).copied().unwrap_or(self.raw_len);
        if loc.pack_id.is_zero() || row.kind != kind || row.len != loc.raw_len || loc.raw_offset >= limit - start
            || checked_range(start, loc.raw_offset, self.raw_len, "record offset")? != row.stream_off {
            return Err(WireError::Invalid { field: "record locator" });
        }
        let end = checked_range(row.stream_off, row.len, self.raw_len, "record end")?;
        Ok(FrameSpans { frames: FrameBounds::Directory(&self.starts, self.raw_len),
            pack_id: loc.pack_id, frame: loc.frame_id, frame_start: start, at: row.stream_off, end })
    }
}

// A checked directory already holds the prefix sums of every frame's
// decoded length. Only the allocation-free reader needs the wire table.
#[derive(Clone, Debug)]
enum FrameBounds<'a> {
    Wire(&'a [u8]),
    #[cfg(any(test, feature = "alloc"))]
    Directory(&'a [u64], u64),
}

/// The per-frame pieces of a span of a pack's record stream ([`PackTables::locate`]).
#[derive(Clone, Debug)]
pub struct FrameSpans<'a> {
    frames: FrameBounds<'a>,
    pack_id: FileId16,
    frame: u64,
    frame_start: u64,
    at: u64,
    end: u64,
}

impl Iterator for FrameSpans<'_> {
    type Item = FrameLocator;

    fn next(&mut self) -> Option<FrameLocator> {
        while self.at < self.end {
            let frame_end = match self.frames {
                FrameBounds::Wire(bytes) => {
                    let f = entry_at(bytes, self.frame, FrameDirEntry::LEN, FrameDirEntry::decode).ok()?;
                    self.frame_start.checked_add(f.raw_len)?
                }
                #[cfg(any(test, feature = "alloc"))]
                FrameBounds::Directory(starts, len) => starts.get(self.frame as usize + 1).copied().unwrap_or(len),
            };
            if frame_end <= self.at {
                self.frame += 1;
                self.frame_start = frame_end;
                continue;
            }
            let len = frame_end.min(self.end) - self.at;
            let loc = FrameLocator { pack_id: self.pack_id, frame_id: self.frame, raw_offset: self.at - self.frame_start, raw_len: len };
            self.at += len;
            return Some(loc);
        }
        None
    }
}

const LZ4_MIN_MATCH: usize = 4;
/// Every match starts at least this many bytes before the end of its block...
const LZ4_MATCH_MARGIN: usize = 12;
/// ...and the block's last bytes, this many, are literals.
const LZ4_LAST_LITERALS: usize = 5;
const LZ4_MAX_OFFSET: usize = 65_535;
/// The bytes the encoder's hash and match test cover: more than the format's shortest match, for
/// cheaper sequences and better candidates in machine code and digests.
const LZ4_PREFIX: usize = 5;
/// The size of the encoder's position table, and of the one for inputs up to [`LZ4_SMALL`].
const LZ4_HASH_BITS: u32 = 14;
const LZ4_SMALL_HASH_BITS: u32 = 12;
const LZ4_SMALL: usize = 4 << 10;

/// Decodes one LZ4 block `src` into exactly `dst`. Matches may reach back into `dict` (its bytes
/// as if they preceded the output; empty for none). Strict, never reading or writing outside
/// its slices: the block fills `dst` exactly and ends with its literals (no match bits), no match
/// starts within 12 bytes of the end or ends within its last 5 (the format's end-of-block rules),
/// and no offset is zero or reaches before the dictionary.
pub fn lz4_decode(src: &[u8], dict: &[u8], dst: &mut [u8]) -> Result<(), WireError> {
    let n = dst.len();
    let (mut ip, mut op) = (0usize, 0usize);
    loop {
        let token = *src.get(ip).ok_or(WireError::Truncated { at: ip, need: 1 })?;
        ip += 1;
        let mut lit = (token >> 4) as usize;
        if lit < 15 && token & 0x0f < 15 && src.len() - ip > 16 && n - op >= 48 {
            // The common sequence, with room to spare: at most 14 literals and 18 match bytes.
            // Any other one, refused ones too, starts over below.
            let (at, len) = (op + lit, (token & 0x0f) as usize + LZ4_MIN_MATCH);
            let off = u16::from_le_bytes([src[ip + lit], src[ip + lit + 1]]) as usize;
            lz4_copy::<16>(dst, op, src, ip);
            if off >= 16 && off <= at {
                lz4_step::<16>(dst, at, off);
                if len > 16 { lz4_step::<2>(dst, at + 16, off); }
                (ip, op) = (ip + lit + 2, at + len);
                continue;
            }
        }
        if lit < 15 && src.len() - ip > 16 && n - op >= 16 {
            // A fixed-size copy: what it writes past the literals is overwritten or refused. An
            // offset follows, as more input remains than these literals can take.
            lz4_copy::<16>(dst, op, src, ip);
            (ip, op) = (ip + lit, op + lit);
        } else {
            if lit == 15 {
                lit = lz4_length(src, &mut ip, lit, n - op)?;
            }
            let lit_end = ip.checked_add(lit).filter(|&e| e <= src.len()).ok_or(WireError::Truncated { at: ip, need: lit })?;
            let out_end = op.checked_add(lit).filter(|&e| e <= n).ok_or(WireError::Invalid { field: "lz4 output length" })?;
            dst[op..out_end].copy_from_slice(&src[ip..lit_end]);
            (ip, op) = (lit_end, out_end);
            if ip == src.len() {
                if token & 0x0f != 0 {
                    return Err(WireError::Invalid { field: "lz4 end of block" });
                }
                if op != n {
                    return Err(WireError::Invalid { field: "lz4 output length" });
                }
                return Ok(());
            }
        }
        let off = src.get(ip..ip + 2).ok_or(WireError::Truncated { at: ip, need: 2 })?;
        let off = u16::from_le_bytes([off[0], off[1]]) as usize;
        ip += 2;
        if off == 0 {
            return Err(WireError::Invalid { field: "lz4 offset" });
        }
        let mut len = (token & 0x0f) as usize + LZ4_MIN_MATCH;
        if token & 0x0f == 15 {
            len = lz4_length(src, &mut ip, len, n - op)?;
        }
        if n - op < LZ4_MATCH_MARGIN || len > n - LZ4_LAST_LITERALS - op {
            return Err(WireError::Invalid { field: "lz4 end of block" });
        }
        if off <= op {
            lz4_repeat(dst, op, off, len);
            op += len;
            continue;
        }
        // The match begins in the dictionary, and goes on at the start of the output.
        let back = off - op;
        let from = dict.len().checked_sub(back).ok_or(WireError::Invalid { field: "lz4 offset" })?;
        let k = back.min(len);
        dst[op..op + k].copy_from_slice(&dict[from..from + k]);
        op += k;
        if k < len {
            lz4_repeat(dst, op, off, len - k);
            op += len - k;
        }
    }
}

#[inline(always)]
fn lz4_copy<const N: usize>(dst: &mut [u8], to: usize, src: &[u8], from: usize) {
    dst[to..to + N].copy_from_slice(&src[from..from + N]);
}

/// Copies `N` bytes from `off >= N` back.
#[inline(always)]
fn lz4_step<const N: usize>(dst: &mut [u8], at: usize, off: usize) {
    let bytes: [u8; N] = dst[at - off..at - off + N].try_into().unwrap();
    dst[at..at + N].copy_from_slice(&bytes);
}

/// Writes the `len` bytes at `at` that repeat those `off` back (`1..=at`): a pattern when they
/// overlap. Short matches take fixed-size steps where `dst` has room for whole ones; the bytes
/// past the match are the next sequence's to write.
#[inline(always)]
fn lz4_repeat(dst: &mut [u8], at: usize, off: usize, len: usize) {
    let room = dst.len() - at;
    if off >= 16 && len <= 32 && room >= 32 {
        lz4_step::<16>(dst, at, off);
        if len > 16 { lz4_step::<16>(dst, at + 16, off); }
    } else if off >= 8 && len <= 24 && room >= 24 {
        lz4_step::<8>(dst, at, off);
        lz4_step::<8>(dst, at + 8, off);
        if len > 16 { lz4_step::<8>(dst, at + 16, off); }
    } else if off >= len {
        dst.copy_within(at - off..at - off + len, at);
    } else if off == 1 {
        let byte = dst[at - 1];
        dst[at..at + len].fill(byte);
    } else {
        // Each copy doubles the pattern the next one can take.
        let (from, end) = (at - off, at + len);
        let mut at = at;
        while at < end {
            let k = (at - from).min(end - at);
            dst.copy_within(from..from + k, at);
            at += k;
        }
    }
}

/// A length continued by bytes of 255 and one below it; at most `room`.
fn lz4_length(src: &[u8], ip: &mut usize, mut len: usize, room: usize) -> Result<usize, WireError> {
    loop {
        let b = *src.get(*ip).ok_or(WireError::Truncated { at: *ip, need: 1 })?;
        *ip += 1;
        len += b as usize;
        if len > room {
            return Err(WireError::Invalid { field: "lz4 output length" });
        }
        if b != 255 {
            return Ok(len);
        }
    }
}

/// Encodes `src` as one LZ4 block that [`lz4_decode`] decodes against the same `dict` (its last
/// 65,535 bytes count): greedy matching on a hash of [`LZ4_PREFIX`]-byte sequences, no allocation
/// (its table takes 64 KiB of stack), deterministic. Returns the block's length.
pub fn lz4_encode(src: &[u8], dict: &[u8], w: &mut impl WireWriter) -> Result<u64, WireError> {
    let mut out = Counted { w, n: 0 };
    lz4_append::<LZ4_PREFIX>(src, dict, &mut out)?;
    Ok(out.n)
}

/// [`lz4_encode`] for tables of small numbers ([`crate::blocks`]), where the shortest matches
/// pay: slower, and shorter there.
#[cfg(any(test, feature = "alloc"))]
pub(crate) fn lz4_encode_table(src: &[u8], w: &mut impl WireWriter) -> Result<(), WireError> {
    lz4_append::<LZ4_MIN_MATCH>(src, &[], w)
}

fn lz4_append<const PREFIX: usize>(src: &[u8], dict: &[u8], out: &mut impl WireWriter) -> Result<(), WireError> {
    let mut sequences = Sequences::new(src, out);
    let tail = lz4_matches::<PREFIX>(src, dict, |from, to, offset, len| sequences.put(from, to, offset, len))?;
    sequences.flush()?;
    lz4_sequence(out, &src[tail..], None)
}

/// The writer of a block's matched sequences. It gathers the short ones, so that each costs a
/// few fixed-size stores and the output takes them a buffer at a time.
struct Sequences<'a, W> {
    src: &'a [u8],
    w: &'a mut W,
    buf: [u8; LZ4_GATHER],
    n: usize,
}

const LZ4_GATHER: usize = 2 << 10;

impl<'a, W: WireWriter> Sequences<'a, W> {
    /// The most a gathered sequence stores: its token, 16 bytes of literals, its offset and one
    /// length byte.
    const ROOM: usize = 20;

    fn new(src: &'a [u8], w: &'a mut W) -> Self {
        Self { src, w, buf: [0; LZ4_GATHER], n: 0 }
    }

    /// The literals `src[from..to]`, then a match.
    #[inline(always)]
    fn put(&mut self, from: usize, to: usize, offset: usize, len: usize) -> Result<(), WireError> {
        let (literals, more) = (to - from, len - LZ4_MIN_MATCH);
        if self.n + Self::ROOM > LZ4_GATHER { self.flush()?; }
        // A match starts 12 bytes before the end at the latest, so only a block's last sequences
        // lack 16 bytes to copy.
        if literals >= 15 || more >= 15 + 255 || self.src.len() - from < 16 {
            self.flush()?;
            return lz4_sequence(self.w, &self.src[from..to], Some((offset, len)));
        }
        let out = &mut self.buf[self.n..self.n + Self::ROOM];
        out[0] = (literals as u8) << 4 | more.min(15) as u8;
        lz4_copy::<16>(out, 1, self.src, from);
        out[1 + literals..3 + literals].copy_from_slice(&(offset as u16).to_le_bytes());
        self.n += 3 + literals;
        if more >= 15 {
            out[3 + literals] = (more - 15) as u8;
            self.n += 1;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), WireError> {
        self.w.put(&self.buf[..self.n])?;
        self.n = 0;
        Ok(())
    }
}

/// Independent chunks of one LZ4 block. Offsets never cross a chunk
/// boundary. Unmatched tails are folded into the following chunk's first
/// sequence, leaving just one final literal sequence in the joined block.
#[cfg(any(test, feature = "alloc"))]
pub struct Lz4Chunk<'a> {
    source: &'a [u8],
    first: Option<(usize, usize, usize)>,
    inside: Vec<u8>,
    tail: usize,
}

#[cfg(any(test, feature = "alloc"))]
impl<'a> Lz4Chunk<'a> {
    pub fn encode(source: &'a [u8]) -> Result<Self, WireError> {
        let mut first = None;
        let mut inside = Vec::with_capacity(source.len() / 2);
        let mut sequences = Sequences::new(source, &mut inside);
        let tail = lz4_matches::<LZ4_PREFIX>(source, &[], |from, to, offset, len| {
            if first.is_none() {
                first = Some((to, offset, len));
                Ok(())
            } else {
                sequences.put(from, to, offset, len)
            }
        })?;
        sequences.flush()?;
        Ok(Self { source, first, inside, tail })
    }

    /// Join consecutive chunks of `source` in order, even when some have
    /// no matches. The resulting block needs no dictionary or framing.
    pub fn join(source: &[u8], chunks: &[Self], out: &mut impl WireWriter) -> Result<(), WireError> {
        let tail = Self::sequences(source, chunks, |literals, found, inside| {
            lz4_sequence(out, literals, Some(found))?;
            out.put(inside)
        })?;
        lz4_sequence(out, tail, None)
    }

    fn sequences<'s>(source: &'s [u8], chunks: &[Self],
        mut emit: impl FnMut(&[u8], (usize, usize), &[u8]) -> Result<(), WireError>) -> Result<&'s [u8], WireError> {
        let (mut cursor, mut literals) = (0, 0);
        for chunk in chunks {
            if !source[cursor..].get(..chunk.source.len()).is_some_and(|s| core::ptr::eq(s, chunk.source)) {
                return Err(WireError::Invalid { field: "lz4 chunk order" });
            }
            if let Some((start, offset, len)) = chunk.first {
                emit(&source[literals..cursor + start], (offset, len), &chunk.inside)?;
                literals = cursor + chunk.tail;
            }
            cursor += chunk.source.len();
        }
        if cursor != source.len() { return Err(WireError::Invalid { field: "lz4 chunk length" }); }
        Ok(&source[literals..])
    }
}

/// Join batches of independent chunks into one ordinary LZ4 block. The input
/// can be reused after each append. Even a run of entirely literal chunks
/// occupies just its place in the output, with no second, unbounded buffer.
#[cfg(any(test, feature = "alloc"))]
#[derive(Default)]
pub struct Lz4Block {
    bytes: Vec<u8>,
    pending: usize,
}

#[cfg(any(test, feature = "alloc"))]
impl Lz4Block {
    pub fn with_capacity(need: usize) -> Result<Self, WireError> {
        let mut block = Self::default();
        block.bytes.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
        Ok(block)
    }

    pub fn append(&mut self, source: &[u8], chunks: &[Lz4Chunk<'_>]) -> Result<(), WireError> {
        let tail = Lz4Chunk::sequences(source, chunks, |literals, found, inside| {
            self.sequence(literals, Some(found))?;
            self.bytes.put(inside)
        })?;
        self.bytes.put(tail)?;
        self.pending += tail.len();
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>, WireError> {
        self.sequence(&[], None)?;
        Ok(self.bytes)
    }

    fn sequence(&mut self, literals: &[u8], found: Option<(usize, usize)>) -> Result<(), WireError> {
        if self.pending == 0 { return lz4_sequence(&mut self.bytes, literals, found); }
        // The next match determines the token and the end of the literal
        // run. Open space for its header by moving just the unresolved tail.
        let n = self.pending.checked_add(literals.len()).ok_or(WireError::Overflow { field: "lz4 literals" })?;
        let head = if n < 15 { 1 } else { 2 + (n - 15) / 255 };
        let end = self.bytes.len();
        let start = end - self.pending;
        self.bytes.try_reserve(head).map_err(|_| WireError::NoRoom { at: end, need: head })?;
        self.bytes.resize(end + head, 0);
        self.bytes.copy_within(start..end, start + head);
        let mut header = crate::SliceWriter::new(&mut self.bytes[start..start + head]);
        lz4_header(&mut header, n, found)?;
        header.finish()?;
        self.pending = 0;
        self.bytes.put(literals)?;
        lz4_match(&mut self.bytes, found)
    }
}

/// Passes each match to `emit`, with the literals before it (`src[from..to]`), its offset and its
/// length. Returns where the last literals start.
fn lz4_matches<const PREFIX: usize>(src: &[u8], dict: &[u8], emit: impl FnMut(usize, usize, usize, usize) -> Result<(), WireError>)
    -> Result<usize, WireError> {
    // Independent desktop frames never need to test whether a candidate
    // or an extension crosses the dictionary boundary.
    if !dict.is_empty() {
        lz4_scan::<PREFIX, true, LZ4_HASH_BITS, { 1 << LZ4_HASH_BITS }>(src, dict, emit)
    } else if src.len() > LZ4_SMALL {
        lz4_scan::<PREFIX, false, LZ4_HASH_BITS, { 1 << LZ4_HASH_BITS }>(src, dict, emit)
    } else {
        lz4_scan::<PREFIX, false, LZ4_SMALL_HASH_BITS, { 1 << LZ4_SMALL_HASH_BITS }>(src, dict, emit)
    }
}

fn lz4_scan<const PREFIX: usize, const DICT: bool, const BITS: u32, const SLOTS: usize>(src: &[u8], dict: &[u8],
    mut emit: impl FnMut(usize, usize, usize, usize) -> Result<(), WireError>) -> Result<usize, WireError> {
    // Positions count from the dictionary's start. Only whole words from either slice are read,
    // so a dictionary shorter than one is of no use.
    let dict = if DICT && dict.len() >= 8 { &dict[dict.len().saturating_sub(LZ4_MAX_OFFSET)..] } else { &[][..] };
    let (dl, n) = (dict.len(), src.len());
    if dl + n >= u32::MAX as usize {
        return Err(WireError::Overflow { field: "lz4 input" });
    }
    let at = |p: usize| if p < dl { dict[p] } else { src[p - dl] };
    let word = |p: usize| {
        let (bytes, p) = if p < dl { (dict, p) } else { (src, p - dl) };
        u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap())
    };
    let unused = 64 - 8 * PREFIX as u32;
    let hash = |word: u64| ((word << unused).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS)) as usize;
    // Whether the match test covers `q`, a position before `p` within reach. A probe ahead can
    // leave a position in the table that a match then passes.
    let hit = |p: usize, q: usize, at_p: u64| p.wrapping_sub(q).wrapping_sub(1) < LZ4_MAX_OFFSET && (at_p ^ word(q)) << unused == 0;
    // An empty slot names position 0, a candidate like any other: its bytes are compared.
    let mut table = [0u32; SLOTS];
    for p in 0..dl.saturating_sub(7) {
        table[hash(word(p))] = p as u32;
    }
    let mut anchor = 0;
    if n > LZ4_MATCH_MARGIN {
        let (last_start, last_end) = (n - LZ4_MATCH_MARGIN, n - LZ4_LAST_LITERALS);
        let mut i = usize::from(dl == 0);
        while i <= last_start {
            // Look up two positions before testing the first, whose test is hard to predict.
            let here = word(dl + i);
            let slot = &mut table[hash(here)];
            let mut cand = *slot as usize;
            *slot = (dl + i) as u32;
            let step = 1 + ((i - anchor) >> 6);
            let next = i + step;
            if next <= last_start {
                let there = word(dl + next);
                let slot = &mut table[hash(there)];
                let second = *slot as usize;
                *slot = (dl + next) as u32;
                if !hit(dl + i, cand, here) {
                    if !hit(dl + next, second, there) {
                        i = next + step;
                        continue;
                    }
                    (i, cand) = (next, second);
                }
            } else if !hit(dl + i, cand, here) {
                i = next;
                continue;
            }
            let offset = dl + i - cand;
            let (mut i0, mut c) = (i, cand);
            let mut len = PREFIX;
            // Long runs in index tables and record headers are common. A
            // match starting in the dictionary can cross into src, so use
            // the byte path there and for the final partial word.
            let mut partial = true;
            if c >= dl {
                let left = &src[(c - dl)..];
                let right = &src[i0..last_end];
                while right.len() - len >= 8 {
                    let a = u64::from_le_bytes(left[len..len + 8].try_into().unwrap());
                    let b = u64::from_le_bytes(right[len..len + 8].try_into().unwrap());
                    if a != b {
                        len += (a ^ b).trailing_zeros() as usize / 8;
                        partial = false;
                        break;
                    }
                    len += 8;
                }
            }
            if partial {
                while i0 + len < last_end && at(c + len) == src[i0 + len] {
                    len += 1;
                }
            }
            while i0 > anchor && c > 0 && at(c - 1) == src[i0 - 1] {
                (i0, c, len) = (i0 - 1, c - 1, len + 1);
            }
            emit(anchor, i0, offset, len)?;
            i = i0 + len;
            anchor = i;
            if i <= n - 6 { table[hash(word(dl + i - 2))] = (dl + i - 2) as u32; }
        }
    }
    Ok(anchor)
}

/// The minimum of the keys pushed at the last `width` positions of a right to left scan.
#[cfg(any(test, feature = "alloc"))]
#[derive(Default)]
struct MinWindow(VecDeque<(u32, u32)>);

#[cfg(any(test, feature = "alloc"))]
impl MinWindow {
    fn push(&mut self, at: usize, key: u32) {
        while self.0.back().is_some_and(|&(_, k)| k > key) { self.0.pop_back(); }
        self.0.push_back((at as u32, key));
    }

    /// The least key in `at..at + width` as (key, position). Of equals the farthest: it makes
    /// the longest literal run.
    fn min(&mut self, at: usize, width: usize) -> Option<(u32, u32)> {
        while self.0.front().is_some_and(|&(p, _)| p as usize >= at + width) { self.0.pop_front(); }
        self.0.front().map(|&(p, k)| (k, p))
    }
}

/// The encoder of packs that are written once and read many times. Its blocks follow the same
/// format as [`lz4_encode`]'s and are never longer; it costs many times the work, and scratch of
/// some 14 bytes per input byte, kept from one block to the next.
///
/// An offset always takes two bytes, so only a match's length matters: a hash chain finds a long
/// match at each position, and any prefix of it is a match too. A scan from the end then finds
/// the parse of the fewest bytes, counting literal runs exactly. The greedy encoder's sequences
/// are among the choices, which is what bounds the result by its length.
#[cfg(any(test, feature = "alloc"))]
#[derive(Default)]
pub struct Lz4Optimal {
    /// The dictionary's last bytes and the source, when there is a dictionary.
    joined: Vec<u8>,
    head: Vec<u32>,
    prev: Vec<u32>,
    /// Per source position: the match there (its longest, then its chosen length; 0 for none)...
    len: Vec<u32>,
    off: Vec<u16>,
    /// ...where the literals of a sequence starting there end (until it is chosen, the length of
    /// the greedy encoder's match there), and the bytes from there on.
    lit_end: Vec<u32>,
    cost: Vec<u32>,
    short: MinWindow,
    long: MinWindow,
}

#[cfg(any(test, feature = "alloc"))]
impl Lz4Optimal {
    const HASH_BITS: u32 = 15;
    /// Candidates tried per position.
    const DEPTH: usize = 128;
    /// A match this long is taken as found, and shortened by one at each next position.
    const NICE: usize = 256;
    /// Literals, and match bytes over the shortest match, that need no extra length byte.
    const SHORT: usize = 15;
    /// The lengths one more length byte covers.
    const STEP: usize = 255;

    /// Encodes `src` as one LZ4 block that [`lz4_decode`] decodes against the same `dict`.
    /// Deterministic, whatever this encoder did before. Returns the block's length.
    pub fn encode(&mut self, src: &[u8], dict: &[u8], w: &mut impl WireWriter) -> Result<u64, WireError> {
        let dict = &dict[dict.len().saturating_sub(LZ4_MAX_OFFSET)..];
        if src.len() >= u32::MAX as usize / 4 {
            return Err(WireError::Overflow { field: "lz4 input" });
        }
        self.find(src, dict)?;
        self.parse(src.len());
        let mut out = Counted { w, n: 0 };
        let mut at = 0;
        loop {
            let end = self.lit_end[at] as usize;
            if end == src.len() {
                lz4_sequence(&mut out, &src[at..], None)?;
                return Ok(out.n);
            }
            let len = self.len[end] as usize;
            lz4_sequence(&mut out, &src[at..end], Some((self.off[end] as usize, len)))?;
            at = end + len;
        }
    }

    /// The longest match found at each position.
    fn find(&mut self, src: &[u8], dict: &[u8]) -> Result<(), WireError> {
        let Self { joined, head, prev, len, off, lit_end, .. } = self;
        let n = src.len();
        len.clear();
        len.resize(n + 1, 0);
        off.clear();
        off.resize(n + 1, 0);
        lit_end.clear();
        lit_end.resize(n + 1, 0);
        if n <= LZ4_MATCH_MARGIN { return Ok(()); }
        lz4_matches::<LZ4_PREFIX>(src, dict, |_, at, offset, length| {
            (len[at], off[at], lit_end[at]) = (length as u32, offset as u16, length as u32);
            Ok(())
        })?;
        let bytes = if dict.is_empty() { src } else {
            joined.clear();
            joined.extend_from_slice(dict);
            joined.extend_from_slice(src);
            &joined[..]
        };
        let (start, end) = (dict.len(), bytes.len() - LZ4_LAST_LITERALS);
        head.clear();
        head.resize(1 << Self::HASH_BITS, u32::MAX);
        prev.resize(LZ4_MAX_OFFSET + 1, u32::MAX);
        let (mut best, mut offset) = (0, 0);
        for p in 0..=bytes.len() - LZ4_MATCH_MARGIN {
            let seq = u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap());
            let hash = (seq.wrapping_mul(2_654_435_761) >> (32 - Self::HASH_BITS)) as usize;
            if let Some(i) = p.checked_sub(start) {
                // The match one position back still holds here, one byte shorter.
                best = if best > LZ4_MIN_MATCH { best - 1 } else { 0 };
                if len[i] as usize > best { (best, offset) = (len[i] as usize, off[i] as usize); }
                let mut from = head[hash] as usize;
                for _ in 0..Self::DEPTH {
                    if best >= Self::NICE || p + best >= end || from == u32::MAX as usize || p - from > LZ4_MAX_OFFSET { break; }
                    if bytes[from + best] == bytes[p + best] {
                        let found = common_prefix(&bytes[from..], &bytes[p..end]);
                        if found >= LZ4_MIN_MATCH && found > best { (best, offset) = (found, p - from); }
                    }
                    from = prev[from & LZ4_MAX_OFFSET] as usize;
                }
                (len[i], off[i]) = (best as u32, offset as u16);
            }
            prev[p & LZ4_MAX_OFFSET] = head[hash];
            head[hash] = p as u32;
        }
        Ok(())
    }

    /// Chooses the sequences, from the end: `lit_end` where a sequence starts, `len` where its
    /// match does.
    fn parse(&mut self, n: usize) {
        let Self { len, lit_end, cost, short, long, .. } = self;
        cost.clear();
        cost.resize(n + 1, 0);
        short.0.clear();
        long.0.clear();
        // For the next positions, the best end of a run whose first SHORT literals are behind
        // it: every further STEP of them costs a byte.
        let mut runs = [(0u32, 0u32); Self::STEP + 1];
        let extra = |len: usize| if len < Self::SHORT { 0 } else { 1 + (len - Self::SHORT) / Self::STEP };
        for i in (0..=n).rev() {
            // What follows the literals: a match and the rest, or the end of the block.
            let longest = len[i] as usize;
            let mut rest = (i == n).then_some(0);
            if longest != 0 {
                let mut take = |l: usize| {
                    let c = 2 + extra(l - LZ4_MIN_MATCH) as u32 + cost[i + l];
                    if rest.is_none_or(|r| c < r) {
                        rest = Some(c);
                        len[i] = l as u32;
                    }
                };
                // A shorter match pays only by leaving bytes to a better one, or by saving a
                // length byte. So try the longest few, the end of the step below, and all short
                // ones; and the greedy encoder's, to never do worse.
                let near = longest.saturating_sub(Self::SHORT).max(LZ4_MIN_MATCH);
                for l in (near..=longest).rev() { take(l); }
                let free = LZ4_MIN_MATCH + Self::SHORT - 1;
                if longest > free { take(free + (longest - free - 1) / Self::STEP * Self::STEP); }
                for l in (LZ4_MIN_MATCH..near.min(free + 1)).rev() { take(l); }
                if lit_end[i] != 0 { take(lit_end[i] as usize); }
            }
            if let Some(rest) = rest {
                short.push(i, rest + i as u32);
                long.push(i, rest + i as u32);
            }
            let far = i + Self::STEP;
            let mut run = long.min(i, Self::STEP).map_or((u32::MAX, 0), |(key, end)| (key - i as u32, end));
            if far <= n {
                let (c, end) = runs[far % runs.len()];
                if c + (Self::STEP + 1) as u32 <= run.0 { run = (c + (Self::STEP + 1) as u32, end); }
            }
            runs[i % runs.len()] = run;
            let mut best = short.min(i, Self::SHORT).map_or((u32::MAX, 0), |(key, end)| (key - i as u32, end));
            if i + Self::SHORT <= n {
                let (c, end) = runs[(i + Self::SHORT) % runs.len()];
                if c + (Self::SHORT + 1) as u32 <= best.0 { best = (c + (Self::SHORT + 1) as u32, end); }
            }
            (cost[i], lit_end[i]) = (best.0 + 1, best.1);
        }
    }
}

/// How many leading bytes of `b` are also `a`'s. `a` is at least as long.
#[cfg(any(test, feature = "alloc"))]
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0;
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        let diff = u64::from_le_bytes(x.try_into().unwrap()) ^ u64::from_le_bytes(y.try_into().unwrap());
        if diff != 0 { return n + diff.trailing_zeros() as usize / 8; }
        n += 8;
    }
    n + a[n..].iter().zip(&b[n..]).take_while(|(x, y)| x == y).count()
}

/// One sequence: literals, then a match `(offset, length)` unless it is the block's last.
fn lz4_sequence(w: &mut impl WireWriter, lits: &[u8], m: Option<(usize, usize)>) -> Result<(), WireError> {
    lz4_header(w, lits.len(), m)?;
    w.put(lits)?;
    lz4_match(w, m)
}

fn lz4_header(w: &mut impl WireWriter, literals: usize, m: Option<(usize, usize)>) -> Result<(), WireError> {
    let ml = m.map_or(0, |(_, len)| len - LZ4_MIN_MATCH);
    w.put_u8((literals.min(15) as u8) << 4 | ml.min(15) as u8)?;
    lz4_put_length(w, literals)
}

fn lz4_match(w: &mut impl WireWriter, m: Option<(usize, usize)>) -> Result<(), WireError> {
    if let Some((off, len)) = m {
        w.put_u16(off as u16)?;
        lz4_put_length(w, len - LZ4_MIN_MATCH)?;
    }
    Ok(())
}

fn lz4_put_length(w: &mut impl WireWriter, n: usize) -> Result<(), WireError> {
    if n < 15 {
        return Ok(());
    }
    let mut left = n - 15;
    while left >= 255 {
        w.put_u8(255)?;
        left -= 255;
    }
    w.put_u8(left as u8)
}

/// A writer that counts what passes through it.
struct Counted<'w, W> {
    w: &'w mut W,
    n: u64,
}

impl<W: WireWriter> WireWriter for Counted<'_, W> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.w.put(bytes)?;
        self.n += bytes.len() as u64;
        Ok(())
    }
}

/// A checked, immutable schema-2 record. Keep the decoded fields paired
/// with the exact bytes that passed validation, so a pack can copy one
/// without a line table and no other encode.
#[cfg(any(test, feature = "alloc"))]
#[derive(Clone, Copy)]
pub struct EncodedFunction<'a> {
    bytes: &'a [u8],
    record: crate::record::StampedFnRecord<'a>,
}

#[cfg(any(test, feature = "alloc"))]
impl<'a> EncodedFunction<'a> {
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let record = crate::record::StampedFnRecord::decode(bytes)?;
        Ok(Self { bytes, record })
    }

    pub fn record(&self) -> &crate::record::StampedFnRecord<'a> { &self.record }
    /// The length a pack stores.
    pub fn stored_len(&self) -> Result<u64, WireError> {
        let lines = self.record.body.diag.lines();
        let removed = if lines.is_empty() { 0 } else { crate::record::DiagEntry::HEAD_LEN + lines.len() };
        Ok((self.bytes.len() - removed) as u64)
    }

    /// The identity-independent body digest, including diagnostics other than lines.
    pub fn body_digest(&self, sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Digest32, WireError> {
        self.record.stored_digest(self.bytes, &Digest32::ZERO, &Digest32::ZERO, sha256)
    }
}

/// Builds a pack: dictionaries, then records in stream order with frame cuts between them.
#[cfg(any(test, feature = "alloc"))]
pub struct PackBuilder<'d> {
    frame_raw_max: u64,
    dicts: Vec<DictRef<'d>>,
    stream: Vec<u8>,
    records: Vec<RecordEntry>,
    /// Where each run of frames starts in the stream, and the dictionary its frames use.
    cuts: Vec<(u64, Option<FileId16>)>,
    lines: crate::lines::PackLinesBuilder,
    optimal: bool,
}

#[cfg(any(test, feature = "alloc"))]
impl<'d> PackBuilder<'d> {
    /// A builder whose frames hold at most `frame_raw_max` decoded bytes (a packing goal, such
    /// as 64-256 KiB; at most [`MAX_FRAME_RAW_LEN`]): a longer run is split, the cut falling
    /// inside a record where it must.
    pub fn new(frame_raw_max: u64) -> Result<Self, WireError> {
        if frame_raw_max == 0 || frame_raw_max > MAX_FRAME_RAW_LEN {
            return Err(WireError::Invalid { field: "frame size" });
        }
        Ok(PackBuilder { frame_raw_max, dicts: Vec::new(), stream: Vec::new(), records: Vec::new(), cuts: alloc::vec![(0, None)],
            lines: Default::default(), optimal: false })
    }

    /// Compresses the frames and line tables with [`Lz4Optimal`].
    pub fn optimal(mut self) -> Self {
        self.optimal = true;
        self
    }

    /// Reserve a batch whose record lengths the placement pass already measured.
    pub fn reserve(&mut self, bytes: usize, records: usize) -> Result<(), WireError> {
        self.stream.try_reserve_exact(bytes).map_err(|_| WireError::NoRoom { at: self.stream.len(), need: bytes })?;
        self.records.try_reserve_exact(records).map_err(|_| WireError::NoRoom { at: self.records.len(), need: records })
    }

    /// Adds a dictionary frames may name.
    pub fn add_dict(&mut self, dict: DictRef<'d>) -> Result<(), WireError> {
        if dict.dict_id.is_zero() {
            return Err(WireError::Invalid { field: "dictionary id" });
        }
        if dict.bytes.is_empty() || dict.bytes.len() as u64 > MAX_DICT_LEN {
            return Err(WireError::Invalid { field: "dictionary length" });
        }
        match self.dicts.binary_search_by(|d| d.dict_id.cmp(&dict.dict_id)) {
            Ok(_) => Err(WireError::Invalid { field: "duplicate dictionary" }),
            Err(at) => {
                self.dicts.insert(at, dict);
                Ok(())
            }
        }
    }

    fn dict(&self, id: FileId16) -> Option<&DictRef<'d>> {
        self.dicts.binary_search_by(|d| d.dict_id.cmp(&id)).ok().and_then(|i| self.dicts.get(i))
    }

    /// Ends the current frame here and compresses the following ones against `dict`.
    pub fn cut(&mut self, dict: Option<FileId16>) -> Result<(), WireError> {
        if dict.is_some_and(|d| self.dict(d).is_none()) {
            return Err(WireError::Invalid { field: "frame dictionary" });
        }
        let at = self.stream.len() as u64;
        match self.cuts.last_mut() {
            Some(last) if last.0 == at => last.1 = dict,
            _ => self.cuts.push((at, dict)),
        }
        Ok(())
    }

    /// Appends `record` to the stream (checked as it is encoded); a function's line table goes
    /// to LINES.
    pub fn push(&mut self, record: &Record<'_>) -> Result<RecordEntry, WireError> {
        match record {
            Record::Fn(r) => self.append(r.object_id, RecordKind::Fn, Some(r), |out| r.without_lines().encode(out)),
            Record::Data(_) => self.append(record.id(), record.kind(), None, |out| record.encode(out)),
        }
    }

    /// Opt-in schema-2 body. A legacy record reader still rejects its header.
    pub fn push_stamped(&mut self, record: &crate::record::StampedFnRecord<'_>) -> Result<RecordEntry, WireError> {
        self.append(record.body.object_id, RecordKind::Fn, Some(&record.body), |out| record.without_lines().encode(out))
    }

    pub fn push_encoded(&mut self, record: &EncodedFunction<'_>) -> Result<RecordEntry, WireError> {
        let body = &record.record.body;
        self.append(body.object_id, RecordKind::Fn, Some(body), |out| {
            if body.diag.lines().is_empty() { return out.put(record.bytes); }
            let ids = [&body.object_id, &body.fn_code_key, &body.cert_digest];
            record.record.stored_parts(record.bytes, &[], ids, |parts| {
                parts.iter().try_for_each(|part| out.put(part))
            })?
        })
    }

    /// The function `id`, with the line table `lines`, shares the code of `record`, the last one
    /// pushed.
    pub fn share_lines(&mut self, record: &crate::record::FnRecord<'_>, id: Digest32, lines: &[u8]) -> Result<(), WireError> {
        self.lines.sharer(record, &id, lines)
    }

    fn append(&mut self, id: Digest32, kind: RecordKind, body: Option<&crate::record::FnRecord<'_>>, encode: impl FnOnce(&mut Vec<u8>) -> Result<(), WireError>) -> Result<RecordEntry, WireError> {
        let at = self.stream.len();
        if let Err(e) = encode(&mut self.stream).and_then(|()| self.lines.record(body)) {
            self.stream.truncate(at);
            return Err(e);
        }
        let entry = RecordEntry { id, kind, stream_off: at as u64, len: (self.stream.len() - at) as u64 };
        self.records.push(entry);
        Ok(entry)
    }

    /// The pack's bytes. Each frame is an LZ4 block when that is shorter than its bytes (against
    /// its run's dictionary), else raw; the same records, cuts and dictionaries give the same bytes.
    pub fn finish(self, sha: &impl Sha256) -> Result<Vec<u8>, WireError> {
        if self.records.is_empty() {
            return Err(WireError::Invalid { field: "record count" });
        }
        let n_records = u32::try_from(self.records.len()).map_err(|_| WireError::Overflow { field: "record count" })?;
        let mut order: Vec<u32> = (0..n_records).collect();
        order.sort_unstable_by(|&a, &b| self.records[a as usize].id.cmp(&self.records[b as usize].id));
        if order.windows(2).any(|p| self.records[p[0] as usize].id == self.records[p[1] as usize].id) {
            return Err(WireError::Invalid { field: "duplicate record id" });
        }

        let stream_end = self.stream.len() as u64;
        let runs = self.cuts.iter().enumerate().map(|(k, &(start, dict))| {
            let stop = self.cuts.get(k + 1).map_or(stream_end, |c| c.0);
            (start, stop, dict)
        });
        // Frame cuts fix the table lengths before compression. Append
        // each block at its final offset, then seal the reserved directory.
        let frames: u64 = runs.clone().map(|(start, stop, _)| (stop - start).div_ceil(self.frame_raw_max)).sum();
        let dict_len = self.dicts.iter().map(|d| d.bytes.len() as u64).sum::<u64>();
        let lens = [
            checked_mul(frames, FrameDirEntry::LEN as u64, "frame table length")?,
            checked_mul(self.dicts.len() as u64, DictEntry::LEN as u64, "dictionary table length")? + dict_len,
            checked_mul(self.records.len() as u64, RecordEntry::LEN as u64, "record table length")?,
            self.records.len() as u64 * 4,
        ];
        let data_off = lens.iter().try_fold(PackLayout::HEAD_LEN as u64, |n, l| n.checked_add(*l)).ok_or(WireError::Overflow { field: "pack length" })?;
        let need = to_usize(data_off, "pack tables")?;
        let mut out = Vec::new();
        // Raw frames bound the output. If that reservation fails a
        // compressed pack may still fit, so let it grow block by block.
        let surplus = self.stream.len().min(self.frame_raw_max as usize) / 255 + 16;
        if out.try_reserve_exact(need.saturating_add(self.stream.len()).saturating_add(surplus)).is_err() {
            out.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
        }
        out.resize(need, 0);
        let mut frame_id = 0;
        let mut frame_digest = Digest32::ZERO;
        let mut cursor = PackLayout::HEAD_LEN;
        let mut optimal = self.optimal.then(Lz4Optimal::default);
        for (start, stop, dict) in runs {
            let dict_bytes = dict.and_then(|d| self.dict(d)).map_or(&[][..], |d| d.bytes);
            let mut at = start;
            while at < stop {
                let raw = &self.stream[at as usize..(at + (stop - at).min(self.frame_raw_max)) as usize];
                // Emit directly into the pack. Only an incompressible block
                // has to be replaced, before any locator names its bytes.
                let offset = out.len();
                match &mut optimal {
                    Some(encoder) => { encoder.encode(raw, dict_bytes, &mut out)?; }
                    None => lz4_append::<LZ4_PREFIX>(raw, dict_bytes, &mut out)?,
                }
                let (encoding, dict_id) = if out.len() - offset < raw.len() {
                    (SectionEncoding::Lz4Block, dict)
                } else {
                    out.truncate(offset);
                    out.put(raw)?;
                    (SectionEncoding::Raw, None)
                };
                let stored = &out[offset..];
                let entry = FrameDirEntry { frame_id, encoding, stored_off: offset as u64, stored_len: stored.len() as u64,
                    raw_len: raw.len() as u64, sha256: sha.sha256(stored), dict_id };
                frame_digest = entry.sha256;
                let mut row = crate::SliceWriter::new(&mut out[cursor..cursor + FrameDirEntry::LEN]);
                entry.encode(&mut row)?;
                row.finish()?;
                cursor += FrameDirEntry::LEN;
                frame_id += 1;
                at += raw.len() as u64;
            }
        }
        let data_len = out.len() as u64 - data_off;
        out.put(&self.lines.finish(self.optimal)?)?;
        let lines_len = out.len() as u64 - data_off - data_len;
        let mut tables = crate::SliceWriter::new(&mut out[cursor..need]);
        let mut off = 0;
        for d in &self.dicts {
            DictEntry { dict_id: d.dict_id, offset: off, len: d.bytes.len() as u64, sha256: sha.sha256(d.bytes) }.encode(&mut tables)?;
            off += d.bytes.len() as u64;
        }
        for d in &self.dicts { tables.put(d.bytes)?; }
        for r in &self.records { r.encode(&mut tables)?; }
        for i in &order { tables.put_u32(*i)?; }
        tables.finish()?;

        let counts = [frames, self.dicts.len() as u64, n_records as u64, n_records as u64, frames, if lines_len == 0 { 0 } else { n_records as u64 }];
        let lens = [lens[0], lens[1], lens[2], lens[3], data_len, lines_len];
        let file_len = out.len() as u64;
        let (head, mut tail) = out.split_at_mut(PackLayout::HEAD_LEN);
        let mut header = crate::SliceWriter::new(head);
        FileHeader { magic: MAGIC_PACK, schema: PACK_SCHEMA, kind: PACK_KIND, flags: PACK_FLAGS, file_len, dir_off: FileHeader::LEN as u64, dir_count: PackSection::ALL.len() as u64 }
            .encode(&mut header)?;
        let mut at = PackLayout::HEAD_LEN as u64;
        for (i, s) in PackSection::ALL.into_iter().enumerate() {
            let len = lens[i];
            let (bytes, rest) = tail.split_at_mut(len as usize);
            let sha256 = if frames == 1 && s == PackSection::FrameData { frame_digest } else { sha.sha256(bytes) };
            SectionDirRow { section: s as u16, encoding: SectionEncoding::Raw as u16, flags: 0, offset: at, stored_len: len, raw_len: len, count: counts[i], sha256 }
                .encode(&mut header)?;
            at += len;
            tail = rest;
        }
        header.finish()?;
        Ok(out)
    }
}

/// Checks a whole pack in memory, as a verifier or a collector reads one before trusting or
/// copying it: the head and tables ([`PackLayout::parse`], [`PackTables::parse`]), the frame data
/// and line digests, every frame's digest and exact decode, the line tables, and every record decoding (fully) to the one
/// its entry names. Decodes the whole stream (`raw_len` bytes, reserved up front, refused
/// rather than aborting when it cannot be).
#[cfg(any(test, feature = "alloc"))]
pub fn check_pack<'f>(file: &'f [u8], sha: &impl Sha256) -> Result<(PackLayout, PackTables<'f>), WireError> {
    let head = file.get(..PackLayout::HEAD_LEN).ok_or(WireError::Truncated { at: 0, need: PackLayout::HEAD_LEN })?;
    let layout = PackLayout::parse(head, file.len() as u64)?;
    let range = |off: u64, len: u64| -> Result<&'f [u8], WireError> {
        let end = checked_range(off, len, file.len() as u64, "pack range")?;
        Ok(&file[to_usize(off, "pack range")?..to_usize(end, "pack range")?])
    };
    let (start, end) = layout.tables_range();
    let tables = PackTables::parse(&layout, range(start, end - start)?, sha)?;
    let data = layout.row(PackSection::FrameData);
    if sha.sha256(range(data.offset, data.stored_len)?) != data.sha256 {
        return Err(WireError::Invalid { field: PackSection::FrameData.digest_field() });
    }
    let row = layout.row(PackSection::Lines);
    let lines = layout.lines(range(row.offset, row.stored_len)?, sha)?;
    let raw_len = to_usize(tables.raw_len(), "pack raw length")?;
    let mut stream = Vec::new();
    stream.try_reserve_exact(raw_len).map_err(|_| WireError::NoRoom { at: 0, need: raw_len })?;
    for f in tables.frames() {
        let at = stream.len();
        stream.resize(at + to_usize(f.raw_len, "frame raw length")?, 0);
        tables.decode_frame(f.frame_id, range(f.stored_off, f.stored_len)?, sha, &mut stream[at..])?;
    }
    for (i, e) in tables.records().enumerate() {
        let bytes = &stream[to_usize(e.stream_off, "record span")?..to_usize(e.stream_off + e.len, "record span")?];
        let record = Record::decode(bytes)?;
        e.check_record(&record)?;
        if let Record::Fn(r) = record {
            if !r.diag.lines().is_empty() { return Err(WireError::Invalid { field: "record line table" }); }
            lines.function(i as u64, &e.id, r.target_arch, r.text_len)?;
        }
    }
    Ok((layout, tables))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::codec::{crc32_ieee, crc32_ieee_update};
    use crate::record::tests::{a64_record, d, ro_record, sealed};
    use crate::record::{DataKind, DataRecord, FnRecord, Table};
    use crate::types::{RelocField, RelocRole, WireReloc};

    /// A stand-in for SHA-256: the codec only stores and compares digests, so any function that
    /// changes with every byte will do. Two IEEE CRC-32 lanes spread over 32 bytes.
    pub(crate) fn test_digest(bytes: &[u8]) -> Digest32 {
        let (a, b) = (crc32_ieee(bytes), crc32_ieee_update(0x5eed_1234, bytes));
        let mut out = [0u8; 32];
        for (k, chunk) in out.chunks_mut(4).enumerate() {
            chunk.copy_from_slice(&(a.rotate_left(4 * k as u32) ^ b.wrapping_mul(2 * k as u32 + 1)).to_le_bytes());
        }
        Digest32(out)
    }

    fn rng(seed: u64) -> impl FnMut() -> u64 {
        let mut x = seed;
        move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        }
    }

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut next = rng(seed);
        (0..n).map(|_| next() as u8).collect()
    }

    fn encode(src: &[u8], dict: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        assert_eq!(lz4_encode(src, dict, &mut v), Ok(v.len() as u64));
        v
    }

    fn decode(block: &[u8], dict: &[u8], n: usize) -> Result<Vec<u8>, WireError> {
        let mut out = alloc::vec![0u8; n];
        lz4_decode(block, dict, &mut out).map(|_| out)
    }

    // ------------------------------------------------------------ LZ4 blocks

    #[test]
    fn lz4_decodes_hand_built_blocks() {
        assert_eq!(decode(&[0x50, b'h', b'e', b'l', b'l', b'o'], &[], 5).unwrap(), b"hello");
        assert_eq!(decode(&[0x00], &[], 0).unwrap(), b"");
        // literals, a match 4 back, then the last 5 literals
        let b = [0x48, b'a', b'b', b'c', b'd', 4, 0, 0x50, b'W', b'X', b'Y', b'Z', b'!'];
        assert_eq!(decode(&b, &[], 21).unwrap(), b"abcdabcdabcdabcdWXYZ!");
        // a run: offset 1, length 19 + 6
        let b = [0x1f, b'z', 1, 0, 6, 0x50, b't', b'a', b'i', b'l', b'!'];
        let mut want = alloc::vec![b'z'; 26];
        want.extend_from_slice(b"tail!");
        assert_eq!(decode(&b, &[], 31).unwrap(), want);
        // a match in the dictionary, and one that runs from its end into the output
        let dict = b"0123456789";
        assert_eq!(decode(&[0x06, 10, 0, 0x50, b'a', b'b', b'c', b'd', b'e'], dict, 15).unwrap(), b"0123456789abcde");
        assert_eq!(decode(&[0x28, b'X', b'Y', 12, 0, 0x50, b'v', b'w', b'x', b'y', b'z'], dict, 19).unwrap(), b"XY0123456789XYvwxyz");
    }

    #[test]
    fn lz4_independent_chunks_are_one_block() {
        let mut bytes = noise(125, 64);
        bytes.extend_from_slice(&[42; 256]);
        bytes.extend_from_slice(&noise(129, 8));
        bytes.extend_from_slice(&b"abcdefghij".repeat(55));
        bytes.extend_from_slice(&noise(93, 1));
        for n in [1, 3, 5, 12, 13, 17, 64, 128, 256, bytes.len()] {
            let mut chunks: Vec<_> = bytes.chunks(n).map(|s| Lz4Chunk::encode(s).unwrap()).collect();
            let mut block = Vec::new();
            Lz4Chunk::join(&bytes, &chunks, &mut block).unwrap();
            assert_eq!(decode(&block, &[], bytes.len()).unwrap(), bytes);
            let mut stream = Lz4Block::default();
            for (source, group) in bytes.chunks(n * 3).zip(chunks.chunks(3)) {
                stream.append(source, group).unwrap();
            }
            assert_eq!(stream.finish().unwrap(), block);
            if chunks.len() > 1 {
                chunks.swap(0, 1);
                assert!(Lz4Chunk::join(&bytes, &chunks, &mut Vec::new()).is_err());
                assert!(Lz4Block::default().append(&bytes, &chunks).is_err());
            }
        }
        assert!(Lz4Chunk::join(&bytes, &[], &mut Vec::new()).is_err());
    }

    #[test]
    fn lz4_literal_runs_span_reused_buffers() {
        for n in [0, 1, 14, 15, 16, 269, 270, 271, 525] {
            let bytes = noise(n, 5);
            let mut stream = Lz4Block::default();
            let mut buffer = [0; LZ4_MATCH_MARGIN];
            for piece in bytes.chunks(buffer.len()) {
                let part = &mut buffer[..piece.len()];
                part.copy_from_slice(piece);
                stream.append(part, &[Lz4Chunk::encode(part).unwrap()]).unwrap();
            }
            let block = stream.finish().unwrap();
            assert_eq!(decode(&block, &[], n).unwrap(), bytes);
        }
    }

    #[test]
    fn lz4_refuses_malformed_blocks() {
        let inv = |field| Err(WireError::Invalid { field });
        assert_eq!(decode(&[], &[], 3), Err(WireError::Truncated { at: 0, need: 1 }));
        assert_eq!(decode(&[0x50, b'h', b'e'], &[], 5), Err(WireError::Truncated { at: 1, need: 5 }));
        assert_eq!(decode(&[0x50, b'h', b'e', b'l', b'l', b'o'], &[], 6), inv("lz4 output length"));
        assert_eq!(decode(&[0x50, b'h', b'e', b'l', b'l', b'o'], &[], 4), inv("lz4 output length"));
        assert_eq!(decode(&[0x51, b'h', b'e', b'l', b'l', b'o'], &[], 5), inv("lz4 end of block"));
        assert_eq!(decode(&[0xf0], &[], 40), Err(WireError::Truncated { at: 1, need: 1 }));
        assert_eq!(decode(&[0xf0, 255, 255, 3], &[], 40), inv("lz4 output length"));
        let tail = [0x50, b'W', b'X', b'Y', b'Z', b'!'];
        let with_tail = |head: &[u8]| [head, &tail[..]].concat();
        assert_eq!(decode(&[0x40, b'a', b'b', b'c', b'd', 4], &[], 21), Err(WireError::Truncated { at: 5, need: 2 }));
        assert_eq!(decode(&with_tail(&[0x48, b'a', b'b', b'c', b'd', 0, 0]), &[], 21), inv("lz4 offset"));
        assert_eq!(decode(&with_tail(&[0x48, b'a', b'b', b'c', b'd', 5, 0]), &[], 21), inv("lz4 offset"), "before the output, no dictionary");
        assert_eq!(decode(&with_tail(&[0x48, b'a', b'b', b'c', b'd', 9, 0]), b"0123", 21), inv("lz4 offset"), "before the dictionary");
        assert_eq!(decode(&with_tail(&[0x48, b'a', b'b', b'c', b'd', 5, 0]), b"0", 21).unwrap(), b"abcd0abcd0abcd0aWXYZ!");
        // a match ending within the last five bytes, and one starting within the last twelve
        assert_eq!(decode(&[0x49, b'a', b'b', b'c', b'd', 4, 0, 0x40, b'X', b'Y', b'Z', b'!'], &[], 21), inv("lz4 end of block"));
        assert_eq!(decode(&[0x90, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', b'i', 4, 0, 0x50, b'v', b'w', b'x', b'y', b'z'], &[], 18),
            inv("lz4 end of block"));
        assert_eq!(decode(&[0x40, b'a', b'b', b'c', b'd', 4, 0], &[], 8), inv("lz4 end of block"), "a block ending in a match");
    }

    #[test]
    fn lz4_round_trips_with_and_without_a_dictionary() {
        const PHRASE: &[u8] = b"the pool stores one copy of every compiled function across every app; ";
        let text = PHRASE.repeat(40);
        let mut mixed = noise(3_000, 7);
        mixed.extend_from_slice(&[0u8; 5_000]);
        mixed.extend_from_slice(&text);
        mixed.extend(noise(200, 9));
        let inputs: [&[u8]; 9] = [b"", b"x", b"twelve bytes", b"thirteen byte", &[7u8; 13], &[0u8; 100_000], &text, &noise(5_000, 3), &mixed];
        let big_dict = noise(70_000, 5);
        for src in inputs {
            for dict in [&b""[..], &text[..500], &big_dict[..]] {
                let block = encode(src, dict);
                assert_eq!(decode(&block, dict, src.len()).unwrap(), src, "len {} dict {}", src.len(), dict.len());
                assert_eq!(encode(src, dict), block, "deterministic");
                if dict.is_empty() {
                    let mut generic = Vec::new();
                    let scan = if src.len() > LZ4_SMALL { lz4_scan::<LZ4_PREFIX, true, LZ4_HASH_BITS, { 1 << LZ4_HASH_BITS }> }
                        else { lz4_scan::<LZ4_PREFIX, true, LZ4_SMALL_HASH_BITS, { 1 << LZ4_SMALL_HASH_BITS }> };
                    let tail = scan(src, dict, |from, to, off, len| {
                        lz4_sequence(&mut generic, &src[from..to], Some((off, len)))
                    }).unwrap();
                    lz4_sequence(&mut generic, &src[tail..], None).unwrap();
                    assert_eq!(block, generic, "independent and dictionary scanners must agree");
                }
            }
        }
        assert!(encode(&[0u8; 100_000], &[]).len() < 500);
        assert!(encode(&noise(5_000, 3), &[]).len() > 5_000, "noise does not shrink");
        // a dictionary holding the content: the block shrinks, and needs it
        let record = &text[..400];
        let (with, without) = (encode(record, &text[..PHRASE.len() * 10]), encode(record, &[]));
        assert!(with.len() * 4 < without.len(), "{} vs {}", with.len(), without.len());
        assert_eq!(decode(&with, &[], record.len()), Err(WireError::Invalid { field: "lz4 offset" }));
        let mut room = [0u8; 10];
        assert!(matches!(lz4_encode(&noise(100, 1), &[], &mut crate::codec::SliceWriter::new(&mut room)), Err(WireError::NoRoom { .. })));
    }

    #[test]
    fn lz4_optimal_blocks_round_trip_and_never_outgrow_greedy() {
        let mut next = rng(0x51ab_0c1e_77d3_9f05);
        // Records of a few shapes with counters and noise between repeats, as a pack's are.
        let mut records = |n: usize| {
            let mut out = Vec::new();
            while out.len() < n {
                let (r, at) = (next(), out.len());
                match r % 5 {
                    0 => out.extend_from_slice(b"library/core/src/ptr/mod.rs::drop_in_place"),
                    1 => out.extend((0..r >> 8 & 31).map(|k| (r >> (k % 8)) as u8)),
                    2 => out.extend_from_slice(&(at as u32).to_le_bytes()),
                    3 => out.resize(at + (r >> 8) as usize % 600, (r >> 20) as u8 & 3),
                    _ => {
                        let from = (r >> 8) as usize % (at + 1);
                        out.extend_from_within(from..at.min(from + (r >> 40) as usize % 400));
                    }
                }
            }
            out.truncate(n);
            out
        };
        let mut inputs = Vec::new();
        for n in (0..=40).chain([269, 270, 271, 272, 273, 274, 525, 4096, 65_535, 65_536, 65_537]) {
            inputs.push(records(n));
            inputs.push(alloc::vec![0; n]);
            inputs.push(noise(n, n as u64 + 1));
            inputs.push((0..n).map(|i| (i % 3) as u8).collect());
        }
        // Literal runs and matches on both sides of every length byte.
        for n in [14, 15, 16, 269, 270, 271, 524, 525, 526] {
            let mut src = noise(n, 77);
            src.extend_from_within(..n.min(20));
            src.extend(noise(n, 78));
            src.extend_from_within(..n);
            src.extend_from_slice(b"tail!");
            inputs.push(src);
        }
        inputs.push(records(200_000));
        let dict = records(3_000);
        let mut encoder = Lz4Optimal::default();
        let (mut small, mut large) = (0, 0);
        for src in &inputs {
            for dict in [&[][..], &dict] {
                let mut block = Vec::new();
                assert_eq!(encoder.encode(src, dict, &mut block), Ok(block.len() as u64));
                assert_eq!(block.len(), encoder.cost[0] as usize, "the parse counts the bytes it writes");
                assert!(decode(&block, dict, src.len()).unwrap() == *src, "len {} dict {}", src.len(), dict.len());
                let greedy = encode(src, dict);
                assert!(block.len() <= greedy.len(), "len {} dict {}: {} > {}", src.len(), dict.len(), block.len(), greedy.len());
                small += block.len();
                large += greedy.len();
                let mut fresh = Vec::new();
                Lz4Optimal::default().encode(src, dict, &mut fresh).unwrap();
                assert!(fresh == block, "an earlier block changed this one");
            }
        }
        assert!(small < large);
    }

    #[test]
    fn lz4_corruption_never_panics() {
        let dict = b"shared dictionary bytes: core::ptr::drop_in_place alloc::vec::Vec".repeat(3);
        let src = [&dict[10..90], &noise(300, 11)[..], &[1u8; 200][..], &dict[..]].concat();
        let block = encode(&src, &dict);
        let mut next = rng(0x9e37_79b9_7f4a_7c15);
        for i in 0..block.len() {
            for bit in 0..8 {
                let mut m = block.clone();
                m[i] ^= 1 << bit;
                let _ = decode(&m, &dict, src.len());
            }
        }
        for _ in 0..2_000 {
            let mut m = block.clone();
            for _ in 0..1 + next() % 4 {
                let at = next() as usize % m.len();
                m[at] = next() as u8;
            }
            let cut = next() as usize % (m.len() + 1);
            let n = (src.len() as i64 + (next() % 9) as i64 - 4).max(0) as usize;
            let _ = decode(&m[..cut], &dict[..next() as usize % (dict.len() + 1)], n);
        }
    }

    /// The format's rules a byte at a time, refusing in [`lz4_decode`]'s order.
    fn reference(src: &[u8], dict: &[u8], n: usize) -> Result<Vec<u8>, WireError> {
        let inv = |field| Err(WireError::Invalid { field });
        let mut out = dict.to_vec();
        let mut ip = 0;
        loop {
            let token = *src.get(ip).ok_or(WireError::Truncated { at: ip, need: 1 })?;
            ip += 1;
            let room = n - (out.len() - dict.len());
            let mut lit = (token >> 4) as usize;
            if lit == 15 { lit = lz4_length(src, &mut ip, lit, room)?; }
            if lit > src.len() - ip { return Err(WireError::Truncated { at: ip, need: lit }); }
            if lit > room { return inv("lz4 output length"); }
            for _ in 0..lit { out.push(src[ip]); ip += 1; }
            let room = room - lit;
            if ip == src.len() {
                if token & 15 != 0 { return inv("lz4 end of block"); }
                return if room == 0 { Ok(out.split_off(dict.len())) } else { inv("lz4 output length") };
            }
            if src.len() - ip < 2 { return Err(WireError::Truncated { at: ip, need: 2 }); }
            let off = u16::from_le_bytes([src[ip], src[ip + 1]]) as usize;
            ip += 2;
            if off == 0 { return inv("lz4 offset"); }
            let mut len = (token & 15) as usize + 4;
            if len == 19 { len = lz4_length(src, &mut ip, len, room)?; }
            if room < 12 || len + 5 > room { return inv("lz4 end of block"); }
            if off > out.len() { return inv("lz4 offset"); }
            for _ in 0..len { out.push(out[out.len() - off]); }
        }
    }

    #[test]
    fn lz4_decoder_agrees_with_the_format_on_any_input() {
        let mut next = rng(0x3c6e_f372_fe94_f82b);
        let dict = noise(40, 21);
        let (mut accepted, mut refused) = (0, 0);
        let mut check = |block: &[u8], dict: &[u8], n: usize| {
            let (got, want) = (decode(block, dict, n), reference(block, dict, n));
            if want.is_ok() { accepted += 1 } else { refused += 1 }
            assert!(got == want, "{} bytes to {n}: {:?} {:?}", block.len(), got.err(), want.err());
        };
        for case in 0..3_000 {
            // Sequences no encoder of ours would choose: any offset, and lengths on both sides
            // of every fixed-size copy and length byte.
            let dict = if case % 3 == 0 { &dict[..] } else { &[] };
            let (mut block, mut n) = (Vec::new(), 0);
            for _ in 0..next() % 12 {
                let r = next();
                let lit = match r % 16 { 0 => 255 + (r >> 8) as usize % 32, 1..4 => 12 + (r >> 8) as usize % 8, _ => (r >> 8) as usize % 15 };
                let lit = if n + lit + dict.len() == 0 { 1 } else { lit };
                let reach = n + lit + dict.len();
                let near = [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33][(r >> 16) as usize % 14];
                let off = if r >> 24 & 3 == 0 { 1 + (r >> 32) as usize % reach } else { near.min(reach) };
                let len = match r >> 28 & 15 { 0 => 265 + (r >> 40) as usize % 20, 1 => 4 + (r >> 40) as usize % 1500, _ => 4 + (r >> 40) as usize % 36 };
                lz4_sequence(&mut block, &noise(lit, r | 1), Some((off, len))).unwrap();
                n += lit + len;
            }
            // From the shortest tail the format allows to one that leaves room for every fixed copy.
            let tail = 5 + case % 40;
            lz4_sequence(&mut block, &noise(tail, next() | 1), None).unwrap();
            n += tail;
            check(&block, dict, n);
            for n in [n - 1, n + 1, n + 40] { check(&block, dict, n); }
            check(&block[..next() as usize % block.len()], dict, n);
            for _ in 0..4 {
                let (i, r) = (next() as usize % block.len(), next());
                let old = core::mem::replace(&mut block[i], [0, 255, r as u8][(r >> 8) as usize % 3]);
                check(&block, dict, n);
                block[i] = old;
            }
            check(&noise(next() as usize % 64, next() | 1), dict, next() as usize % 200);
        }
        assert!(accepted > 3_000 && refused > 10_000, "{accepted} {refused}");
    }

    #[test]
    fn lz4_encoder_writes_the_format_at_every_length_and_period() {
        let check = |src: &[u8], dict: &[u8]| {
            assert!(reference(&encode(src, dict), dict, src.len()).unwrap() == src, "len {} dict {}", src.len(), dict.len());
            let mut table = Vec::new();
            lz4_encode_table(src, &mut table).unwrap();
            assert!(reference(&table, &[], src.len()).unwrap() == src, "table of len {}", src.len());
        };
        let text = noise(LZ4_SMALL + 80, 31);
        for n in (0..=80).chain([269, 270, 271, 273, 274, 275, 529, LZ4_SMALL - 1, LZ4_SMALL, LZ4_SMALL + 1]) {
            for period in [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33, 1021] {
                let src: Vec<u8> = text[..period].iter().copied().cycle().take(n).collect();
                check(&src, &[]);
                for dict in [1, 7, 8, 9, 70] { check(&src, &text[..dict]); }
            }
        }
        for gap in [65_534, 65_535, 65_536, 131_072] {
            // The farthest offset there is, and past it.
            let mut src = noise(gap, 17);
            src.extend_from_within(..64);
            src.extend_from_slice(b"tail!");
            check(&src, &[]);
        }
        // After a long miss the two probes are far apart: a short match at the first ends before
        // the second, which later positions must not take for one behind them.
        for at in 200..330 {
            let mut src = noise(600, at as u64);
            src.copy_within(0..6, at);
            src.copy_within(at + 4..at + 12, at + 6);
            check(&src, &[]);
        }
    }

    // ------------------------------------------------------------ frame and table entries

    fn frame(encoding: SectionEncoding, stored_len: u64, raw_len: u64) -> FrameDirEntry {
        FrameDirEntry { frame_id: 0, encoding, stored_off: 400, stored_len, raw_len, sha256: Digest32([9; 32]), dict_id: None }
    }

    #[test]
    fn frame_entry_golden_bytes_and_rules() {
        let f = FrameDirEntry { dict_id: Some(FileId16([0xa1; 16])), ..frame(SectionEncoding::Lz4Block, 0x100, 0x400) };
        let mut b = Vec::new();
        f.encode(&mut b).unwrap();
        let mut want = Vec::new();
        want.extend_from_slice(&0u64.to_le_bytes());
        want.extend_from_slice(&[1, 0, 0, 0]);
        want.extend_from_slice(&400u64.to_le_bytes());
        want.extend_from_slice(&0x100u64.to_le_bytes());
        want.extend_from_slice(&0x400u64.to_le_bytes());
        want.extend_from_slice(&[9; 32]);
        want.extend_from_slice(&[0xa1; 16]);
        assert_eq!(b, want);
        assert_eq!(b.len(), FrameDirEntry::LEN);
        assert_eq!(FrameDirEntry::decode(&mut WireReader::new(&b)), Ok(f));
        b[10] = 1;
        assert_eq!(FrameDirEntry::decode(&mut WireReader::new(&b)), Err(WireError::Reserved { field: "frame flags" }));
        b[10] = 0;
        b[8] = 2;
        assert_eq!(FrameDirEntry::decode(&mut WireReader::new(&b)), Err(WireError::UnknownTag { field: "section encoding", tag: 2 }));

        let inv = |field| Err(WireError::Invalid { field });
        assert_eq!(frame(SectionEncoding::Raw, 0, 0).validate(), inv("frame raw length"));
        assert_eq!(frame(SectionEncoding::Raw, MAX_FRAME_RAW_LEN + 1, MAX_FRAME_RAW_LEN + 1).validate(), inv("frame raw length"));
        assert_eq!(frame(SectionEncoding::Raw, MAX_FRAME_RAW_LEN, MAX_FRAME_RAW_LEN).validate(), Ok(()));
        assert_eq!(frame(SectionEncoding::Raw, 9, 10).validate(), inv("raw frame length"));
        assert_eq!(FrameDirEntry { dict_id: Some(FileId16([1; 16])), ..frame(SectionEncoding::Raw, 10, 10) }.validate(), inv("raw frame dictionary"));
        assert_eq!(frame(SectionEncoding::Lz4Block, 0, 10).validate(), inv("lz4 frame length"));
        assert_eq!(frame(SectionEncoding::Lz4Block, 10, 10).validate(), inv("lz4 frame length"), "a block that does not shrink is stored raw");
        // impossible decoded sizes: more than 255 bytes out per byte in
        assert_eq!(frame(SectionEncoding::Lz4Block, 4, 4 * 255).validate(), Ok(()));
        assert_eq!(frame(SectionEncoding::Lz4Block, 4, 4 * 255 + 1).validate(), inv("impossible lz4 raw length"));
        assert_eq!(frame(SectionEncoding::Lz4Block, 1, MAX_FRAME_RAW_LEN).validate(), inv("impossible lz4 raw length"));
        assert_eq!(FrameDirEntry { stored_off: u64::MAX, ..frame(SectionEncoding::Raw, 10, 10) }.validate(), Err(WireError::Overflow { field: "frame range" }));

        let e = DictEntry { dict_id: FileId16([3; 16]), offset: 7, len: 9, sha256: Digest32([4; 32]) };
        let mut b = Vec::new();
        e.encode(&mut b).unwrap();
        assert_eq!(b.len(), DictEntry::LEN);
        assert_eq!(DictEntry::decode(&mut WireReader::new(&b)), Ok(e));
        let r = RecordEntry { id: d(5), kind: RecordKind::Data, stream_off: 11, len: 90 };
        let mut b = Vec::new();
        r.encode(&mut b).unwrap();
        assert_eq!(b.len(), RecordEntry::LEN);
        assert_eq!(RecordEntry::decode(&mut WireReader::new(&b)), Ok(r));
        b[32] = 3;
        assert_eq!(RecordEntry::decode(&mut WireReader::new(&b)), Err(WireError::UnknownTag { field: "record kind", tag: 3 }));
    }

    // ------------------------------------------------------------ packs

    const DICT_A: FileId16 = FileId16([0xa1; 16]);
    const DICT_B: FileId16 = FileId16([0xb2; 16]);

    struct Sample {
        fn_bytes: Vec<u8>,
        ro_bytes: Vec<u8>,
        dict_a: Vec<u8>,
        noise: Vec<u8>,
    }

    impl Sample {
        fn new() -> Sample {
            let mut fn_bytes = Vec::new();
            sealed(a64_record()).encode(&mut fn_bytes).unwrap();
            let mut ro_bytes = Vec::new();
            ro_record().encode(&mut ro_bytes).unwrap();
            Sample { dict_a: fn_bytes.clone(), fn_bytes, ro_bytes, noise: noise(600, 21) }
        }

        fn records(&self) -> [Record<'_>; 4] {
            let f = FnRecord::decode(&self.fn_bytes).unwrap();
            let f2 = sealed(FnRecord { fn_code_key: d(0xf2), frame_size: 64, ..f });
            let ro = DataRecord::decode(&self.ro_bytes).unwrap();
            let blob = DataRecord { data_id: d(0xd2), kind: DataKind::Data, align: 8, size: self.noise.len() as u64, init: &self.noise,
                syms: Table::default(), relocs: Table::default(), ..ro };
            [Record::Fn(f), Record::Data(ro), Record::Fn(f2), Record::Data(blob)]
        }

        /// Two dictionaries, three runs of frames (dictionary A, B, none), frames of at most
        /// `frame_max` bytes.
        fn pack(&self, frame_max: u64) -> Vec<u8> {
            let [f, ro, f2, blob] = self.records();
            let mut b = PackBuilder::new(frame_max).unwrap();
            b.add_dict(DictRef { dict_id: DICT_B, bytes: b"GREETINGhello" }).unwrap();
            b.add_dict(DictRef { dict_id: DICT_A, bytes: &self.dict_a }).unwrap();
            b.cut(Some(DICT_A)).unwrap();
            b.push(&f).unwrap();
            b.push(&f2).unwrap();
            b.cut(Some(DICT_B)).unwrap();
            b.push(&ro).unwrap();
            b.cut(None).unwrap();
            b.push(&blob).unwrap();
            b.finish(&test_digest).unwrap()
        }
    }

    /// Reads `entry`'s record the way a range reader does: its spans, each frame decoded alone.
    fn read_record(file: &[u8], tables: &PackTables<'_>, entry: &RecordEntry) -> Vec<u8> {
        let mut out = Vec::new();
        for loc in tables.locate(FileId16([0x77; 16]), entry.stream_off, entry.len).unwrap() {
            let f = tables.check_locator(&loc).unwrap();
            let mut raw = alloc::vec![0u8; f.raw_len as usize];
            tables.decode_frame(f.frame_id, &file[f.stored_off as usize..f.stored_end().unwrap() as usize], &test_digest, &mut raw).unwrap();
            out.extend_from_slice(&raw[loc.raw_offset as usize..(loc.raw_offset + loc.raw_len) as usize]);
        }
        out
    }

    #[test]
    fn mapped_directory_authenticates_the_borrowed_tables() {
        struct File(Vec<u8>);
        impl AsRef<[u8]> for File { fn as_ref(&self) -> &[u8] { &self.0 } }
        impl crate::MappedBytes for File {}

        let mut bytes = Sample::new().pack(97);
        let (layout, _) = check_pack(&bytes, &test_digest).unwrap();
        let file = Arc::new(File(bytes.clone()));
        let dir = PackDirectory::mapped(&layout, file.clone(), &test_digest).unwrap();
        let (start, end) = layout.tables_range();
        assert_eq!(dir.tables().frames.as_ptr(), file.0[start as usize..].as_ptr());
        let tables = dir.tables();
        for (i, row) in tables.records().enumerate() {
            let first = tables.locate(FileId16([1; 16]), row.stream_off, row.len).unwrap().next().unwrap();
            let whole = FrameLocator { raw_len: row.len, ..first };
            let parts = dir.record_spans(row.id, row.kind, &whole).unwrap();
            let ordered = dir.record_spans_at(i as u64, row.id, row.kind, &whole).unwrap();
            assert!(ordered.eq(parts.clone()));
            assert!(parts.clone().eq(tables.locate(whole.pack_id, row.stream_off, row.len).unwrap()));
            let invalid = FrameLocator { frame_id: tables.frame_count(), ..whole };
            assert!(dir.record_spans_at(i as u64, row.id, row.kind, &invalid).is_err());
            assert!(dir.record_spans_at(i as u64 + 1, row.id, row.kind, &whole).is_err());
            let short = FrameLocator { raw_len: row.len - 1, ..whole };
            assert!(dir.record_spans_at(i as u64, row.id, row.kind, &short).is_err());
            // A function of any identity can name a function record by its exact place, nothing else.
            let other = Digest32([0xee; 32]);
            for id in [row.id, other] {
                let shared = dir.function_spans(id, &whole);
                if row.kind == RecordKind::Fn { assert!(shared.unwrap().eq(parts.clone())); } else { assert!(shared.is_err()); }
                assert!(dir.function_spans(id, &short).is_err() && dir.function_spans(id, &invalid).is_err());
                assert!(dir.function_spans(id, &FrameLocator { raw_offset: whole.raw_offset + 1, ..whole }).is_err());
            }
            assert_eq!(parts.map(|l| l.raw_len).sum::<u64>(), row.len);
        }
        bytes[end as usize - 1] ^= 1;
        assert!(PackDirectory::mapped(&layout, Arc::new(File(bytes.clone())), &test_digest).is_err());
        bytes.truncate(start as usize);
        assert!(PackDirectory::mapped(&layout, Arc::new(File(bytes)), &test_digest).is_err());
    }

    #[test]
    fn pack_round_trip_with_dictionaries_and_spanning_records() {
        let s = Sample::new();
        let records = s.records();
        for frame_max in [MAX_FRAME_RAW_LEN, 256, 97] {
            let file = s.pack(frame_max);
            assert_eq!(s.pack(frame_max), file, "deterministic");
            let (layout, tables) = check_pack(&file, &test_digest).unwrap();
            assert_eq!(layout.header().file_len, file.len() as u64);
            assert_eq!((tables.record_count(), tables.dict_count()), (4, 2));
            assert_eq!(tables.dict(DICT_B).map(|d| d.bytes), Some(&b"GREETINGhello"[..]));
            assert_eq!(tables.dict(FileId16([0xc3; 16])), None);
            assert!(tables.frames().all(|f| f.raw_len <= frame_max));
            let encodings = tables.frames().map(|f| (f.encoding, f.dict_id)).collect::<Vec<_>>();
            assert!(encodings.contains(&(SectionEncoding::Lz4Block, Some(DICT_A))), "{encodings:?}");
            if frame_max < MAX_FRAME_RAW_LEN {
                assert!(encodings.contains(&(SectionEncoding::Raw, None)), "frames of the noise image are stored raw");
            }
            for r in &records {
                let e = tables.find(&r.id()).unwrap();
                assert_eq!(e.kind, r.kind());
                let bytes = read_record(&file, &tables, &e);
                assert_eq!(Record::decode(&bytes).as_ref(), Ok(r));
            }
            assert_eq!(tables.find(&d(0x99)), None);
            let [f, ro, f2, blob] = records;
            assert_eq!(tables.records().map(|e| e.id).collect::<Vec<_>>(), [f, f2, ro, blob].map(|r| r.id()), "stream order is push order");
            if frame_max == 97 {
                let spans = tables.locate(FileId16([1; 16]), 0, tables.record(0).unwrap().len).unwrap().count();
                assert!(spans > 2, "a record spanning {spans} frames");
            }
        }
        // the dictionary pays: the same records' frames are larger without it
        let with = s.pack(MAX_FRAME_RAW_LEN);
        let mut b = PackBuilder::new(MAX_FRAME_RAW_LEN).unwrap();
        for r in &records {
            b.push(r).unwrap();
        }
        let without = b.finish(&test_digest).unwrap();
        let frame_data = |file: &[u8]| check_pack(file, &test_digest).unwrap().0.row(PackSection::FrameData).stored_len;
        assert!(frame_data(&with) < frame_data(&without), "{} vs {}", frame_data(&with), frame_data(&without));
    }

    #[test]
    fn pack_golden_layout() {
        let s = Sample::new();
        let file = s.pack(MAX_FRAME_RAW_LEN);
        let u16_at = |at: usize| u16::from_le_bytes([file[at], file[at + 1]]);
        let u64_at = |at: usize| u64::from_le_bytes(file[at..at + 8].try_into().unwrap());
        assert_eq!(&file[..8], b"MKPPCK01");
        assert_eq!((u16_at(8), u16_at(10)), (2, 1));
        assert_eq!(&file[12..16], &[0; 4]);
        assert_eq!((u64_at(16), u64_at(24), u64_at(32)), (file.len() as u64, 40, 6));
        let mut end = 472;
        let mut frames = 0;
        for (i, want) in [(0, 1u16), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6)] {
            let row = 40 + 72 * i;
            assert_eq!((u16_at(row), u16_at(row + 2), &file[row + 4..row + 8]), (want, 0, &[0u8; 4][..]));
            assert_eq!(u64_at(row + 8), end, "section {want} follows the previous one");
            let (len, count) = (u64_at(row + 16), u64_at(row + 32));
            assert_eq!(u64_at(row + 24), len, "raw rows");
            match want {
                1 => {
                    frames = count;
                    assert_eq!(len, count * 84);
                }
                2 => assert_eq!((count, len), (2, 2 * 64 + 13 + s.dict_a.len() as u64)),
                3 => assert_eq!((count, len), (4, 4 * 50)),
                4 => assert_eq!((count, len), (4, 16)),
                5 => assert_eq!(count, frames),
                _ => assert_eq!((count, len), (0, 0), "no function here has a line table"),
            }
            assert_eq!(&file[row + 40..row + 72], &test_digest(&file[end as usize..(end + len) as usize]).0);
            end += len;
        }
        assert_eq!(end, file.len() as u64);
        // dictionaries ascend by id: B was added first, A sorts first
        let pool = 472 + frames as usize * 84;
        assert_eq!(&file[pool..pool + 16], &[0xa1; 16]);
        assert_eq!(&file[pool + 64..pool + 80], &[0xb2; 16]);
    }

    /// G0: a single-bit change anywhere in a pack is refused.
    #[test]
    fn pack_every_byte_corruption_is_refused() {
        let s = Sample::new();
        let file = s.pack(256);
        for i in 0..file.len() {
            let mut m = file.clone();
            m[i] ^= 1 << (i % 8);
            assert!(check_pack(&m, &test_digest).is_err(), "byte {i}");
        }
        for len in 0..file.len() {
            assert!(check_pack(&file[..len], &test_digest).is_err(), "prefix {len}");
        }
        let mut long = file.clone();
        long.push(0);
        assert_eq!(check_pack(&long, &test_digest).err(), Some(WireError::Invalid { field: "file length" }));
    }

    /// Recomputes every section row's digest, so a test reaches the checks behind them.
    fn reseal(file: &mut [u8]) {
        for i in 0..6 {
            let row = 40 + 72 * i;
            let off = u64::from_le_bytes(file[row + 8..row + 16].try_into().unwrap()) as usize;
            let len = u64::from_le_bytes(file[row + 16..row + 24].try_into().unwrap()) as usize;
            let digest = test_digest(&file[off..off + len]);
            file[row + 40..row + 72].copy_from_slice(&digest.0);
        }
    }

    fn row_offset(file: &[u8], section: PackSection) -> usize {
        let row = 40 + 72 * (section as usize - 1);
        u64::from_le_bytes(file[row + 8..row + 16].try_into().unwrap()) as usize
    }

    /// The pack with its `section`'s bytes at `at` (relative to the section) replaced, resealed.
    fn patched(file: &[u8], section: PackSection, at: usize, bytes: &[u8]) -> Result<(), WireError> {
        let mut m = file.to_vec();
        let at = row_offset(file, section) + at;
        m[at..at + bytes.len()].copy_from_slice(bytes);
        reseal(&mut m);
        check_pack(&m, &test_digest).map(|_| ())
    }

    /// Replaces the little-endian u64 at `at` with `f` of it.
    fn edit_u64(m: &mut [u8], at: usize, f: impl Fn(u64) -> u64) {
        let v = u64::from_le_bytes(m[at..at + 8].try_into().unwrap());
        m[at..at + 8].copy_from_slice(&f(v).to_le_bytes());
    }

    #[test]
    fn pack_head_rules() {
        let s = Sample::new();
        let file = s.pack(MAX_FRAME_RAW_LEN);
        let head = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut m = file.clone();
            f(&mut m);
            PackLayout::parse(&m[..472], m.len() as u64).map(|_| ())
        };
        let inv = |field| Err(WireError::Invalid { field });
        assert_eq!(head(&|_| {}), Ok(()));
        assert_eq!(head(&|m| m[..8].copy_from_slice(b"MKPIDX01")), Err(WireError::BadMagic { found: *b"MKPIDX01" }));
        assert_eq!(head(&|m| m[8] = 1), Err(WireError::BadVersion { found: 1 }));
        assert_eq!(head(&|m| m[10] = 2), Err(WireError::UnknownTag { field: "pack kind", tag: 2 }));
        assert_eq!(head(&|m| m[12] = 1), Err(WireError::Reserved { field: "file flags" }));
        assert_eq!(head(&|m| m[32] = 4), inv("pack directory"));
        assert_eq!(head(&|m| m[24] = 41), inv("pack directory"));
        assert_eq!(head(&|m| m[16] ^= 1), inv("file length"));
        assert_eq!(head(&|m| m[40 + 72] = 9), Err(WireError::UnknownTag { field: "pack section", tag: 9 }));
        assert_eq!(head(&|m| m[40 + 72] = 3), inv("pack section order"));
        assert_eq!(head(&|m| m[40 + 72 + 2] = 1), inv("pack section encoding"));
        assert_eq!(head(&|m| m[40 + 72 + 2] = 7), Err(WireError::UnknownTag { field: "section encoding", tag: 7 }));
        assert_eq!(head(&|m| m[40 + 72 + 4] = 1), Err(WireError::Reserved { field: "section flags" }));
        assert_eq!(head(&|m| m[40 + 72 * 4 + 24] ^= 1), inv("raw section length"));
        // counts that disagree with their sections
        assert_eq!(head(&|m| edit_u64(m, 40 + 32, |c| c + 1)), inv("frame table length"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 2 + 32, |c| c - 1)), inv("record table length"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 3 + 32, |c| c + 1)), inv("record id table length"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 + 32, |c| c + 20)), inv("dictionary table length"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 4 + 32, |c| c + 1)), inv("frame count"));
        // a section that leaves a gap, starts inside the previous one, or leaves the file's end
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 2 + 8, |o| o + 1)), inv("pack section placement"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 4 + 8, |o| o - 1)), Err(WireError::Overlap { first: 3, second: 4 }));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 4 + 8, |o| o + 1)), Err(WireError::OutOfBounds { field: "section range" }));
        let shorter = |m: &mut Vec<u8>| {
            edit_u64(m, 40 + 72 * 4 + 16, |l| l - 1);
            edit_u64(m, 40 + 72 * 4 + 24, |l| l - 1);
            edit_u64(m, 40 + 72 * 5 + 8, |o| o - 1);
        };
        assert_eq!(head(&shorter), inv("pack length"));
        assert_eq!(head(&|m| edit_u64(m, 40 + 72 * 5 + 32, |c| c + 1)), inv("line table count"));
        assert_eq!(PackLayout::parse(&file[..471], file.len() as u64).err(), Some(WireError::Truncated { at: 40, need: 432 }));
        assert_eq!(PackLayout::parse(&file[..473], file.len() as u64).err(), Some(WireError::Trailing { at: 472, left: 1 }));
        assert_eq!(check_pack(&file[..39], &test_digest).err(), Some(WireError::Truncated { at: 0, need: 472 }));
    }

    #[test]
    fn pack_table_rules() {
        let s = Sample::new();
        let file = s.pack(256);
        let (_, tables) = check_pack(&file, &test_digest).unwrap();
        let n_frames = tables.frame_count() as usize;
        let inv = |field| Err(WireError::Invalid { field });
        let ft = PackSection::FrameTable;
        let frame_at = |i: usize, field: usize| i * FrameDirEntry::LEN + field;
        // frames: dense ids, tiled placement, real dictionaries, possible sizes
        assert_eq!(patched(&file, ft, frame_at(1, 0), &5u64.to_le_bytes()), inv("frame id"));
        let second = u64::from_le_bytes(file[row_offset(&file, ft) + frame_at(1, 12)..][..8].try_into().unwrap());
        assert_eq!(patched(&file, ft, frame_at(1, 12), &(second - 1).to_le_bytes()), Err(WireError::Overlap { first: 0, second: 1 }));
        assert_eq!(patched(&file, ft, frame_at(1, 12), &(second + 1).to_le_bytes()), inv("frame gap"));
        assert_eq!(patched(&file, ft, frame_at(0, 12), &471u64.to_le_bytes()), Err(WireError::OutOfBounds { field: "frame placement" }));
        let lz4 = tables.frames().find(|f| f.encoding == SectionEncoding::Lz4Block && f.dict_id.is_some()).unwrap().frame_id as usize;
        assert_eq!(patched(&file, ft, frame_at(lz4, 68), &[0xc3; 16]), inv("frame dictionary"));
        assert_eq!(patched(&file, ft, frame_at(lz4, 8), &0u16.to_le_bytes()), inv("raw frame length"));
        assert_eq!(patched(&file, ft, frame_at(lz4, 10), &1u16.to_le_bytes()), Err(WireError::Reserved { field: "frame flags" }));
        let stored = tables.frame(lz4 as u64).unwrap().stored_len;
        assert_eq!(patched(&file, ft, frame_at(lz4, 28), &(stored * 255 + 1).to_le_bytes()), inv("impossible lz4 raw length"));
        assert_eq!(patched(&file, ft, frame_at(lz4, 28), &(MAX_FRAME_RAW_LEN + 1).to_le_bytes()), inv("frame raw length"));
        let raw = tables.frame(lz4 as u64).unwrap().raw_len;
        assert_eq!(patched(&file, ft, frame_at(lz4, 28), &(raw + 1).to_le_bytes()), inv("record stream length"),
            "a frame claiming one more byte: the records no longer tile the stream");
        assert_eq!(patched(&file, ft, frame_at(lz4, 28), &(raw - 1).to_le_bytes()), Err(WireError::OutOfBounds { field: "record span" }));
        // the frame data: a frame's digest, and its bytes
        assert_eq!(patched(&file, ft, frame_at(n_frames - 1, 36), &[0; 4]), inv("frame digest"));
        let data = row_offset(&file, PackSection::FrameData);
        let mut m = file.clone();
        m[data] ^= 1;
        reseal(&mut m);
        assert_eq!(check_pack(&m, &test_digest).err(), Some(WireError::Invalid { field: "frame digest" }));

        // dictionaries: ids ascending and nonzero, lengths, placement, digests
        let dp = PackSection::DictPool;
        assert_eq!(patched(&file, dp, 0, &[0; 16]), inv("dictionary id"));
        assert_eq!(patched(&file, dp, 0, &[0xb2; 16]), inv("duplicate dictionary"));
        assert_eq!(patched(&file, dp, 0, &[0xc3; 16]), inv("dictionary order"));
        assert_eq!(patched(&file, dp, 24, &0u64.to_le_bytes()), inv("dictionary length"));
        assert_eq!(patched(&file, dp, 16, &1u64.to_le_bytes()), inv("dictionary placement"));
        assert_eq!(patched(&file, dp, 64 + 32, &[0; 4]), inv("dictionary digest"));
        assert_eq!(patched(&file, dp, 128, &[0x55]), inv("dictionary digest"));

        // records: ids, kinds, tiling, lengths
        let rc = PackSection::Records;
        assert_eq!(patched(&file, rc, 50, &[0; 32]), inv("record id"));
        assert_eq!(patched(&file, rc, 32, &9u16.to_le_bytes()), Err(WireError::UnknownTag { field: "record kind", tag: 9 }));
        assert_eq!(patched(&file, rc, 32, &2u16.to_le_bytes()), inv("record kind mismatch"));
        assert_eq!(patched(&file, rc, 50 + 42, &10u64.to_le_bytes()), inv("record length"));
        let first_len = tables.record(0).unwrap().len;
        assert_eq!(patched(&file, rc, 50 + 34, &(first_len - 1).to_le_bytes()), Err(WireError::Overlap { first: 0, second: 1 }));
        assert_eq!(patched(&file, rc, 50 + 34, &(first_len + 1).to_le_bytes()), inv("record gap"));
        // duplicate ids: the record after the first in id order renamed as the first
        let ri = PackSection::RecordIds;
        let ids: Vec<Digest32> = tables.records().map(|e| e.id).collect();
        let order: Vec<usize> = file[row_offset(&file, ri)..][..16].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap()) as usize).collect();
        assert_eq!(patched(&file, rc, order[1] * 50, &ids[order[0]].0), inv("duplicate record id"));
        // two catalog entries trading ids (and places in the id order): each names the other's bytes
        let mut m = file.clone();
        let at = row_offset(&file, rc);
        m[at..at + 32].copy_from_slice(&ids[2].0);
        m[at + 100..at + 132].copy_from_slice(&ids[0].0);
        let swapped: Vec<u8> = order.iter().flat_map(|&i| ([2, 1, 0, 3][i] as u32).to_le_bytes()).collect();
        let at = row_offset(&file, ri);
        m[at..at + 16].copy_from_slice(&swapped);
        reseal(&mut m);
        assert_eq!(check_pack(&m, &test_digest).err(), Some(WireError::Invalid { field: "record id mismatch" }));
        // the id order: an index past the records, and an order that is not ascending
        assert_eq!(patched(&file, ri, 4, &4u32.to_le_bytes()), Err(WireError::OutOfBounds { field: "record id index" }));
        let first = u32::from_le_bytes(file[row_offset(&file, ri)..][..4].try_into().unwrap());
        let second = u32::from_le_bytes(file[row_offset(&file, ri) + 4..][..4].try_into().unwrap());
        assert_eq!(patched(&file, ri, 0, &[second.to_le_bytes(), first.to_le_bytes()].concat()), inv("record id order"));
        assert_eq!(patched(&file, ri, 4, &first.to_le_bytes()), inv("duplicate record id"));
    }

    #[test]
    fn locators_and_frame_decodes_are_checked() {
        let s = Sample::new();
        let file = s.pack(97);
        let (_, tables) = check_pack(&file, &test_digest).unwrap();
        let pack = FileId16([1; 16]);
        let raw = tables.raw_len();
        assert_eq!(tables.locate(FileId16::ZERO, 0, 1).err(), Some(WireError::Invalid { field: "locator pack" }));
        assert_eq!(tables.locate(pack, 0, 0).err(), Some(WireError::Invalid { field: "empty span" }));
        assert_eq!(tables.locate(pack, raw, 1).err(), Some(WireError::OutOfBounds { field: "stream span" }));
        assert_eq!(tables.locate(pack, u64::MAX, 2).err(), Some(WireError::Overflow { field: "stream span" }));
        // the whole stream: one locator per frame, each the whole frame
        let all: Vec<FrameLocator> = tables.locate(pack, 0, raw).unwrap().collect();
        assert_eq!(all.len() as u64, tables.frame_count());
        assert!(all.iter().zip(tables.frames()).all(|(l, f)| l.frame_id == f.frame_id && l.raw_offset == 0 && l.raw_len == f.raw_len));
        // a span across a frame boundary
        let parts: Vec<FrameLocator> = tables.locate(pack, 90, 20).unwrap().collect();
        assert_eq!(parts, [FrameLocator { pack_id: pack, frame_id: 0, raw_offset: 90, raw_len: 7 }, FrameLocator { pack_id: pack, frame_id: 1, raw_offset: 0, raw_len: 13 }]);
        assert_eq!(tables.check_locator(&parts[1]).map(|f| f.frame_id), Ok(1));
        assert_eq!(tables.check_locator(&FrameLocator { raw_len: 98, ..parts[1] }).err(), Some(WireError::OutOfBounds { field: "locator span" }));
        assert_eq!(tables.check_locator(&FrameLocator { pack_id: FileId16::ZERO, ..parts[1] }).err(), Some(WireError::Invalid { field: "locator pack" }));
        assert_eq!(tables.check_locator(&FrameLocator { frame_id: 999, ..parts[1] }).err(), Some(WireError::OutOfBounds { field: "locator frame" }));
        // decode: lengths and digest before any byte is decoded
        let f = tables.frame(0).unwrap();
        let stored = &file[f.stored_off as usize..f.stored_end().unwrap() as usize];
        let mut out = alloc::vec![0u8; f.raw_len as usize];
        assert_eq!(tables.decode_frame(0, stored, &test_digest, &mut out), Ok(()));
        assert_eq!(tables.decode_frame(0, &stored[1..], &test_digest, &mut out), Err(WireError::Invalid { field: "frame stored length" }));
        assert_eq!(tables.decode_frame(0, stored, &test_digest, &mut out[1..]), Err(WireError::Invalid { field: "frame output length" }));
        assert_eq!(tables.decode_frame(999, stored, &test_digest, &mut out), Err(WireError::OutOfBounds { field: "frame id" }));
        let mut bad = stored.to_vec();
        bad[0] ^= 4;
        assert_eq!(tables.decode_frame(0, &bad, &test_digest, &mut out), Err(WireError::Invalid { field: "frame digest" }));
    }

    #[test]
    fn builder_refuses_what_a_pack_cannot_hold() {
        let inv = |field| Err(WireError::Invalid { field });
        assert_eq!(PackBuilder::new(0).err(), Some(WireError::Invalid { field: "frame size" }));
        assert_eq!(PackBuilder::new(MAX_FRAME_RAW_LEN + 1).err(), Some(WireError::Invalid { field: "frame size" }));
        let mut b = PackBuilder::new(1024).unwrap();
        assert_eq!(b.add_dict(DictRef { dict_id: FileId16::ZERO, bytes: b"x" }), inv("dictionary id"));
        assert_eq!(b.add_dict(DictRef { dict_id: DICT_A, bytes: b"" }), inv("dictionary length"));
        let long = alloc::vec![1u8; MAX_DICT_LEN as usize + 1];
        assert_eq!(b.add_dict(DictRef { dict_id: DICT_A, bytes: &long }), inv("dictionary length"));
        assert_eq!(b.add_dict(DictRef { dict_id: DICT_A, bytes: &long[1..] }), Ok(()));
        assert_eq!(b.add_dict(DictRef { dict_id: DICT_A, bytes: b"y" }), inv("duplicate dictionary"));
        assert_eq!(b.cut(Some(DICT_B)), inv("frame dictionary"));
        let bad = FnRecord { cert_digest: Digest32::ZERO, ..a64_record() };
        assert_eq!(b.push(&Record::Fn(bad)).err(), Some(WireError::Invalid { field: "cert digest" }));
        assert_eq!(PackBuilder::new(1024).unwrap().finish(&test_digest).err(), Some(WireError::Invalid { field: "record count" }));
        let r = Record::Data(ro_record());
        b.push(&r).unwrap();
        b.push(&r).unwrap();
        assert_eq!(b.finish(&test_digest).err(), Some(WireError::Invalid { field: "duplicate record id" }));
    }

    /// G0 scale: a record with more than 65,535 symbols and relocations and a diagnostic tail
    /// over 64 KiB, across many 64 KiB frames.
    #[test]
    fn pack_of_large_records_round_trips() {
        let n = 70_000usize;
        let syms: Vec<Digest32> = (0..n)
            .map(|i| {
                let mut b = [0u8; 32];
                b[24..].copy_from_slice(&(i as u64 + 1).to_be_bytes());
                Digest32(b)
            })
            .collect();
        let code = alloc::vec![0u8; n * 8];
        let relocs: Vec<WireReloc> =
            (0..n).map(|i| WireReloc { off: i as u32 * 8, field: RelocField::Pool64, role: RelocRole::Slot, local: i as u32, addend: 0 }).collect();
        let note = alloc::vec![b'#'; 80_000];
        let diag = [crate::record::DiagEntry { kind: crate::record::DiagKind::Note, bytes: &note }];
        let big = sealed(FnRecord { code: &code, text_len: code.len() as u64, part: None, syms: Table::new(&syms), relocs: Table::new(&relocs),
            diag: crate::record::DiagTail::new(&diag), ..a64_record() });
        let mut b = PackBuilder::new(64 << 10).unwrap();
        b.push(&Record::Data(ro_record())).unwrap();
        b.push(&Record::Fn(big)).unwrap();
        let file = b.finish(&test_digest).unwrap();
        let (_, tables) = check_pack(&file, &test_digest).unwrap();
        assert!(tables.frame_count() > 50, "{} frames", tables.frame_count());
        let e = tables.find(&big.object_id).unwrap();
        let bytes = read_record(&file, &tables, &e);
        let back = FnRecord::decode(&bytes).unwrap();
        assert_eq!(back, big);
        assert_eq!(back.relocs.get(n - 1).map(|r| r.local), Some(n as u32 - 1));
    }
}
