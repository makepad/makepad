//! A function's line table: from an instruction offset to file, line and the chain of inlined
//! calls around it. Each function names its own, also where it shares its code with others; equal
//! tables are stored once.
//!
//! ```text
//! table  file count, string ids | site count, sites | row count, rows
//! site   parent (0: the function itself, else a site above, from 1) | inlined function's name
//!        | the call's file, line, column
//! row    head: file changed 1, site changed 2, PC step << 2 (63: 63 or more, the rest follows)
//!        | PC step - 63? | file? | site? | line step (signed) | column
//! ```
//!
//! Names are string ids, files indexes into the table's own list. A PC step counts instructions.
//! Files, sites and rows are in order of first use and rows that change nothing are left out, so
//! a table has one encoding.

use super::*;
use crate::lines::{hash, EncodeScratch, Places};
use alloc::string::String;

const FILE: u8 = 1;
const SITE: u8 = 2;
const LONG: u32 = 63;

/// One inlined call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Site {
    /// The site this call was inlined into: its index plus one, 0 for the function itself.
    pub parent: u32,
    /// The inlined function's name, a string.
    pub function: u32,
    /// Where it is called: file (a string), one-based line, column.
    pub file: u32,
    pub line: u32,
    pub column: u32,
}

/// Where the instructions from `pc` up to the next row's come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRow {
    pub pc: u32,
    /// The innermost inlined call around them: its index plus one, 0 for none.
    pub site: u32,
    pub file: u32,
    pub line: u32,
    pub column: u32,
}

impl Site {
    fn valid(&self, index: usize, strings: u32) -> bool {
        self.parent as usize <= index && self.line != 0 && self.function < strings && self.file < strings
    }
}

impl LineRow {
    fn valid(&self, arch: TargetArch, text_len: u32, strings: u32, sites: usize) -> bool {
        self.pc < text_len && self.pc % super::model::insn(arch) == 0 && self.line != 0 && self.file < strings
            && self.site as usize <= sites
    }
}

/// One frame of a resolved PC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFrame {
    pub function: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lines {
    /// Each after its parent.
    pub sites: Vec<Site>,
    /// Ascending by `pc`.
    pub rows: Vec<LineRow>,
}

/// `file`'s index in the table's own list, its last one if it is new.
fn file_index(places: &mut Places, files: &mut Vec<u32>, file: u32) -> u32 {
    let at = places.find(hash([file.into()]), files.len(), |i| files[i] == file);
    if at == files.len() { files.push(file); }
    at as u32
}

impl Lines {
    pub fn is_empty(&self) -> bool { self.rows.is_empty() }

    /// The rules a table of `text_len` instruction bytes keeps.
    pub(crate) fn check(&self, arch: TargetArch, text_len: u32, strings: u32) -> Result<(), WireError> {
        for (i, s) in self.sites.iter().enumerate() {
            require(s.valid(i, strings), "inline site")?;
        }
        for row in &self.rows {
            require(row.valid(arch, text_len, strings, self.sites.len()), "line row")?;
        }
        require(self.rows.is_sorted_by(|a, b| a.pc < b.pc), "line row order")
    }

    /// The canonical table with the same answers, its strings renumbered: sites no row reaches
    /// and rows that change nothing dropped, equal sites merged, the rest in order of first use.
    /// The table was checked.
    pub fn canonical(&self, string: impl FnMut(u32) -> u32) -> Lines {
        let mut s = EncodeScratch::default();
        self.canonical_into(string, &mut s);
        s.table
    }

    /// [`Self::canonical`], into the scratch's table.
    pub(crate) fn canonical_into(&self, mut string: impl FnMut(u32) -> u32, s: &mut EncodeScratch) {
        let EncodeScratch { ids, chain, places, table: out, .. } = s;
        ids.clear();
        ids.resize(self.sites.len(), 0);
        // (a `string` that unwinds leaves some)
        chain.clear();
        places.reset(self.sites.len());
        out.sites.clear();
        out.rows.clear();
        for row in &self.rows {
            let mut at = row.site;
            while at != 0 && ids[at as usize - 1] == 0 {
                chain.push(at - 1);
                at = self.sites[at as usize - 1].parent;
            }
            while let Some(i) = chain.pop() {
                let i = i as usize;
                let s = self.sites[i];
                let parent = if s.parent == 0 { 0 } else { ids[s.parent as usize - 1] };
                let site = Site { parent, function: string(s.function), file: string(s.file), ..s };
                let key = hash([site.parent, site.function, site.file, site.line, site.column].map(u64::from));
                let at = places.find(key, out.sites.len(), |i| out.sites[i] == site);
                if at == out.sites.len() { out.sites.push(site); }
                ids[i] = at as u32 + 1;
            }
            let site = if row.site == 0 { 0 } else { ids[row.site as usize - 1] };
            let row = LineRow { site, file: string(row.file), ..*row };
            if out.rows.last().is_none_or(|last| *last != LineRow { pc: last.pc, ..row }) { out.rows.push(row); }
        }
    }

