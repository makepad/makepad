//! What an archive holds, decoded: the owned form [`Model::encode`] writes and
//! [`super::Archive::model`] reads back, with the encoding of each element.

use super::*;
use crate::recipe::AppSeal;
use crate::types::{LoweringMode, RelocField, RelocRole};
use crate::record::{BodyFeatureStamp, DataKind};
use alloc::string::String;

/// The first 16 bytes of a symbol's digest. The identity node beside it proves the symbol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(pub [u8; KEY_LEN]);

impl Key {
    pub fn of(sym: &Digest32) -> Self {
        let mut key = [0; KEY_LEN];
        key.copy_from_slice(&sym.0[..KEY_LEN]);
        Key(key)
    }
}

/// How many of everything an ordinal can name.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub strings: u32,
    pub nodes: u32,
    pub stamps: u32,
    pub fns: u32,
    pub descs: u32,
    pub data: u32,
}

impl Limits {
    pub fn of(header: &Header) -> Self {
        let count = |section| header.count(section);
        Self { strings: count(Section::Strings), nodes: count(Section::Dict), stamps: count(Section::Stamps), fns: count(Section::Fns),
            descs: count(Section::Descs), data: count(Section::Data) }
    }
}

/// What code, data and boot items point at. Ordinals, so no digest is repeated in a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Ref {
    /// The first row of a function's symbol; the app's slot list picks the variant.
    Fn(u32),
    Desc(u32),
    Data(u32),
    /// The code of the body holding the reference, whichever function it runs as; its function's
    /// slot is a [`Ref::Fn`]. Only in code.
    Own,
}

impl Ref {
    /// The wire number: the ordinal above a two-bit tag, 3 for none and 7 for the body itself.
    fn number(target: Option<Ref>) -> u64 {
        match target {
            Some(Ref::Fn(n)) => u64::from(n) << 2,
            Some(Ref::Desc(n)) => u64::from(n) << 2 | 1,
            Some(Ref::Data(n)) => u64::from(n) << 2 | 2,
            None => 3,
            Some(Ref::Own) => 7,
        }
    }

    fn put(target: Option<Ref>, w: &mut Vec<u8>) -> Result<(), WireError> { put_uint(w, Ref::number(target)) }

    fn get(r: &mut WireReader<'_>, limits: &Limits) -> Result<Option<Ref>, WireError> {
        let v = uint(r)?;
        Ok(match v & 3 {
            0 => Some(Ref::Fn(below(v >> 2, limits.fns, "function reference")?)),
            1 => Some(Ref::Desc(below(v >> 2, limits.descs, "descriptor reference")?)),
            2 => Some(Ref::Data(below(v >> 2, limits.data, "data reference")?)),
            _ => match v {
                3 => None,
                7 => Some(Ref::Own),
                tag => return Err(WireError::UnknownTag { field: "reference", tag }),
            },
        })
    }
}

/// The optimisation a body was built with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Tier {
    /// Unoptimised startup code.
    Base = 0,
    O1 = 1,
    O2 = 2,
    /// O3 without a measured profile.
    O3 = 3,
    /// O3 from a measured profile.
    O3Pgo = 4,
    /// Optimised for size: cold code.
    CompactOz = 5,
    /// O3 without a measured profile that copies callees outside its loops too.
    O3Full = 6,
}

impl Tier {
    pub const ALL: [Tier; 7] = [Tier::Base, Tier::O1, Tier::O2, Tier::O3, Tier::O3Pgo, Tier::CompactOz, Tier::O3Full];

    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        Tier::ALL.get(usize::from(v)).copied().ok_or(WireError::UnknownTag { field: "tier", tag: v.into() })
    }

    pub const fn label(self) -> &'static str {
        match self {
            Tier::Base => "base",
            Tier::O1 => "O1",
            Tier::O2 => "O2",
            Tier::O3 => "O3",
            Tier::O3Pgo => "O3+PGO",
            Tier::CompactOz => "Oz",
            Tier::O3Full => "O3 full",
        }
    }
}

/// How a body was built and what may become of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub tier: Tier,
    pub mode: LoweringMode,
    /// The body's checks passed: only verified code runs.
    pub verified: bool,
    /// Built before one of its inputs was final.
    pub provisional: bool,
    /// May be re-armed with counters for a profile.
    pub counting: bool,
    /// Its tier is the function's ceiling.
    pub capped: bool,
    /// The generation of the profile behind an `O3Pgo` body; 0 for every other tier.
    pub profile_gen: u64,
}

