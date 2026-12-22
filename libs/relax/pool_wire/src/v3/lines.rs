//! A function's line table: from an instruction offset to file, line and the chain of inlined
//! calls around it. Each function has its own, also where it shares its code with others.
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

impl Lines {
    pub fn is_empty(&self) -> bool { self.rows.is_empty() }

    /// The rules a table of `text_len` instruction bytes keeps.
    pub(super) fn check(&self, arch: TargetArch, text_len: u32, strings: u32) -> Result<(), WireError> {
        for (i, s) in self.sites.iter().enumerate() {
            require(s.parent as usize <= i && s.line != 0 && s.function < strings && s.file < strings, "inline site")?;
        }
        for row in &self.rows {
            require(row.pc < text_len && row.pc % super::model::insn(arch) == 0 && row.line != 0 && row.file < strings
                && row.site as usize <= self.sites.len(), "line row")?;
        }
        require(self.rows.is_sorted_by(|a, b| a.pc < b.pc), "line row order")
    }

    /// The canonical table with the same answers, its strings renumbered: sites no row reaches
    /// and rows that change nothing dropped, equal sites merged, the rest in order of first use.
    /// The table was checked.
    pub(super) fn canonical(&self, string: impl Fn(u32) -> u32) -> Lines {
        let mut ids: Vec<u32> = alloc::vec![0; self.sites.len()];
        let mut known = alloc::collections::BTreeMap::new();
        let mut out = Lines::default();
        let mut chain = Vec::new();
        for row in &self.rows {
            let mut at = row.site;
            while at != 0 && ids[at as usize - 1] == 0 {
                chain.push(at as usize - 1);
                at = self.sites[at as usize - 1].parent;
            }
            while let Some(i) = chain.pop() {
                let s = self.sites[i];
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

    /// Writes a canonical table; nothing for an empty one.
    pub(super) fn encode(&self, arch: TargetArch, w: &mut Vec<u8>) -> Result<(), WireError> {
        if self.rows.is_empty() { return Ok(()); }
        let mut index = alloc::collections::BTreeMap::new();
        let mut files = Vec::new();
        for file in self.sites.iter().map(|s| s.file).chain(self.rows.iter().map(|r| r.file)) {
            index.entry(file).or_insert_with(|| {
                files.push(file);
                files.len() as u32 - 1
            });
        }
        put_uint(w, files.len() as u64)?;
        for &file in &files { put_uint(w, file.into())?; }
        put_uint(w, self.sites.len() as u64)?;
        for s in &self.sites {
            for n in [s.parent, s.function, index[&s.file], s.line, s.column] { put_uint(w, n.into())?; }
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
            if row.file != last.file { put_uint(w, index[&row.file].into())?; }
            if row.site != last.site { put_uint(w, row.site.into())?; }
            put_int(w, i64::from(row.line) - i64::from(last.line))?;
            put_uint(w, row.column.into())?;
            last = *row;
        }
        Ok(())
    }

    /// Reads the table of a function with `text_len` instruction bytes.
    pub(super) fn decode(bytes: &[u8], arch: TargetArch, text_len: u32, strings: u32) -> Result<Self, WireError> {
        let mut out = Lines::default();
        if bytes.is_empty() { return Ok(out); }
        let mut r = WireReader::new(bytes);
        let mut files = Vec::new();
        for _ in 0..count_of(&mut r, "line files")? { files.push(below(uint(&mut r)?, strings, "line file")?); }
        let file = |r: &mut WireReader<'_>| -> Result<u32, WireError> { Ok(files[below(uint(r)?, files.len() as u32, "line file")? as usize]) };
        for _ in 0..count_of(&mut r, "inline sites")? {
            out.sites.push(Site { parent: uint32(&mut r, "inline site")?, function: uint32(&mut r, "inline site")?, file: file(&mut r)?,
                line: uint32(&mut r, "line")?, column: uint32(&mut r, "column")? });
        }
        let n = count_of(&mut r, "line rows")?;
        let mut last = LineRow { pc: 0, site: 0, file: *files.first().ok_or(WireError::Invalid { field: "line file" })?, line: 0, column: 0 };
        for _ in 0..n {
            let head = r.u8()?;
            let mut step = u64::from(head >> 2);
            if step == LONG.into() { step += u64::from(uint32(&mut r, "line row")?); }
            last.pc = u32::try_from(u64::from(last.pc) + step * u64::from(super::model::insn(arch))).map_err(|_| WireError::Overflow { field: "line row" })?;
            if head & FILE != 0 { last.file = file(&mut r)?; }
            if head & SITE != 0 { last.site = uint32(&mut r, "line row")?; }
            last.line = i64::from(last.line).checked_add(int(&mut r)?).and_then(|n| u32::try_from(n).ok()).ok_or(WireError::Overflow { field: "line" })?;
            last.column = uint32(&mut r, "column")?;
            out.rows.push(last);
        }
        r.finish()?;
        out.check(arch, text_len, strings)?;
        Ok(out)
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
