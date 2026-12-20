//! Compact, borrowed views of function diagnostic entries. All ordinals and PCs
//! are local to the function, and source locations carry their own file paths.

use super::{DiagEntry, DiagKind, Digest32, FnRecord, Table, TableItem, WireError, WireReader, WireWriter};

fn text(bytes: &[u8]) -> Result<&str, WireError> {
    let bad = WireError::Invalid { field: "diagnostic string" };
    if bytes.is_empty() || bytes.contains(&0) { return Err(bad); }
    core::str::from_utf8(bytes).map_err(|_| bad)
}

/// The function's display key. The entry header already supplies its byte length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FnName<'a>(pub &'a str);

impl<'a> FnName<'a> {
    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put(text(self.0.as_bytes())?.as_bytes())
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        Ok(Self(text(bytes)?))
    }
}

/// A PC-to-source row. The line is one-based, the column and file byte offset
/// zero-based. For inline chains the location identifies a frame's call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocation<'a> {
    pub pc: u32,
    pub path: &'a str,
    pub byte: u32,
    pub line: u32,
    pub column: u32,
    pub inline: Option<InlineSite<'a>>,
}

/// Consecutive rows with the same `[pc, end)` give a chain, innermost first.
/// Different chains have ordered, non-overlapping ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSite<'a> {
    pub end: u32,
    pub name: FnName<'a>,
}

// Unsigned LEB128, rejecting aliases and values beyond u32 on the fifth byte.
fn put_number(w: &mut impl WireWriter, mut n: u32) -> Result<(), WireError> {
    while n >= 128 {
        w.put_u8((n & 127) as u8 | 128)?;
        n >>= 7;
    }
    w.put_u8(n as u8)
}

fn number(r: &mut WireReader<'_>) -> Result<u32, WireError> {
    let mut value = 0;
    for shift in (0..32).step_by(7) {
        let b = r.u8()?;
        if shift == 28 && b > 15 { return Err(WireError::Overflow { field: "diagnostic integer" }); }
        value |= u32::from(b & 127) << shift;
        if b < 128 {
            if shift != 0 && b == 0 { return Err(WireError::Invalid { field: "overlong diagnostic integer" }); }
            return Ok(value);
        }
    }
    Err(WireError::Overflow { field: "diagnostic integer" })
}

fn put_string(w: &mut impl WireWriter, s: &str) -> Result<(), WireError> {
    let n = u32::try_from(s.len()).map_err(|_| WireError::Overflow { field: "diagnostic string" })?;
    put_number(w, n)?;
    w.put(text(s.as_bytes())?.as_bytes())
}

fn string<'a>(r: &mut WireReader<'a>, n: u32) -> Result<&'a str, WireError> {
    text(r.take(crate::to_usize(u64::from(n), "diagnostic string")?)?)
}

impl SourceLocation<'_> {
    fn check(&self, prev: Option<Self>, kind: DiagKind, body: &FnRecord<'_>) -> Result<(), WireError> {
        let align = body.target_arch.insn_align();
        if self.line == 0 || u64::from(self.pc) >= body.text_len || u64::from(self.pc) % align != 0 {
            return Err(WireError::Invalid { field: "source location" });
        }
        match (kind, self.inline) {
            (DiagKind::PcSource, None) => {
                if prev.is_some_and(|p| p.pc >= self.pc) { return Err(WireError::Invalid { field: "source order" }); }
            }
            (DiagKind::InlineFrames, Some(site)) => {
                if site.end <= self.pc || u64::from(site.end) > body.text_len || u64::from(site.end) % align != 0 {
                    return Err(WireError::Invalid { field: "inline range" });
                }
                if let Some(Self { pc, inline: Some(last), .. }) = prev {
                    if self.pc < last.end && (self.pc, site.end) != (pc, last.end) {
                        return Err(WireError::Invalid { field: "inline chain order" });
                    }
                }
            }
            _ => return Err(WireError::Invalid { field: "source kind" }),
        }
        Ok(())
    }
}