impl Verdict {
    pub(super) fn flags(&self) -> u8 {
        u8::from(self.verified) | u8::from(self.provisional) << 1 | u8::from(self.counting) << 2 | u8::from(self.capped) << 3
    }

    pub(super) fn from_wire(tier: u8, mode: u8, flags: u8, profile_gen: u64) -> Result<Self, WireError> {
        if flags & !15 != 0 { return Err(WireError::Reserved { field: "verdict flags" }); }
        let v = Verdict { tier: Tier::from_u8(tier)?, mode: LoweringMode::from_u8(mode)?, verified: flags & 1 != 0, provisional: flags & 2 != 0,
            counting: flags & 4 != 0, capped: flags & 8 != 0, profile_gen };
        v.validate()?;
        Ok(v)
    }

    /// A profile exactly on `O3Pgo` bodies, and compile-time evaluation only at the base tier.
    pub fn validate(&self) -> Result<(), WireError> {
        require((self.tier == Tier::O3Pgo) == (self.profile_gen != 0), "tier profile")?;
        require(self.mode != LoweringMode::Ctfe || self.tier == Tier::Base, "ctfe tier")
    }
}

/// The receiver capabilities (`ABI_*` of the archive's architecture) and the correctness epochs
/// of the compiler features a body was built under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub abi_flags: u32,
    pub features: BodyFeatureStamp,
}

impl Stamp {
    pub const LEN: usize = 4 + BodyFeatureStamp::LEN;

    pub(super) fn encode(&self, arch: TargetArch, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.check(arch)?;
        w.put_u32(self.abi_flags)?;
        self.features.encode(w)
    }

    pub(super) fn decode(bytes: &[u8], arch: TargetArch) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let stamp = Stamp { abi_flags: r.u32()?, features: BodyFeatureStamp::decode(&mut r)? };
        r.finish()?;
        stamp.check(arch)?;
        Ok(stamp)
    }

    fn check(&self, arch: TargetArch) -> Result<(), WireError> {
        if self.abi_flags & !arch.abi_flags() != 0 { return Err(WireError::Reserved { field: "abi flags" }); }
        Ok(())
    }
}

/// One identity node: opaque bytes over earlier nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Node {
    pub bytes: Vec<u8>,
    pub children: Vec<u32>,
}

impl Node {
    /// `at`: the node's own id. Children are written as their distance back from it.
    pub(super) fn encode(&self, at: u32, w: &mut Vec<u8>) -> Result<(), WireError> {
        put_uint(w, self.children.len() as u64)?;
        for &child in &self.children {
            require(child < at, "node order")?;
            put_uint(w, (at - child).into())?;
        }
        w.put(&self.bytes)
    }

    pub(super) fn decode(at: u32, bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let mut children = Vec::new();
        for _ in 0..count_of(&mut r, "node children")? {
            let back = uint(&mut r)?;
            require(back != 0 && back <= at.into(), "node order")?;
            children.push(at - back as u32);
        }
        Ok(Node { children, bytes: r.take(r.remaining())?.into() })
    }
}

/// One relocation: patch `field` at `off` with the resolved `role` of `target` plus `addend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reloc {
    pub off: u32,
    pub field: RelocField,
    pub role: RelocRole,
    /// None: a role that needs no symbol.
    pub target: Option<Ref>,
    pub addend: i64,
}

/// The instruction alignment, and the unit of a line row's PC steps.
pub(super) const fn insn(arch: TargetArch) -> u32 {
    match arch {
        TargetArch::X86_64 => 1,
        TargetArch::Aarch64 => 4,
    }
}

impl Reloc {
    pub(super) fn key(&self) -> (u32, u8, u8, u64, i64) { (self.off, self.field as u8, self.role as u8, Ref::number(self.target), self.addend) }

    /// `relocs` to the end of a body or data item.
    pub(super) fn put_all(relocs: &[Reloc], w: &mut Vec<u8>) -> Result<(), WireError> {
        let mut at = 0;
        for r in relocs {
            put_uint(w, r.off.checked_sub(at).ok_or(WireError::Invalid { field: "relocation order" })?.into())?;
            at = r.off;
            w.put_u8(r.field as u8 | (r.role as u8) << 4)?;
            Ref::put(r.target, w)?;
            put_int(w, r.addend)?;
        }
        Ok(())
    }

