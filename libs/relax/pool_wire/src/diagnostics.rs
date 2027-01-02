//! Compact, borrowed views of function diagnostic entries.

use super::{DiagKind, Digest32, FnRecord, Table, TableItem, WireError, WireReader, WireWriter};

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

/// What the installed version depends on. The summaries read for a
/// single call may differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ReloadKind {
    Inlined = 1,
    RetainedCopy = 2,
    Nounwind = 3,
    Nocapture = 4,
    GuardedTarget = 6,
    SummaryFile = 7,
    AddressTaken = 8,
    VtableMaker = 9,
    Layout = 10,
    IpSummary = 11,
    ConstCopy = 12,
}

impl ReloadKind {
    pub const ALL: [Self; 11] = [Self::Inlined, Self::RetainedCopy, Self::Nounwind, Self::Nocapture,
        Self::GuardedTarget, Self::SummaryFile, Self::AddressTaken, Self::VtableMaker, Self::Layout, Self::IpSummary, Self::ConstCopy];
}

/// Stable reverse edge to a function, file, vtable or layout-sensitive object.
/// The proof names the exact certified read, including its context (e.g. argument)
/// and fact. Resolve it against this body's certificate.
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
