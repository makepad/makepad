//! Unlinked objects as the pool stores them: function records ([`FnRecord`]) and data records
//! ([`DataRecord`]), each one self-delimiting little-endian byte string in a pack's record stream
//! ([`crate::frame`]).
//!
//! A record holds no address, pack position or process-local number. Its symbols are logical
//! identities in a sorted table, its relocations index that table, and the bytes under its
//! whole-field relocations are zero, so one record serves every app and receiver of its target.
//! The encoding is canonical: bytes that decode re-encode to exactly themselves, so a digest of a
//! record names its content ([`FnRecord::digest`]).
//!
//! ```text
//! header     kind u16, schema u16 = 1, flags u32, record_len u64 (the whole record)       16 B
//! FnRecord   object_id, fn_code_key, cert_digest [32 each], verdict [11], target_arch u16,
//!            code_align u16, abi_flags u32, frame_size u32, entry_off u64, text_len u64,
//!            code_len u64, n_syms u32, n_relocs u32, unwind_len u64, part_off u64,
//!            part_unwind_len u64, diag_len u64, diag_crc u32                            203 B
//!            then code, syms (32 B each), relocs (18 B each), unwind, part unwind, diag tail
//! DataRecord data_id [32], kind u16, align u32, size u64, n_syms u32, n_relocs u32,
//!            diag_len u64, diag_crc u32                                                  82 B
//!            then the initial image (size bytes; none when zero-filled), syms, relocs, diag tail
//! diag tail  entries (kind u16, len u64, bytes), kinds ascending, none empty; diag_crc is its
//!            IEEE CRC-32, so a reader can skip the tail and check it on its own later
//! ```

use crate::codec::{checked_mul, crc32_ieee_update, to_usize, WireError, WireReader, WireWriter};
use crate::types::{Digest32, RelocField, TierVerdict, WireReloc};
use core::cmp::Ordering;
use core::fmt;

/// The active schema of every record kind. [`StampedFnRecord`] is opt-in.
pub const RECORD_SCHEMA: u16 = 1;

/// The symbol-table entry naming the record's own object. A record's identity is a digest of the
/// record, so a self reference (data pointing into itself, a body addressing its own bytes) names
/// this instead and no record digest depends on itself.
pub const SELF_SYM: Digest32 = Digest32::ZERO;

/// The kinds of record in a pack's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum RecordKind {
    /// A function body: [`FnRecord`].
    Fn = 1,
    /// A data object: [`DataRecord`].
    Data = 2,
}

impl RecordKind {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            1 => Ok(RecordKind::Fn),
            2 => Ok(RecordKind::Data),
            tag => Err(WireError::UnknownTag { field: "record kind", tag: tag as u64 }),
        }
    }

    const fn known_flags(self) -> u32 {
        match self {
            RecordKind::Fn => FnRecord::PART,
            RecordKind::Data => 0,
        }
    }

    /// The length of the kind's fixed part, header included: the least a record of it can be.
    pub const fn fixed_len(self) -> u64 {
        match self {
            RecordKind::Fn => FnRecord::FIXED_LEN as u64,
            RecordKind::Data => DataRecord::FIXED_LEN as u64,
        }
    }
}

/// The 16 bytes every record starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHeader {
    pub kind: RecordKind,
    pub flags: u32,
    /// The whole record's length, header included.
    pub record_len: u64,
}

impl RecordHeader {
    pub const LEN: usize = 16;

    /// The header `bytes` start with, checked: a known kind and schema, no flag its kind leaves
    /// undefined, and a length that holds the kind's fixed part. A stream walker takes
    /// `record_len` bytes from here.
    pub fn peek(bytes: &[u8]) -> Result<Self, WireError> {
        RecordHeader::read(&mut WireReader::new(bytes), RECORD_SCHEMA)
    }

    fn read(r: &mut WireReader<'_>, expected_schema: u16) -> Result<Self, WireError> {
        let kind = RecordKind::from_u16(r.u16()?)?;
        let schema = r.u16()?;
        if schema != expected_schema {
            return Err(WireError::BadVersion { found: schema as u32 });
        }
        let flags = r.u32()?;
        if flags & !kind.known_flags() != 0 {
            return Err(WireError::Reserved { field: "record flags" });
        }
        let record_len = r.u64()?;
        if record_len < kind.fixed_len() {
            return Err(WireError::Invalid { field: "record length" });
        }
        Ok(RecordHeader { kind, flags, record_len })
    }

    fn write(&self, w: &mut impl WireWriter, schema: u16) -> Result<(), WireError> {
        w.put_u16(self.kind as u16)?;
        w.put_u16(schema)?;
        w.put_u32(self.flags)?;
        w.put_u64(self.record_len)
    }
}

/// A reader past the header of a record of `kind` that must fill `bytes` exactly.
fn record_reader(bytes: &[u8], kind: RecordKind, schema: u16) -> Result<(RecordHeader, WireReader<'_>), WireError> {
    let mut r = WireReader::new(bytes);
    let h = RecordHeader::read(&mut r, schema)?;
    if h.kind != kind {
        return Err(WireError::Invalid { field: "record kind" });
    }
    let len = bytes.len() as u64;
    match h.record_len.cmp(&len) {
        Ordering::Greater => Err(WireError::Truncated { at: bytes.len(), need: to_usize(h.record_len - len, "record length")? }),
        Ordering::Less => Err(WireError::Trailing { at: to_usize(h.record_len, "record length")?, left: to_usize(len - h.record_len, "record length")? }),
        Ordering::Equal => Ok((h, r)),
    }
}

/// The instruction set a function record's code is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum TargetArch {
    X86_64 = 1,
    Aarch64 = 2,
}

impl TargetArch {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            1 => Ok(TargetArch::X86_64),
            2 => Ok(TargetArch::Aarch64),
            tag => Err(WireError::UnknownTag { field: "target arch", tag: tag as u64 }),
        }
    }

    /// The `abi_flags` bits defined for the target.
    pub const fn abi_flags(self) -> u32 {
        match self {
            TargetArch::X86_64 => ABI_X64_POPCNT | ABI_X64_LZCNT | ABI_X64_BMI1 | ABI_X64_BMI2 | ABI_X64_AVX | ABI_X64_AVX2 | ABI_X64_FMA
                | ABI_X64_AVX512 | ABI_X64_MOVBE | ABI_X64_AVX512BW | ABI_X64_AVX512DQ,
            TargetArch::Aarch64 => ABI_A64_LSE | ABI_A64_DOTPROD,
        }
    }

    /// The alignment of every instruction.
    const fn insn_align(self) -> u64 {
        match self {
            TargetArch::X86_64 => 1,
            TargetArch::Aarch64 => 4,
        }
    }
}

// `abi_flags`: the receiver capabilities a body's code uses (relax-session's CpuFeatures and the
// arm64 atomics class). A receiver lacking one never links the record.
/// ARMv8.1 LSE atomics (`cas`, `ldadd`, ...) instead of exclusive-access loops.
pub const ABI_A64_LSE: u32 = 1 << 0;
/// FEAT_DotProd (`sdot` / `udot`).
pub const ABI_A64_DOTPROD: u32 = 1 << 1;
pub const ABI_X64_POPCNT: u32 = 1 << 8;
pub const ABI_X64_LZCNT: u32 = 1 << 9;
pub const ABI_X64_BMI1: u32 = 1 << 10;
pub const ABI_X64_BMI2: u32 = 1 << 11;
pub const ABI_X64_AVX: u32 = 1 << 12;
pub const ABI_X64_AVX2: u32 = 1 << 13;
pub const ABI_X64_FMA: u32 = 1 << 14;
/// AVX-512F + AVX-512VL.
pub const ABI_X64_AVX512: u32 = 1 << 15;
pub const ABI_X64_MOVBE: u32 = 1 << 16;
/// AVX-512BW (byte/word vector ops & 32/64-bit opmasks).
pub const ABI_X64_AVX512BW: u32 = 1 << 17;
/// AVX-512DQ (64-bit integer multiply/convert & 8-bit opmasks).
pub const ABI_X64_AVX512DQ: u32 = 1 << 18;

/// A value with one fixed-width little-endian form, as record tables hold it.
pub trait TableItem: Copy + PartialEq + fmt::Debug {
    const LEN: usize;
    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError>;
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError>;
}

impl TableItem for Digest32 {
    const LEN: usize = Digest32::LEN;

    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(&self.0)
    }

    #[inline]
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Digest32(r.array()?))
    }
}

impl TableItem for WireReloc {
    const LEN: usize = WireReloc::LEN;

    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.encode(w)
    }

    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        WireReloc::decode(r)
    }
}

/// A record's table of fixed-width values: the caller's values (to encode) or a decoded record's
/// bytes, read in place (no copy, no allocation). Tables compare by value, whichever form.
#[derive(Clone, Copy)]
pub struct Table<'a, T> {
    repr: TableRepr<'a, T>,
}

#[derive(Clone, Copy)]
enum TableRepr<'a, T> {
    Items(&'a [T]),
    /// Whole items, each one checked by the decoder that made the table.
    Wire(&'a [u8]),
}

impl<'a, T: TableItem> Table<'a, T> {
    pub const fn new(items: &'a [T]) -> Self {
        Table { repr: TableRepr::Items(items) }
    }

    pub fn len(&self) -> usize {
        match self.repr {
            TableRepr::Items(s) => s.len(),
            TableRepr::Wire(b) => b.len() / T::LEN,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> Option<T> {
        self.try_get(i).ok()
    }

    pub fn iter(&self) -> impl Iterator<Item = T> + 'a {
        let t = *self;
        (0..t.len()).map_while(move |i| t.get(i))
    }

    fn try_get(&self, i: usize) -> Result<T, WireError> {
        match self.repr {
            TableRepr::Items(s) => s.get(i).copied().ok_or(WireError::OutOfBounds { field: "table index" }),
            TableRepr::Wire(b) => {
                let at = i.checked_mul(T::LEN).ok_or(WireError::Overflow { field: "table index" })?;
                let bytes = b.get(at..).and_then(|b| b.get(..T::LEN)).ok_or(WireError::OutOfBounds { field: "table index" })?;
                T::get(&mut WireReader::new(bytes))
            }
        }
    }

    fn count(&self, field: &'static str) -> Result<u32, WireError> {
        u32::try_from(self.len()).map_err(|_| WireError::Overflow { field })
    }

    fn wire_len(&self) -> Result<u64, WireError> {
        checked_mul(self.len() as u64, T::LEN as u64, "table length")
    }

    fn write(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self.repr {
            TableRepr::Items(s) => s.iter().try_for_each(|x| x.put(w)),
            TableRepr::Wire(b) => w.put(b),
        }
    }

    /// The `count` items `r` holds next, checked later by the record's rules.
    fn read(r: &mut WireReader<'a>, count: u32, field: &'static str) -> Result<Self, WireError> {
        let len = checked_mul(count as u64, T::LEN as u64, field)?;
        Ok(Table { repr: TableRepr::Wire(r.take(to_usize(len, field)?)?) })
    }
}

impl<T: TableItem> Default for Table<'_, T> {
    fn default() -> Self {
        Table::new(&[])
    }
}

impl<T: TableItem> PartialEq for Table<'_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|i| self.try_get(i) == other.try_get(i))
    }
}

impl<T: TableItem> fmt::Debug for Table<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

#[path = "diagnostics.rs"]
mod diagnostics;
pub use diagnostics::*;

/// The kinds of diagnostic entry a record's tail holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u16)]
pub enum DiagKind {
    /// The symbol's display name (UTF-8).
    Name = 1,
    /// A function's PC map: (code offset u32, source position u64) rows, offsets ascending and
    /// inside the code.
    PcMap = 2,
    /// Free-form notes (UTF-8).
    Note = 3,
    /// Function display key ([`FnName`]).
    FnName = 4,
    /// Dependency proofs for this installed body ([`ReloadDeps`]).
    ReloadDeps = 7,
    /// The function's line table (`crate::lines::FunctionLines`). It travels with a record, last in
    /// its tail, and is no part of its identity: a pack keeps it in its LINES section.
    Lines = 8,
}

impl DiagKind {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            1 => Ok(DiagKind::Name),
            2 => Ok(DiagKind::PcMap),
            3 => Ok(DiagKind::Note),
            4 => Ok(DiagKind::FnName),
            7 => Ok(DiagKind::ReloadDeps),
            8 => Ok(DiagKind::Lines),
            tag => Err(WireError::UnknownTag { field: "diag kind", tag: tag as u64 }),
        }
    }
}

/// One entry of a diagnostic tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiagEntry<'a> {
    pub kind: DiagKind,
    pub bytes: &'a [u8],
}

impl DiagEntry<'_> {
    /// The entry's head on the wire: kind u16, len u64.
    pub const HEAD_LEN: usize = 10;
    /// One PC map row.
    pub const PC_ROW_LEN: usize = 12;
}

/// A record's diagnostic tail: what fault reports, profiles and tools read, never the linker. Its
/// length is in the record's fixed part and its checksum covers it alone, so a reader can skip it
/// ([`FnRecord::decode_hot`]) and check it on its own when it is needed.
#[derive(Clone, Copy)]
pub struct DiagTail<'a> {
    items: &'a [DiagEntry<'a>],
    /// Entries as stored, after `items`.
    wire: &'a [u8],
    /// The bytes of the [`DiagKind::Lines`] entry that ends the tail; empty for none.
    lines: &'a [u8],
    /// The checksum a decoded tail came with.
    stored_crc: Option<u32>,
}