    /// The relocation after one at `at`.
    fn get(r: &mut WireReader<'_>, at: u32, limits: &Limits) -> Result<Self, WireError> {
        let off = at.checked_add(uint32(r, "relocation offset")?).ok_or(WireError::Overflow { field: "relocation offset" })?;
        let kind = r.u8()?;
        Ok(Reloc { off, field: RelocField::from_u8(kind & 15)?, role: RelocRole::from_u8(kind >> 4)?, target: Ref::get(r, limits)?, addend: int(r)? })
    }

    /// Appends the relocations up to the end of `r`.
    fn get_all(r: &mut WireReader<'_>, limits: &Limits, relocs: &mut Vec<Reloc>) -> Result<(), WireError> {
        // Each takes four bytes at least.
        relocs.reserve(r.remaining() / 4);
        let mut at = 0u32;
        while r.remaining() > 0 {
            let reloc = Reloc::get(r, at, limits)?;
            at = reloc.off;
            relocs.push(reloc);
        }
        Ok(())
    }

    /// Checks relocations against the bytes they patch, code for `arch` or a data image for None:
    /// strictly ascending, inside the bytes, disjoint, fields the target has, and zeros under
    /// every whole-field patch.
    pub(super) fn check_all(relocs: &[Reloc], bytes: &[u8], arch: Option<TargetArch>) -> Result<(), WireError> {
        require(relocs.is_sorted_by(|a, b| a.key() < b.key()), "relocation order")?;
        let mut patched = 0;
        relocs.iter().try_for_each(|r| r.check(&mut patched, bytes, arch))
    }

    /// The rules of one relocation. `patched` is where the patches before it end.
    fn check(&self, patched: &mut u64, bytes: &[u8], arch: Option<TargetArch>) -> Result<(), WireError> {
        let end = checked_range(self.off.into(), self.field.width(), bytes.len() as u64, "reloc site")?;
        match (self.field, arch) {
            (RelocField::Pool64 | RelocField::Imm32, _) => {}
            (RelocField::Note, Some(_)) => require(self.off == 0, "note offset")?,
            (RelocField::X64Rel32 | RelocField::X64Branch32, Some(TargetArch::X86_64)) => {}
            (RelocField::A64Adrp | RelocField::A64AddLo12 | RelocField::A64LdrLo12X | RelocField::A64LdrUImm12X | RelocField::A64MovzMovk
                | RelocField::A64Branch26, Some(TargetArch::Aarch64)) => {
                if self.off % insn(TargetArch::Aarch64) != 0 { return Err(WireError::Misaligned { field: "reloc site" }); }
            }
            _ => return Err(WireError::Invalid { field: "reloc field for target" }),
        }
        require(arch.is_some() || self.target != Some(Ref::Own), "data reference to itself")?;
        if self.field == RelocField::Note { return Ok(()); }
        require(u64::from(self.off) >= *patched, "overlapping relocations")?;
        *patched = end;
        if matches!(self.field, RelocField::Pool64 | RelocField::Imm32 | RelocField::X64Rel32 | RelocField::X64Branch32) {
            require(bytes[self.off as usize..end as usize].iter().all(|&b| b == 0), "reloc placeholder")?;
        }
        Ok(())
    }
}

/// A body's relocations, each decoded and checked against its code ([`Reloc::check_all`]) as it is
/// taken. The first bad one is the last.
pub(super) struct Relocs<'a> {
    r: WireReader<'a>,
    limits: Limits,
    code: &'a [u8],
    arch: TargetArch,
    last: Option<Reloc>,
    patched: u64,
}

impl<'a> Relocs<'a> {
    pub(super) fn new(r: WireReader<'a>, limits: Limits, code: &'a [u8], arch: TargetArch) -> Self { Self { r, limits, code, arch, last: None, patched: 0 } }

    fn take(&mut self) -> Result<Reloc, WireError> {
        let reloc = Reloc::get(&mut self.r, self.last.map_or(0, |l| l.off), &self.limits)?;
        require(self.last.is_none_or(|l| l.key() < reloc.key()), "relocation order")?;
        reloc.check(&mut self.patched, self.code, Some(self.arch))?;
        self.last = Some(reloc);
        Ok(reloc)
    }
}