    /// Writes a canonical table; nothing for an empty one.
    pub(crate) fn encode(&self, arch: TargetArch, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.write(arch, &mut Places::default(), &mut Vec::new(), w)
    }

    pub(crate) fn write(&self, arch: TargetArch, places: &mut Places, files: &mut Vec<u32>, w: &mut Vec<u8>) -> Result<(), WireError> {
        if self.rows.is_empty() { return Ok(()); }
        // Only where the file changes does it need its index.
        let named = || self.sites.iter().map(|s| s.file).chain(self.rows.iter().map(|r| r.file));
        let mut last = None;
        places.reset(named().filter(|&file| last.replace(file) != Some(file)).count());
        files.clear();
        let mut last = None;
        for file in named() {
            if last.replace(file) != Some(file) { file_index(places, files, file); }
        }
        put_uint(w, files.len() as u64)?;
        for &file in files.iter() { put_uint(w, file.into())?; }
        put_uint(w, self.sites.len() as u64)?;
        for s in &self.sites {
            for n in [s.parent, s.function, file_index(places, files, s.file), s.line, s.column] { put_uint(w, n.into())?; }
        }
        put_uint(w, self.rows.len() as u64)?;
        let mut last = LineRow { pc: 0, site: 0, file: files[0], line: 0, column: 0 };
        for row in &self.rows {
            let step = (row.pc - last.pc) / super::model::insn(arch);
            let mut head = (step.min(LONG) as u8) << 2;
            if row.file != last.file { head |= FILE; }
            if row.site != last.site { head |= SITE; }
            w.put_u8(head)?;
            if step >= LONG { put_uint(w, (step - LONG).into())?; }
            if row.file != last.file { put_uint(w, file_index(places, files, row.file).into())?; }
            if row.site != last.site { put_uint(w, row.site.into())?; }
            put_int(w, i64::from(row.line) - i64::from(last.line))?;
            put_uint(w, row.column.into())?;
            last = *row;
        }
        Ok(())
    }

    /// Reads the table of a function with `text_len` instruction bytes.
    pub(crate) fn decode(bytes: &[u8], arch: TargetArch, text_len: u32, strings: u32) -> Result<Self, WireError> {
        let mut out = Lines::default();
        Self::read(bytes, arch, text_len, strings, Some(&mut out))?;
        Ok(out)
    }