impl<'a> DiagTail<'a> {
    pub const EMPTY: DiagTail<'static> = DiagTail::new(&[]);

    /// A tail of `entries`, none of them a line table ([`DiagTail::with_lines`]).
    pub const fn new(entries: &'a [DiagEntry<'a>]) -> Self {
        DiagTail { items: entries, wire: &[], lines: &[], stored_crc: None }
    }

    /// The tail without its line table.
    pub fn without_lines(&self) -> Self {
        if self.lines.is_empty() { *self } else { DiagTail { lines: &[], stored_crc: None, ..*self } }
    }

    /// The tail with `lines` as its line table, empty for none.
    pub fn with_lines(&self, lines: &'a [u8]) -> Self {
        if lines.is_empty() { self.without_lines() } else { DiagTail { lines, stored_crc: None, ..*self } }
    }

    /// The line table's bytes, empty for none; meaningful once the tail is checked.
    pub fn lines(&self) -> &'a [u8] { self.lines }

    fn lines_entry(&self) -> Option<DiagEntry<'a>> {
        (!self.lines.is_empty()).then_some(DiagEntry { kind: DiagKind::Lines, bytes: self.lines })
    }

    /// The tail's encoded length.
    pub fn wire_len(&self) -> Result<u64, WireError> {
        self.items.iter().copied().chain(self.lines_entry())
            .try_fold(self.wire.len() as u64, |n, e| n.checked_add(DiagEntry::HEAD_LEN as u64)?.checked_add(e.bytes.len() as u64))
            .ok_or(WireError::Overflow { field: "diag length" })
    }

    fn crc(&self) -> u32 {
        if let Some(crc) = self.stored_crc { return crc; }
        let entry = |crc, e: &DiagEntry<'_>| {
            let crc = crc32_ieee_update(crc, &(e.kind as u16).to_le_bytes());
            let crc = crc32_ieee_update(crc, &(e.bytes.len() as u64).to_le_bytes());
            crc32_ieee_update(crc, e.bytes)
        };
        let crc = crc32_ieee_update(self.items.iter().fold(0, entry), self.wire);
        self.lines_entry().iter().fold(crc, entry)
    }

    fn write(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        fn entry(w: &mut impl WireWriter, e: &DiagEntry<'_>) -> Result<(), WireError> {
            w.put_u16(e.kind as u16)?;
            w.put_u64(e.bytes.len() as u64)?;
            w.put(e.bytes)
        }
        for e in self.items { entry(w, e)?; }
        w.put(self.wire)?;
        if let Some(e) = self.lines_entry() { entry(w, &e)?; }
        Ok(())
    }

    fn read(r: &mut WireReader<'a>, len: u64, crc32: u32) -> Result<Self, WireError> {
        let bytes = r.take(to_usize(len, "diag length")?)?;
        let mut tail = DiagTail { wire: bytes, stored_crc: Some(crc32), ..DiagTail::EMPTY };
        let mut entries = WireReader::new(bytes);
        while entries.remaining() > DiagEntry::HEAD_LEN {
            let at = bytes.len() - entries.remaining();
            let (kind, len) = (entries.u16()?, entries.u64()?);
            // A malformed tail stays whole, for `check` to refuse.
            let Some(body) = usize::try_from(len).ok().and_then(|n| entries.take(n).ok()) else { break };
            if kind == DiagKind::Lines as u16 && entries.remaining() == 0 && !body.is_empty() { (tail.wire, tail.lines) = (&bytes[..at], body); }
        }
        Ok(tail)
    }

    /// The entries, as written; meaningful once [`DiagTail::check`] passed.
    fn entries(&self) -> DiagIter<'a> {
        DiagIter { items: self.items.iter(), wire: WireReader::new(self.wire), lines: self.lines_entry() }
    }

    /// Checks the tail: its checksum (as decoded), then known kinds in ascending order, none
    /// empty, and each kind's grammar. Only function records carry instruction locations.
    fn check(&self, body: Option<&FnRecord<'_>>) -> Result<(), WireError> {
        if let Some(stored) = self.stored_crc {
            let computed = DiagTail { stored_crc: None, ..*self }.crc();
            if computed != stored { return Err(WireError::BadChecksum { stored, computed }); }
        }
        let mut prev = None;
        if self.items.iter().any(|e| e.kind == DiagKind::Lines) { return Err(WireError::Invalid { field: "line table entry" }); }
        let mut entry = |e: &DiagEntry<'_>| {
            check_diag_entry(prev, e, body)?;
            prev = Some(e.kind);
            Ok::<_, WireError>(())
        };
        self.items.iter().try_for_each(&mut entry)?;
        let mut r = WireReader::new(self.wire);
        while r.remaining() > 0 {
            let kind = DiagKind::from_u16(r.u16()?)?;
            let len = r.u64()?;
            entry(&DiagEntry { kind, bytes: r.take(to_usize(len, "diag entry")?)? })?;
        }
        self.lines_entry().iter().try_for_each(entry)
    }
}

fn check_diag_entry(prev: Option<DiagKind>, e: &DiagEntry<'_>, body: Option<&FnRecord<'_>>) -> Result<(), WireError> {
    if prev.is_some_and(|p| p >= e.kind) {
        return Err(WireError::Invalid { field: "diag order" });
    }
    if e.bytes.is_empty() {
        return Err(WireError::Invalid { field: "empty diag entry" });
    }
    let function = || body.ok_or(WireError::Invalid { field: "function diagnostic on data" });
    match e.kind {
        DiagKind::Name | DiagKind::Note => {
            core::str::from_utf8(e.bytes).map_err(|_| WireError::Invalid { field: "diag text" })?;
        }
        DiagKind::PcMap => {
            let code_len = body.ok_or(WireError::Invalid { field: "data pc map" })?.code.len() as u64;
            if e.bytes.len() % DiagEntry::PC_ROW_LEN != 0 {
                return Err(WireError::Invalid { field: "pc map length" });
            }
            let mut r = WireReader::new(e.bytes);
            let mut last = 0;
            while r.remaining() > 0 {
                let off = r.u32()?;
                r.u64()?;
                if off < last {
                    return Err(WireError::Invalid { field: "pc map order" });
                }
                if off as u64 > code_len {
                    return Err(WireError::OutOfBounds { field: "pc map offset" });
                }
                last = off;
            }
        }
        DiagKind::FnName => {
            function()?;
            FnName::decode(e.bytes)?;
        }
        DiagKind::Lines => {
            let _body = function()?;
            #[cfg(any(test, feature = "alloc"))]
            crate::lines::FunctionLines::validate(e.bytes, _body.target_arch, _body.text_len)?;
        }
        DiagKind::ReloadDeps => {
            function()?;
            ReloadDeps::decode(e.bytes)?;
        }
    }
    Ok(())
}

impl Default for DiagTail<'_> {
    fn default() -> Self {
        DiagTail::EMPTY
    }
}

impl PartialEq for DiagTail<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.crc() == other.crc() && self.entries().eq(other.entries())
    }
}

impl fmt::Debug for DiagTail<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.entries()).finish()
    }
}

/// A checked diagnostic tail's entries, in order.
#[derive(Clone)]
pub struct DiagIter<'a> {
    items: core::slice::Iter<'a, DiagEntry<'a>>,
    wire: WireReader<'a>,
    lines: Option<DiagEntry<'a>>,
}

impl<'a> Iterator for DiagIter<'a> {
    type Item = DiagEntry<'a>;

    fn next(&mut self) -> Option<DiagEntry<'a>> {
        if let Some(e) = self.items.next() { return Some(*e); }
        if self.wire.remaining() == 0 { return self.lines.take(); }
        let kind = DiagKind::from_u16(self.wire.u16().ok()?).ok()?;
        let len = usize::try_from(self.wire.u64().ok()?).ok()?;
        Some(DiagEntry { kind, bytes: self.wire.take(len).ok()? })
    }
}

/// Checks a symbol table: strictly ascending, so every symbol appears once and an index into the
/// table is canonical.
fn check_syms(syms: &Table<'_, Digest32>) -> Result<(), WireError> {
    syms.count("symbol count")?;
    let mut prev = None;
    for i in 0..syms.len() {
        let s = syms.try_get(i)?;
        match prev.map(|p: Digest32| p.cmp(&s)) {
            Some(Ordering::Equal) => return Err(WireError::Invalid { field: "duplicate symbol" }),
            Some(Ordering::Greater) => return Err(WireError::Invalid { field: "symbol order" }),
            _ => {}
        }
        prev = Some(s);
    }
    Ok(())
}

/// The target a relocation field's encoding belongs to (None: any).
fn field_arch(field: RelocField) -> Option<TargetArch> {
    match field {
        RelocField::X64Rel32 | RelocField::X64Branch32 => Some(TargetArch::X86_64),
        RelocField::A64Adrp | RelocField::A64AddLo12 | RelocField::A64LdrLo12X | RelocField::A64LdrUImm12X | RelocField::A64MovzMovk
        | RelocField::A64Branch26 => Some(TargetArch::Aarch64),
        RelocField::Pool64 | RelocField::Imm32 | RelocField::Note => None,
    }
}

/// Checks a relocation table against the `bytes` it patches (a body for `arch`, or a data image
/// for None): each site inside the bytes and each symbol in the table ([`WireReloc::check`]),
/// strictly ascending by (offset, field, role, symbol, addend), no two patched ranges sharing a
/// byte, and zero bytes under every whole-field patch (an unlinked record carries no address).
/// A body's fields are its target's (a note at offset 0, arm64 sites on instructions); a data
/// image's are pointer words and 32-bit immediates only.
fn check_relocs(relocs: &Table<'_, WireReloc>, bytes: &[u8], locals: usize, arch: Option<TargetArch>) -> Result<(), WireError> {
    relocs.count("relocation count")?;
    let mut prev = None;
    let mut written: Option<(usize, u64)> = None;
    for i in 0..relocs.len() {
        let r = relocs.try_get(i)?;
        r.check(bytes.len() as u64, locals as u64)?;
        match arch {
            Some(arch) => {
                if field_arch(r.field).is_some_and(|a| a != arch) {
                    return Err(WireError::Invalid { field: "reloc field for target" });
                }
                if r.field == RelocField::Note && r.off != 0 {
                    return Err(WireError::Invalid { field: "note offset" });
                }
                if field_arch(r.field) == Some(TargetArch::Aarch64) && r.off as u64 % arch.insn_align() != 0 {
                    return Err(WireError::Misaligned { field: "reloc site" });
                }
            }
            None if !matches!(r.field, RelocField::Pool64 | RelocField::Imm32) => return Err(WireError::Invalid { field: "data reloc field" }),
            None => {}
        }
        let key = (r.off, r.field as u8, r.role as u8, r.local, r.addend);
        match prev.map(|p| key.cmp(&p)) {
            Some(Ordering::Equal) => return Err(WireError::Invalid { field: "duplicate relocation" }),
            Some(Ordering::Less) => return Err(WireError::Invalid { field: "relocation order" }),
            _ => {}
        }
        prev = Some(key);
        let width = r.field.width();
        if width == 0 {
            continue;
        }
        if let Some((j, end)) = written {
            if (r.off as u64) < end {
                return Err(WireError::Overlap { first: j as u64, second: i as u64 });
            }
        }
        let end = r.off as u64 + width;
        written = Some((i, end));
        if matches!(r.field, RelocField::Pool64 | RelocField::Imm32 | RelocField::X64Rel32 | RelocField::X64Branch32) {
            let site = bytes.get(r.off as usize..end as usize).ok_or(WireError::OutOfBounds { field: "reloc site" })?;
            if site.iter().any(|&b| b != 0) {
                return Err(WireError::Invalid { field: "reloc placeholder" });
            }
        }
    }
    Ok(())
}

/// A function body split into a host and an outlined (cold) part that follows it in the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FnPart<'a> {
    /// Where the part's code starts.
    pub offset: u64,
    /// The part's own unwind trailer.
    pub unwind: &'a [u8],
}

/// One unlinked function body: one immutable implementation of a function family
/// (`fn_code_key`) certified by `cert_digest`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FnRecord<'a> {
    /// The record's identity: [`FnRecord::digest`] of its content.
    pub object_id: Digest32,
    /// The lookup family: symbol, own inputs, ABI and lowering mode.
    pub fn_code_key: Digest32,
    /// The inputs this build actually read.
    pub cert_digest: Digest32,
    pub verdict: TierVerdict,
    pub target_arch: TargetArch,
    /// The receiver capabilities the code uses (`ABI_*` of `target_arch`).
    pub abi_flags: u32,
    /// The placement alignment of the code (a power of two, at least an instruction's).
    pub code_align: u16,
    /// The stack frame's size: the frame pointer minus the stack pointer in the body.
    pub frame_size: u32,
    /// Where calls enter.
    pub entry_off: u64,
    /// The end of the instructions; the constant pool follows.
    pub text_len: u64,
    /// The machine code, every relocated field zeroed.
    pub code: &'a [u8],
    /// The symbols the relocations name, ascending; identities the body only depends on may
    /// follow them in the same order.
    pub syms: Table<'a, Digest32>,
    pub relocs: Table<'a, WireReloc>,
    /// The host's unwind trailer (callee-saved registers, landing pads): Relax's own format.
    pub unwind: &'a [u8],
    pub part: Option<FnPart<'a>>,
    pub diag: DiagTail<'a>,
}

