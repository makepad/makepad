//! The pool's shared vocabulary: identities, file headers and section directories, tiers,
//! relocation tags and feature negotiation. Each fixed-size value has one little-endian encoding.

use crate::codec::{checked_mul, checked_range, WireError, WireReader, WireWriter};
use core::cmp::Ordering;
use core::fmt;

/// Pack file magic (`pack-<id>.bin`).
pub const MAGIC_PACK: [u8; 8] = *b"MKPPCK01";
/// Index file magic (`code_index-<id>.bin` and its child pages).
pub const MAGIC_INDEX: [u8; 8] = *b"MKPIDX01";
/// Selector magic (`selector.bin`): names the selector only, never an index or a pack.
pub const MAGIC_SELECTOR: [u8; 8] = *b"MKPJIT02";

fn write_hex(f: &mut fmt::Formatter<'_>, name: &str, bytes: &[u8]) -> fmt::Result {
    write!(f, "{name}(")?;
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    write!(f, ")")
}

/// A logical digest (SHA-256 width): roots, sections, objects, seals.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Digest32(pub [u8; 32]);

impl Digest32 {
    pub const LEN: usize = 32;
    pub const ZERO: Digest32 = Digest32([0; 32]);

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 32]
    }
}

impl fmt::Debug for Digest32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, "Digest32", &self.0)
    }
}

/// A physical file identity (an index or a pack), allocated create-exclusive: never reused for
/// other bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct FileId16(pub [u8; 16]);

impl FileId16 {
    pub const LEN: usize = 16;
    pub const ZERO: FileId16 = FileId16([0; 16]);

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }
}

impl fmt::Debug for FileId16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, "FileId16", &self.0)
    }
}

/// Where an object's bytes are: a span of one frame's decoded (raw) bytes in one pack. Frame
/// coordinates, never file offsets: a frame's stored place is in its pack's authenticated
/// directory. An object larger than one frame is an ordered list of locators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct FrameLocator {
    pub pack_id: FileId16,
    pub frame_id: u64,
    pub raw_offset: u64,
    pub raw_len: u64,
}

impl FrameLocator {
    pub const LEN: usize = 40;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.pack_id.0)?;
        w.put_u64(self.frame_id)?;
        w.put_u64(self.raw_offset)?;
        w.put_u64(self.raw_len)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(FrameLocator { pack_id: FileId16(r.array()?), frame_id: r.u64()?, raw_offset: r.u64()?, raw_len: r.u64()? })
    }

    /// The span's end inside a frame of `frame_raw_len` decoded bytes.
    pub fn raw_end(&self, frame_raw_len: u64) -> Result<u64, WireError> {
        if self.pack_id.is_zero() {
            return Err(WireError::Invalid { field: "locator pack" });
        }
        checked_range(self.raw_offset, self.raw_len, frame_raw_len, "locator span")
    }
}

/// The header every immutable pool file starts with (40 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileHeader {
    pub magic: [u8; 8],
    /// The schema of the file's sections (its magic's reader defines the values).
    pub schema: u16,
    /// The file's kind within its schema (a root index, a child page, ...).
    pub kind: u16,
    pub flags: u32,
    /// The whole file's length, header included.
    pub file_len: u64,
    /// Where the section directory starts, and its row count.
    pub dir_off: u64,
    pub dir_count: u64,
}

impl FileHeader {
    pub const LEN: usize = 40;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.magic)?;
        w.put_u16(self.schema)?;
        w.put_u16(self.kind)?;
        w.put_u32(self.flags)?;
        w.put_u64(self.file_len)?;
        w.put_u64(self.dir_off)?;
        w.put_u64(self.dir_count)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(FileHeader {
            magic: r.array()?,
            schema: r.u16()?,
            kind: r.u16()?,
            flags: r.u32()?,
            file_len: r.u64()?,
            dir_off: r.u64()?,
            dir_count: r.u64()?,
        })
    }

    /// The header of a file whose first bytes are `prefix` and whose length is `actual_len`,
    /// checked: its magic and schema are the expected ones, it sets no flag outside
    /// `known_flags`, it states the file's real length, and its directory lies past the header and
    /// inside the file.
    pub fn parse(prefix: &[u8], magic: [u8; 8], schema: u16, known_flags: u32, actual_len: u64) -> Result<Self, WireError> {
        let h = FileHeader::decode(&mut WireReader::new(prefix))?;
        h.validate(magic, schema, known_flags, actual_len)?;
        Ok(h)
    }

    pub fn validate(&self, magic: [u8; 8], schema: u16, known_flags: u32, actual_len: u64) -> Result<(), WireError> {
        if self.magic != magic {
            return Err(WireError::BadMagic { found: self.magic });
        }
        if self.schema != schema {
            return Err(WireError::BadVersion { found: self.schema as u32 });
        }
        if self.flags & !known_flags != 0 {
            return Err(WireError::Reserved { field: "file flags" });
        }
        if self.file_len != actual_len {
            return Err(WireError::Invalid { field: "file length" });
        }
        if self.dir_off < FileHeader::LEN as u64 {
            return Err(WireError::OutOfBounds { field: "directory" });
        }
        self.dir_end().map(|_| ())
    }

    /// The directory's end: `dir_off + dir_count * DIR_ROW_LEN`, inside the file.
    pub fn dir_end(&self) -> Result<u64, WireError> {
        let len = checked_mul(self.dir_count, SectionDirRow::LEN as u64, "directory")?;
        checked_range(self.dir_off, len, self.file_len, "directory")
    }
}