impl DiagKind {
    /// PC deltas, paths (zero length repeats the previous path), source positions
    /// and optional inline span lengths and names. Each integer uses unsigned LEB128.
    pub fn encode_sources(self, rows: &[SourceLocation<'_>], body: &FnRecord<'_>, w: &mut impl WireWriter) -> Result<(), WireError> {
        if rows.is_empty() { return Err(WireError::Invalid { field: "empty source map" }); }
        put_number(w, u32::try_from(rows.len()).map_err(|_| WireError::Overflow { field: "source count" })?)?;
        let mut prev = None;
        for row in rows {
            row.check(prev, self, body)?;
            put_number(w, row.pc - prev.map_or(0, |p| p.pc))?;
            if prev.is_some_and(|p| p.path == row.path) { put_number(w, 0)?; } else { put_string(w, row.path)?; }
            put_number(w, row.byte)?;
            put_number(w, row.line)?;
            put_number(w, row.column)?;
            if let Some(site) = row.inline {
                put_number(w, site.end - row.pc)?;
                put_string(w, site.name.0)?;
            }
            prev = Some(*row);
        }
        Ok(())
    }
}

impl<'a> DiagEntry<'a> {
    /// Visit each source location without allocating. The tail's CRC is checked
    /// before the record yields the entry via [`FnRecord::diag_entries`].
    pub fn visit_sources(&self, body: &FnRecord<'_>, mut visit: impl FnMut(SourceLocation<'a>)) -> Result<(), WireError> {
        let mut r = WireReader::new(self.bytes);
        let count = number(&mut r)?;
        if count == 0 { return Err(WireError::Invalid { field: "empty source map" }); }
        let mut prev: Option<SourceLocation<'_>> = None;
        for _ in 0..count {
            let pc = prev.map_or(0, |p| p.pc).checked_add(number(&mut r)?).ok_or(WireError::Overflow { field: "source pc" })?;
            let n = number(&mut r)?;
            let path = if n == 0 {
                prev.ok_or(WireError::Invalid { field: "missing source path" })?.path
            } else {
                let path = string(&mut r, n)?;
                if prev.is_some_and(|p| p.path == path) { return Err(WireError::Invalid { field: "repeated source path" }); }
                path
            };
            let (byte, line, column) = (number(&mut r)?, number(&mut r)?, number(&mut r)?);
            let inline = if self.kind == DiagKind::InlineFrames {
                let end = pc.checked_add(number(&mut r)?).ok_or(WireError::Overflow { field: "inline end" })?;
                let n = number(&mut r)?;
                Some(InlineSite { end, name: FnName(string(&mut r, n)?) })
            } else { None };
            let row = SourceLocation { pc, path, byte, line, column, inline };
            row.check(prev, self.kind, body)?;
            visit(row);
            prev = Some(row);
        }
        r.finish()
    }
}

/// What the installed version depends on. A guard producer and its fallback
/// target may differ, as may the summaries read for a single call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ReloadKind {
    Inlined = 1,
    RetainedCopy = 2,
    Nounwind = 3,
    Nocapture = 4,
    GuardProducer = 5,
    GuardedTarget = 6,
    SummaryFile = 7,
    AddressTaken = 8,
    VtableMaker = 9,
    Layout = 10,
    IpSummary = 11,
    ConstCopy = 12,
}

impl ReloadKind {
    pub const ALL: [Self; 12] = [Self::Inlined, Self::RetainedCopy, Self::Nounwind, Self::Nocapture, Self::GuardProducer,
        Self::GuardedTarget, Self::SummaryFile, Self::AddressTaken, Self::VtableMaker, Self::Layout, Self::IpSummary, Self::ConstCopy];
}

/// Stable reverse edge to a function, file, vtable or layout-sensitive object.
/// The proof names the exact certified read, including its context (e.g. argument
/// or patch offset) and fact. Resolve it against this body's certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReloadDep {
    pub kind: ReloadKind,
    pub subject: Digest32,
    pub proof: Digest32,
}

impl TableItem for ReloadDep {
    const LEN: usize = 1 + 2 * Digest32::LEN;

    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u8(self.kind as u8)?;
        self.subject.put(w)?;
        self.proof.put(w)
    }

    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let tag = r.u8()?;
        let kind = ReloadKind::ALL.into_iter().find(|&k| k as u8 == tag)
            .ok_or(WireError::UnknownTag { field: "reload dependency", tag: u64::from(tag) })?;
        Ok(Self { kind, subject: Digest32::get(r)?, proof: Digest32::get(r)? })
    }
}

/// Exact set for the containing object's installed version. An explicitly
/// encoded zero count is distinct from a missing certificate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReloadDeps<'a>(pub Table<'a, ReloadDep>);

impl<'a> ReloadDeps<'a> {
    fn check(&self) -> Result<(), WireError> {
        let mut prev = None;
        for i in 0..self.0.len() {
            let dep = self.0.try_get(i)?;
            if dep.subject.is_zero() || dep.proof.is_zero() || prev.is_some_and(|p| p >= dep) {
                return Err(WireError::Invalid { field: "reload dependency" });
            }
            prev = Some(dep);
        }
        Ok(())
    }

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.check()?;
        w.put_u32(self.0.count("reload dependencies")?)?;
        self.0.write(w)
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let count = r.u32()?;
        let deps = Self(Table::read(&mut r, count, "reload dependencies")?);
        r.finish()?;
        deps.check()?;
        Ok(deps)
    }
}

impl<'a> FnRecord<'a> {
    /// A missing or corrupt proof requires a conservative restart.
    pub fn reload_deps(&self) -> Result<ReloadDeps<'a>, WireError> {
        let entry = self.diag_entries()?.find(|e| e.kind == DiagKind::ReloadDeps)
            .ok_or(WireError::Invalid { field: "missing reload dependencies" })?;
        ReloadDeps::decode(entry.bytes)
    }
}