impl Iterator for Relocs<'_> {
    type Item = Result<Reloc, WireError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.r.remaining() == 0 { return None; }
        let next = self.take();
        if next.is_err() { self.r = WireReader::new(&[]); }
        Some(next)
    }

    // Each takes four bytes at least.
    fn size_hint(&self) -> (usize, Option<usize>) { (0, Some(self.r.remaining() / 4)) }
}

/// Whether no row of `list` is there twice.
fn distinct(list: &[u32]) -> bool {
    let Some(&max) = list.iter().max() else { return true };
    let words = max as usize / 64 + 1;
    if words > list.len().max(1024) {
        let mut sorted = list.to_vec();
        sorted.sort_unstable();
        return sorted.is_sorted_by(|a, b| a < b);
    }
    let mut seen = alloc::vec![0u64; words];
    list.iter().all(|&n| {
        let (word, bit) = (&mut seen[n as usize / 64], 1 << (n % 64));
        let new = *word & bit == 0;
        *word |= bit;
        new
    })
}

/// The outlined (cold) part of a body, inside its code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub offset: u32,
    pub unwind: Vec<u8>,
}

/// One body, unlinked: every relocated field is zero where the relocation writes all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code {
    pub verdict: Verdict,
    /// Into [`Model::stamps`].
    pub stamp: u32,
    /// A power of two, at least an instruction's alignment.
    pub align: u32,
    pub frame_size: u32,
    /// Where calls enter.
    pub entry: u32,
    /// The end of the instructions; the constant pool follows.
    pub text_len: u32,
    pub code: Vec<u8>,
    pub unwind: Vec<u8>,
    pub part: Option<Part>,
    pub relocs: Vec<Reloc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Known, not built: compiled when it is first called.
    Absent,
    /// Runs the code of another function (its symbol's first row).
    Alias(u32),
    Code(Code),
}

/// What an edge names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subject {
    /// The first row of a function's symbol.
    Fn(u32),
    /// An identity node: a definition, type, impl query or file.
    Node(u32),
    Data(u32),
    /// The function whose edge it is.
    Own,
}

/// The facts an edge states beyond the dependency itself. Every other fact is recomputed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeFact {
    None,
    /// On [`Edge::ADDRESS_TAKEN`] edges: whether the subject's address is taken.
    AddressTaken(bool),
}

/// Something a build read: an input whose change makes the body stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    /// The compiler's read kind, 1..=31.
    pub kind: u8,
    pub subject: Subject,
    /// A node that qualifies the subject, for the kinds that need one.
    pub context: Option<u32>,
    pub fact: EdgeFact,
}

impl Edge {
    pub const ADDRESS_TAKEN: u8 = 23;

    /// Kind, whether edges have a context, and the subject's space: one run on the wire.
    fn run(&self) -> u8 {
        let space = match self.subject {
            Subject::Fn(_) => 0,
            Subject::Node(_) => 1,
            Subject::Data(_) => 2,
            Subject::Own => 3,
        };
        self.kind | space << 5 | u8::from(self.context.is_some()) << 7
    }

    fn ordinal(&self) -> u32 {
        match self.subject {
            Subject::Fn(n) | Subject::Node(n) | Subject::Data(n) => n,
            Subject::Own => 0,
        }
    }

    fn key(&self) -> (u8, u32, Option<u32>, EdgeFact) { (self.run(), self.ordinal(), self.context, self.fact) }

    /// Sorts and deduplicates `edges` and writes them as runs: a run byte, a count, and per edge
    /// the ordinal's step (shifted over the flag of an `ADDRESS_TAKEN` edge) and context.
    pub(super) fn put_all(mut edges: Vec<Edge>, w: &mut Vec<u8>) -> Result<(), WireError> {
        edges.sort_unstable_by_key(Edge::key);
        edges.dedup();
        for run in edges.chunk_by(|a, b| a.run() == b.run()) {
            require((1..=31).contains(&run[0].kind), "edge kind")?;
            w.put_u8(run[0].run())?;
            put_uint(w, run.len() as u64)?;
            let mut last = 0;
            for e in run {
                let step = u64::from(e.ordinal() - last);
                last = e.ordinal();
                match (e.kind, e.fact) {
                    (Edge::ADDRESS_TAKEN, EdgeFact::AddressTaken(taken)) => put_uint(w, step << 1 | u64::from(taken))?,
                    (Edge::ADDRESS_TAKEN, _) | (_, EdgeFact::AddressTaken(_)) => return Err(WireError::Invalid { field: "edge fact" }),
                    (_, EdgeFact::None) => put_uint(w, step)?,
                }
                if let Some(node) = e.context { put_uint(w, node.into())?; }
            }
        }
        Ok(())
    }