    /// Record validation needs the grammar and row count alone. With no
    /// destination, check both levels of file indices without storing either.
    pub(crate) fn read(bytes: &[u8], arch: TargetArch, text_len: u32, strings: u32, mut out: Option<&mut Self>) -> Result<usize, WireError> {
        if bytes.is_empty() { return Ok(0); }
        let mut r = WireReader::new(bytes);
        let mut files = Vec::new();
        let count = count_of(&mut r, "line files")?;
        for _ in 0..count {
            let id = below(uint(&mut r)?, strings, "line file")?;
            if out.is_some() { files.push(id); }
        }
        let file = |r: &mut WireReader<'_>| -> Result<u32, WireError> {
            let i = below(uint(r)?, count as u32, "line file")?;
            Ok(if files.is_empty() { 0 } else { files[i as usize] })
        };
        let sites = count_of(&mut r, "inline sites")?;
        let mut valid_sites = true;
        for i in 0..sites {
            let site = Site { parent: uint32(&mut r, "inline site")?, function: uint32(&mut r, "inline site")?, file: file(&mut r)?,
                line: uint32(&mut r, "line")?, column: uint32(&mut r, "column")? };
            valid_sites &= site.valid(i, strings);
            if let Some(out) = &mut out { out.sites.push(site); }
        }
        let n = count_of(&mut r, "line rows")?;
        require(count != 0, "line file")?;
        let mut last = LineRow { pc: 0, site: 0, file: files.first().copied().unwrap_or(0), line: 0, column: 0 };
        let (mut valid_rows, mut ordered) = (true, true);
        for i in 0..n {
            let head = r.u8()?;
            let mut step = u64::from(head >> 2);
            if step == LONG.into() { step += u64::from(uint32(&mut r, "line row")?); }
            ordered &= i == 0 || step != 0;
            last.pc = u32::try_from(u64::from(last.pc) + step * u64::from(super::model::insn(arch))).map_err(|_| WireError::Overflow { field: "line row" })?;
            if head & FILE != 0 { last.file = file(&mut r)?; }
            if head & SITE != 0 { last.site = uint32(&mut r, "line row")?; }
            last.line = i64::from(last.line).checked_add(int(&mut r)?).and_then(|n| u32::try_from(n).ok()).ok_or(WireError::Overflow { field: "line" })?;
            last.column = uint32(&mut r, "column")?;
            valid_rows &= last.valid(arch, text_len, strings, sites);
            if let Some(out) = &mut out { out.rows.push(last); }
        }
        r.finish()?;
        require(valid_sites, "inline site")?;
        require(valid_rows, "line row")?;
        require(ordered, "line row order")?;
        Ok(n)
    }

    /// The row that covers `pc`, None before the first.
    pub fn row_at(&self, pc: u32) -> Option<&LineRow> { self.rows[..self.rows.partition_point(|r| r.pc <= pc)].last() }

    /// The source frames of `row`, innermost first, as `(function, file, line, column)`. The last
    /// is the function itself, whose name is not in the table: None.
    pub fn frames(&self, row: &LineRow) -> impl Iterator<Item = (Option<u32>, u32, u32, u32)> + '_ {
        let mut next = Some(*row);
        core::iter::from_fn(move || {
            let at = next?;
            // A parent is always a smaller site, so the chain ends.
            let site = (at.site as usize).checked_sub(1).and_then(|i| self.sites.get(i));
            next = site.map(|s| LineRow { pc: at.pc, site: s.parent.min(at.site - 1), file: s.file, line: s.line, column: s.column });
            Some((site.map(|s| s.function), at.file, at.line, at.column))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::{encode_lines_borrowed, FunctionLines, LineScratch};
    use alloc::collections::BTreeMap;

    /// [`Lines::canonical`] with ordered maps, which it must match; as `encode` below.
    fn canonical(lines: &Lines, string: impl Fn(u32) -> u32) -> Lines {
        let mut ids: Vec<u32> = alloc::vec![0; lines.sites.len()];
        let mut known = BTreeMap::new();
        let mut out = Lines::default();
        let mut chain = Vec::new();
        for row in &lines.rows {
            let mut at = row.site;
            while at != 0 && ids[at as usize - 1] == 0 {
                chain.push(at as usize - 1);
                at = lines.sites[at as usize - 1].parent;
            }
            while let Some(i) = chain.pop() {
                let s = lines.sites[i];
                let parent = if s.parent == 0 { 0 } else { ids[s.parent as usize - 1] };
                let site = Site { parent, function: string(s.function), file: string(s.file), ..s };
                ids[i] = *known.entry(site).or_insert_with(|| {
                    out.sites.push(site);
                    out.sites.len() as u32
                });
            }
            let site = if row.site == 0 { 0 } else { ids[row.site as usize - 1] };
            let row = LineRow { site, file: string(row.file), ..*row };
            if out.rows.last().is_none_or(|last| *last != LineRow { pc: last.pc, ..row }) { out.rows.push(row); }
        }
        out
    }

    fn encode(lines: &Lines, arch: TargetArch, w: &mut Vec<u8>) -> Result<(), WireError> {
        let mut index = BTreeMap::new();
        let mut files = Vec::new();
        for file in lines.sites.iter().map(|s| s.file).chain(lines.rows.iter().map(|r| r.file)) {
            index.entry(file).or_insert_with(|| {
                files.push(file);
                files.len() as u32 - 1
            });
        }
        put_uint(w, files.len() as u64)?;
        for &file in &files { put_uint(w, file.into())?; }
        put_uint(w, lines.sites.len() as u64)?;
        for s in &lines.sites {
            for n in [s.parent, s.function, index[&s.file], s.line, s.column] { put_uint(w, n.into())?; }
        }
        put_uint(w, lines.rows.len() as u64)?;
        let mut last = LineRow { pc: 0, site: 0, file: files[0], line: 0, column: 0 };
        for row in &lines.rows {
            let step = (row.pc - last.pc) / super::super::model::insn(arch);
            let mut head = (step.min(LONG) as u8) << 2;
            if row.file != last.file { head |= FILE; }
            if row.site != last.site { head |= SITE; }
            w.put_u8(head)?;
            if step >= LONG { put_uint(w, (step - LONG).into())?; }
            if row.file != last.file { put_uint(w, index[&row.file].into())?; }
            if row.site != last.site { put_uint(w, row.site.into())?; }
            put_int(w, i64::from(row.line) - i64::from(last.line))?;
            put_uint(w, row.column.into())?;
            last = *row;
        }
        Ok(())
    }

    /// Every table against the encoder with ordered maps, all through one scratch.
    #[test]
    fn a_reused_scratch_gives_each_table_its_one_encoding() {
        let arch = TargetArch::X86_64;
        // (the reference: strings by content in order of first use, then the canonical table)
        let expected = |strings: &[String], lines: &Lines| -> Result<Vec<u8>, WireError> {
            let (ids, order) = (core::cell::RefCell::new(BTreeMap::new()), core::cell::RefCell::new(Vec::new()));
            let lines = canonical(lines, |s| *ids.borrow_mut().entry(strings[s as usize].as_str()).or_insert_with_key(|s| {
                order.borrow_mut().push(*s);
                order.borrow().len() as u32 - 1
            }));
            let mut w = Vec::new();
            put_uint(&mut w, order.borrow().len() as u64)?;
            for s in order.borrow().iter() {
                put_uint(&mut w, s.len() as u64)?;
                require(!s.is_empty() && !s.contains('\0'), "line string")?;
                w.put(s.as_bytes())?;
            }
            encode(&lines, arch, &mut w)?;
            Ok(w)
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 32) % u64::from(n)) as u32
        };
        let mut scratch = LineScratch::with_room();
        let mut out = Vec::new();
        let mut check = |strings: &[String], lines: &Lines, text_len: u64| {
            out.clear();
            out.push(0xaa);
            let got = encode_lines_borrowed(arch, text_len, strings.len(), |i| &strings[i], lines, &mut scratch, &mut out);
            let want = expected(strings, lines);
            assert_eq!(got.map(|()| &out[1..]), want.as_deref().map_err(|e| *e));
            assert_eq!(FunctionLines { strings: strings.into(), lines: lines.clone() }.encode(arch, text_len), want);
            scratch.storage()
        };
        let name = |i: u32| alloc::format!("{}/src/lib.rs", (b'a' + (i % 26) as u8) as char).repeat(1 + i as usize / 26);
        for (files, sites, rows) in [(1, 0, 1), (2, 0, 40), (2, 5, 40), (3, 30, 90), (16, 12, 80), (17, 12, 80), (90, 60, 400), (300, 200, 900)] {
            for _ in 0..8 {
                // (each name twice: a string's index says nothing of its text)
                let strings: Vec<String> = (0..2 * files).map(|i| name(i % files)).collect();
                let lines = Lines {
                    sites: (0..sites).map(|i| Site { parent: below(i + 1), function: below(2 * files), file: below(2 * files), line: 1 + below(3), column: below(2) }).collect(),
                    rows: (0..rows).map(|i| LineRow { pc: i * 70, site: below(sites + 1), file: below(2 * files), line: 1 + below(4), column: below(2) }).collect(),
                };
                check(&strings, &lines, 1 << 20);
                // In a pack the same strings have sparse, large ids.
                let sparse = |s: u32| 255 + (s % files) * 70_001;
                let (mut got, mut want) = (Vec::new(), Vec::new());
                lines.canonical(sparse).encode(arch, &mut got).unwrap();
                encode(&canonical(&lines, sparse), arch, &mut want).unwrap();
                assert_eq!(got, want);
            }
        }
        // a file left and come back to
        let row = |pc, file| LineRow { pc, site: 0, file, line: 7, column: 0 };
        let strings = ["a.rs", "b.rs", "a.rs"].map(String::from);
        let flips = Lines { sites: Vec::new(), rows: alloc::vec![row(0, 0), row(1, 1), row(2, 2), row(3, 1), row(4, 0)] };
        let warm = check(&strings, &flips, 5);
        assert_eq!(check(&strings, &flips, 5), warm, "a warm scratch keeps its storage");
        // a bad string counts only where a row names it
        for bad in ["", "a\0b"] {
            check(&[bad.into(), "b.rs".into(), "a.rs".into()], &flips, 5);
            check(&["a.rs".into(), "b.rs".into(), "a.rs".into(), bad.into()], &flips, 5);
        }
        assert_eq!(check(&strings, &flips, 5), warm);
    }

    #[test]
    fn a_scratch_works_on_after_its_string_callback_unwinds() {
        let site = |parent| Site { parent, function: 0, file: 1, line: 2, column: 0 };
        let row = |site| LineRow { pc: 0, site, file: 1, line: 7, column: 0 };
        let nested = Lines { sites: alloc::vec![site(0), site(1), site(2)], rows: alloc::vec![row(3)] };
        let mut scratch = EncodeScratch::default();
        let unwound = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            nested.canonical_into(|_| std::panic::resume_unwind(alloc::boxed::Box::new(())), &mut scratch)
        }));
        assert!(unwound.is_err() && !scratch.chain.is_empty());
        for lines in [Lines { sites: alloc::vec![site(0)], rows: alloc::vec![row(1)] }, nested] {
            lines.canonical_into(|s| s, &mut scratch);
            assert_eq!(scratch.table, canonical(&lines, |s| s));
        }
    }
}