/// How a section's or frame's stored bytes decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum SectionEncoding {
    /// Stored as is: stored and raw lengths are equal.
    Raw = 0,
    /// One LZ4 block.
    Lz4Block = 1,
}

impl SectionEncoding {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            0 => Ok(SectionEncoding::Raw),
            1 => Ok(SectionEncoding::Lz4Block),
            tag => Err(WireError::UnknownTag { field: "section encoding", tag: tag as u64 }),
        }
    }

    /// Bound scratch before a reader allocates the decoded section.
    pub(crate) fn check_lengths(self, raw: u64, stored: u64) -> Result<(), WireError> {
        match self {
            Self::Raw if stored != raw => Err(WireError::Invalid { field: "raw section length" }),
            Self::Lz4Block if (stored == 0) != (raw == 0) || raw > stored.saturating_mul(crate::frame::LZ4_MAX_EXPANSION) =>
                Err(WireError::Invalid { field: "lz4 section length" }),
            _ => Ok(()),
        }
    }
}

/// One row of a file's section directory (72 bytes). The digest covers the stored bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionDirRow {
    pub section: u16,
    pub encoding: u16,
    pub flags: u32,
    pub offset: u64,
    pub stored_len: u64,
    pub raw_len: u64,
    /// Elements in the section (its schema says what an element is).
    pub count: u64,
    pub sha256: Digest32,
}

impl SectionDirRow {
    pub const LEN: usize = 72;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u16(self.section)?;
        w.put_u16(self.encoding)?;
        w.put_u32(self.flags)?;
        w.put_u64(self.offset)?;
        w.put_u64(self.stored_len)?;
        w.put_u64(self.raw_len)?;
        w.put_u64(self.count)?;
        w.put(&self.sha256.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(SectionDirRow {
            section: r.u16()?,
            encoding: r.u16()?,
            flags: r.u32()?,
            offset: r.u64()?,
            stored_len: r.u64()?,
            raw_len: r.u64()?,
            count: r.u64()?,
            sha256: Digest32(r.array()?),
        })
    }

    /// The stored bytes' end: `offset + stored_len` without wrapping.
    pub fn stored_end(&self) -> Result<u64, WireError> {
        self.offset.checked_add(self.stored_len).ok_or(WireError::Overflow { field: "section range" })
    }

    /// Checks the row alone against its file: a known encoding whose lengths agree, no flag outside
    /// `known_flags`, and stored bytes inside the file, clear of the header and the directory.
    pub fn validate(&self, header: &FileHeader, known_flags: u32) -> Result<(), WireError> {
        if self.flags & !known_flags != 0 {
            return Err(WireError::Reserved { field: "section flags" });
        }
        SectionEncoding::from_u16(self.encoding)?.check_lengths(self.raw_len, self.stored_len)?;
        let end = checked_range(self.offset, self.stored_len, header.file_len, "section range")?;
        if self.offset < FileHeader::LEN as u64 {
            return Err(WireError::OutOfBounds { field: "section range" });
        }
        let dir_end = header.dir_end()?;
        if self.stored_len > 0 && self.offset < dir_end && header.dir_off < end {
            return Err(WireError::OutOfBounds { field: "section range" });
        }
        Ok(())
    }

    /// Whether the two rows' stored bytes share a byte.
    pub fn overlaps(&self, other: &SectionDirRow) -> Result<bool, WireError> {
        let (a_end, b_end) = (self.stored_end()?, other.stored_end()?);
        Ok(self.stored_len > 0 && other.stored_len > 0 && self.offset < b_end && other.offset < a_end)
    }
}