    /// Each edge of a function, in order.
    pub(super) fn each(bytes: &[u8], limits: &Limits, mut f: impl FnMut(Edge) -> Result<(), WireError>) -> Result<(), WireError> {
        let mut r = WireReader::new(bytes);
        while r.remaining() > 0 {
            let run = r.u8()?;
            let kind = run & 31;
            require(kind != 0, "edge kind")?;
            let mut last = 0u64;
            for _ in 0..count_of(&mut r, "edge count")? {
                let mut step = uint(&mut r)?;
                let mut fact = EdgeFact::None;
                if kind == Edge::ADDRESS_TAKEN {
                    fact = EdgeFact::AddressTaken(step & 1 != 0);
                    step >>= 1;
                }
                last = last.checked_add(step).ok_or(WireError::Overflow { field: "edge subject" })?;
                let subject = match run >> 5 & 3 {
                    0 => Subject::Fn(below(last, limits.fns, "edge subject")?),
                    1 => Subject::Node(below(last, limits.nodes, "edge subject")?),
                    2 => Subject::Data(below(last, limits.data, "edge subject")?),
                    _ => {
                        require(last == 0, "edge subject")?;
                        Subject::Own
                    }
                };
                let context = if run & 0x80 != 0 { Some(below(uint(&mut r)?, limits.nodes, "edge context")?) } else { None };
                f(Edge { kind, subject, context, fact })?;
            }
        }
        Ok(())
    }
}

/// One function of one symbol. Functions of equal `key` are variants of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub key: Key,
    /// The identity node whose hash is the symbol.
    pub node: u32,
    /// The display name, into [`Model::strings`].
    pub name: u32,
    pub body: Body,
    pub edges: Vec<Edge>,
    pub lines: Lines,
}

/// Something the receiver resolves itself. The compiler owns the tags and payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desc {
    pub key: Key,
    pub tag: u8,
    pub flags: u8,
    pub aux: u16,
    pub target: Option<Ref>,
    pub node: Option<u32>,
    pub payload: Vec<u8>,
}

fn put_option(v: Option<u32>, w: &mut Vec<u8>) -> Result<(), WireError> { put_uint(w, v.map_or(0, |n| u64::from(n) + 1)) }

fn node_option(r: &mut WireReader<'_>, limits: &Limits) -> Result<Option<u32>, WireError> {
    uint(r)?.checked_sub(1).map(|n| below(n, limits.nodes, "identity node")).transpose()
}

impl Desc {
    pub(super) fn encode(&self, w: &mut Vec<u8>) -> Result<(), WireError> {
        require(self.target != Some(Ref::Own), "descriptor target")?;
        w.put_u8(self.tag)?;
        w.put_u8(self.flags)?;
        w.put_u16(self.aux)?;
        Ref::put(self.target, w)?;
        put_option(self.node, w)?;
        w.put(&self.payload)
    }

    pub(super) fn decode(key: Key, bytes: &[u8], limits: &Limits) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let (tag, flags, aux) = (r.u8()?, r.u8()?, r.u16()?);
        let target = Ref::get(&mut r, limits)?;
        require(target != Some(Ref::Own), "descriptor target")?;
        Ok(Desc { key, tag, flags, aux, target, node: node_option(&mut r, limits)?, payload: r.take(r.remaining())?.into() })
    }
}

/// One data object. Objects may point at each other: they are placed first and patched after.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Data {
    pub key: Key,
    pub kind: DataKind,
    /// A power of two that divides `size`.
    pub align: u32,
    pub size: u64,
    pub node: Option<u32>,
    /// `size` bytes, every patched word zero; empty for a zero-filled kind.
    pub init: Vec<u8>,
    /// Pointer words (`Pool64`) and 32-bit immediates (`Imm32`).
    pub relocs: Vec<Reloc>,
}

/// A data item without its image: where that is in DATA_IMAGE, `size` bytes of it.
pub struct DataItem {
    pub data: Data,
    pub image: Option<u64>,
}