impl<'a> FnRecord<'a> {
    pub const FIXED_LEN: usize = 203;
    /// Header flag: the body has an outlined part.
    pub const PART: u32 = 1 << 0;

    fn flags(&self) -> u32 {
        if self.part.is_some() {
            FnRecord::PART
        } else {
            0
        }
    }

    pub fn encoded_len(&self) -> Result<u64, WireError> {
        let part = self.part.map_or(0, |p| p.unwind.len() as u64);
        [self.code.len() as u64, self.syms.wire_len()?, self.relocs.wire_len()?, self.unwind.len() as u64, part, self.diag.wire_len()?]
            .into_iter()
            .try_fold(FnRecord::FIXED_LEN as u64, |n, len| n.checked_add(len))
            .ok_or(WireError::Overflow { field: "record length" })
    }

    /// Checks every rule a decoded record satisfies (what [`FnRecord::encode`] refuses).
    pub fn validate(&self) -> Result<(), WireError> {
        self.check_hot()?;
        self.diag.check(Some(self))
    }

    fn check_hot(&self) -> Result<(), WireError> {
        for (id, field) in [(&self.object_id, "object id"), (&self.fn_code_key, "fn code key"), (&self.cert_digest, "cert digest")] {
            if id.is_zero() {
                return Err(WireError::Invalid { field });
            }
        }
        self.verdict.validate()?;
        let arch = self.target_arch;
        if self.abi_flags & !arch.abi_flags() != 0 {
            return Err(WireError::Reserved { field: "abi flags" });
        }
        let insn = arch.insn_align();
        if !self.code_align.is_power_of_two() || (self.code_align as u64) < insn {
            return Err(WireError::Invalid { field: "code align" });
        }
        if self.text_len == 0 || self.text_len > self.code.len() as u64 {
            return Err(WireError::OutOfBounds { field: "text length" });
        }
        if self.entry_off >= self.text_len {
            return Err(WireError::OutOfBounds { field: "entry offset" });
        }
        if self.text_len % insn != 0 {
            return Err(WireError::Misaligned { field: "text length" });
        }
        if self.entry_off % insn != 0 {
            return Err(WireError::Misaligned { field: "entry offset" });
        }
        if let Some(p) = self.part {
            if p.offset == 0 || p.offset >= self.text_len {
                return Err(WireError::OutOfBounds { field: "part offset" });
            }
            if p.offset % insn != 0 {
                return Err(WireError::Misaligned { field: "part offset" });
            }
        }
        check_syms(&self.syms)?;
        check_relocs(&self.relocs, self.code, self.syms.len(), Some(arch))
    }

    /// Writes the record, checked first.
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.validate()?;
        self.write(w, &self.object_id)
    }

    fn write(&self, w: &mut impl WireWriter, object_id: &Digest32) -> Result<(), WireError> {
        RecordHeader { kind: RecordKind::Fn, flags: self.flags(), record_len: self.encoded_len()? }.write(w, RECORD_SCHEMA)?;
        self.write_fields(w, object_id)
    }

    fn write_fields(&self, w: &mut impl WireWriter, object_id: &Digest32) -> Result<(), WireError> {
        w.put(&object_id.0)?;
        w.put(&self.fn_code_key.0)?;
        w.put(&self.cert_digest.0)?;
        self.verdict.encode(w)?;
        w.put_u16(self.target_arch as u16)?;
        w.put_u16(self.code_align)?;
        w.put_u32(self.abi_flags)?;
        w.put_u32(self.frame_size)?;
        w.put_u64(self.entry_off)?;
        w.put_u64(self.text_len)?;
        w.put_u64(self.code.len() as u64)?;
        w.put_u32(self.syms.count("symbol count")?)?;
        w.put_u32(self.relocs.count("relocation count")?)?;
        w.put_u64(self.unwind.len() as u64)?;
        let (part_off, part_unwind) = self.part.map_or((0, &[][..]), |p| (p.offset, p.unwind));
        w.put_u64(part_off)?;
        w.put_u64(part_unwind.len() as u64)?;
        w.put_u64(self.diag.wire_len()?)?;
        w.put_u32(self.diag.crc())?;
        w.put(self.code)?;
        self.syms.write(w)?;
        self.relocs.write(w)?;
        w.put(self.unwind)?;
        w.put(part_unwind)?;
        self.diag.write(w)
    }

    /// The record `bytes` hold exactly, every rule checked.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let rec = FnRecord::decode_hot(bytes)?;
        rec.diag.check(Some(&rec))?;
        Ok(rec)
    }

    /// [`FnRecord::decode`] without reading the diagnostic tail past its length: what a linker
    /// needs. [`FnRecord::diag_entries`] checks the tail when it is wanted.
    pub fn decode_hot(bytes: &'a [u8]) -> Result<Self, WireError> {
        let (h, r) = record_reader(bytes, RecordKind::Fn, RECORD_SCHEMA)?;
        Self::read_fields(h, r)
    }

    fn read_fields(h: RecordHeader, mut r: WireReader<'a>) -> Result<Self, WireError> {
        let object_id = Digest32(r.array()?);
        let fn_code_key = Digest32(r.array()?);
        let cert_digest = Digest32(r.array()?);
        let verdict = TierVerdict::decode(&mut r)?;
        let target_arch = TargetArch::from_u16(r.u16()?)?;
        let code_align = r.u16()?;
        let abi_flags = r.u32()?;
        let frame_size = r.u32()?;
        let entry_off = r.u64()?;
        let text_len = r.u64()?;
        let code_len = r.u64()?;
        let n_syms = r.u32()?;
        let n_relocs = r.u32()?;
        let unwind_len = r.u64()?;
        let part_off = r.u64()?;
        let part_unwind_len = r.u64()?;
        let diag_len = r.u64()?;
        let diag_crc = r.u32()?;
        let has_part = h.flags & FnRecord::PART != 0;
        if !has_part && (part_off != 0 || part_unwind_len != 0) {
            return Err(WireError::Reserved { field: "part fields" });
        }
        let code = r.take(to_usize(code_len, "code length")?)?;
        let syms = Table::read(&mut r, n_syms, "symbol table")?;
        let relocs = Table::read(&mut r, n_relocs, "relocation table")?;
        let unwind = r.take(to_usize(unwind_len, "unwind length")?)?;
        let part_unwind = r.take(to_usize(part_unwind_len, "part unwind length")?)?;
        let diag = DiagTail::read(&mut r, diag_len, diag_crc)?;
        r.finish()?;
        let rec = FnRecord {
            object_id,
            fn_code_key,
            cert_digest,
            verdict,
            target_arch,
            abi_flags,
            code_align,
            frame_size,
            entry_off,
            text_len,
            code,
            syms,
            relocs,
            unwind,
            part: has_part.then_some(FnPart { offset: part_off, unwind: part_unwind }),
            diag,
        };
        rec.check_hot()?;
        Ok(rec)
    }

    /// The diagnostic tail's entries, the tail checked first (its checksum, kinds and grammar).
    pub fn diag_entries(&self) -> Result<DiagIter<'a>, WireError> {
        self.diag.check(Some(self))?;
        Ok(self.diag.entries())
    }

    /// The record's content digest: SHA-256 of `"relax-object-v1\0"` and the record's encoding
    /// with `object_id` zeroed and no line table. A function record's `object_id` is this digest
    /// (it covers the family, certificate, verdict and every unlinked byte, and no pack position).
    #[cfg(any(test, feature = "alloc"))]
    pub fn digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        self.validate()?;
        let bare = self.without_lines();
        let mut v = digest_buffer(DIGEST_DOMAIN, bare.encoded_len()?)?;
        bare.write(&mut v, &Digest32::ZERO)?;
        Ok(sha.sha256(&v))
    }

    /// The record as a pack stores it.
    pub fn without_lines(&self) -> Self { FnRecord { diag: self.diag.without_lines(), ..*self } }
}

const DIGEST_DOMAIN: &[u8] = b"relax-object-v1\0";

#[cfg(any(test, feature = "alloc"))]
fn digest_buffer(domain: &[u8], len: u64) -> Result<alloc::vec::Vec<u8>, WireError> {
    let need = to_usize(len, "record digest")?.checked_add(domain.len()).ok_or(WireError::Overflow { field: "record digest" })?;
    let mut bytes = alloc::vec::Vec::new();
    bytes.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
    bytes.extend_from_slice(domain);
    Ok(bytes)
}

/// Correctness epochs of precisely the IR features used by one body. The target's
/// CPU requirements remain in [`FnRecord::abi_flags`]. Both participate in its identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyFeatureStamp {
    pub ir_feature_mask: u64,
    pub feature_epoch: Digest32,
    pub core_abi: u32,
}

impl BodyFeatureStamp {
    pub const LEN: usize = 8 + Digest32::LEN + 4;
    /// Bit zero is IrFeature::CoreAbi in the backend's append-only mask.
    pub const CORE_ABI: u64 = 1;

    fn check(&self) -> Result<(), WireError> {
        if self.ir_feature_mask & Self::CORE_ABI == 0 || self.core_abi == 0 || self.feature_epoch.is_zero() {
            return Err(WireError::Invalid { field: "body feature stamp" });
        }
        Ok(())
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.check()?;
        w.put_u64(self.ir_feature_mask)?;
        w.put(&self.feature_epoch.0)?;
        w.put_u32(self.core_abi)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let stamp = Self { ir_feature_mask: r.u64()?, feature_epoch: Digest32(r.array()?), core_abi: r.u32()? };
        stamp.check()?;
        Ok(stamp)
    }
}

/// Opt-in function schema. The stamp follows the record header, before the ordinary
/// function fields. A schema-1 reader refuses the record even when skipping diagnostics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StampedFnRecord<'a> {
    pub body: FnRecord<'a>,
    pub stamp: BodyFeatureStamp,
}

impl<'a> StampedFnRecord<'a> {
    pub const SCHEMA: u16 = 2;
    const DOMAIN: &'static [u8] = b"relax-object-v2\0";

    pub fn encoded_len(&self) -> Result<u64, WireError> {
        self.body.encoded_len()?.checked_add(BodyFeatureStamp::LEN as u64).ok_or(WireError::Overflow { field: "record length" })
    }

    fn write(&self, w: &mut impl WireWriter, object_id: &Digest32) -> Result<(), WireError> {
        RecordHeader { kind: RecordKind::Fn, flags: self.body.flags(), record_len: self.encoded_len()? }.write(w, Self::SCHEMA)?;
        self.stamp.encode(w)?;
        self.body.write_fields(w, object_id)
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.body.validate()?;
        self.stamp.check()?;
        self.write(w, &self.body.object_id)
    }