/// Decodes and checks the directory `dir` (exactly the `dir_count` rows at `dir_off`) of a file
/// with `header`: each row alone ([`SectionDirRow::validate`]), and each row starting at or after
/// the previous row's end (ascending, no two overlapping). `each` sees every row, with its index,
/// in order. O(rows), no allocation. Section ids may repeat (paged sections): their schema says
/// whether a repeat is legal.
pub fn read_dir(header: &FileHeader, dir: &[u8], known_flags: u32, mut each: impl FnMut(u64, &SectionDirRow) -> Result<(), WireError>) -> Result<(), WireError> {
    let len = checked_mul(header.dir_count, SectionDirRow::LEN as u64, "directory")?;
    if dir.len() as u64 != len {
        return Err(WireError::Invalid { field: "directory length" });
    }
    let mut r = WireReader::new(dir);
    let mut prev: Option<(u64, u64)> = None;
    for i in 0..header.dir_count {
        let row = SectionDirRow::decode(&mut r)?;
        row.validate(header, known_flags)?;
        // each row starts at or after the previous one's end: ascending and disjoint at once
        if let Some((p, p_end)) = prev {
            if row.offset < p_end {
                return Err(WireError::Overlap { first: p, second: i });
            }
        }
        prev = Some((i, row.stored_end()?));
        each(i, &row)?;
    }
    r.finish()
}

/// An object's optimisation tier, in rank order. Its stored byte ([`TierRank::to_u8`]) is not in
/// this order. Legacy tier bytes are mapped by their readers (a legacy final O3 is `O3Baseline`,
/// never `O3Pgo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TierRank {
    /// Startup/baseline code: unoptimised, built before the first present.
    InternalBase,
    O1,
    O2,
    /// Verified O3 built without a measured profile.
    O3Baseline,
    /// Baseline O3 of a function whose time matters: it copies callees outside its loops too.
    O3Full,
    /// O3 built from a measured profile.
    O3Pgo,
}

impl TierRank {
    pub const ALL: [TierRank; 6] = [TierRank::InternalBase, TierRank::O1, TierRank::O2, TierRank::O3Baseline, TierRank::O3Full, TierRank::O3Pgo];

    /// The stored byte of a tier never changes: `O3Full` came after `O3Pgo` had taken 4.
    pub const fn to_u8(self) -> u8 {
        match self {
            TierRank::InternalBase => 0,
            TierRank::O1 => 1,
            TierRank::O2 => 2,
            TierRank::O3Baseline => 3,
            TierRank::O3Pgo => 4,
            TierRank::O3Full => 5,
        }
    }

    /// O3 without a profile, whatever it copies.
    pub fn is_baseline_o3(self) -> bool {
        matches!(self, TierRank::O3Baseline | TierRank::O3Full)
    }

    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(TierRank::InternalBase),
            1 => Ok(TierRank::O1),
            2 => Ok(TierRank::O2),
            3 => Ok(TierRank::O3Baseline),
            4 => Ok(TierRank::O3Pgo),
            5 => Ok(TierRank::O3Full),
            tag => Err(WireError::UnknownTag { field: "tier", tag: tag as u64 }),
        }
    }
}

/// How a body was lowered. Objects of different modes never substitute for each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LoweringMode {
    Normal = 0,
    /// The Plain twin: noalias facts withheld, calls redirected.
    Plain = 1,
    /// A sandboxed domain's code.
    Sandbox = 2,
    /// Compile-time evaluation code (step, back-edge and frame semantics): baseline only.
    Ctfe = 3,
}

impl LoweringMode {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(LoweringMode::Normal),
            1 => Ok(LoweringMode::Plain),
            2 => Ok(LoweringMode::Sandbox),
            3 => Ok(LoweringMode::Ctfe),
            tag => Err(WireError::UnknownTag { field: "lowering mode", tag: tag as u64 }),
        }
    }
}

/// What a candidate object is, as selection weighs it (11 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TierVerdict {
    pub rank: TierRank,
    pub mode: LoweringMode,
    /// The body's checks passed (a clean verdict): only verified code is eligible.
    pub verified: bool,
    /// Built before one of its inputs was final (a stand-in, pending slots): ranks below complete
    /// code of its tier.
    pub provisional: bool,
    /// May be re-armed with counters for a profile.
    pub counting_eligible: bool,
    /// Its tier is the slot's ceiling (a valid individual outcome).
    pub capped: bool,
    /// Built from a measured profile; exactly the `O3Pgo` objects.
    pub profile_present: bool,
    /// The profile's generation in its lineage (0 without a profile).
    pub profile_gen: u64,
}

