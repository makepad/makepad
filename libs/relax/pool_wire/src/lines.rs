//! The line tables of a pack's functions: file, line and inlined calls by instruction offset, for
//! fault reports, panics and tools. They are apart from the records, so linking never reads one,
//! and a pack without them links as well.
//!
//! A table is [`crate::v3::Lines`]. On its own ([`FunctionLines`], what a record carries to its
//! pack) it brings its strings along. In a pack they are shared:
//!
//! ```text
//! LINES    empty, or a block table (crate::blocks) of BLOCK-byte blocks over
//! strings  count, lengths
//! records  count, table lengths: one per record of the pack, in stream order, 0 for none
//! sharers  count, then per sharer: record (as a step from the one before), the first 8 bytes of
//!          its object id, table length
//! bytes    the strings, the records' tables, the sharers' tables
//! ```
//!
//! A sharer is a function whose code another function's record holds. It has a table of its own
//! here only where its lines differ from that record's.

use crate::blocks::{decode_blocks, encode_blocks_with};
use crate::codec::{to_usize, WireError, WireReader, WireWriter};
use crate::index::require;
use crate::record::{FnRecord, TargetArch};
use crate::types::Digest32;
use crate::v3::{count_of, put_uint, uint, uint32, Lines};
use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};
use core::ops::Range;

/// The decoded bytes of a block.
pub const BLOCK: u32 = 256 << 10;
const KEY: usize = 8;

fn text(bytes: &[u8]) -> Result<&str, WireError> {
    require(!bytes.is_empty() && !bytes.contains(&0), "line string")?;
    core::str::from_utf8(bytes).map_err(|_| WireError::Invalid { field: "line string" })
}

/// The table's instruction bytes end within a u32.
fn limit(text_len: u64) -> Result<u32, WireError> {
    u32::try_from(text_len).map_err(|_| WireError::Overflow { field: "line table text" })
}

/// One function's table with the strings it names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FunctionLines {
    pub strings: Vec<String>,
    pub lines: Lines,
}

/// One frame of a resolved PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineFrame<'a> {
    /// The inlined function's name; None for the function the table belongs to.
    pub function: Option<&'a str>,
    pub file: &'a str,
    /// One-based.
    pub line: u32,
    /// Zero-based.
    pub column: u32,
}

/// Places in a caller's list by the hash of what is there, one plus each; 0 for none.
#[derive(Default)]
pub(crate) struct Places(pub(crate) Vec<u32>);

impl Places {
    /// None, with room for `most`.
    pub fn reset(&mut self, most: usize) {
        self.0.clear();
        if most != 0 { self.0.resize((2 * most).next_power_of_two(), 0); }
    }

    /// The place `same` accepts, else `next`, which is now taken.
    pub fn find(&mut self, hash: u64, next: usize, same: impl Fn(usize) -> bool) -> usize {
        let mask = self.0.len() - 1;
        let mut at = (hash >> 32) as usize & mask;
        loop {
            match self.0[at] as usize {
                0 => {
                    self.0[at] = next as u32 + 1;
                    return next;
                }
                n if same(n - 1) => return n - 1,
                _ => at = (at + 1) & mask,
            }
        }
    }
}

/// Its upper half is well mixed.
pub(crate) fn hash(words: impl IntoIterator<Item = u64>) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let h = words.into_iter().fold(0, |h: u64, w| (h.rotate_left(5) ^ w).wrapping_mul(K));
    (h ^ h >> 32).wrapping_mul(K)
}

/// The encoder's buffers, reused from table to table.
#[derive(Default)]
pub(crate) struct EncodeScratch {
    /// Each site's number in the canonical table, 0 before its first use.
    pub ids: Vec<u32>,
    pub chain: Vec<u32>,
    pub places: Places,
    pub files: Vec<u32>,
    /// The canonical table.
    pub table: Lines,
}

impl EncodeScratch {
    /// Writes the table [`Lines::canonical_into`] left here; nothing for an empty one.
    pub fn write(&mut self, arch: TargetArch, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.table.write(arch, &mut self.places, &mut self.files, w)
    }
}

/// What [`encode_lines_borrowed`] works in. An encoder of many tables keeps one.
#[derive(Default)]
pub struct LineScratch {
    /// The first strings' numbers in the table, 0 before their first use.
    numbers: Vec<u32>,
    /// The table's strings, in order of first use.
    order: Vec<u32>,
    places: Places,
    lines: EncodeScratch,
}