    /// Appends the record's encoding with its own [`Self::digest`] as its `object_id`, whatever
    /// that field holds, and returns the digest: each byte is written once.
    #[cfg(any(test, feature = "alloc"))]
    pub fn encode_with_digest(&self, out: &mut alloc::vec::Vec<u8>, sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Digest32, WireError> {
        self.body.validate()?;
        self.stamp.check()?;
        let need = to_usize(self.encoded_len()?, "record length")?;
        out.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: out.len(), need })?;
        let from = out.len();
        self.write(out, &Digest32::ZERO)?;
        let id = self.stored_digest(&out[from..], &self.body.fn_code_key, &self.body.cert_digest, sha256)?;
        out[from + RecordHeader::LEN + BodyFeatureStamp::LEN..][..Digest32::LEN].copy_from_slice(&id.0);
        Ok(id)
    }

    /// Structural checks only, for use after authenticating the containing block.
    /// [`FnRecord::diag_entries`] verifies the skipped tail on demand.
    pub fn decode_hot(bytes: &'a [u8]) -> Result<Self, WireError> {
        let (h, mut r) = record_reader(bytes, RecordKind::Fn, Self::SCHEMA)?;
        let stamp = BodyFeatureStamp::decode(&mut r)?;
        Ok(Self { stamp, body: FnRecord::read_fields(h, r)? })
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let rec = Self::decode_hot(bytes)?;
        rec.body.diag.check(Some(&rec.body))?;
        Ok(rec)
    }

    /// Before linking, check the receiver's ISA, available CPU features and epochs.
    /// The receiver supplies its target-specific digest of the indicated features
    /// including CoreAbi, or None for any unsupported feature.
    pub fn validate_for(&self, arch: TargetArch, available: u32, core_abi: u32,
        epoch: impl FnOnce(TargetArch, u64) -> Option<Digest32>) -> Result<(), WireError> {
        self.stamp.check()?;
        if self.body.target_arch != arch || available & !arch.abi_flags() != 0 || self.body.abi_flags & !available != 0 {
            return Err(WireError::Invalid { field: "body target" });
        }
        if self.stamp.core_abi != core_abi || epoch(arch, self.stamp.ir_feature_mask) != Some(self.stamp.feature_epoch) {
            return Err(WireError::Invalid { field: "body feature epoch" });
        }
        Ok(())
    }

    /// Use this identity for both installation and reload, including after a later
    /// tier wins election. It covers the stamp and every body byte with object_id zero, and
    /// no line table.
    #[cfg(any(test, feature = "alloc"))]
    pub fn digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        self.body.validate()?;
        self.object_digest(sha)
    }

    #[cfg(any(test, feature = "alloc"))]
    fn object_digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        let bare = self.without_lines();
        let mut v = digest_buffer(Self::DOMAIN, bare.encoded_len()?)?;
        bare.write(&mut v, &Digest32::ZERO)?;
        Ok(sha.sha256(&v))
    }

    /// The record as a pack stores it.
    pub fn without_lines(&self) -> Self { Self { body: self.body.without_lines(), ..*self } }

    /// The digest of the record `bytes` decoded to, as [`Self::digest`] gives it for a record of
    /// this family and certificate, without encoding it again.
    pub(crate) fn stored_digest(&self, bytes: &[u8], fn_code_key: &Digest32, cert_digest: &Digest32,
        sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Digest32, WireError> {
        self.stored_parts(bytes, Self::DOMAIN, [&Digest32::ZERO, fn_code_key, cert_digest], sha256)
    }

    /// The stored image of these decoded bytes, with a caller-supplied prefix and identity.
    /// Moving the last line entry out of the tail changes just two lengths and the tail CRC.
    pub(crate) fn stored_parts<T>(&self, bytes: &[u8], prefix: &[u8], ids: [&Digest32; 3],
        visit: impl FnOnce(&[&[u8]]) -> T) -> Result<T, WireError> {
        const IDS: usize = RecordHeader::LEN + BodyFeatureStamp::LEN;
        const REST: usize = IDS + 3 * Digest32::LEN;
        // The tail's length and checksum end the fixed part.
        const FIXED: usize = BodyFeatureStamp::LEN + FnRecord::FIXED_LEN;
        const TAIL: usize = FIXED - 12;
        let ids = ids.map(|id| id.0.as_slice());
        let kept = self.body.diag.without_lines();
        if self.body.diag.lines().is_empty() {
            return Ok(visit(&[prefix, &bytes[..IDS], ids[0], ids[1], ids[2], &bytes[REST..]]));
        }
        let kept_len = kept.wire_len()?;
        let end = bytes.len() - to_usize(self.body.diag.wire_len()? - kept_len, "diag length")?;
        let len = (end as u64).to_le_bytes();
        let (tail_len, crc) = (kept_len.to_le_bytes(), kept.crc().to_le_bytes());
        Ok(visit(&[prefix, &bytes[..RecordHeader::LEN - 8], &len, &bytes[RecordHeader::LEN..IDS], ids[0], ids[1], ids[2],
            &bytes[REST..TAIL], &tail_len, &crc, &bytes[FIXED..end]]))
    }

    /// Authenticate all bytes against the selected object. As in decode_hot,
    /// the tail's own CRC and grammar are checked when diagnostics are read.
    #[cfg(any(test, feature = "alloc"))]
    pub fn decode_verified(bytes: &'a [u8], selected: Digest32, sha: &impl crate::frame::Sha256) -> Result<Self, WireError> {
        Self::decode_verified_parts(bytes, selected, |parts| sha.sha256(&parts.concat()))
    }

    /// The digest of the record without its identity (object id, code key, certificate): records
    /// that agree on it differ in those 96 bytes and their line tables alone, and one stored copy
    /// serves them all through [`Self::decode_as`].
    #[cfg(any(test, feature = "alloc"))]
    pub fn body_digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        Self { body: FnRecord { fn_code_key: Digest32::ZERO, cert_digest: Digest32::ZERO, ..self.body }, ..*self }.object_digest(sha)
    }

    /// [`Self::body_digest`] of a record a pack stores, without decoding or copying it.
    pub fn stored_body_digest(bytes: &[u8], sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Digest32, WireError> {
        let at = RecordHeader::LEN + BodyFeatureStamp::LEN;
        let rest = bytes.get(at + 3 * Digest32::LEN..).ok_or(WireError::Truncated { at: bytes.len(), need: at + 3 * Digest32::LEN })?;
        Ok(sha256(&[Self::DOMAIN, &bytes[..at], &[0; 3 * Digest32::LEN], rest]))
    }

    /// Verify a stored record as the function a row selects: the digest covers the row's own
    /// identity in place of the stored one, which may be another function's. The record returned
    /// carries the row's identity.
    pub fn decode_as(bytes: &'a [u8], object_id: Digest32, fn_code_key: Digest32, cert_digest: Digest32,
        sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Self, WireError> {
        let rec = Self::decode_hot(bytes)?;
        if object_id.is_zero() || rec.stored_digest(bytes, &fn_code_key, &cert_digest, sha256)? != object_id {
            return Err(WireError::Invalid { field: "stamped object digest" });
        }
        Ok(Self { body: FnRecord { object_id, fn_code_key, cert_digest, ..rec.body }, ..rec })
    }

    /// Verify the original canonical bytes without re-encoding a record.
    /// The caller can feed each slice to the same SHA-256 state in order.
    pub fn decode_verified_parts(bytes: &'a [u8], selected: Digest32,
        sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Self, WireError> {
        let rec = Self::decode_hot(bytes)?;
        if rec.body.object_id != selected || rec.stored_digest(bytes, &rec.body.fn_code_key, &rec.body.cert_digest, sha256)? != selected {
            return Err(WireError::Invalid { field: "stamped object digest" });
        }
        Ok(rec)
    }
}

/// What a data object is to the receiver: how it is placed, whether it starts zeroed, and
/// whether each thread has its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum DataKind {
    /// Immutable bytes (constants, promoted values, string literals).
    Rodata = 1,
    /// An immutable vtable.
    Vtable = 2,
    /// A mutable static's initial image.
    Data = 3,
    /// A zero-filled mutable static.
    Bss = 4,
    /// A thread-local's initial image.
    Tls = 5,
    /// A zero-filled thread-local.
    TlsBss = 6,
}

impl DataKind {
    pub fn from_u16(v: u16) -> Result<Self, WireError> {
        match v {
            1 => Ok(DataKind::Rodata),
            2 => Ok(DataKind::Vtable),
            3 => Ok(DataKind::Data),
            4 => Ok(DataKind::Bss),
            5 => Ok(DataKind::Tls),
            6 => Ok(DataKind::TlsBss),
            tag => Err(WireError::UnknownTag { field: "data kind", tag: tag as u64 }),
        }
    }

    /// Whether the object starts as zeros (no image, no relocations).
    pub const fn zero_filled(self) -> bool {
        matches!(self, DataKind::Bss | DataKind::TlsBss)
    }
}

/// One unlinked data object. Relocations name symbols by identity, so objects pointing at each
/// other (cycles included) are placed first and patched after: no record contains another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DataRecord<'a> {
    /// The object's identity: a content digest for immutable data, an allocation site for
    /// mutable storage (never merged by bytes).
    pub data_id: Digest32,
    pub kind: DataKind,
    /// A power of two; `size` is a multiple of it.
    pub align: u32,
    pub size: u64,
    /// The initial image (`size` bytes, every patched word zeroed); empty when zero-filled.
    pub init: &'a [u8],
    pub syms: Table<'a, Digest32>,
    /// Pointer words (`Pool64`) and 32-bit immediates (`Imm32`) to patch.
    pub relocs: Table<'a, WireReloc>,
    pub diag: DiagTail<'a>,
}

impl<'a> DataRecord<'a> {
    pub const FIXED_LEN: usize = 82;

    pub fn encoded_len(&self) -> Result<u64, WireError> {
        [self.init.len() as u64, self.syms.wire_len()?, self.relocs.wire_len()?, self.diag.wire_len()?]
            .into_iter()
            .try_fold(DataRecord::FIXED_LEN as u64, |n, len| n.checked_add(len))
            .ok_or(WireError::Overflow { field: "record length" })
    }

    /// Checks every rule a decoded record satisfies (what [`DataRecord::encode`] refuses).
    pub fn validate(&self) -> Result<(), WireError> {
        self.check_hot()?;
        self.diag.check(None)
    }

    fn check_hot(&self) -> Result<(), WireError> {
        if self.data_id.is_zero() {
            return Err(WireError::Invalid { field: "data id" });
        }
        if !self.align.is_power_of_two() {
            return Err(WireError::Invalid { field: "data align" });
        }
        if self.size % self.align as u64 != 0 {
            return Err(WireError::Misaligned { field: "data size" });
        }
        if self.kind.zero_filled() {
            if !self.init.is_empty() {
                return Err(WireError::Invalid { field: "zero-filled image" });
            }
            if !self.relocs.is_empty() {
                return Err(WireError::Invalid { field: "zero-filled relocation" });
            }
        } else if self.init.len() as u64 != self.size {
            return Err(WireError::Invalid { field: "data image length" });
        }
        check_syms(&self.syms)?;
        check_relocs(&self.relocs, self.init, self.syms.len(), None)
    }

    /// Writes the record, checked first.
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.validate()?;
        self.write(w, &self.data_id)
    }

    fn write(&self, w: &mut impl WireWriter, data_id: &Digest32) -> Result<(), WireError> {
        RecordHeader { kind: RecordKind::Data, flags: 0, record_len: self.encoded_len()? }.write(w, RECORD_SCHEMA)?;
        w.put(&data_id.0)?;
        w.put_u16(self.kind as u16)?;
        w.put_u32(self.align)?;
        w.put_u64(self.size)?;
        w.put_u32(self.syms.count("symbol count")?)?;
        w.put_u32(self.relocs.count("relocation count")?)?;
        w.put_u64(self.diag.wire_len()?)?;
        w.put_u32(self.diag.crc())?;
        w.put(self.init)?;
        self.syms.write(w)?;
        self.relocs.write(w)?;
        self.diag.write(w)
    }

    /// The record `bytes` hold exactly, every rule checked.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let rec = DataRecord::decode_hot(bytes)?;
        rec.diag.check(None)?;
        Ok(rec)
    }

    /// Verify the canonical content without re-encoding. A mutable object
    /// can have a storage identity distinct from its content digest. Callers
    /// check that identity separately against the requested initializer.
    pub fn decode_verified_parts(bytes: &'a [u8], digest: Digest32,
        sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<Self, WireError> {
        let (rec, actual) = Self::decode_with_digest(bytes, sha256)?;
        if actual != digest { return Err(WireError::Invalid { field: "initializer digest" }); }
        Ok(rec)
    }

    /// Check the entire encoded record and hash its content with the storage
    /// identity zeroed, just as in [`DataRecord::digest`].
    pub fn decode_with_digest(bytes: &'a [u8], sha256: impl FnOnce(&[&[u8]]) -> Digest32) -> Result<(Self, Digest32), WireError> {
        let rec = Self::decode(bytes)?;
        let at = RecordHeader::LEN;
        let parts: [&[u8]; 4] = [DIGEST_DOMAIN, &bytes[..at], &Digest32::ZERO.0, &bytes[at + Digest32::LEN..]];
        Ok((rec, sha256(&parts)))
    }

    /// [`DataRecord::decode`] without reading the diagnostic tail past its length.
    pub fn decode_hot(bytes: &'a [u8]) -> Result<Self, WireError> {
        let (_, mut r) = record_reader(bytes, RecordKind::Data, RECORD_SCHEMA)?;
        let data_id = Digest32(r.array()?);
        let kind = DataKind::from_u16(r.u16()?)?;
        let align = r.u32()?;
        let size = r.u64()?;
        let n_syms = r.u32()?;
        let n_relocs = r.u32()?;
        let diag_len = r.u64()?;
        let diag_crc = r.u32()?;
        let init = r.take(if kind.zero_filled() { 0 } else { to_usize(size, "data size")? })?;
        let syms = Table::read(&mut r, n_syms, "symbol table")?;
        let relocs = Table::read(&mut r, n_relocs, "relocation table")?;
        let diag = DiagTail::read(&mut r, diag_len, diag_crc)?;
        r.finish()?;
        let rec = DataRecord { data_id, kind, align, size, init, syms, relocs, diag };
        rec.check_hot()?;
        Ok(rec)
    }

    /// The diagnostic tail's entries, the tail checked first.
    pub fn diag_entries(&self) -> Result<DiagIter<'a>, WireError> {
        self.diag.check(None)?;
        Ok(self.diag.entries())
    }

    /// The record's content digest, as [`FnRecord::digest`] with `data_id` zeroed. Immutable
    /// data outside pointer cycles may be named by it; a cycle's members and mutable storage
    /// are named otherwise.
    #[cfg(any(test, feature = "alloc"))]
    pub fn digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        self.validate()?;
        let mut v = digest_buffer(DIGEST_DOMAIN, self.encoded_len()?)?;
        self.write(&mut v, &Digest32::ZERO)?;
        Ok(sha.sha256(&v))
    }
}