impl TierVerdict {
    pub const LEN: usize = 11;
    const VERIFIED: u8 = 1 << 0;
    const PROVISIONAL: u8 = 1 << 1;
    const COUNTING: u8 = 1 << 2;
    const CAPPED: u8 = 1 << 3;
    const PROFILE: u8 = 1 << 4;
    const FLAGS: u8 = Self::VERIFIED | Self::PROVISIONAL | Self::COUNTING | Self::CAPPED | Self::PROFILE;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.validate()?;
        let mut flags = 0;
        for (on, bit) in [(self.verified, Self::VERIFIED), (self.provisional, Self::PROVISIONAL), (self.counting_eligible, Self::COUNTING),
            (self.capped, Self::CAPPED), (self.profile_present, Self::PROFILE)] {
            if on {
                flags |= bit;
            }
        }
        w.put_u8(self.rank.to_u8())?;
        w.put_u8(self.mode as u8)?;
        w.put_u8(flags)?;
        w.put_u64(self.profile_gen)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let rank = TierRank::from_u8(r.u8()?)?;
        let mode = LoweringMode::from_u8(r.u8()?)?;
        let flags = r.u8()?;
        if flags & !Self::FLAGS != 0 {
            return Err(WireError::Reserved { field: "tier flags" });
        }
        let v = TierVerdict {
            rank,
            mode,
            verified: flags & Self::VERIFIED != 0,
            provisional: flags & Self::PROVISIONAL != 0,
            counting_eligible: flags & Self::COUNTING != 0,
            capped: flags & Self::CAPPED != 0,
            profile_present: flags & Self::PROFILE != 0,
            profile_gen: r.u64()?,
        };
        v.validate()?;
        Ok(v)
    }

    /// The combinations that mean something: a profile exactly on `O3Pgo` objects with a nonzero
    /// generation, and compile-time evaluation code only at the baseline tier.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.profile_present != (self.rank == TierRank::O3Pgo) || self.profile_present != (self.profile_gen != 0) {
            return Err(WireError::Invalid { field: "tier profile" });
        }
        if self.mode == LoweringMode::Ctfe && self.rank != TierRank::InternalBase {
            return Err(WireError::Invalid { field: "ctfe tier" });
        }
        Ok(())
    }

    /// Whether the object may be selected at all: a meaningful verdict on verified code.
    pub fn eligible(&self) -> bool {
        self.verified && self.validate().is_ok()
    }

    /// The order of two candidates for one binding: eligibility first, then tier, then complete
    /// over provisional, then the newer profile of a lineage. None: the modes differ, so neither
    /// can replace the other. `Equal` is a tie the caller settles deterministically (the lower
    /// object digest), never by arrival order.
    pub fn preference(&self, other: &TierVerdict) -> Option<Ordering> {
        if self.mode != other.mode {
            return None;
        }
        let key = |v: &TierVerdict| (v.eligible(), v.rank, !v.provisional, if v.rank == TierRank::O3Pgo { v.profile_gen } else { 0 });
        Some(key(self).cmp(&key(other)))
    }

    /// Whether this candidate replaces `incumbent`: strictly preferred. An ineligible or
    /// incompatible candidate never displaces an eligible one, whatever its tier.
    pub fn better_than(&self, incumbent: &TierVerdict) -> bool {
        self.preference(incumbent) == Some(Ordering::Greater)
    }
}

/// The instruction field a relocation patches (its width and encoding).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RelocField {
    /// An 8-byte pool word.
    Pool64 = 0,
    /// x86-64 signed 32-bit displacement from the field's end.
    X64Rel32 = 1,
    /// x86-64 rel32 of a branch (the only x86-64 field a veneer may serve).
    X64Branch32 = 2,
    /// ARM64 ADRP: signed 21-bit 4 KiB page delta.
    A64Adrp = 3,
    /// ARM64 ADD: low 12 bits.
    A64AddLo12 = 4,
    /// ARM64 64-bit LDR: low 12 bits scaled by 8.
    A64LdrLo12X = 5,
    /// ARM64 64-bit LDR: an aligned unsigned offset in 0..=32760.
    A64LdrUImm12X = 6,
    /// A 32-bit immediate.
    Imm32 = 7,
    /// ARM64 MOVZ/MOVK pair (8 bytes).
    A64MovzMovk = 8,
    /// ARM64 B/BL: 26-bit word displacement.
    A64Branch26 = 9,
    /// No bytes: a realtime reach note.
    Note = 10,
}