impl LineScratch {
    /// Every buffer with its first storage, for an owner whose storage must come from one heap.
    pub fn with_room() -> Self {
        fn room<T>() -> Vec<T> { Vec::with_capacity(16) }
        Self { numbers: room(), order: room(), places: Places(room()), lines: EncodeScratch { ids: room(), chain: room(),
            places: Places(room()), files: room(), table: Lines { sites: room(), rows: room() } } }
    }

    /// Where each buffer's storage is, and its bytes.
    pub fn storage(&self) -> [(*const u8, usize); 9] {
        fn of<T>(v: &Vec<T>) -> (*const u8, usize) { (v.as_ptr().cast(), v.capacity() * size_of::<T>()) }
        let Self { numbers, order, places, lines: EncodeScratch { ids, chain, places: sites, files, table } } = self;
        [of(numbers), of(order), of(&places.0), of(ids), of(chain), of(&sites.0), of(files), of(&table.sites), of(&table.rows)]
    }
}

/// Appends the one encoding of `lines`, whose strings are `string(0..strings)`, with only those it
/// uses; nothing for a table without rows. Its work and its scratch follow the table's size, however
/// many strings there are to choose from.
pub fn encode_lines_borrowed<'s>(arch: TargetArch, text_len: u64, strings: usize, string: impl Fn(usize) -> &'s str, lines: &Lines,
    scratch: &mut LineScratch, out: &mut Vec<u8>) -> Result<(), WireError> {
    let count = u32::try_from(strings).map_err(|_| WireError::Overflow { field: "line strings" })?;
    lines.check(arch, limit(text_len)?, count)?;
    if lines.is_empty() { return Ok(()); }
    let LineScratch { numbers, order, places, lines: table } = scratch;
    // No table names more than these.
    let most = lines.sites.len().saturating_mul(2).saturating_add(lines.rows.len()).min(strings);
    numbers.clear();
    numbers.resize(most, 0);
    order.clear();
    places.reset(most);
    lines.canonical_into(|s| {
        // A string past `numbers` is found by its text each time.
        if let Some(&n @ 1..) = numbers.get(s as usize) { return n - 1; }
        let text = string(s as usize);
        let words = text.as_bytes().chunks(8).map(|c| c.iter().fold(0, |w, &b| w << 8 | u64::from(b)));
        let at = places.find(hash(words), order.len(), |i| string(order[i] as usize) == text);
        if at == order.len() { order.push(s); }
        if let Some(n) = numbers.get_mut(s as usize) { *n = at as u32 + 1; }
        at as u32
    }, table);
    put_uint(out, order.len() as u64)?;
    for &s in order.iter() {
        let s = string(s as usize);
        put_uint(out, s.len() as u64)?;
        out.put(text(s.as_bytes())?.as_bytes())?;
    }
    table.write(arch, out)
}

impl FunctionLines {
    /// The table's one encoding, with only the strings it uses; empty for a table without rows.
    pub fn encode(&self, arch: TargetArch, text_len: u64) -> Result<Vec<u8>, WireError> {
        let mut out = Vec::new();
        encode_lines_borrowed(arch, text_len, self.strings.len(), |i| &self.strings[i], &self.lines, &mut LineScratch::default(), &mut out)?;
        Ok(out)
    }

    /// Reads the table of a function with `text_len` instruction bytes.
    pub fn decode(bytes: &[u8], arch: TargetArch, text_len: u64) -> Result<Self, WireError> {
        let mut out = Self::default();
        Self::read(bytes, arch, text_len, |s| out.strings.push(s.into()), Some(&mut out.lines))?;
        Ok(out)
    }

    pub(crate) fn validate(bytes: &[u8], arch: TargetArch, text_len: u64) -> Result<(), WireError> {
        Self::read(bytes, arch, text_len, |_| {}, None)
    }

    fn read<'a>(bytes: &'a [u8], arch: TargetArch, text_len: u64, mut string: impl FnMut(&'a str),
        lines: Option<&mut Lines>) -> Result<(), WireError> {
        if bytes.is_empty() { return Ok(()); }
        let mut r = WireReader::new(bytes);
        let count = count_of(&mut r, "line strings")?;
        for _ in 0..count {
            let len = to_usize(uint(&mut r)?, "line string")?;
            string(text(r.take(len)?)?);
        }
        let rows = Lines::read(r.take(r.remaining())?, arch, limit(text_len)?, count as u32, lines)?;
        require(rows != 0, "line table without rows")
    }