impl Data {
    /// `image`: where the object's image starts in DATA_IMAGE.
    pub(super) fn encode(&self, image: u64, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.check()?;
        w.put_u8(self.kind as u8)?;
        w.put_u8(self.align.trailing_zeros() as u8)?;
        put_uint(w, self.size)?;
        put_option(self.node, w)?;
        if !self.kind.zero_filled() { put_uint(w, image)?; }
        Reloc::put_all(&self.relocs, w)
    }

    /// The object without its relocations, which go to the end of `relocs`.
    pub(super) fn decode(key: Key, bytes: &[u8], limits: &Limits, relocs: &mut Vec<Reloc>) -> Result<DataItem, WireError> {
        let mut r = WireReader::new(bytes);
        let kind = DataKind::from_u16(r.u8()?.into())?;
        let align = 1u32.checked_shl(r.u8()?.into()).ok_or(WireError::Invalid { field: "data align" })?;
        let size = uint(&mut r)?;
        let node = node_option(&mut r, limits)?;
        let image = if kind.zero_filled() { None } else { Some(uint(&mut r)?) };
        Reloc::get_all(&mut r, limits, relocs)?;
        Ok(DataItem { data: Data { key, kind, align, size, node, init: Vec::new(), relocs: Vec::new() }, image })
    }

    pub(super) fn check(&self) -> Result<(), WireError> {
        require(self.align.is_power_of_two(), "data align")?;
        if self.size % u64::from(self.align) != 0 { return Err(WireError::Misaligned { field: "data size" }); }
        require(self.init.len() as u64 == if self.kind.zero_filled() { 0 } else { self.size }, "data image length")?;
        Reloc::check_all(&self.relocs, &self.init, None)
    }
}

/// One step of an app's startup beside its code: an import, a declaration, a set of vtable
/// makers. The compiler owns the tags and payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootItem {
    pub tag: u8,
    pub refs: Vec<Ref>,
    pub payload: Vec<u8>,
}

/// One app: which of the archive's functions it runs and how it starts. Function numbers here
/// are rows, so they pick a variant; `slots` holds every one of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// The digest of the app's id. Apps are ordered by it.
    pub id: Digest32,
    /// The digest of everything the receiver must match beyond the build domain: source,
    /// features, provided interfaces, build environment.
    pub seal: Digest32,
    /// The app's name, into [`Model::strings`].
    pub label: u32,
    pub entry: u32,
    pub main: u32,
    pub lang_item: Option<u32>,
    /// In order, with repeats.
    pub ctors: Vec<u32>,
    pub callbacks: Vec<u32>,
    /// The bodies placed before the first call, in placement order.
    pub startup: Vec<u32>,
    /// The data objects placed at startup, in placement order.
    pub data: Vec<u32>,
    pub boot: Vec<BootItem>,
    /// Ascending, one row per symbol.
    pub slots: Vec<u32>,
}

impl BootItem {
    /// Present if every body below O3 is a deliberate cold decision.
    pub const COMPLETE: u8 = 10;
    /// The app's whole seal, which [`App::seal`] is the digest of.
    pub const SEAL: u8 = 11;
}

impl App {
    /// The seal the app was built for, if the archive states it: every field, so that a receiver
    /// can tell which one differs from its own.
    pub fn stated_seal(&self, sha: &dyn crate::frame::Sha256) -> Result<Option<AppSeal>, WireError> {
        let Some(item) = self.boot.iter().find(|b| b.tag == BootItem::SEAL) else { return Ok(None) };
        let mut r = WireReader::new(&item.payload);
        let seal = AppSeal::decode(&mut r)?;
        r.finish()?;
        require(seal.key.app_id_digest == self.id && crate::page::seal_digest(&seal, sha)? == self.seal, "app seal")?;
        Ok(Some(seal))
    }

    /// Whether nothing is left to build at O3.
    pub fn complete_o3(&self) -> bool { self.boot.iter().any(|b| b.tag == BootItem::COMPLETE) }