impl RelocField {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        Ok(match v {
            0 => RelocField::Pool64,
            1 => RelocField::X64Rel32,
            2 => RelocField::X64Branch32,
            3 => RelocField::A64Adrp,
            4 => RelocField::A64AddLo12,
            5 => RelocField::A64LdrLo12X,
            6 => RelocField::A64LdrUImm12X,
            7 => RelocField::Imm32,
            8 => RelocField::A64MovzMovk,
            9 => RelocField::A64Branch26,
            10 => RelocField::Note,
            tag => return Err(WireError::UnknownTag { field: "reloc field", tag: tag as u64 }),
        })
    }

    /// The bytes the field occupies at its offset.
    pub const fn width(self) -> u64 {
        match self {
            RelocField::Pool64 | RelocField::A64MovzMovk => 8,
            RelocField::Note => 0,
            _ => 4,
        }
    }
}

/// What a relocation's target is to the receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RelocRole {
    /// A symbol's address.
    Sym = 0,
    /// The entry table word of a slot.
    Slot = 1,
    /// The permanent callable value of a slot (callback hook included).
    Thunk = 2,
    /// The permanent machine thunk a call targets.
    Call = 3,
    /// The replaceable body word.
    Body = 4,
    /// A thread-local key.
    TlsKey = 5,
    /// The thread-local slow-path helper.
    TlsSlow = 6,
    /// A resume point.
    Resume = 7,
}

impl RelocRole {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        Ok(match v {
            0 => RelocRole::Sym,
            1 => RelocRole::Slot,
            2 => RelocRole::Thunk,
            3 => RelocRole::Call,
            4 => RelocRole::Body,
            5 => RelocRole::TlsKey,
            6 => RelocRole::TlsSlow,
            7 => RelocRole::Resume,
            tag => return Err(WireError::UnknownTag { field: "reloc role", tag: tag as u64 }),
        })
    }
}

/// One relocation of an unlinked body (18 bytes): patch `field` at `off` with the resolved `role`
/// of local symbol `local` plus the full-width `addend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WireReloc {
    pub off: u32,
    pub field: RelocField,
    pub role: RelocRole,
    /// An index into the body's symbol list, or [`WireReloc::NO_LOCAL`] for a role with no symbol.
    pub local: u32,
    pub addend: i64,
}

impl WireReloc {
    pub const LEN: usize = 18;
    pub const NO_LOCAL: u32 = u32::MAX;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u32(self.off)?;
        w.put_u8(self.field as u8)?;
        w.put_u8(self.role as u8)?;
        w.put_u32(self.local)?;
        w.put_i64(self.addend)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(WireReloc {
            off: r.u32()?,
            field: RelocField::from_u8(r.u8()?)?,
            role: RelocRole::from_u8(r.u8()?)?,
            local: r.u32()?,
            addend: r.i64()?,
        })
    }

    /// Checks that the patched bytes lie inside a body of `code_len` bytes and that `local` names
    /// one of its `locals` symbols (or none).
    pub fn check(&self, code_len: u64, locals: u64) -> Result<(), WireError> {
        checked_range(self.off as u64, self.field.width(), code_len, "reloc site")?;
        if self.local != WireReloc::NO_LOCAL && self.local as u64 >= locals {
            return Err(WireError::OutOfBounds { field: "reloc symbol" });
        }
        Ok(())
    }
}

/// Feature bits a file or index declares. A reader refuses required bits it does not implement
/// and ignores optional ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct PoolFeatureFlags(pub u64);

impl PoolFeatureFlags {
    pub const NONE: PoolFeatureFlags = PoolFeatureFlags(0);
    /// The features this build reads. None is defined yet: each lands with the code that writes
    /// and reads it.
    pub const SUPPORTED: PoolFeatureFlags = PoolFeatureFlags(0);

    pub const fn contains(self, other: PoolFeatureFlags) -> bool {
        self.0 & other.0 == other.0
    }

    /// The features in force for a reader that implements `supported`, of a file that requires
    /// `required` and offers `optional`: every required bit and the optional bits it implements.
    pub fn negotiate(required: PoolFeatureFlags, optional: PoolFeatureFlags, supported: PoolFeatureFlags) -> Result<PoolFeatureFlags, WireError> {
        if required.0 & optional.0 != 0 {
            return Err(WireError::Invalid { field: "features" });
        }
        let unknown = required.0 & !supported.0;
        if unknown != 0 {
            return Err(WireError::UnknownFeatures { bits: unknown });
        }
        Ok(PoolFeatureFlags(required.0 | (optional.0 & supported.0)))
    }
}