    /// Where the instruction at `pc` comes from: the innermost inlined call first, the function
    /// itself last. Empty if no row covers it.
    pub fn resolve(&self, pc: u32) -> impl Iterator<Item = LineFrame<'_>> {
        let string = |s: u32| self.strings.get(s as usize).map_or("", |s| s.as_str());
        self.lines.row_at(pc).into_iter().flat_map(|row| self.lines.frames(row))
            .map(move |(function, file, line, column)| LineFrame { function: function.map(string), file: string(file), line, column })
    }
}

/// The strings of a pack's tables, and the buffers that bring a table to them.
#[derive(Default)]
struct PackStrings {
    known: BTreeMap<Box<str>, u32>,
    order: Vec<Box<str>>,
    ids: Vec<u32>,
    lines: Lines,
    scratch: EncodeScratch,
}

/// Collects the tables of a pack's records, in stream order.
#[derive(Default)]
pub(crate) struct PackLinesBuilder {
    strings: PackStrings,
    /// Each record's table length.
    records: Vec<u32>,
    tables: Vec<u8>,
    /// Each sharer's record, key and table.
    sharers: Vec<(u32, [u8; KEY], Vec<u8>)>,
}

impl PackStrings {
    /// Appends `bytes` (a [`FunctionLines`]) in the pack's strings.
    fn table(&mut self, body: &FnRecord<'_>, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), WireError> {
        if bytes.is_empty() { return Ok(()); }
        let mut strings = Vec::new();
        self.lines.sites.clear();
        self.lines.rows.clear();
        FunctionLines::read(bytes, body.target_arch, body.text_len, |s| strings.push(s), Some(&mut self.lines))?;
        self.ids.clear();
        for s in strings {
            self.ids.push(match self.known.get(s) {
                Some(&id) => id,
                None => {
                    let id = u32::try_from(self.order.len()).map_err(|_| WireError::Overflow { field: "line strings" })?;
                    let s: Box<str> = s.into();
                    self.order.push(s.clone());
                    self.known.insert(s, id);
                    id
                }
            });
        }
        self.lines.canonical_into(|s| self.ids[s as usize], &mut self.scratch);
        self.scratch.write(body.target_arch, out)
    }
}

impl PackLinesBuilder {
    /// The next record's table: a function's as it carries it, none for data.
    pub fn record(&mut self, body: Option<&FnRecord<'_>>) -> Result<(), WireError> {
        self.append(|strings, tables| body.map_or(Ok(()), |body| strings.table(body, body.diag.lines(), tables)))
    }

    /// The next record's table as `write` appends it. One that fails leaves neither a record nor bytes.
    fn append(&mut self, write: impl FnOnce(&mut PackStrings, &mut Vec<u8>) -> Result<(), WireError>) -> Result<(), WireError> {
        let from = self.tables.len();
        let len = write(&mut self.strings, &mut self.tables)
            .and_then(|()| u32::try_from(self.tables.len() - from).map_err(|_| WireError::Overflow { field: "line table" }));
        match len {
            Ok(len) => self.records.push(len),
            Err(e) => {
                self.tables.truncate(from);
                return Err(e);
            }
        }
        Ok(())
    }

    /// The table of a function that shares the last record, `body`.
    pub fn sharer(&mut self, body: &FnRecord<'_>, id: &Digest32, lines: &[u8]) -> Result<(), WireError> {
        if lines == body.diag.lines() { return Ok(()); }
        let record = self.records.len().checked_sub(1).ok_or(WireError::Invalid { field: "line sharer" })? as u32;
        let mut table = Vec::new();
        self.strings.table(body, lines, &mut table)?;
        self.sharers.push((record, *id.0.first_chunk().unwrap(), table));
        Ok(())
    }