/// A record of either kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Record<'a> {
    Fn(FnRecord<'a>),
    Data(DataRecord<'a>),
}

impl<'a> Record<'a> {
    /// The record `bytes` hold exactly, of the kind its header names, every rule checked.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        match RecordHeader::peek(bytes)?.kind {
            RecordKind::Fn => FnRecord::decode(bytes).map(Record::Fn),
            RecordKind::Data => DataRecord::decode(bytes).map(Record::Data),
        }
    }

    /// [`Record::decode`] without reading the diagnostic tail past its length.
    pub fn decode_hot(bytes: &'a [u8]) -> Result<Self, WireError> {
        match RecordHeader::peek(bytes)?.kind {
            RecordKind::Fn => FnRecord::decode_hot(bytes).map(Record::Fn),
            RecordKind::Data => DataRecord::decode_hot(bytes).map(Record::Data),
        }
    }

    pub fn kind(&self) -> RecordKind {
        match self {
            Record::Fn(_) => RecordKind::Fn,
            Record::Data(_) => RecordKind::Data,
        }
    }

    /// The record's identity (`object_id` or `data_id`).
    pub fn id(&self) -> Digest32 {
        match self {
            Record::Fn(f) => f.object_id,
            Record::Data(d) => d.data_id,
        }
    }

    pub fn encoded_len(&self) -> Result<u64, WireError> {
        match self {
            Record::Fn(f) => f.encoded_len(),
            Record::Data(d) => d.encoded_len(),
        }
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Record::Fn(f) => f.encode(w),
            Record::Data(d) => d.encode(w),
        }
    }

    #[cfg(any(test, feature = "alloc"))]
    pub fn digest(&self, sha: &impl crate::frame::Sha256) -> Result<Digest32, WireError> {
        match self {
            Record::Fn(f) => f.digest(sha),
            Record::Data(d) => d.digest(sha),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::tests::test_digest;
    use crate::types::{LoweringMode, RelocRole, TierRank};
    use alloc::vec::Vec;

    pub(crate) fn d(b: u8) -> Digest32 {
        Digest32([b; 32])
    }

    pub(crate) fn verdict() -> TierVerdict {
        TierVerdict {
            rank: TierRank::O3Baseline,
            mode: LoweringMode::Normal,
            verified: true,
            provisional: false,
            counting_eligible: true,
            capped: false,
            profile_present: false,
            profile_gen: 0,
        }
    }

    fn reloc(off: u32, field: RelocField, role: RelocRole, local: u32, addend: i64) -> WireReloc {
        WireReloc { off, field, role, local, addend }
    }

    /// An arm64 body: six instructions, then an 8-byte pool word at 24 (zeroed under its reloc).
    pub(crate) const A64_CODE: [u8; 32] = [
        0xfd, 0x7b, 0xbf, 0xa9, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x91, 0x00, 0x00, 0x00, 0x94, //
        0xfd, 0x7b, 0xc1, 0xa8, 0xc0, 0x03, 0x5f, 0xd6, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    pub(crate) const A64_SYMS: [Digest32; 3] = [SELF_SYM, Digest32([0x11; 32]), Digest32([0x22; 32])];
    pub(crate) const A64_RELOCS: [WireReloc; 5] = [
        WireReloc { off: 0, field: RelocField::Note, role: RelocRole::Sym, local: 1, addend: 0 },
        WireReloc { off: 4, field: RelocField::A64Adrp, role: RelocRole::Sym, local: 1, addend: 16 },
        WireReloc { off: 8, field: RelocField::A64AddLo12, role: RelocRole::Sym, local: 1, addend: 16 },
        WireReloc { off: 12, field: RelocField::A64Branch26, role: RelocRole::Call, local: 2, addend: 0 },
        WireReloc { off: 24, field: RelocField::Pool64, role: RelocRole::Slot, local: WireReloc::NO_LOCAL, addend: -8 },
    ];
    pub(crate) const PC_MAP: [u8; 36] = [
        0, 0, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, //
        8, 0, 0, 0, 101, 0, 0, 0, 0, 0, 0, 0, //
        16, 0, 0, 0, 102, 0, 0, 0, 0, 0, 0, 0,
    ];
    pub(crate) const DIAG: [DiagEntry<'static>; 3] = [
        DiagEntry { kind: DiagKind::Name, bytes: b"core::ptr::drop_in_place" },
        DiagEntry { kind: DiagKind::PcMap, bytes: &PC_MAP },
        DiagEntry { kind: DiagKind::Note, bytes: b"inlined 2" },
    ];

    /// An arm64 function record with every optional part, its id still a placeholder.
    pub(crate) fn a64_record() -> FnRecord<'static> {
        FnRecord {
            object_id: d(0x01),
            fn_code_key: d(0xf1),
            cert_digest: d(0xc1),
            verdict: verdict(),
            target_arch: TargetArch::Aarch64,
            abi_flags: ABI_A64_LSE,
            code_align: 16,
            frame_size: 48,
            entry_off: 0,
            text_len: 24,
            code: &A64_CODE,
            syms: Table::new(&A64_SYMS),
            relocs: Table::new(&A64_RELOCS),
            unwind: &[0xa5, 0, 0, 0, 0x10, 0, 0, 0],
            part: Some(FnPart { offset: 16, unwind: &[0xa5, 0, 0, 0] }),
            diag: DiagTail::new(&DIAG),
        }
    }

    /// `r` with `object_id` set to its digest, as a producer writes it.
    pub(crate) fn sealed(mut r: FnRecord<'_>) -> FnRecord<'_> {
        r.object_id = r.digest(&test_digest).unwrap();
        r
    }

    pub(crate) const RO_IMAGE: [u8; 24] = *b"hello\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    pub(crate) const RO_SYMS: [Digest32; 2] = [SELF_SYM, Digest32([0x33; 32])];
    pub(crate) const RO_RELOCS: [WireReloc; 2] = [
        WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 4 },
        WireReloc { off: 16, field: RelocField::Pool64, role: RelocRole::Sym, local: 0, addend: 0 },
    ];

    /// Read-only data pointing at another object and at itself.
    pub(crate) fn ro_record() -> DataRecord<'static> {
        DataRecord {
            data_id: d(0xd1),
            kind: DataKind::Rodata,
            align: 8,
            size: 24,
            init: &RO_IMAGE,
            syms: Table::new(&RO_SYMS),
            relocs: Table::new(&RO_RELOCS),
            diag: DiagTail::new(&[DiagEntry { kind: DiagKind::Name, bytes: b"GREETING" }]),
        }
    }

    fn encode_fn(r: &FnRecord<'_>) -> Vec<u8> {
        let mut v = Vec::new();
        r.encode(&mut v).unwrap();
        v
    }

    fn encode_data(r: &DataRecord<'_>) -> Vec<u8> {
        let mut v = Vec::new();
        r.encode(&mut v).unwrap();
        v
    }

    fn fn_err(f: impl FnOnce(&mut FnRecord<'static>)) -> WireError {
        let mut r = a64_record();
        f(&mut r);
        let e = r.validate().unwrap_err();
        assert_eq!(r.encode(&mut Vec::new()), Err(e), "encode refuses what validate refuses");
        e
    }

    fn data_err(f: impl FnOnce(&mut DataRecord<'static>)) -> WireError {
        let mut r = ro_record();
        f(&mut r);
        let e = r.validate().unwrap_err();
        assert_eq!(r.encode(&mut Vec::new()), Err(e), "encode refuses what validate refuses");
        e
    }

    /// The function record's bytes laid out field by field, independently of the encoder.
    fn golden_fn_bytes(r: &FnRecord<'_>) -> Vec<u8> {
        let mut diag = Vec::new();
        for e in DIAG {
            diag.extend_from_slice(&(e.kind as u16).to_le_bytes());
            diag.extend_from_slice(&(e.bytes.len() as u64).to_le_bytes());
            diag.extend_from_slice(e.bytes);
        }
        let mut b = Vec::new();
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        let len = 203 + 32 + 3 * 32 + 5 * 18 + 8 + 4 + diag.len();
        b.extend_from_slice(&(len as u64).to_le_bytes());
        b.extend_from_slice(&r.object_id.0);
        b.extend_from_slice(&[0xf1; 32]);
        b.extend_from_slice(&[0xc1; 32]);
        b.extend_from_slice(&[3, 0, 1 | 4]);
        b.extend_from_slice(&0u64.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&48u32.to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        b.extend_from_slice(&24u64.to_le_bytes());
        b.extend_from_slice(&32u64.to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&5u32.to_le_bytes());
        b.extend_from_slice(&8u64.to_le_bytes());
        b.extend_from_slice(&16u64.to_le_bytes());
        b.extend_from_slice(&4u64.to_le_bytes());
        b.extend_from_slice(&(diag.len() as u64).to_le_bytes());
        b.extend_from_slice(&crate::codec::crc32_ieee(&diag).to_le_bytes());
        assert_eq!(b.len(), FnRecord::FIXED_LEN);
        b.extend_from_slice(&A64_CODE);
        for s in A64_SYMS {
            b.extend_from_slice(&s.0);
        }
        for r in A64_RELOCS {
            b.extend_from_slice(&r.off.to_le_bytes());
            b.extend_from_slice(&[r.field as u8, r.role as u8]);
            b.extend_from_slice(&r.local.to_le_bytes());
            b.extend_from_slice(&r.addend.to_le_bytes());
        }
        b.extend_from_slice(&[0xa5, 0, 0, 0, 0x10, 0, 0, 0]);
        b.extend_from_slice(&[0xa5, 0, 0, 0]);
        b.extend_from_slice(&diag);
        assert_eq!(b.len(), len);
        b
    }

    #[test]
    fn fn_record_golden_bytes_and_round_trip() {
        let r = sealed(a64_record());
        let bytes = encode_fn(&r);
        assert_eq!(bytes, golden_fn_bytes(&r));
        assert_eq!(r.encoded_len(), Ok(bytes.len() as u64));
        let back = FnRecord::decode(&bytes).unwrap();
        assert_eq!(back, r);
        assert_eq!(encode_fn(&back), bytes, "decoded records re-encode to their bytes");
        assert_eq!(FnRecord::decode_hot(&bytes), Ok(r));
        assert_eq!(back.digest(&test_digest), Ok(r.object_id));
        assert_eq!(back.diag_entries().unwrap().collect::<Vec<_>>(), DIAG);
        assert_eq!(back.relocs.iter().collect::<Vec<_>>(), A64_RELOCS);
        assert_eq!(back.syms.get(2), Some(d(0x22)));
        assert_eq!(back.syms.get(3), None);
        assert_eq!(RecordHeader::peek(&bytes), Ok(RecordHeader { kind: RecordKind::Fn, flags: FnRecord::PART, record_len: bytes.len() as u64 }));
        assert_eq!(Record::decode(&bytes), Ok(Record::Fn(r)));

        // without the optional parts
        let bare = FnRecord { part: None, diag: DiagTail::EMPTY, unwind: &[], ..a64_record() };
        let bytes = encode_fn(&bare);
        assert_eq!(bytes.len(), 203 + 32 + 96 + 90);
        assert_eq!(&bytes[4..8], &[0; 4], "no part flag");
        assert_eq!(FnRecord::decode(&bytes), Ok(bare));
    }

    #[test]
    fn data_record_round_trip_every_kind() {
        let r = ro_record();
        let bytes = encode_data(&r);
        assert_eq!(bytes.len(), 82 + 24 + 64 + 36 + 18);
        assert_eq!(&bytes[48..50], &1u16.to_le_bytes());
        assert_eq!(&bytes[50..54], &8u32.to_le_bytes());
        assert_eq!(&bytes[54..62], &24u64.to_le_bytes());
        assert_eq!(&bytes[82..106], &RO_IMAGE);
        assert_eq!(DataRecord::decode(&bytes), Ok(r));
        let content = r.digest(&test_digest).unwrap();
        let hash = |parts: &[&[u8]]| test_digest(&parts.concat());
        assert_eq!(DataRecord::decode_verified_parts(&bytes, content, hash), Ok(r));
        let mut damaged = bytes.clone();
        damaged[DataRecord::FIXED_LEN] ^= 1;
        assert!(DataRecord::decode_verified_parts(&damaged, content, hash).is_err());
        assert_eq!(Record::decode(&bytes).map(|r| (r.kind(), r.id())), Ok((RecordKind::Data, d(0xd1))));
        for kind in [DataKind::Rodata, DataKind::Vtable, DataKind::Data, DataKind::Tls] {
            let r = DataRecord { kind, ..ro_record() };
            assert_eq!(DataRecord::decode(&encode_data(&r)), Ok(r));
            let other = DataRecord { data_id: d(9), ..r };
            assert_eq!(DataRecord::decode_with_digest(&encode_data(&other), hash), Ok((other, r.digest(&test_digest).unwrap())));
        }
        for kind in [DataKind::Bss, DataKind::TlsBss] {
            let r = DataRecord { kind, size: 4096, align: 64, init: &[], relocs: Table::default(), ..ro_record() };
            let bytes = encode_data(&r);
            assert_eq!(bytes.len(), 82 + 64 + 18, "a zero-filled object stores no image");
            assert_eq!(DataRecord::decode(&bytes), Ok(r));
        }
        let zst = DataRecord { size: 0, align: 1, init: &[], syms: Table::default(), relocs: Table::default(), diag: DiagTail::EMPTY, ..ro_record() };
        assert_eq!(DataRecord::decode(&encode_data(&zst)), Ok(zst));
    }

    #[test]
    fn fn_record_rules() {
        let inv = |field| WireError::Invalid { field };
        assert_eq!(fn_err(|r| r.object_id = Digest32::ZERO), inv("object id"));
        assert_eq!(fn_err(|r| r.fn_code_key = Digest32::ZERO), inv("fn code key"));
        assert_eq!(fn_err(|r| r.cert_digest = Digest32::ZERO), inv("cert digest"));
        assert_eq!(fn_err(|r| r.verdict.profile_gen = 3), inv("tier profile"));
        assert_eq!(fn_err(|r| r.abi_flags = ABI_X64_AVX2), WireError::Reserved { field: "abi flags" });
        assert_eq!(fn_err(|r| r.abi_flags = 1 << 31), WireError::Reserved { field: "abi flags" });
        assert_eq!(fn_err(|r| r.code_align = 12), inv("code align"));
        assert_eq!(fn_err(|r| r.code_align = 2), inv("code align"), "below an arm64 instruction");
        assert_eq!(fn_err(|r| r.text_len = 0), WireError::OutOfBounds { field: "text length" });
        assert_eq!(fn_err(|r| r.text_len = 36), WireError::OutOfBounds { field: "text length" });
        assert_eq!(fn_err(|r| r.text_len = 22), WireError::Misaligned { field: "text length" });
        assert_eq!(fn_err(|r| r.entry_off = 24), WireError::OutOfBounds { field: "entry offset" });
        assert_eq!(fn_err(|r| r.entry_off = 2), WireError::Misaligned { field: "entry offset" });
        assert_eq!(fn_err(|r| r.part = Some(FnPart { offset: 0, unwind: &[] })), WireError::OutOfBounds { field: "part offset" });
        assert_eq!(fn_err(|r| r.part = Some(FnPart { offset: 24, unwind: &[] })), WireError::OutOfBounds { field: "part offset" });
        assert_eq!(fn_err(|r| r.part = Some(FnPart { offset: 18, unwind: &[] })), WireError::Misaligned { field: "part offset" });
        static DESCENDING: [Digest32; 3] = [SELF_SYM, Digest32([0x22; 32]), Digest32([0x11; 32])];
        assert_eq!(fn_err(|r| r.syms = Table::new(&DESCENDING)), inv("symbol order"));
        static REPEATED: [Digest32; 3] = [SELF_SYM, Digest32([0x11; 32]), Digest32([0x11; 32])];
        assert_eq!(fn_err(|r| r.syms = Table::new(&REPEATED)), inv("duplicate symbol"));
        assert_eq!(fn_err(|r| r.syms = Table::new(&A64_SYMS[..2])), WireError::OutOfBounds { field: "reloc symbol" });
        assert_eq!(fn_err(|r| r.diag = DiagTail::new(&[DiagEntry { kind: DiagKind::Note, bytes: b"x" }, DiagEntry { kind: DiagKind::Name, bytes: b"y" }])), inv("diag order"));

        static OOB: [WireReloc; 1] = [WireReloc { off: 28, field: RelocField::Pool64, role: RelocRole::Sym, local: 0, addend: 0 }];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&OOB)), WireError::OutOfBounds { field: "reloc site" });
        static X64: [WireReloc; 1] = [WireReloc { off: 4, field: RelocField::X64Rel32, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&X64)), inv("reloc field for target"));
        static NOTE: [WireReloc; 1] = [WireReloc { off: 4, field: RelocField::Note, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&NOTE)), inv("note offset"));
        static ODD: [WireReloc; 1] = [WireReloc { off: 6, field: RelocField::A64AddLo12, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&ODD)), WireError::Misaligned { field: "reloc site" });
        static UNSORTED: [WireReloc; 2] = [
            WireReloc { off: 8, field: RelocField::A64AddLo12, role: RelocRole::Sym, local: 1, addend: 0 },
            WireReloc { off: 4, field: RelocField::A64Adrp, role: RelocRole::Sym, local: 1, addend: 0 },
        ];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&UNSORTED)), inv("relocation order"));
        static TWICE: [WireReloc; 2] = [A64_RELOCS[1], A64_RELOCS[1]];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&TWICE)), inv("duplicate relocation"));
        static OVERLAP: [WireReloc; 2] = [
            WireReloc { off: 4, field: RelocField::A64MovzMovk, role: RelocRole::Sym, local: 1, addend: 0 },
            WireReloc { off: 8, field: RelocField::A64AddLo12, role: RelocRole::Sym, local: 1, addend: 0 },
        ];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&OVERLAP)), WireError::Overlap { first: 0, second: 1 });
        static LINKED: [WireReloc; 1] = [WireReloc { off: 16, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(fn_err(|r| r.relocs = Table::new(&LINKED)), inv("reloc placeholder"), "a linked pool word is refused");
        // x64 code sees its own fields, any alignment
        let x64_relocs = [reloc(24, RelocField::X64Rel32, RelocRole::Sym, 1, -4)];
        let x64 = FnRecord { target_arch: TargetArch::X86_64, abi_flags: ABI_X64_AVX2 | ABI_X64_BMI2, code_align: 1, text_len: 23, entry_off: 3,
            part: Some(FnPart { offset: 17, unwind: &[] }), relocs: Table::new(&x64_relocs), ..a64_record() };
        assert_eq!(FnRecord::decode(&encode_fn(&x64)), Ok(x64));
        static A64_ON_X64: [WireReloc; 1] = [WireReloc { off: 4, field: RelocField::A64Adrp, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(FnRecord { relocs: Table::new(&A64_ON_X64), ..x64 }.validate(), Err(inv("reloc field for target")));
    }

    #[test]
    fn one_pass_gives_the_digest_and_the_bytes_of_two() {
        use crate::v3::{LineRow, Lines};
        let sha = |parts: &[&[u8]]| test_digest(&parts.concat());
        let stamp = BodyFeatureStamp { ir_feature_mask: 0x101, feature_epoch: d(5), core_abi: 7 };
        let row = LineRow { pc: 4, site: 0, file: 0, line: 3, column: 1 };
        let table = crate::lines::FunctionLines { strings: alloc::vec!["a.rs".into()], lines: Lines { sites: Vec::new(), rows: alloc::vec![row] } }
            .encode(TargetArch::Aarch64, 24).unwrap();
        let whole = a64_record();
        let bare = FnRecord { diag: DiagTail::EMPTY, syms: Table::new(&[]), relocs: Table::new(&[]), part: None, ..whole };
        for body in [whole, bare, FnRecord { diag: whole.diag.with_lines(&table), ..whole }, FnRecord { diag: bare.diag.with_lines(&table), ..bare }] {
            let mut rec = StampedFnRecord { body, stamp };
            let mut once = b"before".to_vec();
            let id = rec.encode_with_digest(&mut once, sha).unwrap();
            assert_eq!(rec.digest(&test_digest), Ok(id));
            rec.body.object_id = id;
            let mut twice = b"before".to_vec();
            rec.encode(&mut twice).unwrap();
            assert_eq!(once, twice);
            assert_eq!(StampedFnRecord::decode_verified_parts(&once[6..], id, sha), Ok(rec));
        }
        let refused = StampedFnRecord { body: FnRecord { entry_off: 3, ..whole }, stamp };
        let unstamped = StampedFnRecord { body: whole, stamp: BodyFeatureStamp { core_abi: 0, ..stamp } };
        for bad in [refused, unstamped] {
            let mut out = b"before".to_vec();
            assert_eq!(bad.encode_with_digest(&mut out, sha), Err(bad.digest(&test_digest).unwrap_err()));
            assert_eq!(out, b"before");
        }
    }

    #[test]
    fn a_dotprod_body_links_only_on_a_dotprod_receiver() {
        let dot = FnRecord { abi_flags: ABI_A64_LSE | ABI_A64_DOTPROD, ..a64_record() };
        assert_eq!(FnRecord::decode(&encode_fn(&dot)), Ok(dot));
        let stamp = BodyFeatureStamp { ir_feature_mask: 0x101, feature_epoch: d(5), core_abi: 7 };
        let epoch = |arch, mask| (arch == TargetArch::Aarch64 && mask == 0x101).then_some(d(5));
        let rec = StampedFnRecord { body: sealed(dot), stamp };
        assert_eq!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE, 7, epoch), Err(WireError::Invalid { field: "body target" }));
        assert_eq!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE | ABI_A64_DOTPROD, 7, epoch), Ok(()));
        // an LSE-only body still links on a receiver with both
        let lse = StampedFnRecord { body: sealed(a64_record()), stamp };
        assert_eq!(lse.validate_for(TargetArch::Aarch64, ABI_A64_LSE | ABI_A64_DOTPROD, 7, epoch), Ok(()));
        assert_eq!(fn_err(|r| r.abi_flags = ABI_A64_DOTPROD << 1), WireError::Reserved { field: "abi flags" });
    }

    #[test]
    fn an_avx512bw_body_links_only_on_an_avx512bw_receiver() {
        let relocs = [reloc(24, RelocField::X64Rel32, RelocRole::Sym, 1, -4)];
        let bw = FnRecord { target_arch: TargetArch::X86_64, abi_flags: ABI_X64_AVX512 | ABI_X64_AVX512BW | ABI_X64_AVX512DQ, code_align: 1, text_len: 23,
            entry_off: 3, part: Some(FnPart { offset: 17, unwind: &[] }), relocs: Table::new(&relocs), ..a64_record() };
        assert_eq!(FnRecord::decode(&encode_fn(&bw)), Ok(bw));
        let stamp = BodyFeatureStamp { ir_feature_mask: 0x101, feature_epoch: d(5), core_abi: 7 };
        let epoch = |arch, mask| (arch == TargetArch::X86_64 && mask == 0x101).then_some(d(5));
        let rec = StampedFnRecord { body: sealed(bw), stamp };
        let base = ABI_X64_AVX | ABI_X64_AVX2 | ABI_X64_FMA;
        let target = Err(WireError::Invalid { field: "body target" });
        assert_eq!(rec.validate_for(TargetArch::X86_64, base, 7, epoch), target, "an AVX2-only receiver");
        assert_eq!(rec.validate_for(TargetArch::X86_64, base | ABI_X64_AVX512, 7, epoch), target, "an AVX-512F+VL-only receiver");
        assert_eq!(rec.validate_for(TargetArch::X86_64, base | ABI_X64_AVX512 | ABI_X64_AVX512BW, 7, epoch), target, "a receiver without DQ");
        assert_eq!(rec.validate_for(TargetArch::X86_64, base | ABI_X64_AVX512 | ABI_X64_AVX512BW | ABI_X64_AVX512DQ, 7, epoch), Ok(()));
        // a BW body needs BW, however much else the receiver has
        let only_bw = StampedFnRecord { body: sealed(FnRecord { abi_flags: ABI_X64_AVX512BW, ..bw }), stamp };
        assert_eq!(only_bw.validate_for(TargetArch::X86_64, base | ABI_X64_AVX512 | ABI_X64_AVX512DQ, 7, epoch), target);
        assert_eq!(only_bw.validate_for(TargetArch::X86_64, ABI_X64_AVX512BW, 7, epoch), Ok(()));
        // the bits are x86-64 only; the next bit up is reserved
        assert_eq!(rec.validate_for(TargetArch::Aarch64, ABI_A64_LSE | ABI_X64_AVX512BW, 7, epoch), target);
        assert_eq!(fn_err(|r| r.abi_flags = ABI_X64_AVX512BW), WireError::Reserved { field: "abi flags" });
        assert_eq!(fn_err(|r| r.abi_flags = ABI_X64_AVX512DQ), WireError::Reserved { field: "abi flags" });
        let x64_err = |flags| FnRecord { abi_flags: flags, ..bw }.validate();
        assert_eq!(x64_err(ABI_X64_AVX512DQ << 1), Err(WireError::Reserved { field: "abi flags" }));
        assert_eq!(x64_err(ABI_A64_LSE), Err(WireError::Reserved { field: "abi flags" }));
    }

    #[test]
    fn data_record_rules() {
        let inv = |field| WireError::Invalid { field };
        assert_eq!(data_err(|r| r.data_id = Digest32::ZERO), inv("data id"));
        assert_eq!(data_err(|r| r.align = 0), inv("data align"));
        assert_eq!(data_err(|r| r.align = 24), inv("data align"));
        assert_eq!(data_err(|r| r.align = 16), WireError::Misaligned { field: "data size" });
        assert_eq!(data_err(|r| r.size = 32), inv("data image length"));
        assert_eq!(data_err(|r| r.init = &RO_IMAGE[..16]), inv("data image length"));
        assert_eq!(data_err(|r| r.kind = DataKind::Bss), inv("zero-filled image"));
        assert_eq!(data_err(|r| {
            r.kind = DataKind::TlsBss;
            r.init = &[];
        }), inv("zero-filled relocation"));
        static CODE_FIELD: [WireReloc; 1] = [WireReloc { off: 8, field: RelocField::X64Rel32, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(data_err(|r| r.relocs = Table::new(&CODE_FIELD)), inv("data reloc field"));
        static NOTE: [WireReloc; 1] = [WireReloc { off: 0, field: RelocField::Note, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(data_err(|r| r.relocs = Table::new(&NOTE)), inv("data reloc field"));
        static OVER: [WireReloc; 2] = [
            WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 0 },
            WireReloc { off: 12, field: RelocField::Imm32, role: RelocRole::Sym, local: 1, addend: 0 },
        ];
        assert_eq!(data_err(|r| r.relocs = Table::new(&OVER)), WireError::Overlap { first: 0, second: 1 });
        static ON_TEXT: [WireReloc; 1] = [WireReloc { off: 0, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(data_err(|r| r.relocs = Table::new(&ON_TEXT)), inv("reloc placeholder"));
        static PAST: [WireReloc; 1] = [WireReloc { off: 20, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 0 }];
        assert_eq!(data_err(|r| r.relocs = Table::new(&PAST)), WireError::OutOfBounds { field: "reloc site" });
        static FAR: [WireReloc; 1] = [WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Sym, local: 2, addend: 0 }];
        assert_eq!(data_err(|r| r.relocs = Table::new(&FAR)), WireError::OutOfBounds { field: "reloc symbol" });
        let pc = [DiagEntry { kind: DiagKind::PcMap, bytes: &PC_MAP[..12] }];
        assert_eq!(DataRecord { diag: DiagTail::new(&pc), ..ro_record() }.validate(), Err(inv("data pc map")));
    }

    #[test]
    fn header_kind_schema_flags_and_length_are_checked() {
        let bytes = encode_fn(&sealed(a64_record()));
        let with = |at: usize, v: &[u8]| {
            let mut b = bytes.clone();
            b[at..at + v.len()].copy_from_slice(v);
            b
        };
        assert_eq!(FnRecord::decode(&with(0, &2u16.to_le_bytes())), Err(WireError::Reserved { field: "record flags" }), "no part flag on data");
        assert_eq!(FnRecord::decode(&with(0, &7u16.to_le_bytes())), Err(WireError::UnknownTag { field: "record kind", tag: 7 }));
        assert_eq!(FnRecord::decode(&with(2, &2u16.to_le_bytes())), Err(WireError::BadVersion { found: 2 }));
        assert_eq!(FnRecord::decode(&with(4, &3u32.to_le_bytes())), Err(WireError::Reserved { field: "record flags" }));
        assert_eq!(FnRecord::decode(&with(4, &0u32.to_le_bytes())), Err(WireError::Reserved { field: "part fields" }));
        assert_eq!(FnRecord::decode(&with(8, &202u64.to_le_bytes())), Err(WireError::Invalid { field: "record length" }));
        let n = bytes.len();
        assert_eq!(FnRecord::decode(&with(8, &(n as u64 + 3).to_le_bytes())), Err(WireError::Truncated { at: n, need: 3 }));
        assert_eq!(FnRecord::decode(&with(8, &(n as u64 - 3).to_le_bytes())), Err(WireError::Trailing { at: n - 3, left: 3 }));
        for len in 0..n {
            assert!(FnRecord::decode(&bytes[..len]).is_err(), "prefix {len}");
            assert!(Record::decode(&bytes[..len]).is_err(), "prefix {len}");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(FnRecord::decode(&long), Err(WireError::Trailing { at: n, left: 1 }));
        // a length field that disagrees with the record's length
        assert!(matches!(FnRecord::decode(&with(151, &33u64.to_le_bytes())), Err(WireError::Trailing { .. } | WireError::Truncated { .. })));
        assert_eq!(FnRecord::decode(&with(159, &u32::MAX.to_le_bytes())), Err(WireError::Truncated { at: 235, need: u32::MAX as usize * 32 }));
        assert_eq!(FnRecord::decode(&with(123, &3u16.to_le_bytes())), Err(WireError::UnknownTag { field: "target arch", tag: 3 }));
        let data = encode_data(&ro_record());
        assert_eq!(FnRecord::decode(&data), Err(WireError::Invalid { field: "record kind" }));
        assert_eq!(DataRecord::decode(&bytes), Err(WireError::Invalid { field: "record kind" }));
        let mut d2 = data.clone();
        d2[48..50].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(DataRecord::decode(&d2), Err(WireError::UnknownTag { field: "data kind", tag: 9 }));
        d2[4] = 1;
        assert_eq!(DataRecord::decode(&d2), Err(WireError::Reserved { field: "record flags" }));
    }

    /// G0: every single-bit corruption of an encoded record is refused by the decoder, or
    /// decodes to a different canonical record whose identity no longer names its content.
    #[test]
    fn every_bit_flip_is_refused_or_breaks_the_identity() {
        let check = |bytes: &[u8]| {
            for i in 0..bytes.len() {
                for bit in 0..8 {
                    let mut m = bytes.to_vec();
                    m[i] ^= 1 << bit;
                    let Ok(r) = Record::decode(&m) else { continue };
                    let mut re = Vec::new();
                    r.encode(&mut re).unwrap();
                    assert_eq!(re, m, "byte {i} bit {bit}: a decoded record re-encodes to its bytes");
                    assert_ne!(r.digest(&test_digest).unwrap(), r.id(), "byte {i} bit {bit}: corruption keeps the identity");
                }
            }
        };
        check(&encode_fn(&sealed(a64_record())));
        let mut ro = ro_record();
        ro.data_id = ro.digest(&test_digest).unwrap();
        check(&encode_data(&ro));
    }

    #[test]
    fn diag_tail_is_skippable_and_checked_on_its_own() {
        let r = sealed(a64_record());
        let bytes = encode_fn(&r);
        let tail_at = bytes.len() - r.diag.wire_len().unwrap() as usize;
        // a damaged tail byte: the strict decoder refuses it, the hot one skips it
        let mut m = bytes.clone();
        m[tail_at + 12] ^= 0x20;
        assert!(matches!(FnRecord::decode(&m), Err(WireError::BadChecksum { .. })));
        let hot = FnRecord::decode_hot(&m).unwrap();
        assert_eq!((hot.code, hot.relocs), (r.code, r.relocs));
        assert!(matches!(hot.diag_entries().err(), Some(WireError::BadChecksum { .. })));
        // a wrong stored checksum
        let mut m = bytes.clone();
        m[199] ^= 1;
        assert!(matches!(FnRecord::decode(&m), Err(WireError::BadChecksum { .. })));

        // grammar behind a matching checksum
        let tail = |entries: &[DiagEntry<'_>]| {
            let rec = FnRecord { diag: DiagTail::new(entries), ..r };
            rec.diag.check(Some(&rec))
        };
        let inv = |field| Err(WireError::Invalid { field });
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::Name, bytes: b"" }]), inv("empty diag entry"));
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::Name, bytes: &[0xff, 0xfe] }]), inv("diag text"));
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::Note, bytes: b"a" }, DiagEntry { kind: DiagKind::Note, bytes: b"b" }]), inv("diag order"));
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::PcMap, bytes: &PC_MAP[..13] }]), inv("pc map length"));
        let mut back = PC_MAP;
        back[12] = 0;
        back[0] = 4;
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::PcMap, bytes: &back }]), inv("pc map order"));
        let mut past = PC_MAP;
        past[24] = 33;
        assert_eq!(tail(&[DiagEntry { kind: DiagKind::PcMap, bytes: &past }]), Err(WireError::OutOfBounds { field: "pc map offset" }));
        // an unknown kind, a truncated entry, and an entry running past the tail, each sealed
        let sealed_tail = |tail: &[u8]| {
            let mut b = bytes[..tail_at].to_vec();
            let len = (tail_at + tail.len()) as u64;
            b[8..16].copy_from_slice(&len.to_le_bytes());
            b[191..199].copy_from_slice(&(tail.len() as u64).to_le_bytes());
            b[199..203].copy_from_slice(&crate::codec::crc32_ieee(tail).to_le_bytes());
            b.extend_from_slice(tail);
            b
        };
        assert_eq!(FnRecord::decode(&sealed_tail(&[9, 0, 1, 0, 0, 0, 0, 0, 0, 0, b'x'])), Err(WireError::UnknownTag { field: "diag kind", tag: 9 }));
        assert_eq!(FnRecord::decode(&sealed_tail(&[1, 0, 4, 0])), Err(WireError::Truncated { at: 2, need: 8 }));
        assert_eq!(FnRecord::decode(&sealed_tail(&[1, 0, 4, 0, 0, 0, 0, 0, 0, 0, b'x'])), Err(WireError::Truncated { at: 10, need: 4 }));
        assert!(FnRecord::decode(&sealed_tail(&[1, 0, 1, 0, 0, 0, 0, 0, 0, 0, b'x'])).is_ok());
    }

    /// G0 scale: more than 65,535 symbols and relocations, and a diagnostic tail over 64 KiB.
    #[test]
    fn records_beyond_u16_counts_and_64k_tails_round_trip() {
        let n = 70_000usize;
        let syms: Vec<Digest32> = (0..n)
            .map(|i| {
                let mut b = [0u8; 32];
                b[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
                Digest32(b)
            })
            .collect();
        let code = alloc::vec![0u8; n * 4];
        let relocs: Vec<WireReloc> = (0..n).map(|i| reloc(i as u32 * 4, RelocField::Imm32, RelocRole::Sym, (n - 1 - i) as u32, i as i64 - 1)).collect();
        let pc: Vec<u8> = (0..6_000u32).flat_map(|k| [(k * 8).to_le_bytes().as_slice(), (k as u64 + 7).to_le_bytes().as_slice()].concat()).collect();
        let diag = [DiagEntry { kind: DiagKind::PcMap, bytes: &pc }];
        let r = FnRecord { target_arch: TargetArch::X86_64, abi_flags: 0, code_align: 16, text_len: code.len() as u64, entry_off: 0, part: None,
            code: &code, syms: Table::new(&syms), relocs: Table::new(&relocs), diag: DiagTail::new(&diag), ..a64_record() };
        let r = sealed(r);
        assert!(r.diag.wire_len().unwrap() > 64 * 1024);
        let bytes = encode_fn(&r);
        let back = FnRecord::decode(&bytes).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.relocs.len(), n);
        assert_eq!(back.relocs.get(0).map(|r| r.local), Some(n as u32 - 1), "a local index past u16");
        assert_eq!(back.syms.get(n - 1), Some(syms[n - 1]));
        assert_eq!(back.diag_entries().unwrap().next().map(|e| e.bytes.len()), Some(72_000));
        let note = [b'n'; 70_000];
        let note = [DiagEntry { kind: DiagKind::Note, bytes: &note }];
        let d = DataRecord { kind: DataKind::Rodata, align: 8, size: code.len() as u64, init: &code, syms: Table::new(&syms),
            relocs: Table::new(&relocs), diag: DiagTail::new(&note), ..ro_record() };
        let bytes = encode_data(&d);
        assert_eq!(DataRecord::decode(&bytes), Ok(d));
    }

    #[test]
    fn random_corruption_never_panics() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for good in [encode_fn(&sealed(a64_record())), encode_data(&ro_record())] {
            for _ in 0..3_000 {
                let mut m = good.clone();
                for _ in 0..1 + next() % 6 {
                    let at = next() as usize % m.len();
                    m[at] = next() as u8;
                }
                let cut = if next() % 4 == 0 { next() as usize % m.len() } else { m.len() };
                let _ = Record::decode(&m[..cut]);
                if let Ok(r) = Record::decode_hot(&m[..cut]) {
                    let _ = r.digest(&test_digest);
                }
            }
        }
    }
}