    pub(super) fn encode(&self, w: &mut Vec<u8>) -> Result<(), WireError> {
        self.check()?;
        w.put(&self.id.0)?;
        w.put(&self.seal.0)?;
        for n in [self.label, self.entry, self.main] { put_uint(w, n.into())?; }
        put_option(self.lang_item, w)?;
        for list in [&self.ctors, &self.callbacks, &self.startup, &self.data] {
            put_uint(w, list.len() as u64)?;
            let mut last = 0;
            for &n in list {
                put_int(w, i64::from(n) - last)?;
                last = n.into();
            }
        }
        put_uint(w, self.boot.len() as u64)?;
        for item in &self.boot {
            w.put_u8(item.tag)?;
            put_uint(w, item.refs.len() as u64)?;
            for &target in &item.refs { Ref::put(Some(target), w)?; }
            put_uint(w, item.payload.len() as u64)?;
            w.put(&item.payload)?;
        }
        put_uint(w, self.slots.len() as u64)?;
        let mut next = 0;
        for &slot in &self.slots {
            put_uint(w, (slot - next).into())?;
            next = slot + 1;
        }
        Ok(())
    }

    pub(super) fn decode(bytes: &[u8], limits: &Limits) -> Result<Self, WireError> {
        let mut r = WireReader::new(bytes);
        let (id, seal) = (Digest32(r.array()?), Digest32(r.array()?));
        let label = below(uint(&mut r)?, limits.strings, "app label")?;
        let (entry, main) = (uint32(&mut r, "app root")?, uint32(&mut r, "app root")?);
        let lang_item = uint(&mut r)?.checked_sub(1).map(|n| below(n, limits.fns, "app root")).transpose()?;
        let mut list = |limit| -> Result<Vec<u32>, WireError> {
            let n = count_of(&mut r, "app list")?;
            let mut out = Vec::with_capacity(n);
            let mut last = 0i64;
            for _ in 0..n {
                last = last.checked_add(int(&mut r)?).filter(|n| (0..i64::from(limit)).contains(n)).ok_or(WireError::OutOfBounds { field: "app list" })?;
                out.push(last as u32);
            }
            Ok(out)
        };
        let (ctors, callbacks, startup, data) = (list(limits.fns)?, list(limits.fns)?, list(limits.fns)?, list(limits.data)?);
        let mut boot = Vec::new();
        for _ in 0..count_of(&mut r, "boot plan")? {
            let tag = r.u8()?;
            let n = count_of(&mut r, "boot references")?;
            let mut refs = Vec::with_capacity(n);
            for _ in 0..n {
                refs.push(Ref::get(&mut r, limits)?.ok_or(WireError::Invalid { field: "boot reference" })?);
            }
            let n = count_of(&mut r, "boot payload")?;
            boot.push(BootItem { tag, refs, payload: r.take(n)?.into() });
        }
        let n = count_of(&mut r, "slot list")?;
        let mut slots = Vec::with_capacity(n);
        let mut next = 0u64;
        for _ in 0..n {
            let slot = below(next.checked_add(uint(&mut r)?).ok_or(WireError::Overflow { field: "slot list" })?, limits.fns, "slot list")?;
            next = u64::from(slot) + 1;
            slots.push(slot);
        }
        r.finish()?;
        let app = App { id, seal, label, entry, main, lang_item, ctors, callbacks, startup, data, boot, slots };
        app.check()?;
        Ok(app)
    }

    pub fn has(&self, row: u32) -> bool { self.slots.binary_search(&row).is_ok() }

    /// The rules within one app; variants need the archive's keys and are the writer's to check.
    fn check(&self) -> Result<(), WireError> {
        require(!self.id.is_zero() && !self.seal.is_zero(), "app identity")?;
        require(self.slots.is_sorted_by(|a, b| a < b), "slot order")?;
        let mut rows = [self.entry, self.main].into_iter().chain(self.lang_item).chain(self.ctors.iter().chain(&self.callbacks).chain(&self.startup).copied());
        require(rows.all(|row| self.has(row)), "app function outside its slots")?;
        require(distinct(&self.startup) && distinct(&self.data), "repeated startup row")?;
        require(self.boot.iter().all(|item| !item.refs.contains(&Ref::Own)), "boot reference")
    }
}

/// A whole archive, decoded. References are indexes into these lists: of any order when given
/// to [`Model::encode`], ordinals when read from an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    pub arch: TargetArch,
    pub domain: Digest32,
    pub strings: Vec<String>,
    pub nodes: Vec<Node>,
    pub stamps: Vec<Stamp>,
    pub functions: Vec<Function>,
    pub descs: Vec<Desc>,
    pub data: Vec<Data>,
    pub apps: Vec<App>,
}