    pub fn finish(mut self, optimal: bool) -> Result<Vec<u8>, WireError> {
        if self.tables.is_empty() && self.sharers.is_empty() { return Ok(Vec::new()); }
        self.sharers.sort_unstable();
        require(self.sharers.windows(2).all(|w| (w[0].0, w[0].1) != (w[1].0, w[1].1)), "line sharers")?;
        let mut w = Vec::new();
        let strings = &self.strings.order;
        put_uint(&mut w, strings.len() as u64)?;
        for s in strings { put_uint(&mut w, s.len() as u64)?; }
        put_uint(&mut w, self.records.len() as u64)?;
        for &len in &self.records { put_uint(&mut w, len.into())?; }
        put_uint(&mut w, self.sharers.len() as u64)?;
        let mut last = 0;
        for (record, key, table) in &self.sharers {
            put_uint(&mut w, (record - last).into())?;
            w.put(key)?;
            put_uint(&mut w, table.len() as u64)?;
            last = *record;
        }
        for s in strings { w.put(s.as_bytes())?; }
        w.put(&self.tables)?;
        for (_, _, table) in &self.sharers { w.put(table)?; }
        Ok(encode_blocks_with(&w, BLOCK, optimal)?.0)
    }
}

/// A pack's line tables, decoded.
#[derive(Default)]
pub struct PackLines {
    raw: Vec<u8>,
    /// Where each string, each record's table and each sharer's lies in `raw`.
    strings: Vec<Range<usize>>,
    records: Vec<Range<usize>>,
    sharers: Vec<(u32, [u8; KEY], Range<usize>)>,
}

impl PackLines {
    /// Reads the stored LINES section of a pack of `records` records.
    pub fn decode(section: &[u8], records: u64) -> Result<Self, WireError> {
        if section.is_empty() { return Ok(Self::default()); }
        let raw = decode_blocks(section)?;
        let mut r = WireReader::new(&raw);
        let mut at = 0usize;
        // Lengths until the byte runs' start is known.
        let mut next = |len: u64| -> Result<Range<usize>, WireError> {
            let start = at;
            at = to_usize(len, "line bytes")?.checked_add(at).ok_or(WireError::Overflow { field: "line bytes" })?;
            Ok(start..at)
        };
        let n = count_of(&mut r, "line strings")?;
        let mut strings = (0..n).map(|_| next(uint(&mut r)?)).collect::<Result<Vec<_>, _>>()?;
        let n = count_of(&mut r, "line tables")?;
        require(n as u64 == records, "line table count")?;
        let mut tables = (0..n).map(|_| next(uint(&mut r)?)).collect::<Result<Vec<_>, _>>()?;
        let n = count_of(&mut r, "line sharers")?;
        let mut sharers: Vec<(u32, [u8; KEY], Range<usize>)> = Vec::new();
        for _ in 0..n {
            let record = uint32(&mut r, "line sharer")?.checked_add(sharers.last().map_or(0, |s| s.0)).ok_or(WireError::Overflow { field: "line sharer" })?;
            let sharer = (record, r.array()?, next(uint(&mut r)?)?);
            require(u64::from(record) < records && sharers.last().is_none_or(|s| (s.0, s.1) < (sharer.0, sharer.1)), "line sharer")?;
            sharers.push(sharer);
        }
        require(r.remaining() == at, "line bytes")?;
        let base = raw.len() - at;
        for range in strings.iter_mut().chain(&mut tables).chain(sharers.iter_mut().map(|s| &mut s.2)) {
            *range = range.start + base..range.end + base;
        }
        Ok(Self { raw, strings, records: tables, sharers })
    }

    /// The table of the function `id` whose code is the pack's record `record`, with `text_len`
    /// instruction bytes; empty if it has none.
    pub fn function(&self, record: u64, id: &Digest32, arch: TargetArch, text_len: u64) -> Result<FunctionLines, WireError> {
        let own = self.sharers.binary_search_by(|s| (u64::from(s.0), &s.1[..]).cmp(&(record, &id.0[..KEY]))).ok().map(|i| &self.sharers[i].2);
        let Some(range) = own.or_else(|| self.records.get(usize::try_from(record).ok()?)) else { return Ok(FunctionLines::default()) };
        let lines = Lines::decode(&self.raw[range.clone()], arch, limit(text_len)?, self.strings.len() as u32)?;
        // Only the strings it names, in the table's order.
        let mut ids = Vec::new();
        let lines = lines.canonical(|s| {
            ids.iter().position(|&id| id == s).unwrap_or_else(|| { ids.push(s); ids.len() - 1 }) as u32
        });
        let strings = ids.into_iter().map(|s| Ok(text(&self.raw[self.strings[s as usize].clone()])?.into())).collect::<Result<_, WireError>>()?;
        Ok(FunctionLines { strings, lines })
    }