/// The sealed stream has its own magic and an authenticated image-local
/// namespace. The canonical object stays in its original pack for edits.
#[cfg(any(test, feature = "alloc"))]
pub mod startup {
    use super::*;
    use crate::{fast::FastColdRow, index::require, proofs::{put_varint, varint}, RelocRole};
    use alloc::vec::Vec;

    const MAGIC: &[u8; 8] = b"RLXSTP01";
    // Magic, seal, slot, four digests, at least one byte per operand,
    // a name length, one code byte, target count and five edge counts.
    pub const MIN_LEN: usize = MAGIC.len() + 5 * Digest32::LEN + 4 + 23 + 8;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Target {
        SelfOff,
        Slot(u32),
        Callable(u32),
        TierRec(u32, u8),
        Import(u32),
        Runtime(u16),
        Tls(u32),
        DataRo(u32),
        DataRw(u32),
        StaticAddr(u32),
        Made(u32),
        Note(alloc::string::String),
        Site { file: u32, path: alloc::string::String, pos: u32, line: u32, col: u32, msg: alloc::string::String },
    }

    fn string(r: &mut WireReader<'_>) -> Result<alloc::string::String, WireError> {
        let n = varint(r)? as usize;
        core::str::from_utf8(r.take(n)?).map(Into::into).map_err(|_| WireError::Invalid { field: "startup string" })
    }

    fn count(n: usize, w: &mut impl WireWriter) -> Result<(), WireError> {
        put_varint(u32::try_from(n).map_err(|_| WireError::Overflow { field: "startup count" })?, w)
    }

    fn text(s: &str, w: &mut impl WireWriter) -> Result<(), WireError> {
        count(s.len(), w)?;
        w.put(s.as_bytes())
    }

    impl Target {
        fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
            let (tag, id) = match *self {
                Self::SelfOff => return w.put_u8(0),
                Self::Slot(i) => (1, i),
                Self::Callable(i) => (2, i),
                Self::TierRec(i, field) => {
                    w.put_u8(3)?;
                    put_varint(i, w)?;
                    return w.put_u8(field);
                }
                Self::Import(i) => (4, i),
                Self::Runtime(i) => (5, u32::from(i)),
                Self::Tls(i) => (6, i),
                Self::DataRo(i) => (7, i),
                Self::DataRw(i) => (8, i),
                Self::StaticAddr(i) => (9, i),
                Self::Made(i) => (10, i),
                Self::Note(ref s) => { w.put_u8(11)?; return text(s, w); }
                Self::Site { file, ref path, pos, line, col, ref msg } => {
                    w.put_u8(12)?;
                    put_varint(file, w)?;
                    text(path, w)?;
                    for v in [pos, line, col] { put_varint(v, w)?; }
                    return text(msg, w);
                }
            };
            w.put_u8(tag)?;
            put_varint(id, w)
        }