    /// The bytes of the strings, the records' tables and the sharers' tables, for a census.
    pub fn sizes(&self) -> [u64; 3] {
        let sum = |ranges: &mut dyn Iterator<Item = &Range<usize>>| ranges.map(|r| r.len() as u64).sum();
        [sum(&mut self.strings.iter()), sum(&mut self.records.iter()), sum(&mut self.sharers.iter().map(|s| &s.2))]
    }
}

#[test]
fn validate_function_lines_without_materializing() {
    use crate::v3::{LineRow, Site};
    let arch = TargetArch::X86_64;
    let lines = Lines {
        sites: alloc::vec![Site { parent: 0, function: 0, file: 1, line: 42, column: 7 }],
        rows: alloc::vec![LineRow { pc: 0, site: 1, file: 2, line: 8, column: 0 },
            LineRow { pc: 127, site: 0, file: 1, line: 4, column: 7 }],
    };
    let table = FunctionLines { strings: alloc::vec!["f".into(), "x.rs".into(), "y.rs".into()], lines };
    let bytes = table.encode(arch, 128).unwrap();
    assert_eq!(FunctionLines::decode(&bytes, arch, 128).unwrap(), table);
    assert!(FunctionLines::validate(&bytes, arch, 127).is_err());
    let check = |b: &[u8]| {
        assert_eq!(FunctionLines::validate(b, arch, 128), FunctionLines::decode(b, arch, 128).map(|_| ()));
    };
    for i in 0..bytes.len() {
        check(&bytes[..i]);
        for v in [0, 1, 3, 127, 255] {
            let mut changed = bytes.clone();
            changed[i] = v;
            check(&changed);
        }
    }
}

#[cfg(test)]
fn one_row(file: u32) -> Lines {
    Lines { sites: Vec::new(), rows: alloc::vec![crate::v3::LineRow { pc: 0, site: 0, file, line: 3, column: 1 }] }
}

#[test]
fn a_failed_record_leaves_no_bytes_in_the_pack() {
    let arch = TargetArch::X86_64;
    let mut pack = PackLinesBuilder::default();
    let mut push = |file: &str, error: Option<WireError>| {
        let table = FunctionLines { strings: alloc::vec![file.into()], lines: one_row(0) };
        pack.append(|strings, tables| {
            let id = strings.order.len() as u32;
            strings.order.push(file.into());
            one_row(id).encode(arch, tables)?;
            error.map_or(Ok(()), Err)
        }).map(|()| table)
    };
    let first = push("a.rs", None).unwrap();
    let full = WireError::NoRoom { at: 9, need: 1 };
    assert_eq!(push("b.rs", Some(full)), Err(full));
    let second = push("c.rs", None).unwrap();
    let pack = PackLines::decode(&pack.finish(false).unwrap(), 2).unwrap();
    for (i, want) in [first, second].into_iter().enumerate() {
        assert_eq!(pack.function(i as u64, &Digest32::ZERO, arch, 4), Ok(want));
    }
}

#[test]
fn the_scratch_follows_the_table_not_the_string_count() {
    let arch = TargetArch::X86_64;
    let mut scratch = LineScratch::default();
    let mut encode = |strings: usize, lines: &Lines| {
        let mut out = Vec::new();
        encode_lines_borrowed(arch, 64, strings, |i| if i % 2 == 0 { "a.rs" } else { "b.rs" }, lines, &mut scratch, &mut out).map(|()| out)
    };
    const MANY: usize = 1 << 28;
    assert_eq!(encode(MANY, &one_row(0)), encode(1, &one_row(0)));
    // ids on both sides of what the scratch numbers, each text under several
    let table = |ids: [u32; 5]| Lines { sites: Vec::new(),
        rows: ids.iter().enumerate().map(|(i, &file)| crate::v3::LineRow { pc: i as u32, file, ..one_row(0).rows[0] }).collect() };
    let last = MANY as u32 - 1;
    assert_eq!(encode(MANY, &table([last, 0, last - 2, last - 1, 1])), encode(2, &table([1, 0, 1, 0, 1])));
    if let Ok(past) = usize::try_from(1u64 << 32) {
        for strings in [past, usize::MAX] {
            assert_eq!(encode(strings, &one_row(0)), Err(WireError::Overflow { field: "line strings" }));
        }
    }
    assert!(scratch.storage().iter().map(|s| s.1).sum::<usize>() < 4096);
}