        fn get(r: &mut WireReader<'_>, slots: u32) -> Result<Self, WireError> {
            let slot = |r: &mut WireReader<'_>| {
                let id = varint(r)?;
                require(id < slots, "startup target slot")?;
                Ok::<_, WireError>(id)
            };
            Ok(match r.u8()? {
                0 => Self::SelfOff,
                1 => Self::Slot(slot(r)?),
                2 => Self::Callable(slot(r)?),
                3 => {
                    let i = slot(r)?;
                    let field = r.u8()?;
                    require((1..=3).contains(&field), "tier field")?;
                    Self::TierRec(i, field)
                }
                4 => Self::Import(varint(r)?),
                5 => Self::Runtime(u16::try_from(varint(r)?).map_err(|_| WireError::Overflow { field: "runtime" })?),
                6 => Self::Tls(varint(r)?),
                7 => Self::DataRo(varint(r)?),
                8 => Self::DataRw(varint(r)?),
                9 => Self::StaticAddr(varint(r)?),
                10 => Self::Made(varint(r)?),
                11 => Self::Note(string(r)?),
                12 => Self::Site { file: varint(r)?, path: string(r)?, pos: varint(r)?, line: varint(r)?,
                    col: varint(r)?, msg: string(r)? },
                tag => return Err(WireError::UnknownTag { field: "startup target", tag: tag.into() }),
            })
        }
    }

    /// Convert B/BL displacements to function-relative targets. The high
    /// opcode bits, other instructions and any trailing literal pool survive.
    fn branches(bytes: &mut [u8], encode: bool) {
        for (i, b) in bytes.chunks_exact_mut(4).enumerate() {
            let word = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if word & 0x7c00_0000 == 0x1400_0000 {
                let v = if encode { word.wrapping_add(i as u32) } else { word.wrapping_sub(i as u32) };
                b.copy_from_slice(&((word & 0xfc00_0000) | (v & 0x03ff_ffff)).to_le_bytes());
            }
        }
    }

    /// Slots in each edge list are physical operands for the installed
    /// object's inline, retained, nounwind, nocapture and taken links.
    pub struct Body<C = Vec<u8>, N = alloc::string::String> {
        pub row: FastColdRow,
        pub name: N,
        pub stamp: u32,
        pub abi: u32,
        pub frame: u32,
        pub text_len: u32,
        pub part: u32,
        pub code: C,
        pub targets: Vec<Target>,
        pub relocs: Vec<WireReloc>,
        pub edges: [Vec<u32>; 5],
    }

    impl Body {
        pub fn encode(mut self, slot: u32, inputs: Digest32, arch: TargetArch) -> Result<Vec<u8>, WireError> {
            let mut out = Vec::new();
            out.put(MAGIC)?;
            out.put(&inputs.0)?;
            out.put_u32(slot)?;
            // Keep the four independent winner identities. The record
            // directory supplies the object id and the boot plan the aliases.
            let row = self.row;
            require(row.alias_target == u32::MAX && row.name_len as usize == self.name.len(), "startup winner")?;
            row.verdict()?;
            for d in [row.sym, row.family, row.cert_digest, row.dep_summary_digest] { out.put(&d.0)?; }
            for v in [row.flags, row.pack_idx, row.frame_id, row.raw_off, row.proof_len, row.code_len, row.unwind_len,
                row.reloc_count, row.code_align, row.verdict_packed as u32, self.stamp, self.abi, self.frame, self.text_len, self.part] {
                put_varint(v, &mut out)?;
            }
            for v in [row.raw_len, row.name_off, row.proof_off, row.profile_gen] {
                put_varint(v as u32, &mut out)?;
                put_varint((v >> 32) as u32, &mut out)?;
            }
            text(&self.name, &mut out)?;
            let n = self.row.code_len as usize;
            require(self.code.len() as u64 == n as u64 + u64::from(self.row.unwind_len), "startup bytes")?;
            require(self.text_len > 0 && self.text_len as usize <= n, "startup text")?;
            if arch == TargetArch::Aarch64 { branches(&mut self.code[..self.text_len as usize], true); }
            out.put(&self.code)?;
            count(self.targets.len(), &mut out)?;
            for t in self.targets { t.put(&mut out)?; }
            let mut off = 0;
            require(self.relocs.len() == self.row.reloc_count as usize, "startup relocations")?;
            for p in self.relocs {
                put_varint(p.off.checked_sub(off).ok_or(WireError::Invalid { field: "relocation order" })?, &mut out)?;
                off = p.off;
                out.put_u8(p.field as u8 | (p.role as u8) << 4 | if p.addend != 0 { 128 } else { 0 })?;
                put_varint(p.local.wrapping_add(1), &mut out)?;
                if p.addend != 0 { out.put_i64(p.addend)?; }
            }
            for list in self.edges {
                count(list.len(), &mut out)?;
                for id in list { put_varint(id, &mut out)?; }
            }
            Ok(out)
        }

        pub fn decode(bytes: &[u8], slot: u32, id: Digest32, inputs: Digest32, arch: TargetArch, slots: u32) -> Result<Self, WireError> {
            Self::read(bytes, slot, id, inputs, arch, slots, Vec::new(), |s| s.into(), |bytes, range| bytes[range].to_vec())
        }

        /// Borrow code directly from a private decompressed frame. Branch
        /// filtering mutates the record, so it must not be decoded twice.
        /// The caller can drain and reuse the operand buffer across records.
        pub fn decode_in_place<'a, N>(bytes: &'a mut [u8], slot: u32, id: Digest32, inputs: Digest32, arch: TargetArch,
            slots: u32, targets: Vec<Target>, name: impl FnOnce(&str) -> N) -> Result<Body<&'a mut [u8], N>, WireError> {
            Self::read(bytes, slot, id, inputs, arch, slots, targets, name, |bytes, range| &mut bytes[range])
        }

        fn read<B: AsRef<[u8]>, C: AsMut<[u8]>, N>(bytes: B, slot: u32, id: Digest32, inputs: Digest32, arch: TargetArch,
            slots: u32, mut targets: Vec<Target>, keep_name: impl FnOnce(&str) -> N,
            take_code: impl FnOnce(B, core::ops::Range<usize>) -> C) -> Result<Body<C, N>, WireError> {
            let mut r = WireReader::new(bytes.as_ref());
            require(r.take(8)? == MAGIC && Digest32(r.array()?) == inputs && r.u32()? == slot && slot < slots, "startup identity")?;
            let mut row = FastColdRow { sym: Digest32(r.array()?), family: Digest32(r.array()?), cert_digest: Digest32(r.array()?),
                dep_summary_digest: Digest32(r.array()?), flags: varint(&mut r)?, pack_idx: varint(&mut r)?, frame_id: varint(&mut r)?,
                raw_off: varint(&mut r)?, proof_len: varint(&mut r)?, code_len: varint(&mut r)?, unwind_len: varint(&mut r)?,
                reloc_count: varint(&mut r)?, code_align: varint(&mut r)?, verdict_packed: u64::from(varint(&mut r)?),
                object_id: id, alias_target: u32::MAX, ..Default::default() };
            let (stamp, abi, frame) = (varint(&mut r)?, varint(&mut r)?, varint(&mut r)?);
            let (text_len, part) = (varint(&mut r)?, varint(&mut r)?);
            for v in [&mut row.raw_len, &mut row.name_off, &mut row.proof_off, &mut row.profile_gen] {
                *v = u64::from(varint(&mut r)?) | u64::from(varint(&mut r)?) << 32;
            }
            require(!id.is_zero() && !row.sym.is_zero() && !row.family.is_zero()
                && !row.cert_digest.is_zero() && !row.dep_summary_digest.is_zero()
                && row.pack_idx != 0 && row.raw_len > 0 && row.proof_len > 0 && row.flags != 0
                && row.code_align.is_power_of_two() && u64::from(row.code_align) >= arch.insn_align()
                && text_len > 0 && text_len <= row.code_len && u64::from(text_len) % arch.insn_align() == 0, "startup row")?;
            row.verdict()?;
            row.name_len = varint(&mut r)?;
            let name = keep_name(core::str::from_utf8(r.take(row.name_len as usize)?)
                .map_err(|_| WireError::Invalid { field: "startup string" })?);
            require(abi & !arch.abi_flags() == 0 && part < text_len && u64::from(part) % arch.insn_align() == 0, "startup ABI")?;
            let n = row.code_len as usize;
            let len = n.checked_add(row.unwind_len as usize).ok_or(WireError::Overflow { field: "startup code" })?;
            let start = r.position();
            r.take(len)?;
            let count = varint(&mut r)? as usize;
            require(count <= r.remaining(), "startup targets")?;
            targets.clear();
            for _ in 0..count { targets.push(Target::get(&mut r, slots)?); }
            require(row.reloc_count as usize <= r.remaining() / 3, "startup relocations")?;
            let mut relocs = Vec::with_capacity(row.reloc_count as usize);
            let mut off = 0u32;
            for _ in 0..row.reloc_count {
                off = off.checked_add(varint(&mut r)?).ok_or(WireError::Overflow { field: "startup relocation" })?;
                let tag = r.u8()?;
                let field = RelocField::from_u8(tag & 15)?;
                let role = RelocRole::from_u8((tag >> 4) & 7)?;
                let local = varint(&mut r)?.wrapping_sub(1);
                let addend = if tag & 128 != 0 { r.i64()? } else { 0 };
                relocs.push(WireReloc { off, field, role, local, addend });
            }
            let mut edges = Default::default();
            for list in &mut edges as &mut [Vec<u32>; 5] {
                let n = varint(&mut r)?;
                for _ in 0..n {
                    let id = varint(&mut r)?;
                    require(id < slots, "startup edge")?;
                    list.push(id);
                }
            }
            r.finish()?;
            let mut code = take_code(bytes, start..start + len);
            if arch == TargetArch::Aarch64 { branches(&mut code.as_mut()[..text_len as usize], false); }
            check_relocs(&Table::new(&relocs), &code.as_mut()[..n], count, Some(arch))?;
            Ok(Body { row, name, stamp, abi, frame, text_len, part, code, targets, relocs, edges })
        }
    }

    #[test]
    fn startup_resolves_only_bounded_operands_and_reverses_arm_branches() {
        use super::tests::{d, verdict};
        use alloc::vec;
        let arch = TargetArch::Aarch64;
        let words = [0x1400_0004u32, 0x97ff_ffff, 0x1400_0000, 0xd503_201f, 0, 0, 0x9400_0000];
        let raw: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let encode = |slot, local, off| {
            let mut row = FastColdRow { sym: d(1), cert_digest: d(2), dep_summary_digest: d(3), family: d(4),
                alias_target: u32::MAX, pack_idx: 1, raw_len: 500, proof_len: 1, flags: 1,
                code_align: 8, code_len: 24, unwind_len: 4, reloc_count: 1, name_len: 1, ..Default::default() };
            row.set_verdict(verdict()).unwrap();
            Body { row, name: "f".into(), stamp: 0, abi: 0, frame: 16, text_len: 16, part: 0, code: raw.clone(),
                targets: vec![Target::Slot(slot), Target::TierRec(1, 2), Target::Runtime(4), Target::SelfOff],
                relocs: vec![WireReloc { off, field: RelocField::Pool64, role: RelocRole::Slot, local, addend: 0 }],
                edges: [vec![1], vec![], vec![0], vec![], vec![]] }.encode(0, d(5), arch).unwrap()
        };
        let open = |bytes: &[u8]| Body::decode(bytes, 0, d(6), d(5), arch, 2);
        let bytes = encode(1, 0, 16);
        let body = open(&bytes).unwrap();
        let mut frame = bytes.clone();
        let view = Body::decode_in_place(&mut frame, 0, d(6), d(5), arch, 2, vec![Target::Slot(1)], |s| s.len()).unwrap();
        assert_eq!(view.code, &raw[..]);
        assert_eq!(view.name, 1);
        assert_eq!(view.targets, body.targets);
        assert_eq!(view.relocs, body.relocs);
        assert!(Body::decode_in_place(&mut encode(1, 4, 16), 0, d(6), d(5), arch, 2, Vec::new(), |_| ()).is_err());
        assert_eq!(body.code, raw);
        assert_eq!(body.row.object_id, d(6));
        assert_eq!(body.targets[1], Target::TierRec(1, 2));
        assert_eq!(body.relocs[0].off, 16);
        let mut filtered = raw.clone();
        branches(&mut filtered[..24], true);
        assert_eq!(&filtered[4..8], &0x9400_0000u32.to_le_bytes());
        assert_eq!(&filtered[24..], &raw[24..]);
        assert!(bytes.windows(filtered.len()).any(|s| s == filtered));
        assert!(Body::decode(&bytes, 0, d(6), d(7), arch, 2).is_err());
        assert!(Body::decode(&bytes, 1, d(6), d(5), arch, 2).is_err());
        assert!(open(&encode(2, 0, 16)).is_err());
        assert!(open(&encode(1, 4, 16)).is_err());
        assert!(open(&encode(1, 0, 20)).is_err());
        for len in 0..bytes.len() { assert!(open(&bytes[..len]).is_err()); }
    }
}
