//! Function family keys and input certificates for the global function pool (Codex 6.3 §1.3,
//! phase A2.2).
//!
//! Two questions, two digests:
//! - which implementations can stand for a symbol: its family key,
//!   `FnCodeKey = H("relax-fn-family-v1", Sym, own input proof, ABI, lowering mode)`. Every part is
//!   a sealed input fact known before lowering (the own source, its resolution and layout inputs),
//!   so a warm lookup never lowers to find its key, and nothing run-local (a slot, a symbol
//!   number) is in it.
//! - what one build of that family actually read: its certificate, the canonical sorted set of
//!   `(kind, subject, context, expected fact)` it consumed: inlined bodies, fact-only callees,
//!   layouts, resolution answers including absence, const evaluation, the allocator, guarded
//!   devirtualisation targets and reload metadata. `Cert = H("relax-inputs-v1", record)`.
//!   O3 baseline and O3+PGO builds of one family read different sets, so they are two
//!   certificates under one key; each app elects the best candidate its own environment proves.
//!   A shared body commits to its measured crate closure. Its app's dictionary separately
//!   binds that scope and the canonical certificate to the owner's whole-app inputs.
//!
//! The rule that keeps this sound: nothing certifies by default. A read whose subject or fact
//! could not be named makes the certificate blind; a blind capture is sealed only behind a
//! whole-graph environment digest, which must match exactly. An empty certificate never seals,
//! and an environment that cannot answer a read misses.
//!
//! The capture adapters at the end drive the owning layers' hooks (gate.rs inline contexts,
//! jit/optimize.rs facts, jit/devirt.rs guards, cache/deps.rs resolution, cache/items.rs own
//! source) from immutable views; nothing here writes a record or changes a legacy path.

use super::pool_symbols::{DepTarget, SymArena, SymError, SymRef, TwinBorrow};
use makepad_core_util::sha256::Sha256;
use relax_pool_wire::fast::{FastColdRow, FastRows};
use relax_pool_wire::index::{select_candidate, FunctionEntry};
use relax_pool_wire::proofs::ProofColumn;
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::record::{BodyFeatureStamp, ReloadDep, ReloadKind, TargetArch};
use relax_pool_wire::{proofs, Digest32, LoweringMode, NeverCancel, TierRank, TierVerdict, WireError, WireReader, WireWriter};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Hash domains (versioned with their grammar).
pub const FAMILY_DOMAIN: &[u8] = b"relax-fn-family-v1\0";
pub const OWN_DOMAIN: &[u8] = b"relax-own-input-v1\0";
pub const CERT_DOMAIN: &[u8] = relax_pool_wire::index::Identity::CERT_DOMAIN;
pub const SUMMARY_DOMAIN: &[u8] = b"relax-dep-summary-v1\0";
/// A legacy 128-bit digest widened into a fact (gate digests, item closures, code keys).
pub const LEGACY_DOMAIN: &[u8] = b"relax-legacy-v1\0";
/// The certificate record's schema.
pub const CERT_SCHEMA: u16 = 1;
const BODY_CERT_SCHEMA: u16 = 2;
const PROJECTED_CERT_SCHEMA: u16 = proofs::PROJECTED;
const COMPACT_BODY_SCHEMA: u16 = 4;

/// Why a key or certificate could not be made or read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertError {
    Wire(WireError),
    Sym(SymError),
    /// no read and no environment proof: an empty certificate never means "all proofs passed"
    Empty,
    /// a read could not be named and no whole-graph environment stands in for it
    Blind,
    /// one build saw two different facts for one read
    Conflict,
    /// a zero digest where a real one is required (zero is how unknown spells itself elsewhere)
    Zero,
    /// a lowering mode or tier that may not implement this symbol
    Mode,
    /// a symbol with no code of its own (an alias, a detached owner, an identity-only symbol)
    NoCode,
    /// a record whose digest is not the one it was looked up by
    Digest,
}

impl From<WireError> for CertError {
    fn from(e: WireError) -> Self { CertError::Wire(e) }
}

impl From<SymError> for CertError {
    fn from(e: SymError) -> Self { CertError::Sym(e) }
}

impl std::fmt::Display for CertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CertError::Wire(e) => write!(f, "{e}"),
            CertError::Sym(e) => write!(f, "{e}"),
            CertError::Empty => f.write_str("empty certificate"),
            CertError::Blind => f.write_str("certificate with unknown reads and no environment proof"),
            CertError::Conflict => f.write_str("two facts for one read"),
            CertError::Zero => f.write_str("zero digest"),
            CertError::Mode => f.write_str("lowering mode or tier does not fit the symbol"),
            CertError::NoCode => f.write_str("symbol without code"),
            CertError::Digest => f.write_str("certificate digest mismatch"),
        }
    }
}

pub(crate) fn sha(parts: &[&[u8]]) -> Digest32 {
    let mut hash = Sha256::new();
    for part in parts { hash.update(part); }
    Digest32(hash.finalize())
}

/// Coalesce the wire writer's tags, lengths and digests before each update.
pub(super) struct WireHash {
    hash: Sha256,
    buffer: [u8; 256],
    used: usize,
}

impl WireHash {
    pub(super) fn new(domain: &[u8]) -> Self {
        let mut out = Self { hash: Sha256::new(), buffer: [0; 256], used: 0 };
        out.update(domain);
        out
    }

    pub(super) fn finish(mut self) -> Digest32 {
        self.hash.update(&self.buffer[..self.used]);
        Digest32(self.hash.finalize())
    }

    #[inline]
    fn update(&mut self, bytes: &[u8]) {
        if bytes.len() > self.buffer.len() - self.used {
            self.hash.update(&self.buffer[..self.used]);
            self.used = 0;
            if bytes.len() >= self.buffer.len() {
                self.hash.update(bytes);
                return;
            }
        }
        self.buffer[self.used..self.used + bytes.len()].copy_from_slice(bytes);
        self.used += bytes.len();
    }
}

impl WireWriter for WireHash {
    #[inline]
    fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        self.update(bytes);
        Ok(())
    }
}

/// A canonical digest of `parts` under `domain`, each part length-delimited.
pub fn key_of(domain: &[u8], parts: &[&[u8]]) -> Digest32 {
    key_of_each(domain, parts.iter().copied())
}

/// [`key_of`] parts that lie in no one slice.
pub(super) fn key_of_each<'a>(domain: &[u8], parts: impl IntoIterator<Item = &'a [u8]>) -> Digest32 {
    key_prefix(domain, parts).finish()
}

fn key_prefix<'a>(domain: &[u8], parts: impl IntoIterator<Item = &'a [u8]>) -> WireHash {
    let mut hash = WireHash::new(domain);
    hash.update(&[0]);
    for p in parts {
        hash.update(&(p.len() as u64).to_le_bytes());
        hash.update(p);
    }
    hash
}

/// A legacy 128-bit digest as a 32-byte one (never zero).
pub fn widen(x: u128) -> Digest32 {
    sha(&[LEGACY_DOMAIN, &x.to_le_bytes()])
}

// ------------------------------------------------------------ the family key

/// One part of a symbol's own input proof.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum OwnPart {
    /// its body text with the expansions it calls
    Body = 1,
    /// the body of the owner it is written in (a closure's, an item a body defines), each layer
    OwnerBody = 2,
    /// its file's interface text (its signature, attributes, the items written beside it)
    Interface = 3,
    /// what its item's names resolve to (its item closure, or its crate's interface)
    Resolution = 4,
    /// its own calling convention and layout
    Layout = 5,
    /// non-relocatable compilation inputs (options, cfg, late inputs of its crate)
    CompileInputs = 6,
}

/// The sealed facts a family key stands on, sorted and deduplicated. It must name the own body (or
/// the owner body holding it): a proof with no source is no proof.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OwnInputProof {
    parts: Vec<(OwnPart, Digest32)>,
}

impl OwnInputProof {
    pub fn new(parts: impl IntoIterator<Item = (OwnPart, Digest32)>) -> Result<OwnInputProof, CertError> {
        let mut parts: Vec<(OwnPart, Digest32)> = parts.into_iter().collect();
        if parts.iter().any(|p| p.1.is_zero()) { return Err(CertError::Zero); }
        parts.sort_unstable();
        parts.dedup();
        if !parts.iter().any(|p| matches!(p.0, OwnPart::Body | OwnPart::OwnerBody)) { return Err(CertError::Empty); }
        Ok(OwnInputProof { parts })
    }

    pub fn parts(&self) -> &[(OwnPart, Digest32)] { &self.parts }

    pub fn digest(&self) -> Digest32 {
        let mut hash = WireHash::new(OWN_DOMAIN);
        hash.update(&(self.parts.len() as u32).to_le_bytes());
        for (k, d) in &self.parts {
            hash.update(&[*k as u8]);
            hash.update(&d.0);
        }
        hash.finish()
    }
}

/// The family key of symbol `sym` (pool_symbols) with its own input proof, ABI and lowering mode.
pub fn fn_code_key(sym: &Digest32, own: &OwnInputProof, abi: &Digest32, mode: LoweringMode) -> Result<Digest32, CertError> {
    if sym.is_zero() || abi.is_zero() { return Err(CertError::Zero); }
    Ok(sha(&[FAMILY_DOMAIN, &sym.0, &own.digest().0, &abi.0, &[mode as u8]]))
}

// ------------------------------------------------------------ reads

/// What a read consulted. The discriminants are the wire bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum ReadKind {
    /// source text a body took in (an item, a file)
    Source = 1,
    /// what a name finds from a crate (absent: it found nothing)
    NameLookup = 2,
    /// the impls of a trait that can apply to a type (absent: none; a newly eligible impl changes it)
    TraitImpl = 3,
    Specialization = 4,
    /// an associated const's value
    AssocConst = 5,
    /// a projected type's normalization
    Projection = 6,
    /// a type's size, alignment, field offsets, niche, discriminant, drop and vtable shape
    Layout = 7,
    /// one end of a kept call: argument and result classes, hidden parameters, unwinding
    CallContract = 8,
    /// an inlined body copy, keyed by its callee
    InlineCopy = 9,
    /// a call kept through a permanent dispatch slot: the callee's interface
    KeptCall = 10,
    /// a callee's nounwind answer (direct or through what it reaches)
    Nounwind = 11,
    /// a callee's nocapture answer for one argument, with its extent
    Nocapture = 12,
    /// a callee's interprocedural summary
    IpSummary = 13,
    /// coarse fallback: a whole file's text
    CoarseFile = 14,
    /// coarse fallback: a whole crate's interface
    CoarseInterface = 15,
    /// an evaluated const or static initial value
    ConstValue = 16,
    /// a body or type a const evaluation read
    ConstReader = 17,
    /// a folded read-only load range and its provenance
    FoldedLoad = 18,
    /// the global allocator: its static, type, route or shim
    Allocator = 19,
    /// a PGO guarded devirtualisation target (canonical symbol, signature, indirect fallback)
    GuardedTarget = 20,
    AddressTaken = 23,
    VtableMaker = 24,
    RealtimeNote = 25,
    /// the build's own lowering digest (evidence beside the family key)
    OwnLowering = 26,
    /// An installed, measured O3 build, bound to its generation and machine code.
    Profile = 27,
    /// The contract and exact RIR snapshot used for a checked proof.
    ContractWitness = 28,
}

impl ReadKind {
    pub const ALL: [ReadKind; 26] = [ReadKind::Source, ReadKind::NameLookup, ReadKind::TraitImpl, ReadKind::Specialization, ReadKind::AssocConst,
        ReadKind::Projection, ReadKind::Layout, ReadKind::CallContract, ReadKind::InlineCopy, ReadKind::KeptCall, ReadKind::Nounwind,
        ReadKind::Nocapture, ReadKind::IpSummary, ReadKind::CoarseFile, ReadKind::CoarseInterface, ReadKind::ConstValue, ReadKind::ConstReader,
        ReadKind::FoldedLoad, ReadKind::Allocator, ReadKind::GuardedTarget,
        ReadKind::AddressTaken, ReadKind::VtableMaker, ReadKind::RealtimeNote, ReadKind::OwnLowering, ReadKind::Profile, ReadKind::ContractWitness];

    pub fn from_u8(v: u8) -> Result<ReadKind, WireError> {
        ReadKind::ALL.iter().copied().find(|k| *k as u8 == v).ok_or(WireError::UnknownTag { field: "read kind", tag: v as u64 })
    }
}

/// What a read is about.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Subject {
    /// code of a symbol (called, address taken, guarded)
    Code(Digest32),
    /// a symbol only copied or asked for facts: no code of it is needed
    InlineOnly(Digest32),
    /// an identity-only symbol
    Symbolic(Digest32),
    /// the certified function itself
    SelfRef,
    /// any other canonical subject (a definition, type, crate, file, name), by its digest
    Key(Digest32),
}

impl Subject {
    /// A certificate subject for a dependency target; None for the unknown sentinel.
    pub fn of(t: DepTarget) -> Option<Subject> {
        Some(match t {
            DepTarget::Code(d) => Subject::Code(d),
            DepTarget::InlineOnly(d) => Subject::InlineOnly(d),
            DepTarget::Symbolic(d) => Subject::Symbolic(d),
            DepTarget::SelfRef => Subject::SelfRef,
            DepTarget::Unknown => return None,
        })
    }

    fn digest(&self) -> Option<&Digest32> {
        match self {
            Subject::Code(d) | Subject::InlineOnly(d) | Subject::Symbolic(d) | Subject::Key(d) => Some(d),
            Subject::SelfRef => None,
        }
    }

    fn tag(&self) -> u8 {
        match self { Subject::Code(_) => 1, Subject::InlineOnly(_) => 2, Subject::Symbolic(_) => 3, Subject::SelfRef => 4, Subject::Key(_) => 5 }
    }

    fn put(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        o.put_u8(self.tag())?;
        if let Some(d) = self.digest() { o.put(&d.0)?; }
        Ok(())
    }

    fn get(r: &mut WireReader<'_>) -> Result<Subject, CertError> {
        let tag = r.u8()?;
        let mut d = || -> Result<Digest32, CertError> {
            let d = Digest32(r.array()?);
            if d.is_zero() { return Err(CertError::Zero); }
            Ok(d)
        };
        Ok(match tag {
            1 => Subject::Code(d()?),
            2 => Subject::InlineOnly(d()?),
            3 => Subject::Symbolic(d()?),
            4 => Subject::SelfRef,
            5 => Subject::Key(d()?),
            tag => return Err(WireError::UnknownTag { field: "read subject", tag: tag as u64 }.into()),
        })
    }
}

/// What a read saw.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Fact {
    /// nothing: a negative answer (no item under the name, no applicable impl, no target)
    Absent,
    /// a value or content digest
    Digest(Digest32),
    Bool(bool),
    /// Receiver-only answer. Replay the installed read set under these measured inputs.
    SealedInputs(Digest32),
}

impl Fact {
    /// A legacy 128-bit digest as a fact.
    pub fn legacy(x: u128) -> Fact { Fact::Digest(widen(x)) }

    /// A fact digesting `parts` under `domain`.
    pub fn of(domain: &[u8], parts: &[&[u8]]) -> Fact { Fact::Digest(key_of(domain, parts)) }

    fn put(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Fact::Absent => o.put_u8(0),
            Fact::Digest(d) => {
                o.put_u8(1)?;
                o.put(&d.0)
            }
            Fact::Bool(b) => o.put(&[2, *b as u8]),
            Fact::SealedInputs(_) => unreachable!("receiver evidence is never a recorded fact"),
        }
    }

    fn get(r: &mut WireReader<'_>) -> Result<Fact, CertError> {
        Ok(match r.u8()? {
            0 => Fact::Absent,
            1 => {
                let d = Digest32(r.array()?);
                if d.is_zero() { return Err(CertError::Zero); }
                Fact::Digest(d)
            }
            2 => Fact::Bool(match r.u8()? {
                0 => false,
                1 => true,
                tag => return Err(WireError::UnknownTag { field: "fact bool", tag: tag as u64 }.into()),
            }),
            tag => return Err(WireError::UnknownTag { field: "fact", tag: tag as u64 }.into()),
        })
    }
}

/// A read's context: which of several reads of one subject this is (an argument, a site, an
/// offset range). ZERO: none.
pub fn context_of(domain: &[u8], parts: &[&[u8]]) -> Digest32 { key_of(domain, parts) }

/// An inline copy's context.
pub fn inline_context() -> Digest32 { common_contexts()[1] }

pub(crate) fn retained_context() -> Digest32 { common_contexts()[3] }

pub(super) fn summary_file_context() -> Digest32 { common_contexts()[4] }

/// The high three bits of a stamped read select one of these contexts.
/// Zero carries all 32 bytes. Summary, replay and reload hashes always
/// consume the original question, independent of its storage encoding.
/// The third has no reader; it keeps the numbers of the ones after it.
pub(super) fn common_contexts() -> &'static [Digest32; 5] {
    static VALUES: OnceLock<[Digest32; 5]> = OnceLock::new();
    VALUES.get_or_init(|| [Digest32::ZERO, context_of(b"relax-inline-ctx-v1", &[&[0]]),
        context_of(b"relax-inline-ctx-v1", &[&[1]]), context_of(b"relax-retained-input-v1", &[]),
        context_of(b"relax-summary-source-v1", &[])])
}

const _: () = assert!(ReadKind::ALL.len() < 32);

/// A folded load's context: the byte range read.
pub fn range_context(off: u64, len: u64) -> Digest32 { context_of(b"relax-range-v1", &[&off.to_le_bytes(), &len.to_le_bytes()]) }

/// Which global-allocator assumption a read is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum AllocAssumption { Static = 1, Type = 2, Route = 3, Shim = 4 }

pub fn alloc_context(a: AllocAssumption) -> Digest32 { context_of(b"relax-alloc-v1", &[&[a as u8]]) }

/// One read of a certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CertRead {
    pub kind: ReadKind,
    pub subject: Subject,
    pub context: Digest32,
    pub fact: Fact,
}

impl CertRead {
    /// An optimization input needs a structural identity for validation and
    /// reload. An independent relocation or guard can still require a slot.
    pub(crate) fn proof_input(&self) -> Option<Digest32> {
        use ReadKind::*;
        match (self.kind, self.subject) {
            (InlineCopy | Nounwind | Nocapture | IpSummary | ConstReader, Subject::InlineOnly(sym)) => Some(sym),
            _ => None,
        }
    }

    fn put_question(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        o.put_u8(self.kind as u8)?;
        self.subject.put(o)?;
        o.put(&self.context.0)
    }

    fn put(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        self.put_question(o)?;
        self.fact.put(o)
    }

    fn put_compact(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        let tag = common_contexts().iter().position(|c| *c == self.context).map_or(0, |n| (n + 1) as u8);
        o.put_u8(self.kind as u8 | tag << 5)?;
        self.subject.put(o)?;
        if tag == 0 { o.put(&self.context.0)?; }
        self.fact.put(o)
    }

    // Kind, subject and fact tags, the context and up to two digests.
    const MAX_LEN: usize = 3 + 3 * Digest32::LEN;

    fn encoded_len(&self) -> usize {
        let subject = usize::from(self.subject.digest().is_some()) * Digest32::LEN;
        let fact = match self.fact {
            Fact::Absent => 0,
            Fact::Bool(_) => 1,
            Fact::Digest(_) => Digest32::LEN,
            Fact::SealedInputs(_) => unreachable!("receiver evidence is never a recorded fact"),
        };
        3 + subject + Digest32::LEN + fact
    }

    fn wire<'a>(&self, scratch: &'a mut [u8; Self::MAX_LEN]) -> &'a [u8] {
        let mut out = relax_pool_wire::SliceWriter::new(scratch);
        self.put(&mut out).expect("certificate read");
        let len = out.position();
        debug_assert_eq!(len, self.encoded_len());
        &scratch[..len]
    }

    #[cfg(test)]
    fn encoded(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(100);
        self.put(&mut o).expect("certificate read");
        o
    }

    /// What identifies the read apart from its fact.
    fn question(&self) -> (ReadKind, Subject, Digest32) { (self.kind, self.subject, self.context) }

    /// The first bytes of `question`'s order, which decide nearly every comparison.
    fn leads(&self) -> u128 {
        let head = self.subject.digest().map_or(0, |d| u64::from_be_bytes(*d.0.first_chunk().unwrap()));
        u128::from(self.kind as u8) << 72 | u128::from(self.subject.tag()) << 64 | u128::from(head)
    }

    fn get(r: &mut WireReader<'_>, compact: bool) -> Result<CertRead, CertError> {
        let code = r.u8()?;
        let kind = ReadKind::from_u8(if compact { code & 31 } else { code })?;
        let subject = Subject::get(r)?;
        let context = match code >> 5 {
            0 => {
                let context = Digest32(r.array()?);
                if compact && common_contexts().contains(&context) { return Err(WireError::Invalid { field: "long read context" }.into()); }
                context
            }
            n => *common_contexts().get((n - 1) as usize).ok_or(WireError::UnknownTag { field: "read context", tag: n as u64 })?,
        };
        Ok(CertRead { kind, subject, context, fact: Fact::get(r)? })
    }
}

// ------------------------------------------------------------ certificates

/// How complete a certificate's reads are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Coverage {
    /// every read is listed: each must hold
    Exact,
    /// the fine-grained proof is incomplete: the listed reads must hold and the whole graph
    /// environment must be exactly this one
    GraphEnv(Digest32),
}

/// A capture in progress: reads in any order, plus whether anything could not be named.
#[derive(Default, Debug)]
pub struct CertBuilder {
    reads: Vec<CertRead>,
    unknown: Vec<ReadKind>,
    incomplete: bool,
}

impl CertBuilder {
    pub fn new() -> CertBuilder { CertBuilder::default() }

    /// With room for `reads`.
    pub(super) fn with_room(reads: usize) -> CertBuilder { CertBuilder { reads: Vec::with_capacity(reads), ..CertBuilder::default() } }

    pub(super) fn profile(&mut self, family: Digest32, generation: u64, code: &[u8]) {
        self.reads.push(profile_read(family, generation, code));
    }

    pub fn read(&mut self, kind: ReadKind, subject: Subject, context: Digest32, fact: Fact) {
        self.reads.push(CertRead { kind, subject, context, fact });
    }

    /// A read of `kind` whose subject or fact could not be named.
    pub fn unknown(&mut self, kind: ReadKind) { self.unknown.push(kind); }

    /// The capture knows it missed reads (fine-grained proof incomplete).
    pub fn incomplete(&mut self) { self.incomplete = true; }

    /// Whether only a whole-graph environment proof can make it a certificate.
    pub fn is_blind(&self) -> bool { self.incomplete || !self.unknown.is_empty() }

    /// The kinds of the reads that could not be named.
    pub fn unknown_kinds(&self) -> &[ReadKind] { &self.unknown }

    pub fn reads(&self) -> &[CertRead] { &self.reads }

    /// The certificate: sorted, deduplicated, conflicts refused. A blind capture needs `graph_env`;
    /// with it any capture becomes a coarse certificate. An empty exact capture is refused.
    pub fn seal(self, graph_env: Option<Digest32>) -> Result<Cert, CertError> {
        let (reads, coverage) = self.checked_reads(graph_env)?;
        Ok(Cert::new(reads, coverage, None))
    }

    fn checked_reads(mut self, graph_env: Option<Digest32>) -> Result<(Vec<CertRead>, Coverage), CertError> {
        if self.reads.iter().any(|r| matches!(r.fact, Fact::SealedInputs(_))) { return Err(CertError::Blind); }
        if graph_env.is_some_and(|e| e.is_zero()) { return Err(CertError::Zero); }
        if self.reads.iter().any(|r| r.subject.digest().is_some_and(Digest32::is_zero) || matches!(r.fact, Fact::Digest(d) if d.is_zero())) {
            return Err(CertError::Zero);
        }
        let coverage = match (self.is_blind(), graph_env) {
            (_, Some(e)) => Coverage::GraphEnv(e),
            (false, None) => Coverage::Exact,
            (true, None) => return Err(CertError::Blind),
        };
        // A bare lowering's name lookup and own proof are already in
        // strict order. Distinct kinds cannot repeat or conflict.
        if matches!(&self.reads[..], [a, b] if a.kind < b.kind) { return Ok((self.reads, coverage)); }
        // ReadKind and Subject are ordered by wire tag. The fact never breaks a
        // tie, since two different answers to one question are a conflict.
        self.reads.sort_unstable_by(|a, b| a.leads().cmp(&b.leads()).then_with(|| a.question().cmp(&b.question())));
        self.reads.dedup();
        if self.reads.windows(2).any(|w| w[0].question() == w[1].question()) { return Err(CertError::Conflict); }
        if self.reads.is_empty() && coverage == Coverage::Exact { return Err(CertError::Empty); }
        Ok((self.reads, coverage))
    }

    /// A complete lowering gets a replay proof for the zero-frontend linker.
    /// Keep a blind lowering behind the graph gate, ineligible for live edits.
    pub(super) fn seal_body(self, owner: Digest32, env: Option<Digest32>) -> Result<Cert, CertError> {
        let Some(inputs) = env.filter(|_| !self.is_blind()) else { return self.seal(env) };
        let (mut reads, coverage) = self.checked_reads(None)?;
        // A sealed copy can name both its exact lowering and the
        // callee's input family in one fact. Only combine answers
        // after rejecting conflicts. Preserve
        // any purely transitive dependency. Unsealed environments
        // still answer the original questions independently.
        if reads.iter().any(|r| r.kind == ReadKind::InlineCopy) {
            let retained = retained_context();
            let copied = inline_context();
            reads.dedup_by(|b, a| {
                if a.kind != ReadKind::InlineCopy || b.kind != a.kind || a.subject != b.subject
                    || !matches!(a.subject, Subject::InlineOnly(_)) { return false; }
                let (input, copy) = if a.context == retained { (*a, *b) } else { (*b, *a) };
                if input.context != retained || copy.context != copied { return false; }
                let (Fact::Digest(family), Fact::Digest(body)) = (input.fact, copy.fact) else { return false };
                let fact = Fact::of(b"relax-inline-family-v1", &[&body.0, &family.0]);
                *a = CertRead { fact, ..copy };
                true
            });
        }
        let mut cert = Cert::new(reads, coverage, None);
        let (index, guard) = cert.fields().replay(owner, inputs, None).ok_or(CertError::Blind)?;
        cert.edit().reads[index].context = guard;
        Ok(cert)
    }
}

/// Why a certificate does not prove in an environment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Miss {
    Empty,
    StaleEpoch,
    /// a coarse certificate where the environment has no whole-graph digest
    EnvUnavailable,
    EnvChanged,
    /// the environment cannot answer read `read`: unknown is a miss
    Unanswered { read: usize },
    Changed { read: usize },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Hit,
    Miss(Miss),
}

impl Verdict {
    pub fn is_hit(&self) -> bool { *self == Verdict::Hit }
}

/// An app's current answers (a generation's sealed graph, mode and imports).
pub trait FactEnv {
    /// The fact this environment holds now for a read's kind, subject and context. None: it cannot
    /// answer, which misses. A read of the certified function itself arrives as its code subject.
    fn answer(&self, kind: ReadKind, subject: &Subject, context: &Digest32) -> Option<Fact>;
    /// Its whole-graph environment digest, when it has one.
    fn graph_env(&self) -> Option<Digest32>;
    /// Whether that digest covers everything a build can read: the whole source seal, its std, the
    /// code generator and the options, each measured by this process. Then a certificate sealed under
    /// the same digest needs no answer to its single reads. An answer that is given still counts.
    fn attests_graph_reads(&self) -> bool { false }
    /// True only when this receiver proves the entire seal used to elect the page's winners.
    fn attests_seal(&self, _seal: &AppSeal) -> bool { false }
    /// Immutable, sealed inputs with no per-question overrides. A moving
    /// environment must answer the individual questions at publication.
    fn sealed_inputs(&self) -> Option<Digest32> { None }
}

/// What an authenticated image certificate leaves behind: enough to answer for its row again.
#[derive(Clone, Copy)]
struct ProofSeal {
    summary: Digest32,
}

/// The certificates of one block of image slots. An election reads the summary, and the link
/// after it the reads: `opened` hands that one decode over. Nothing keeps the reads for longer,
/// since the mapped page can always produce them again.
pub(crate) struct ProofGroup {
    seals: Box<[OnceLock<ProofSeal>]>,
    opened: Mutex<HashMap<u32, Arc<Fields>>>,
}

impl ProofGroup {
    pub(crate) fn new(slots: u32) -> Self {
        Self { seals: (0..slots).map(|_| OnceLock::new()).collect(), opened: Mutex::default() }
    }

    fn seal(&self, slot: u32) -> &OnceLock<ProofSeal> { &self.seals[slot as usize % self.seals.len()] }

    fn opened(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<Fields>>> { self.opened.lock().unwrap_or_else(|e| e.into_inner()) }

    fn take(&self, slot: u32) -> Option<Arc<Fields>> {
        let mut opened = self.opened();
        let fields = opened.remove(&slot);
        if opened.is_empty() { *opened = HashMap::new(); }
        fields
    }

    /// Drop what elections opened and no link took.
    pub(crate) fn release(&self) {
        let opened = std::mem::take(&mut *self.opened());
        drop(opened);
    }
}

pub(crate) enum ProjectionPage {
    Tables(super::pool_index::MappedAppPage),
    Image(super::pool_index::MappedImage),
}

/// A checked application's proof table. Retains the same authenticated
/// byte ranges for reload without keeping expanded reads on every slot.
pub(crate) struct ProofMap {
    pub page: ProjectionPage,
    pub inputs: Digest32,
    pub map: Arc<dyn relax_pool_wire::MappedBytes>,
    pub index: std::ops::Range<usize>,
    pub dictionary: std::ops::Range<usize>,
    pub proofs: std::ops::Range<usize>,
    pub cold: std::ops::Range<usize>,
    pub pack_ids: Vec<relax_pool_wire::FileId16>,
    pub stamps: Vec<(TargetArch, BodyFeatureStamp)>,
    pub count: u32,
    /// Set only after the entire pinned slot index passes both directions
    /// of the identity check. Older pages keep checking each cold row.
    pub direct_slots: OnceLock<u32>,
}

impl ProofMap {
    pub(crate) fn image(&self) -> Option<&super::pool_index::MappedImage> {
        if let ProjectionPage::Image(image) = &self.page { Some(image) } else { None }
    }

    pub(crate) fn tables(&self) -> Result<&super::pool_index::MappedAppPage, WireError> {
        if let ProjectionPage::Tables(page) = &self.page { Ok(page) } else { Err(WireError::Invalid { field: "legacy tables" }) }
    }

    #[cfg(test)]
    pub(crate) fn mapped_tables(&self) -> Option<(&Arc<dyn relax_pool_wire::MappedBytes>, &relax_pool_wire::page::PageTables)> {
        self.tables().ok()?.mapped_tables()
    }

    #[cfg(test)]
    pub(crate) fn fast_launch(&self) -> Result<relax_pool_wire::fast::FastLaunch<'_>, super::pool_pack::PoolOpError> {
        self.tables()?.fast_launch()
    }

    pub(crate) fn dictionary(&self) -> &[u8] {
        &self.map.as_ref().as_ref()[self.dictionary.clone()]
    }

    pub(crate) fn bindings(&self) -> Result<relax_pool_wire::fast::FastBindings<'_>, WireError> {
        relax_pool_wire::fast::FastBindings::decode(&self.map.as_ref().as_ref()[self.index.clone()], self.count)
    }

    pub(crate) fn slot(&self, count: usize, sym: &Digest32) -> Option<u32> {
        if let Some(image) = self.image() {
            if count != image.total_syms() as usize { return None; }
            return image.slot(sym).ok()?;
        }
        let bindings = self.bindings().ok()?;
        if let Some(&n) = self.direct_slots.get() {
            let id = bindings.direct_slot(sym).ok()??;
            return (n as usize == count && id < n).then_some(id);
        }
        let t = bindings.lookup(sym).ok()??;
        (t.tag == relax_pool_wire::fast::FastTag::Slot && (t.a as usize) < count && self.row(t.a).ok()?.sym == *sym).then_some(t.a)
    }

    /// Desktop needs every prepared slot, so the launch checked every block
    /// of these two raw sections together with the binding directory.
    pub(crate) fn row(&self, slot: u32) -> Result<relax_pool_wire::fast::FastColdRow, WireError> {
        if let Some(image) = self.image() {
            if let Some(row) = image.startup_row(slot)? { return Ok(row); }
            return image.row(slot);
        }
        relax_pool_wire::fast::FastRows::decode(&self.map.as_ref().as_ref()[self.cold.clone()])?.get(slot as usize)
    }

    pub(crate) fn locator(&self, index: u32, frame: u32, off: u32, raw_len: u64) -> Result<relax_pool_wire::FrameLocator, WireError> {
        let pack_id = *self.pack_ids.get(index as usize).ok_or(WireError::Invalid { field: "fast pack" })?;
        Ok(relax_pool_wire::FrameLocator { pack_id, frame_id: u64::from(frame), raw_offset: u64::from(off), raw_len })
    }

    /// The certificate of image slot `slot`, authenticated against its row. The caller owns the reads.
    fn image_proof(&self, slot: u32, row: &relax_pool_wire::fast::FastColdRow) -> Result<Arc<Fields>, WireError> {
        let image = self.image().ok_or(WireError::Invalid { field: "proof image" })?;
        let group = image.proof_group(slot)?;
        if let Some(fields) = group.take(slot) {
            if fields.digest.get() != Some(&row.cert_digest) { return Err(WireError::CorruptBlock); }
            return Ok(fields);
        }
        let bytes = image.certificate(row)?;
        let fields = Fields::open(&bytes, &row.cert_digest).map_err(|_| WireError::Invalid { field: "image certificate" })?;
        let summary = *fields.summary.get().ok_or(WireError::CorruptBlock)?;
        group.seal(slot).get_or_init(|| ProofSeal { summary });
        Ok(Arc::new(fields))
    }

    /// The dependency summary of slot `slot`'s winner. Only a startup row states its own.
    fn summary(&self, slot: u32, row: &relax_pool_wire::fast::FastColdRow) -> Result<Digest32, WireError> {
        let Some(image) = self.image().filter(|_| row.dep_summary_digest.is_zero()) else { return Ok(row.dep_summary_digest) };
        let group = image.proof_group(slot)?;
        if let Some(seal) = group.seal(slot).get() {
            if image.digest(slot)?.cert_digest != row.cert_digest { return Err(WireError::CorruptBlock); }
            return Ok(seal.summary);
        }
        let fields = self.image_proof(slot, row)?;
        let summary = *fields.summary.get().ok_or(WireError::CorruptBlock)?;
        group.opened().insert(slot, fields);
        Ok(summary)
    }

    /// The certificate of a checked `slot`.
    fn decode(&self, slot: u32) -> Arc<Fields> {
        if self.image().is_some() { return self.image_fields(slot).expect("checked image certificate"); }
        let row = self.row(slot).expect("pinned winner");
        let bytes = self.canonical(&row).expect("pinned certificate span").bytes;
        Arc::new(Fields::decode(&bytes).expect("checked certificate bytes"))
    }

    /// The reads of an image slot, checked against its startup winner when it has one.
    fn image_fields(&self, slot: u32) -> Result<Arc<Fields>, WireError> {
        let row = self.row(slot)?;
        if let Some(app) = self.image().and_then(|image| image.archive()) {
            let (reads, stamp) = app.reads(slot)?;
            return Ok(Arc::new(Fields { reads, coverage: Coverage::Exact, features: self.stamps.get(stamp as usize).copied(), compact: true, projection: None,
                digest: OnceLock::from(row.cert_digest), summary: OnceLock::from(row.dep_summary_digest) }));
        }
        if row.dep_summary_digest.is_zero() { self.image_proof(slot, &row) } else { self.startup_proof(slot) }
    }

    /// Check the full cold winner and its expansion before an edit can
    /// index a startup body. The publication path only needs the sealed row.
    fn startup_proof(&self, slot: u32) -> Result<Arc<Fields>, WireError> {
        let image = self.image().ok_or(WireError::CorruptBlock)?;
        let w = image.startup.get(slot as usize).and_then(OnceLock::get).ok_or(WireError::CorruptBlock)?;
        let mut row = image.row(slot)?;
        let fields = self.image_proof(slot, &row)?;
        row.dep_summary_digest = *fields.summary.get().ok_or(WireError::CorruptBlock)?;
        if row != w.row || image.slot(&row.sym)? != Some(slot) || fields.features != self.stamps.get(w.stamp).copied() {
            return Err(WireError::CorruptBlock);
        }
        Ok(fields)
    }

    /// Check every published startup winner against its cold row.
    pub(crate) fn check_startup_proofs(&self) -> Result<(), WireError> {
        let Some(image) = self.image() else { return Ok(()) };
        for (slot, cell) in image.startup.iter().enumerate() {
            if cell.get().is_some() { self.startup_proof(slot as u32)?; }
        }
        Ok(())
    }

    pub(crate) fn pin_startup(self: &Arc<Self>, slot: u32, row: relax_pool_wire::fast::FastColdRow,
        name: Arc<str>, stamp: usize, generation: u64) -> Result<Cert, WireError> {
        let image = self.image().ok_or(WireError::CorruptBlock)?;
        let cell = image.startup.get(slot as usize).ok_or(WireError::CorruptBlock)?;
        image.check_tier(slot, Some(row.verdict()?))?;
        if row.profile_gen != generation || row.pack_idx as usize >= self.pack_ids.len() || stamp >= self.stamps.len()
            || row.name_off.checked_add(u64::from(row.name_len)).is_none()
            || row.proof_off.checked_add(u64::from(row.proof_len)).is_none() {
            return Err(WireError::CorruptBlock);
        }
        let winner = super::pool_index::StartupWinner { row, name, stamp };
        if let Err(other) = cell.set(winner) {
            let w = cell.get().ok_or(WireError::CorruptBlock)?;
            if w.row != other.row || w.name != other.name || w.stamp != stamp { return Err(WireError::CorruptBlock); }
        }
        Ok(Cert(Certificate::Pinned { map: self.clone(), slot, stamp: Some(stamp), decoded: OnceLock::new() }))
    }

    /// The proof of a release archive's body: its root and block hashes cover the row, and the app's
    /// seal was checked when it was opened.
    pub(crate) fn pin_archived(self: &Arc<Self>, slot: u32, stamp: u32) -> Result<Cert, WireError> {
        if self.image().and_then(|image| image.archive()).is_none() || stamp as usize >= self.stamps.len() { return Err(WireError::CorruptBlock); }
        Ok(Cert(Certificate::Pinned { map: self.clone(), slot, stamp: Some(stamp as usize), decoded: OnceLock::new() }))
    }

    /// Selection and later edits read the same winner from this sealed generation.
    pub(crate) fn function(&self, row: &relax_pool_wire::fast::FastColdRow) -> Result<FunctionEntry, WireError> {
        let slot = match self.image().filter(|_| row.dep_summary_digest.is_zero()) {
            Some(image) => image.slot(&row.sym)?.ok_or(WireError::CorruptBlock)?,
            None => 0,
        };
        self.function_at(slot, row)
    }

    /// `function` for a row read from `slot`.
    fn function_at(&self, slot: u32, row: &relax_pool_wire::fast::FastColdRow) -> Result<FunctionEntry, WireError> {
        let locator = self.locator(row.pack_idx, row.frame_id, row.raw_off, row.raw_len)?;
        let verdict = row.verdict()?;
        let summary = self.summary(slot, row)?;
        if !verdict.eligible() || verdict.provisional || row.cert_digest.is_zero() || summary.is_zero()
            || row.object_id.is_zero() || row.family.is_zero() {
            return Err(WireError::Invalid { field: "ineligible fast winner" });
        }
        Ok(FunctionEntry { fn_code_key: row.family, cert_digest: row.cert_digest, object_id: row.object_id,
            dep_summary_digest: summary, cert_locator: None, verdict, locator })
    }

    /// The launch leaves the name table unread: each of its blocks is checked on its first read.
    pub(crate) fn name(&self, row: &relax_pool_wire::fast::FastColdRow) -> Result<std::borrow::Cow<'_, str>, super::pool_pack::PoolOpError> {
        if let Some(image) = self.image() {
            if let Some(name) = image.startup_name(row) { return Ok(std::borrow::Cow::Borrowed(name)); }
            return Ok(image.name(row)?);
        }
        self.tables()?.fast_row_name(row)
    }

    /// The canonical certificate of a desktop winner. The caller checks it against `row`.
    fn canonical(&self, row: &FastColdRow) -> Result<ExpandedProof, WireError> {
        let column = ProofColumn::decode(&self.map.as_ref().as_ref()[self.proofs.clone()])?;
        let launch = self.tables()?.fast_launch().map_err(|_| WireError::Invalid { field: "proof launch" })?;
        let rows = FastRows::<FastColdRow>::decode(&self.map.as_ref().as_ref()[self.cold.clone()])?;
        expand_proof(&column, row, launch.feature_stamps, &mut |slot| rows.sym(slot as usize))
    }

    /// Keep the verdict only for the precise owner and immutable inputs it
    /// proved. The linker reads its dependency edges from the certificate,
    /// which holds the verified reads until `Cert::release_reads`.
    pub(crate) fn verify(self: &Arc<Self>, slot: u32, owner: Digest32, env: &dyn FactEnv)
        -> Result<Cert, super::pool_pack::PoolOpError> {
        let pinned = |stamp, fields| Cert(Certificate::Pinned { map: self.clone(), slot, stamp, decoded: OnceLock::from(fields) });
        let row = self.row(slot)?;
        if let Some(image) = self.image() {
            if let Some(app) = image.archive() {
                if row.sym != owner || env.sealed_inputs() != Some(self.inputs) { return Err(WireError::Invalid { field: "archive owner" }.into()); }
                let cert = self.pin_archived(slot, app.stamp_of(slot)?)?;
                cert.check_reads()?;
                return Ok(cert);
            }
            let cert = Cert(Certificate::Owned(self.image_fields(slot)?));
            let stamp = cert.features().map(|s| self.stamps.iter().position(|v| *v == s));
            if row.sym != owner || image.slot(&owner)? != Some(slot) || env.sealed_inputs() != Some(self.inputs)
                || stamp == Some(None) || !cert.validate(&owner, env).is_hit() {
                return Err(WireError::Invalid { field: "image replay" }.into());
            }
            let Certificate::Owned(fields) = cert.0 else { unreachable!() };
            return Ok(pinned(stamp.flatten(), fields));
        }
        let ExpandedProof { bytes, made } = self.canonical(&row)?;
        let cert = Fields::open(&bytes, &row.cert_digest)
            .map_err(|_| WireError::Invalid { field: "mapped certificate" })?;
        let stamp = cert.features.map(|s| self.stamps.iter().position(|v| *v == s)
            .ok_or(WireError::Invalid { field: "unmeasured body features" })).transpose()?;
        if row.sym != owner || cert.summary.get() != Some(&row.dep_summary_digest) || env.sealed_inputs() != Some(self.inputs)
            || !cert.validate_made(&owner, env, Some(&bytes), Some(made)).is_hit() {
            return Err(WireError::Invalid { field: "pinned certificate identity" }.into());
        }
        Ok(pinned(stamp, Arc::new(cert)))
    }
}

/// What expanding a certificate computed for its owner, so that checking it need not again. Holds
/// only for bytes that pass their row's digest.
#[derive(Clone, Copy)]
struct Made {
    /// The app's measured inputs, for which any projection was sealed.
    app: Digest32,
    /// Whether the replay guard was computed too.
    guard: bool,
}

pub(super) struct ExpandedProof {
    pub bytes: Vec<u8>,
    made: Made,
}

/// The canonical certificate a desktop page keeps in compact form for the winner `row`. The
/// caller checks it against the row's digest.
pub(super) fn expand_proof(column: &ProofColumn<'_>, row: &FastColdRow,
    stamps: FastRows<'_, (TargetArch, BodyFeatureStamp)>, slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>)
    -> Result<ExpandedProof, WireError> {
    let mut bytes = Vec::with_capacity(4096);
    let guard = column.expand(row, stamps, common_contexts(), slot_sym, &super::pool_pack::WireSha, &mut bytes)?;
    Ok(ExpandedProof { bytes, made: Made { app: column.sealed_inputs, guard } })
}

/// A page's certificates in compact form, in pieces to write one after the other, and the span of
/// each certificate in them.
pub(super) struct CompactProofs {
    pub pieces: Vec<Vec<u8>>,
    pub spans: Vec<(u64, u32)>,
}

/// One worker's certificates taken apart. Equal reads are kept once.
#[derive(Default)]
struct SplitProofs {
    /// Everything of a certificate before its reads, and where each one's ends.
    heads: Vec<u8>,
    head_ends: Vec<usize>,
    /// The reads of each certificate as rows of `ends`, and where each one's end.
    reads: Vec<u32>,
    read_ends: Vec<usize>,
    /// The distinct reads: their bytes, where each one's end, their hash, and how many times a
    /// certificate names one that others may share.
    forms: Vec<u8>,
    ends: Vec<usize>,
    hashes: Vec<u64>,
    uses: Vec<u32>,
    /// The rows others may share, by the [`merge_bucket`] of their hash and then ascending, and
    /// where each bucket's end.
    shareable: Vec<u32>,
    bucket_ends: Vec<usize>,
}

/// Equal reads of all workers meet in one of these, so that each merges on its own.
const MERGE_BUCKETS: usize = 64;

fn merge_bucket(hash: u64) -> usize { (hash >> (u64::BITS - MERGE_BUCKETS.trailing_zeros())) as usize }

/// The first of equal reads: its worker, its row there and how many certificates name it.
#[derive(Clone, Copy)]
struct MergedRead {
    part: u32,
    row: u32,
    uses: usize,
}

const _: () = assert!(std::mem::size_of::<MergedRead>() <= 16 && !std::mem::needs_drop::<MergedRead>());

/// The equal reads of one bucket.
struct MergedBucket {
    /// In the order certificates first name them.
    reads: Vec<MergedRead>,
    /// For each worker's rows of the bucket in turn, the one of `reads` it equals. `u32::MAX`:
    /// another read of the same hash came first, so it stays with its certificate.
    links: Vec<u32>,
    /// Where each worker's links start.
    starts: Vec<usize>,
}

impl MergedBucket {
    fn of(parts: &[SplitProofs], bucket: usize) -> Self {
        let count = parts.iter().map(|part| part.bucket(bucket).len()).sum();
        let mut known = super::FxHashMap::with_capacity_and_hasher(count, Default::default());
        let (mut reads, mut links, mut starts) = (Vec::<MergedRead>::new(), Vec::with_capacity(count), Vec::with_capacity(parts.len()));
        for (p, part) in parts.iter().enumerate() {
            starts.push(links.len());
            for &i in part.bucket(bucket) {
                let uses = part.uses[i as usize] as usize;
                let row = *known.entry(part.hashes[i as usize]).or_insert(reads.len() as u32);
                links.push(match reads.get_mut(row as usize) {
                    None => {
                        reads.push(MergedRead { part: p as u32, row: i, uses });
                        row
                    }
                    Some(first) if parts[first.part as usize].form(first.row as usize) == part.form(i as usize) => {
                        first.uses += uses;
                        row
                    }
                    Some(_) => u32::MAX,
                });
            }
        }
        Self { reads, links, starts }
    }

    /// The reads worker `part` was the first to name, by ascending row.
    fn first_in(&self, part: usize) -> &[MergedRead] {
        let start = self.reads.partition_point(|r| (r.part as usize) < part);
        let len = self.reads[start..].partition_point(|r| r.part as usize == part);
        &self.reads[start..start + len]
    }
}

/// Powers of two of a read's use count.
const USE_CLASSES: usize = usize::BITS as usize;

/// The shared reads one worker was the first to name.
struct SharedRows {
    /// The use class of each of its rows, or `NOT_SHARED`.
    classes: Vec<u8>,
    /// How many rows each class has, and their bytes.
    sizes: [(usize, usize); USE_CLASSES],
}

const NOT_SHARED: u8 = u8::MAX;

/// Room for one worker's shared reads of one use class.
#[derive(Default)]
struct SharedSpan<'a> {
    /// The number of its first read, and where that starts.
    number: u32,
    start: u32,
    area: &'a mut [u8],
    ends: &'a mut [u32],
}

impl SharedRows {
    fn of(part: &SplitProofs, p: usize, merged: &[MergedBucket]) -> Self {
        let mut classes = vec![NOT_SHARED; part.ends.len()];
        for read in merged.iter().flat_map(|bucket| bucket.first_in(p)) {
            if proofs::shares(read.uses, part.form(read.row as usize).len()) { classes[read.row as usize] = read.uses.ilog2() as u8; }
        }
        let mut sizes = [(0, 0); USE_CLASSES];
        for (i, &class) in classes.iter().enumerate().filter(|&(_, &c)| c != NOT_SHARED) {
            let (rows, bytes) = &mut sizes[class as usize];
            *rows += 1;
            *bytes += part.form(i).len();
        }
        Self { classes, sizes }
    }

    /// Copies the shared reads to their `spans`, one for each class. The number of each row.
    fn place(&self, part: &SplitProofs, mut spans: Vec<SharedSpan<'_>>) -> Vec<u32> {
        let mut taken = [(0, 0); USE_CLASSES];
        self.classes.iter().enumerate().map(|(i, &class)| {
            if class == NOT_SHARED { return u32::MAX; }
            let (span, (row, at)) = (&mut spans[class as usize], &mut taken[class as usize]);
            let form = part.form(i);
            span.area[*at..*at + form.len()].copy_from_slice(form);
            *at += form.len();
            span.ends[*row] = span.start + *at as u32;
            *row += 1;
            span.number + *row as u32 - 1
        }).collect()
    }
}

impl SplitProofs {
    fn form(&self, i: usize) -> &[u8] { &self.forms[if i == 0 { 0 } else { self.ends[i - 1] }..self.ends[i]] }

    fn of(certs: &[proofs::ProofCert<'_>], inputs: &proofs::ProofInputs<'_>, slot_of: &dyn Fn(&Digest32) -> Option<u32>) -> Result<Self, WireError> {
        let mut all = Self { head_ends: Vec::with_capacity(certs.len()), read_ends: Vec::with_capacity(certs.len()), ..Self::default() };
        let mut known: super::FxHashMap<u64, u32> = Default::default();
        let mut heads = Vec::new();
        for cert in certs {
            proofs::split_cert(cert, inputs, common_contexts(), slot_of, &super::pool_pack::WireSha, &mut heads, &mut |form, shareable| {
                let hash = if shareable { proofs::read_hash(form) } else { 0 };
                all.read(&mut known, hash, form, shareable);
            })?;
            all.head_ends.push(heads.len());
            all.read_ends.push(all.reads.len());
        }
        all.heads = heads;
        all.sort_shareable();
        Ok(all)
    }

    /// Adds a read to the certificate being taken apart.
    fn read(&mut self, known: &mut super::FxHashMap<u64, u32>, hash: u64, form: &[u8], shareable: bool) {
        let new = self.ends.len() as u32;
        let row = if shareable { *known.entry(hash).or_insert(new) } else { new };
        // Another read of the same hash is a row each time. Which of them the certificates name
        // first, and so which one is shared, only the merge knows.
        let held = row != new && self.form(row as usize) == form;
        if held { self.uses[row as usize] += 1; } else {
            self.forms.extend_from_slice(form);
            self.ends.push(self.forms.len());
            self.hashes.push(hash);
            self.uses.push(u32::from(shareable));
        }
        self.reads.push(if held { row } else { new });
    }

    fn sort_shareable(&mut self) {
        let rows = || self.hashes.iter().zip(&self.uses).enumerate().filter(|(_, (_, &uses))| uses != 0).map(|(i, (&hash, _))| (i as u32, merge_bucket(hash)));
        let mut next = [0; MERGE_BUCKETS];
        for (_, bucket) in rows() { next[bucket] += 1; }
        let mut count = 0;
        for at in &mut next { count += std::mem::replace(at, count); }
        let mut sorted = vec![0; count];
        for (i, bucket) in rows() {
            sorted[next[bucket]] = i;
            next[bucket] += 1;
        }
        self.shareable = sorted;
        self.bucket_ends = next.to_vec();
    }

    /// The shareable rows of `bucket`, ascending.
    fn bucket(&self, bucket: usize) -> &[u32] {
        &self.shareable[if bucket == 0 { 0 } else { self.bucket_ends[bucket - 1] }..self.bucket_ends[bucket]]
    }

    /// The number of each row of this worker, `p`, given those of the rows each worker was the
    /// first to name.
    fn numbers(&self, p: usize, merged: &[MergedBucket], numbers: &[Vec<u32>]) -> Vec<u32> {
        let mut out = vec![u32::MAX; self.ends.len()];
        for (b, bucket) in merged.iter().enumerate() {
            for (&i, &link) in self.bucket(b).iter().zip(&bucket.links[bucket.starts[p]..]) {
                let Some(first) = bucket.reads.get(link as usize) else { continue };
                out[i as usize] = numbers[first.part as usize][first.row as usize];
            }
        }
        out
    }

    /// The certificates with each read `shared` numbers replaced by its number, and their lengths.
    fn encode(&self, shared: &[u32]) -> Result<(Vec<u8>, Vec<u32>), WireError> {
        let mut out = Vec::with_capacity(self.heads.len() + self.reads.len() * 4);
        let mut lens = Vec::with_capacity(self.head_ends.len());
        let (mut head, mut read) = (0, 0);
        for (&head_end, &read_end) in self.head_ends.iter().zip(&self.read_ends) {
            let start = out.len();
            out.extend_from_slice(&self.heads[head..head_end]);
            for &i in &self.reads[read..read_end] {
                match shared[i as usize] {
                    u32::MAX => out.extend_from_slice(self.form(i as usize)),
                    n => proofs::put_shared(n, &mut out)?,
                }
            }
            lens.push(u32::try_from(out.len() - start).map_err(|_| WireError::Overflow { field: "certificate length" })?);
            (head, read) = (head_end, read_end);
        }
        Ok((out, lens))
    }
}

/// `f` of each item, on a worker each, in the order of the items.
fn on_workers<T: Send, R: Send>(items: impl Iterator<Item = T>, f: impl Fn(usize, T) -> Result<R, WireError> + Sync) -> Result<Vec<R>, WireError> {
    crate::pool::scope(|scope| {
        let f = &f;
        let jobs: Vec<_> = items.enumerate().map(|(i, item)| scope.spawn(move || f(i, item))).collect();
        jobs.into_iter().map(|job| job.join().map_err(|_| WireError::Invalid { field: "proof worker" })?).collect()
    })
}

/// The [`ProofColumn`] of `certs`, each with a span of its own, whatever the number of `workers`.
/// `slot_of` gives the slot of a symbol of the page.
pub(super) fn compact_proofs(certs: &[proofs::ProofCert<'_>], stamps: &[(TargetArch, BodyFeatureStamp)], sealed_inputs: Digest32,
    slot_of: &(dyn Fn(&Digest32) -> Option<u32> + Sync), workers: usize) -> Result<CompactProofs, WireError> {
    let workers = workers.max(1);
    let per = certs.len().div_ceil(workers).max(1);
    let mut scopes = on_workers(certs.chunks(per), |_, part| proofs::cert_scopes(part))?.concat();
    scopes.sort_unstable();
    scopes.dedup();
    let inputs = proofs::ProofInputs { stamps, scopes: &scopes, sealed_inputs };
    let parts = on_workers(certs.chunks(per), |_, part| SplitProofs::of(part, &inputs, slot_of))?;
    let (area, ends, numbers, merged) = merge_reads(&parts, workers)?;
    let encoded = on_workers(parts.iter(), |p, part| part.encode(&part.numbers(p, &merged, &numbers)))?;
    let mut pieces = Vec::with_capacity(encoded.len() + 1);
    let mut spans = Vec::with_capacity(certs.len());
    let mut off = 0u64;
    for (bytes, lens) in encoded {
        for len in lens {
            spans.push((off, len));
            off += u64::from(len);
        }
        pieces.push(bytes);
    }
    let mut tail = Vec::with_capacity(area.len() + ends.len() * 4 + scopes.len() * Digest32::LEN + 64);
    ProofColumn::encode_tail(&area, &ends, &scopes, &sealed_inputs, &mut tail)?;
    pieces.push(tail);
    Ok(CompactProofs { pieces, spans })
}

/// The bytes of the shared reads and where each one's end, the number of every row its worker was
/// the first to name, and the merged reads.
///
/// The most used reads get the shortest numbers, and lie together. Powers of two keep the numbers
/// when an edit changes a few counts, so the next index stays a small delta. Within one they are in
/// the order certificates first name them.
fn merge_reads(parts: &[SplitProofs], workers: usize) -> Result<(Vec<u8>, Vec<u32>, Vec<Vec<u32>>, Vec<MergedBucket>), WireError> {
    let per = MERGE_BUCKETS.div_ceil(workers);
    let merged: Vec<_> = on_workers((0..MERGE_BUCKETS).step_by(per), |_, start| {
        Ok((start..MERGE_BUCKETS.min(start + per)).map(|b| MergedBucket::of(parts, b)).collect::<Vec<_>>())
    })?.into_iter().flatten().collect();
    let shared = on_workers(parts.iter(), |p, part| Ok(SharedRows::of(part, p, &merged)))?;
    let (rows, bytes) = shared.iter().flat_map(|s| s.sizes).fold((0, 0), |(rows, bytes), (r, b)| (rows + r, bytes + b));
    if u32::try_from(bytes).is_err() || u32::try_from(rows).is_err() { return Err(WireError::Overflow { field: "shared reads" }); }
    let (mut area, mut ends) = (vec![0; bytes], vec![0; rows]);
    let mut spans: Vec<Vec<_>> = shared.iter().map(|_| (0..USE_CLASSES).map(|_| SharedSpan::default()).collect()).collect();
    let (mut free_area, mut free_ends) = (area.as_mut_slice(), ends.as_mut_slice());
    let (mut number, mut start) = (0, 0);
    for class in (0..USE_CLASSES).rev() {
        for (shared, spans) in shared.iter().zip(&mut spans) {
            let (rows, bytes) = shared.sizes[class];
            let (area, ends);
            (area, free_area) = free_area.split_at_mut(bytes);
            (ends, free_ends) = free_ends.split_at_mut(rows);
            spans[class] = SharedSpan { number, start, area, ends };
            number += rows as u32;
            start += bytes as u32;
        }
    }
    let numbers = on_workers(parts.iter().zip(&shared).zip(spans), |_, ((part, shared), spans)| Ok(shared.place(part, spans)))?;
    Ok((area, ends, numbers, merged))
}

/// A sealed certificate. A mapped winner already holds both digests and its
/// authenticated byte range. Keep only a handle until an edit asks for reads.
#[derive(Clone)]
pub struct Cert(Certificate);

#[derive(Clone)]
enum Certificate {
    Owned(Arc<Fields>),
    Pinned {
        map: Arc<ProofMap>,
        slot: u32,
        stamp: Option<usize>,
        decoded: OnceLock<Arc<Fields>>,
    },
}

/// App-local proof carried only by the dictionary and its fast projection.
/// The immutable function record always names the inner certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Projection {
    scope: Digest32,
    seal: Digest32,
}

impl Projection {
    const LEN: usize = proofs::PROJECTION_LEN;

    fn new(owner: Digest32, scope: Digest32, app: Digest32, cert: Digest32) -> Result<Self, CertError> {
        if owner.is_zero() || scope.is_zero() || app.is_zero() || cert.is_zero() { return Err(CertError::Zero); }
        let seal = proofs::projection_seal(&app, &owner, &scope, &cert, &super::pool_pack::WireSha);
        Ok(Self { scope, seal })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&PROJECTED_CERT_SCHEMA.to_le_bytes());
        out.extend_from_slice(&self.scope.0);
        out.extend_from_slice(&self.seal.0);
    }
}

#[derive(Clone, Debug)]
struct Fields {
    reads: Vec<CertRead>,
    coverage: Coverage,
    features: Option<(TargetArch, BodyFeatureStamp)>,
    compact: bool,
    projection: Option<Projection>,
    digest: OnceLock<Digest32>,
    summary: OnceLock<Digest32>,
}

impl std::fmt::Debug for Cert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.fields().fmt(f) }
}

impl Eq for Cert {}

impl PartialEq for Cert {
    fn eq(&self, other: &Self) -> bool {
        self.reads() == other.reads() && self.coverage() == other.coverage() && self.features() == other.features()
            && self.fields().projection == other.fields().projection
    }
}

/// A certificate's record as an index names it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CertRecord {
    pub cert_digest: Digest32,
    pub summary_digest: Digest32,
    pub bytes: Vec<u8>,
}

impl CertRecord {
    /// Check the canonical bytes against the function record. The app guard
    /// is checked at validation, when the measured owner and inputs are known.
    pub fn open(bytes: &[u8], cert_digest: &Digest32) -> Result<Cert, CertError> {
        Ok(Cert(Certificate::Owned(Arc::new(Fields::open(bytes, cert_digest)?))))
    }
}

/// Keep the authenticated canonical bytes alongside their decoded reads
/// during adoption. Only the app projection can change.
pub(super) struct StoredProof<'a> {
    cert: Cert,
    body: &'a [u8],
}

impl<'a> StoredProof<'a> {
    pub fn open(bytes: &'a [u8], digest: &Digest32) -> Result<Self, CertError> {
        let cert = CertRecord::open(bytes, digest)?;
        if cert.fields().projection.is_none() { return Err(CertError::Digest); }
        Ok(Self { cert, body: &bytes[Projection::LEN..] })
    }

    pub fn cert(&self) -> &Cert { &self.cert }

    pub fn reproject(mut self, owner: Digest32, scope: Digest32, source: Digest32,
        target: &super::pool_runtime::AppFactEnv) -> Result<Self, CertError> {
        self.cert.unproject(owner, scope, source)?;
        // The sealed receiver checks feature epochs and replays this exact
        // owner and scope (or checks the whole graph). Do it once.
        let facts = super::pool_runtime::AppFactEnv { abi: target.abi, environment: scope };
        if !self.cert.validate(&owner, &facts).is_hit() { return Err(CertError::Digest); }
        let projection = Projection::new(owner, scope, target.environment, self.cert.digest())?;
        self.cert.make_mut().projection = Some(projection);
        Ok(self)
    }

    pub fn identity(&self) -> Result<Vec<u8>, WireError> {
        use relax_pool_wire::index::Identity;
        let len = Projection::LEN + self.body.len();
        let mut bytes = Vec::with_capacity(Identity::HEAD_LEN + len);
        Identity::encode_header(self.cert.digest(), Identity::CERT, len, &mut bytes)?;
        self.cert.fields().projection.expect("stored projection").encode(&mut bytes);
        bytes.extend_from_slice(self.body);
        Ok(bytes)
    }
}

fn profile_read(family: Digest32, generation: u64, code: &[u8]) -> CertRead {
    CertRead {
        kind: ReadKind::Profile, subject: Subject::SelfRef, context: family,
        fact: Fact::of(b"relax-measured-body-v1", &[&generation.to_le_bytes(), code]),
    }
}

impl Cert {
    fn new(mut reads: Vec<CertRead>, coverage: Coverage, features: Option<(TargetArch, BodyFeatureStamp)>) -> Self {
        // Sealed reads stay with their body until publication. Discard
        // duplicate space and the builder's spare capacity.
        reads.shrink_to_fit();
        Self(Certificate::Owned(Arc::new(Fields { reads, coverage, features, compact: features.is_some(), projection: None,
            digest: OnceLock::new(), summary: OnceLock::new() })))
    }

    pub(crate) fn check_reads(&self) -> Result<(), WireError> {
        if let Certificate::Pinned { map, slot, decoded, .. } = &self.0 {
            if map.image().is_some() && decoded.get().is_none() { let _ = decoded.set(map.image_fields(*slot)?); }
        }
        Ok(())
    }

    /// A linked body needs its reads again only for an edit. A mapped
    /// certificate decodes them from its page then, so do not hold them.
    pub(crate) fn release_reads(&mut self) {
        if let Certificate::Pinned { decoded, .. } = &mut self.0 { decoded.take(); }
    }

    /// The decoded certificate in memory, in bytes.
    #[cfg(test)]
    pub(crate) fn decoded_bytes(&self) -> usize {
        let fields = match &self.0 { Certificate::Owned(fields) => Some(fields), Certificate::Pinned { decoded, .. } => decoded.get() };
        fields.map_or(0, |f| std::mem::size_of::<Fields>() + f.reads.capacity() * std::mem::size_of::<CertRead>())
    }

    fn fields(&self) -> &Fields {
        match &self.0 {
            Certificate::Owned(fields) => fields,
            Certificate::Pinned { map, slot, decoded, .. } => decoded.get_or_init(|| map.decode(*slot)),
        }
    }

    /// The certificate for one look at it: unlike this one's, the reads it had to decode go with it.
    pub(crate) fn detached(&self) -> Cert {
        Cert(Certificate::Owned(match &self.0 {
            Certificate::Owned(fields) => fields.clone(),
            Certificate::Pinned { map, slot, decoded, .. } => decoded.get().cloned().unwrap_or_else(|| map.decode(*slot)),
        }))
    }

    fn make_mut(&mut self) -> &mut Fields {
        if let Certificate::Pinned { .. } = self.0 { self.0 = Certificate::Owned(Arc::new(self.fields().clone())); }
        let Certificate::Owned(fields) = &mut self.0 else { unreachable!() };
        Arc::make_mut(fields)
    }

    fn edit(&mut self) -> &mut Fields {
        let fields = self.make_mut();
        fields.digest.take();
        fields.summary.take();
        fields
    }

    /// Project a verified body for one app without changing its pack identity.
    pub(super) fn project(&mut self, owner: Digest32, scope: Digest32, app: Digest32) -> Result<(), CertError> {
        if self.fields().projection.is_some() { return Err(CertError::Conflict); }
        let projection = Projection::new(owner, scope, app, self.digest())?;
        match self.coverage() {
            Coverage::Exact => self.fields().check_replay(owner, scope, None).map_err(|_| CertError::Digest)?,
            Coverage::GraphEnv(e) if e != scope => return Err(CertError::Digest),
            Coverage::GraphEnv(_) => {}
        }
        self.make_mut().projection = Some(projection);
        Ok(())
    }

    /// Adoption supplies the source app's inputs and a freshly measured scope.
    /// Only after checking both may it validate the inner proof in the new app.
    pub(super) fn unproject(&mut self, owner: Digest32, scope: Digest32, app: Digest32) -> Result<(), CertError> {
        let expected = Projection::new(owner, scope, app, self.digest())?;
        if self.fields().projection != Some(expected) { return Err(CertError::Digest); }
        self.make_mut().projection = None;
        Ok(())
    }

    pub(super) fn matches_profile(&self, body: &relax_pool_wire::record::FnRecord<'_>) -> bool {
        let expected = body.verdict.profile_present.then(|| profile_read(body.fn_code_key, body.verdict.profile_gen, body.code));
        self.reads().iter().filter(|r| r.kind == ReadKind::Profile).copied().eq(expected)
    }

    pub(super) fn stamp(&mut self, arch: TargetArch, used: u64) -> Result<BodyFeatureStamp, WireError> {
        if self.fields().projection.is_some() { return Err(WireError::Invalid { field: "projected certificate stamp" }); }
        // Epoch 8 readers cannot revalidate MIR witnesses. Never let a
        // process-local specialization enter a persistent pool.
        if used & relax_backend::rir::IrFeature::ContractBounds.bit() != 0 {
            return Err(WireError::Invalid { field: "process-local contract witness" });
        }
        let stamp = super::pool_pack::body_feature_stamp(arch, used)?;
        let fields = self.edit();
        fields.features = Some((arch, stamp));
        fields.compact = true;
        Ok(stamp)
    }

    pub fn features(&self) -> Option<(TargetArch, BodyFeatureStamp)> {
        match &self.0 {
            Certificate::Owned(fields) => fields.features,
            Certificate::Pinned { map, stamp, .. } => stamp.map(|index| map.stamps[index]),
        }
    }

    /// Whether a body feature epoch this body uses has moved since it was
    /// sealed. No environment proves a retired certificate again.
    pub fn retired(&self) -> bool {
        self.features().is_some_and(|features| !features_current(features))
    }

    pub(crate) fn mapped_entry(&self) -> Result<Option<FunctionEntry>, WireError> {
        let Certificate::Pinned { map, slot, .. } = &self.0 else { return Ok(None) };
        Ok(Some(map.function_at(*slot, &map.row(*slot)?)?))
    }

    /// Each reverse edge is tied to one exact read of this installed object's proof.
    pub fn reload_deps(&self, owner: Digest32) -> Vec<ReloadDep> {
        let mut deps = Vec::new();
        let mut scratch = [0; CertRead::MAX_LEN];
        for r in self.reads() {
            let kind = match r.kind {
                ReadKind::InlineCopy => ReloadKind::Inlined,
                ReadKind::KeptCall => ReloadKind::RetainedCopy,
                ReadKind::Nounwind => ReloadKind::Nounwind,
                ReadKind::Nocapture => ReloadKind::Nocapture,
                ReadKind::IpSummary => ReloadKind::IpSummary,
                ReadKind::GuardedTarget => ReloadKind::GuardedTarget,
                ReadKind::CoarseFile => ReloadKind::SummaryFile,
                ReadKind::Source if r.context == summary_file_context() => ReloadKind::SummaryFile,
                ReadKind::AddressTaken => ReloadKind::AddressTaken,
                ReadKind::VtableMaker => ReloadKind::VtableMaker,
                ReadKind::Layout => ReloadKind::Layout,
                ReadKind::ConstReader | ReadKind::FoldedLoad => ReloadKind::ConstCopy,
                _ => continue,
            };
            let subject = if r.kind == ReadKind::VtableMaker {
                // The read names its maker for preparation. The reverse lookup
                // starts at the vtable whose layout may have changed.
                r.context
            } else { r.subject.digest().copied().unwrap_or(owner) };
            let proof = key_of(b"relax-reload-read-v1", &[r.wire(&mut scratch)]);
            deps.push(ReloadDep { kind, subject, proof });
        }
        deps.sort_unstable();
        deps.dedup();
        deps
    }

    pub fn reads(&self) -> &[CertRead] { &self.fields().reads }

    pub fn coverage(&self) -> Coverage { self.fields().coverage }

    fn write(&self, o: &mut impl WireWriter) -> Result<(), WireError> {
        let compact = self.fields().compact;
        if let Some((arch, stamp)) = self.features() {
            o.put_u16(if compact { COMPACT_BODY_SCHEMA } else { BODY_CERT_SCHEMA })?;
            o.put_u16(arch as u16)?;
            stamp.encode(o)?;
        } else {
            o.put_u16(CERT_SCHEMA)?;
        }
        match self.coverage() {
            Coverage::Exact => o.put_u8(0)?,
            Coverage::GraphEnv(e) => {
                o.put_u8(1)?;
                o.put(&e.0)?;
            }
        }
        o.put_u32(self.reads().len() as u32)?;
        for r in self.reads() {
            if compact { r.put_compact(o)?; } else { r.put(o)?; }
        }
        Ok(())
    }

    fn encode_after(&self, prefix: usize, o: &mut Vec<u8>) {
        let projection = self.fields().projection;
        let stamp = if self.features().is_some() { 2 + BodyFeatureStamp::LEN } else { 0 };
        o.clear();
        o.reserve(prefix + 7 + stamp + self.reads().len() * 80 + if projection.is_some() { Projection::LEN } else { 0 });
        o.resize(prefix, 0);
        if let Some(p) = projection { p.encode(o); }
        self.write(o).expect("checked certificate");
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.encode_after(0, &mut bytes);
        bytes
    }

    pub(super) fn identity_into(&self, digest: Digest32, bytes: &mut Vec<u8>) -> Result<(), WireError> {
        use relax_pool_wire::index::Identity;
        self.encode_after(Identity::HEAD_LEN, bytes);
        let (prefix, payload) = bytes.split_at_mut(Identity::HEAD_LEN);
        let mut head = relax_pool_wire::SliceWriter::new(prefix);
        Identity::encode_header(digest, Identity::CERT, payload.len(), &mut head)?;
        head.finish()
    }

    /// A record back: strictly ascending reads, no two facts for one read, known tags, no zero
    /// digest, never empty without an environment digest.
    pub fn decode(bytes: &[u8]) -> Result<Cert, CertError> {
        Ok(Cert(Certificate::Owned(Arc::new(Fields::decode(bytes)?))))
    }

    /// The certificate's identity: its canonical record under the inputs domain.
    pub fn digest(&self) -> Digest32 {
        if let Certificate::Pinned { map, slot, .. } = &self.0 {
            return map.row(*slot).expect("pinned winner").cert_digest;
        }
        *self.fields().digest.get_or_init(|| {
            let mut hash = WireHash::new(CERT_DOMAIN);
            self.write(&mut hash).expect("checked certificate");
            hash.finish()
        })
    }

    /// The shape of what it read, apart from the facts (an index's dependency summary).
    pub fn summary_digest(&self) -> Digest32 {
        if let Certificate::Pinned { map, slot, .. } = &self.0 {
            return map.row(*slot).and_then(|row| map.summary(*slot, &row)).expect("pinned winner");
        }
        *self.fields().summary.get_or_init(|| {
            let mut hash = WireHash::new(SUMMARY_DOMAIN);
            hash.put_u8(matches!(self.coverage(), Coverage::GraphEnv(_)) as u8).expect("infallible hash");
            for r in self.reads() { r.put_question(&mut hash).expect("infallible hash"); }
            hash.finish()
        })
    }

    pub fn record(&self) -> CertRecord {
        CertRecord { cert_digest: self.digest(), summary_digest: self.summary_digest(), bytes: self.encode() }
    }

    /// Whether every read holds in `env` for the function `owner` (its symbol). Unknown misses.
    pub fn validate(&self, owner: &Digest32, env: &dyn FactEnv) -> Verdict {
        self.validate_entry(owner, env, None)
    }

    /// Check both recorded digests and the pinned owner with one slot read.
    pub(crate) fn proves(&self, entry: &FunctionEntry, owner: &Digest32, env: &dyn FactEnv) -> bool {
        self.validate_entry(owner, env, Some(entry)).is_hit()
    }

    fn validate_entry(&self, owner: &Digest32, env: &dyn FactEnv, entry: Option<&FunctionEntry>) -> Verdict {
        let matches = |digest: Digest32, summary: Digest32| entry.is_none_or(|e| e.cert_digest == digest && e.dep_summary_digest == summary);
        if let Certificate::Pinned { map, slot, .. } = &self.0 {
            let Ok(row) = map.row(*slot) else { return Verdict::Miss(Miss::StaleEpoch) };
            if entry.is_some() {
                let Ok(summary) = map.summary(*slot, &row) else { return Verdict::Miss(Miss::StaleEpoch) };
                if !matches(row.cert_digest, summary) { return Verdict::Miss(Miss::StaleEpoch); }
            }
            if env.sealed_inputs() == Some(map.inputs) && row.sym == *owner { return Verdict::Hit; }
            // A startup winner is sealed to its launch. A cold one can still answer read by read.
            if map.image().is_some() && !row.dep_summary_digest.is_zero() { return Verdict::Miss(Miss::StaleEpoch); }
        } else if entry.is_some() && !matches(self.digest(), self.summary_digest()) {
            return Verdict::Miss(Miss::StaleEpoch);
        }
        if self.retired() { return Verdict::Miss(Miss::StaleEpoch); }
        self.fields().validate_reads(owner, env, None)
    }
}

impl Fields {
    /// A fast winner needs its checked reads only during relocation. Decode
    /// into the caller's frame without allocating a second certificate.
    fn open(bytes: &[u8], digest: &Digest32) -> Result<Self, CertError> {
        let cert = Self::decode(bytes)?;
        if cert.digest.get() != Some(digest) { return Err(CertError::Digest); }
        Ok(cert)
    }

    fn decode(bytes: &[u8]) -> Result<Self, CertError> {
        let mut r = WireReader::new(bytes);
        let schema = r.u16()?;
        let (projection, canonical, schema) = if schema == PROJECTED_CERT_SCHEMA {
            let p = Projection { scope: Digest32(r.array()?), seal: Digest32(r.array()?) };
            if p.scope.is_zero() || p.seal.is_zero() { return Err(CertError::Zero); }
            (Some(p), &bytes[r.position()..], r.u16()?)
        } else { (None, bytes, schema) };
        let compact = schema == COMPACT_BODY_SCHEMA;
        let features = match schema {
            CERT_SCHEMA => None,
            BODY_CERT_SCHEMA | COMPACT_BODY_SCHEMA => Some((TargetArch::from_u16(r.u16()?)?, BodyFeatureStamp::decode(&mut r)?)),
            _ => return Err(WireError::BadVersion { found: schema as u32 }.into()),
        };
        let coverage = match r.u8()? {
            0 => Coverage::Exact,
            1 => {
                let e = Digest32(r.array()?);
                if e.is_zero() { return Err(CertError::Zero); }
                Coverage::GraphEnv(e)
            }
            tag => return Err(WireError::UnknownTag { field: "coverage", tag: tag as u64 }.into()),
        };
        let n = r.u32()? as usize;
        let need = n.saturating_mul(if compact { 3 } else { 35 });
        if need > r.remaining() { return Err(WireError::Truncated { at: r.position(), need }.into()); }
        let mut reads: Vec<CertRead> = Vec::new();
        reads.try_reserve_exact(n).map_err(|_| WireError::NoRoom { at: r.position(), need: n })?;
        let mut summary = WireHash::new(SUMMARY_DOMAIN);
        summary.put_u8(matches!(coverage, Coverage::GraphEnv(_)) as u8)?;
        for _ in 0..n {
            let read = CertRead::get(&mut r, compact)?;
            if let Some(last) = reads.last() {
                match last.question().cmp(&read.question()) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => return Err(CertError::Conflict),
                    std::cmp::Ordering::Greater => return Err(WireError::Invalid { field: "certificate read order" }.into()),
                }
            }
            read.put_question(&mut summary)?;
            reads.push(read);
        }
        r.finish()?;
        if reads.is_empty() && coverage == Coverage::Exact { return Err(CertError::Empty); }
        let digest = OnceLock::from(sha(&[CERT_DOMAIN, canonical]));
        Ok(Self { reads, coverage, features, compact, projection, digest, summary: OnceLock::from(summary.finish()) })
    }

    /// Bind the owner, its actual lowering and every structural edge to the
    /// measured launch. The lowering context is reserved for this commitment.
    fn replay(&self, owner: Digest32, inputs: Digest32, checked: Option<&[u8]>) -> Option<(usize, Digest32)> {
        if inputs.is_zero() || self.coverage != Coverage::Exact { return None; }
        let mut len = 0;
        let mut own = None;
        for (i, r) in self.reads.iter().enumerate() {
            if r.kind == ReadKind::OwnLowering {
                if own.replace((i, len)).is_some() || r.subject != Subject::SelfRef || !matches!(r.fact, Fact::Digest(_)) { return None; }
            }
            len += r.encoded_len();
        }
        let (index, prefix) = own?;
        let mut hash = key_prefix(b"relax-body-inputs-v1", [&owner.0[..], &inputs.0]);
        hash.update(&(len as u64).to_le_bytes());
        let mut scratch = [0; CertRead::MAX_LEN];
        let mut lowering = self.reads[index];
        lowering.context = Digest32::ZERO;
        if let Some(bytes) = checked.filter(|_| !self.compact) {
            // Uncompressed reads are the canonical suffix of the certificate.
            // Only the lowering commitment differs from the original stream.
            let reads = &bytes[bytes.len().checked_sub(len)?..];
            hash.update(&reads[..prefix]);
            hash.update(lowering.wire(&mut scratch));
            hash.update(&reads[prefix + lowering.encoded_len()..]);
        } else {
            for (i, r) in self.reads.iter().enumerate() {
                let r = if i == index { &lowering } else { r };
                hash.update(r.wire(&mut scratch));
            }
        }
        Some((index, hash.finish()))
    }

    fn check_replay(&self, owner: Digest32, inputs: Digest32, checked: Option<&[u8]>) -> Result<(), Miss> {
        let (index, guard) = self.replay(owner, inputs, checked).ok_or(Miss::EnvUnavailable)?;
        if self.reads[index].context != guard { return Err(Miss::EnvChanged); }
        Ok(())
    }

    fn validate_reads(&self, owner: &Digest32, env: &dyn FactEnv, checked: Option<&[u8]>) -> Verdict {
        self.validate_made(owner, env, checked, None)
    }

    /// [`Self::validate_reads`]; `made`: what the expansion of these bytes computed for `owner`.
    fn validate_made(&self, owner: &Digest32, env: &dyn FactEnv, checked: Option<&[u8]>, made: Option<Made>) -> Verdict {
        // Demand can forward sealed answers through a per-read snapshot. Check
        // the app guard once, whether the measurement arrives up front or later.
        let mut verified_app = made.map(|m| m.app);
        let mut scope = |app| {
            let Some(p) = self.projection else { return Some(app) };
            if let Some(verified) = verified_app { return (verified == app).then_some(p.scope); }
            if Projection::new(*owner, p.scope, app, *self.digest.get()?).ok()? != p { return None; }
            verified_app = Some(app);
            Some(p.scope)
        };
        let mut replayed = made.filter(|m| m.guard).map(|m| self.projection.map_or(m.app, |p| p.scope));
        if let Some(p) = self.projection {
            if env.sealed_inputs().is_some_and(|app| scope(app).is_none()) { return Verdict::Miss(Miss::EnvChanged); }
            if self.coverage == Coverage::Exact {
                if replayed.is_none() {
                    if let Err(miss) = self.check_replay(*owner, p.scope, checked) { return Verdict::Miss(miss); }
                    replayed = Some(p.scope);
                }
            } else if self.coverage != Coverage::GraphEnv(p.scope) {
                return Verdict::Miss(Miss::EnvChanged);
            }
        }
        let mut attested = false;
        if let Coverage::GraphEnv(e) = self.coverage {
            let Some(graph) = env.graph_env() else { return Verdict::Miss(Miss::EnvUnavailable) };
            attested = env.attests_graph_reads();
            if (attested || graph != e) && scope(graph) != Some(e) {
                return Verdict::Miss(Miss::EnvChanged);
            }
        } else if self.reads.is_empty() {
            return Verdict::Miss(Miss::Empty);
        }
        for (i, r) in self.reads.iter().enumerate() {
            let subject = match r.subject { Subject::SelfRef => Subject::Code(*owner), s => s };
            match env.answer(r.kind, &subject, &r.context) {
                Some(Fact::SealedInputs(app)) => {
                    let Some(inputs) = scope(app) else { return Verdict::Miss(Miss::EnvChanged) };
                    if attested && self.coverage == Coverage::GraphEnv(inputs) { continue; }
                    if replayed != Some(inputs) {
                        if let Err(miss) = self.check_replay(*owner, inputs, checked) { return Verdict::Miss(miss); }
                        replayed = Some(inputs);
                    }
                }
                None if attested => {}
                None => return Verdict::Miss(Miss::Unanswered { read: i }),
                Some(f) if f != r.fact => return Verdict::Miss(Miss::Changed { read: i }),
                Some(_) => {}
            }
        }
        Verdict::Hit
    }
}

// ------------------------------------------------------------ selection and admission

/// The winner for one binding of symbol `owner` in one app environment: among candidates of
/// `family` in `mode`, those whose certificate `cert_of` finds, hashes to their entry's digests and
/// proves against `env`; then the wire's preference (eligibility, tier, completeness, profile
/// generation, lower object id). Another app with another environment elects on its own.
pub fn elect<'a, 'c>(family: &Digest32, mode: LoweringMode, owner: &Digest32, candidates: &'a [FunctionEntry],
    cert_of: &mut dyn FnMut(&FunctionEntry) -> Option<&'c Cert>, env: &dyn FactEnv) -> Result<Option<&'a FunctionEntry>, WireError> {
    select_candidate(*family, mode, candidates.iter(), |c| {
        Ok(cert_of(c).is_some_and(|cert| cert.proves(c, owner, env)))
    }, &NeverCancel)
}

/// Whether a body sealed under these features still runs on this compiler. A feature epoch
/// bump retires every body that uses the feature, whatever facts its certificate read.
pub fn features_current((arch, stamp): (TargetArch, BodyFeatureStamp)) -> bool {
    stamp.ir_feature_mask & relax_backend::rir::IrFeature::ContractBounds.bit() == 0
        && super::pool_pack::body_feature_stamp(arch, stamp.ir_feature_mask) == Ok(stamp)
}

/// Whether code with `verdict` may implement a symbol lowered in `mode`: the modes match (an
/// object of one mode never stands for another), and constant-evaluation code is baseline only,
/// so normal O3 code never substitutes for it nor it for normal code.
pub fn admit(mode: LoweringMode, verdict: &TierVerdict) -> Result<(), CertError> {
    verdict.validate()?;
    if verdict.mode != mode || (mode == LoweringMode::Ctfe && verdict.rank != TierRank::InternalBase) {
        return Err(CertError::Mode);
    }
    Ok(())
}

/// The symbol and family a record of slot `running`'s current body belongs to. A base that runs
/// its borrowed Plain twin records as the twin (Plain mode, the twin's family): the twin's body is
/// never written as the base's certificate.
pub fn record_family(arena: &SymArena, running: SymRef, borrow: Option<&TwinBorrow>, own: &OwnInputProof, abi: &Digest32) -> Result<(SymRef, Digest32), CertError> {
    let owner = match borrow {
        Some(b) if b.base() == running => b.record_owner(),
        Some(_) => return Err(CertError::Mode),
        None => running,
    };
    let node = arena.node(owner);
    if !node.has_code() { return Err(CertError::NoCode); }
    Ok((owner, fn_code_key(&arena.sym(owner), own, abi, node.mode())?))
}

// ------------------------------------------------------------ capture from immutable views

/// The inline reads of the code slot `slot` runs now, from the digest gate: its own lowering and
/// each inline context's copied body (by `sym_of`, inline-only) with its can-wait bit. Digests
/// resolve through the cache's portable identities. No digest for the slot is an unknown read.
pub fn capture_running_code(cache: &mut super::Cache, u: &crate::jit::Unit, slot: u32, sym_of: &mut dyn FnMut(u32) -> Option<Digest32>, out: &mut CertBuilder) {
    let Some(d) = crate::gate::running(u, slot) else {
        out.unknown(ReadKind::OwnLowering);
        return;
    };
    let mut r = crate::gate::Resolver::new(u, cache);
    crate::gate::cert_reads(&d, &mut |g| r.resolve(g), &mut |c| u.callee_slot(c).and_then(&mut *sym_of).map(Subject::InlineOnly), out);
}

/// The fact-only answers an O3 build stood on (nounwind, nocapture with extents, interprocedural
/// summaries), by the subject `name` gives each callee (jit/optimize.rs `cert_fact_reads`).
pub fn capture_facts(nounwind: &[(u32, bool)], nocapture: &[(relax_backend::rir::Callee, u32, bool, relax_backend::rir::Extent)],
    summaries: &[(u32, relax_backend::rir::IpSummary)], name: &mut dyn FnMut(&relax_backend::rir::Callee) -> Option<Subject>, out: &mut CertBuilder) {
    crate::jit::cert_fact_reads(nounwind, nocapture, summaries, name, out);
}

/// The guarded devirtualisation targets an O3+PGO build put in (`devirt_rewrite`'s result), each
/// as its canonical symbol with its signature and the retained indirect fallback; `body` gives a
/// target's snapshot body. A target `sym_of` or `body` cannot name is an unknown read.
pub fn capture_guards<'a>(guarded: &[u32], body: &dyn Fn(u32) -> Option<&'a relax_backend::rir::Func>, sym_of: &mut dyn FnMut(u32) -> Option<Digest32>, out: &mut CertBuilder) {
    for (slot, sig) in crate::jit::devirt_guard_reads(guarded, body) {
        match (sym_of(slot), sig) {
            (Some(s), Some(sig)) => out.read(ReadKind::GuardedTarget, Subject::Code(s), Digest32::ZERO, guard_fact(sig)),
            _ => out.unknown(ReadKind::GuardedTarget),
        }
    }
}

/// A guarded target's fact: its Relax-ABI signature digest, with the indirect fallback kept.
pub fn guard_fact(signature: u128) -> Fact {
    Fact::of(b"relax-guard-v1", &[&signature.to_le_bytes(), &[1]])
}

fn crate_subject(ident: u128) -> Subject { Subject::Key(key_of(b"relax-crate-v1", &[&ident.to_le_bytes()])) }

/// A name lookup's read: what the item graph finds under `name` from the crate keyed `krate`, or
/// its absence.
fn name_read(out: &mut CertBuilder, krate: u128, name: u64, answer: Option<u128>) {
    let subject = Subject::Key(key_of(b"relax-name-v1", &[&krate.to_le_bytes(), &name.to_le_bytes()]));
    out.read(ReadKind::NameLookup, subject, Digest32::ZERO, answer.map_or(Fact::Absent, Fact::legacy));
}

/// A definition's read: its item closure when the graph holds it, else the coarse interface of
/// its crate; unknown when the definition has no portable identity.
fn def_read(out: &mut CertBuilder, def_bytes: Option<&[u8]>, closure: Option<u128>, krate: u128, interface: Option<u128>) {
    match (def_bytes, closure, interface) {
        (Some(b), Some(c), _) => out.read(ReadKind::Source, Subject::Key(key_of(b"relax-def-v1", &[b])), Digest32::ZERO, Fact::legacy(c)),
        (Some(_), None, Some(i)) => out.read(ReadKind::CoarseInterface, crate_subject(krate), Digest32::ZERO, Fact::legacy(i)),
        _ => out.unknown(ReadKind::Source),
    }
}

/// The resolution reads of crate `krate`'s code: each name looked up (deps.rs `name_answer`,
/// absence included) and each definition read (its item closure, or its crate's interface where
/// the item graph holds no node). Without an item graph every read is coarse.
pub fn capture_resolution(cache: &mut super::Cache, u: &crate::jit::Unit, krate: u32, names: &[u64], defs: &[crate::program::DefId], out: &mut CertBuilder) {
    let ident = |c: u32| super::cache_crate_ident(&u.prog, c as usize);
    let iface = |cache: &super::Cache, c: u32| cache.pool_view().crate_keys(c).map(|k| k.interface);
    let graph = cache.deps.clone();
    for &n in names {
        match &graph {
            Some(g) => name_read(out, ident(krate), n, g.name_answer(krate, n)),
            None => match iface(&*cache, krate) {
                Some(i) => out.read(ReadKind::CoarseInterface, crate_subject(ident(krate)), Digest32::ZERO, Fact::legacy(i)),
                None => out.unknown(ReadKind::NameLookup),
            },
        }
    }
    for &d in defs {
        let c = u.prog.def(d).krate as u32;
        let bytes = cache.enc_def_bytes(u, d);
        let closure = graph.as_ref().and_then(|g| g.def_closure(&u.prog, d));
        def_read(out, bytes.as_deref(), closure, ident(c), iface(&*cache, c));
    }
}

/// The own input proof of definition `def`'s code, before lowering: its body (or the owner body it
/// is written in) and its file's interface (items.rs `own_input_parts`), what its item's names
/// resolve to (its item closure, else its crate's interface), and the caller's layout and
/// compilation-input digests. None: no source text to name (an unparsed lazy part, an interface
/// fn) or no resolution answer.
pub fn own_input_proof(cache: &mut super::Cache, u: &crate::jit::Unit, def: crate::program::DefId, layout: Digest32, compile: Digest32) -> Option<OwnInputProof> {
    let d = u.prog.def(def);
    let pf = u.prog.files.get(d.file as usize)?;
    let dg = cache.digest_of(u, d.file as usize)?;
    let mut parts: Vec<(OwnPart, Digest32)> = super::items::own_input_parts(pf, &dg, d.item)?.into_iter().map(|(k, x)| (k, widen(x))).collect();
    let resolution = match cache.deps.as_ref().and_then(|g| g.def_closure(&u.prog, def)) {
        Some(c) => c,
        None => cache.pool_view().crate_keys(d.krate as u32)?.interface,
    };
    parts.extend([(OwnPart::Resolution, widen(resolution)), (OwnPart::Layout, layout), (OwnPart::CompileInputs, compile)]);
    OwnInputProof::new(parts).ok()
}

/// A constant's evaluation reads from its legacy certificate (jit/link.rs `ConstCert`): its value,
/// each body CTFE ran (`body_of`: its symbol and the fact naming its body, such as its code key),
/// each constant or static entry it read with its code key. An incomplete evaluation (code ran, or
/// a value without a certificate) leaves the capture blind.
pub fn capture_const_cert(cert: &crate::jit::ConstCert, value: Digest32, body_of: &mut dyn FnMut(&crate::jit::FnKey) -> Option<(Digest32, Fact)>, out: &mut CertBuilder) {
    out.read(ReadKind::ConstValue, Subject::SelfRef, Digest32::ZERO, Fact::Digest(value));
    for k in &cert.keys {
        match body_of(k) {
            Some((s, body)) => out.read(ReadKind::ConstReader, Subject::InlineOnly(s), Digest32::ZERO, body),
            None => out.unknown(ReadKind::ConstReader),
        }
    }
    for (bytes, code_key) in &cert.items {
        out.read(ReadKind::ConstReader, Subject::Key(key_of(b"relax-const-entry-v1", &[bytes.as_slice()])), Digest32::ZERO, Fact::legacy(*code_key));
    }
    if !cert.complete {
        out.incomplete();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::pool_symbols::{tests::{crate_a, def, every_kind}, Node};
    use super::*;
    use relax_pool_wire::FrameLocator;

    fn d(n: u8) -> Digest32 { Digest32([n; 32]) }

    /// `cert`, sealed under a body feature epoch this compiler never issued.
    pub(crate) fn retire(cert: &Cert) -> Cert {
        let mut stale = cert.clone();
        stale.edit().features.as_mut().expect("a stamped certificate").1.feature_epoch = d(7);
        stale
    }

    /// An app's answers by read.
    #[derive(Clone, Default)]
    struct MapEnv {
        facts: HashMap<(ReadKind, Subject, Digest32), Fact>,
        env: Option<Digest32>,
        attests: bool,
    }

    impl MapEnv {
        fn of(cert: &Cert, owner: Digest32) -> MapEnv {
            let mut e = MapEnv::default();
            for r in cert.reads() {
                let s = match r.subject { Subject::SelfRef => Subject::Code(owner), s => s };
                e.facts.insert((r.kind, s, r.context), r.fact);
            }
            e
        }
        fn set(&mut self, kind: ReadKind, subject: Subject, context: Digest32, fact: Fact) { self.facts.insert((kind, subject, context), fact); }
    }

    impl FactEnv for MapEnv {
        fn answer(&self, kind: ReadKind, subject: &Subject, context: &Digest32) -> Option<Fact> { self.facts.get(&(kind, *subject, *context)).copied() }
        fn graph_env(&self) -> Option<Digest32> { self.env }
        fn attests_graph_reads(&self) -> bool { self.attests }
    }

    const OWNER: Digest32 = Digest32([0x0f; 32]);
    fn inlinee() -> Subject { Subject::InlineOnly(d(1)) }
    fn fact_callee() -> Subject { Subject::Code(d(2)) }
    fn assoc() -> Subject { Subject::Key(key_of(b"assoc", &[b"<A as Kind>::K"])) }
    fn projected() -> Subject { Subject::Key(key_of(b"proj", &[b"<T as Tr>::Out"])) }
    fn niche() -> Subject { Subject::Key(key_of(b"layout", &[b"Option<Box<u8>>"])) }
    fn impls() -> Subject { Subject::Key(key_of(b"impls", &[b"Kind for A"])) }
    fn folded() -> Subject { Subject::Symbolic(d(3)) }
    fn xcrate() -> Subject { Subject::InlineOnly(d(4)) }
    fn target() -> Subject { Subject::Code(d(5)) }

    /// The reads of an O3 baseline build of one fn: an inlined callee, fact-only nounwind and
    /// nocapture callees, an associated const, a projected type, an enum niche, an impl set that is
    /// empty (a negative answer) and a folded read-only load.
    fn baseline() -> CertBuilder {
        let mut b = CertBuilder::new();
        b.read(ReadKind::OwnLowering, Subject::SelfRef, Digest32::ZERO, Fact::legacy(10));
        b.read(ReadKind::InlineCopy, inlinee(), inline_context(), Fact::legacy(11));
        b.read(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(true));
        b.read(ReadKind::Nocapture, fact_callee(), context_of(b"arg", &[&[0]]), Fact::of(b"nocap", &[&[1]]));
        b.read(ReadKind::AssocConst, assoc(), Digest32::ZERO, Fact::of(b"value", &[&7u32.to_le_bytes()]));
        b.read(ReadKind::Projection, projected(), Digest32::ZERO, Fact::of(b"ty", &[b"u32"]));
        b.read(ReadKind::Layout, niche(), Digest32::ZERO, Fact::of(b"layout", &[b"niche 0 at 0"]));
        b.read(ReadKind::TraitImpl, impls(), Digest32::ZERO, Fact::Absent);
        b.read(ReadKind::FoldedLoad, folded(), range_context(16, 8), Fact::of(b"bytes", &[&42u64.to_le_bytes()]));
        b
    }

    /// The O3+PGO build of the same fn: everything the baseline read, plus a cross-crate inline and a
    /// guarded devirtualisation target.
    fn pgo() -> CertBuilder {
        let mut b = baseline();
        b.read(ReadKind::InlineCopy, xcrate(), inline_context(), Fact::legacy(12));
        b.read(ReadKind::GuardedTarget, target(), Digest32::ZERO, guard_fact(0x77));
        b
    }

    #[test]
    fn contracts_are_process_local_in_epoch_eight() {
        let mask = relax_backend::rir::IrFeature::ContractBounds.bit();
        let arch = TargetArch::X86_64;
        let mut b = pgo();
        b.read(ReadKind::ContractWitness, Subject::SelfRef, d(14), Fact::Digest(d(15)));
        let mut cert = b.seal(None).unwrap();
        assert_eq!(Cert::decode(&cert.encode()).unwrap(), cert);
        assert!(cert.stamp(arch, mask).is_err());
        assert!(!features_current((arch, super::super::pool_pack::body_feature_stamp(arch, mask).unwrap())));
        assert!(pgo().seal(None).unwrap().stamp(arch, 0).is_ok());
    }

    #[test]
    fn pool_body_replay_requires_the_owner_inputs_and_complete_read_set() {
        let env = super::super::pool_runtime::AppFactEnv { abi: d(8), environment: d(9) };
        let mut builder = pgo();
        builder.profile(d(7), 3, b"measured");
        let cert = builder.seal_body(OWNER, Some(d(9))).unwrap();
        let cert = Cert::decode(&cert.encode()).unwrap();
        let mut canonical = Vec::new();
        for mut read in cert.reads().iter().copied() {
            if read.kind == ReadKind::OwnLowering { read.context = Digest32::ZERO; }
            canonical.extend_from_slice(&read.encoded());
        }
        let guard = key_of(b"relax-body-inputs-v1", &[&OWNER.0, &env.environment.0, &canonical]);
        assert_eq!(cert.fields().replay(OWNER, env.environment, None).unwrap().1, guard);
        let record = cert.record();
        let fields = Fields::open(&record.bytes, &record.cert_digest).unwrap();
        assert_eq!(fields.replay(OWNER, env.environment, Some(&record.bytes)).unwrap().1, guard);
        assert!(fields.validate_reads(&OWNER, &env, Some(&record.bytes)).is_hit());
        assert!(!fields.validate_reads(&d(6), &env, Some(&record.bytes)).is_hit());
        assert_eq!(cert.coverage(), Coverage::Exact);
        assert!(cert.validate(&OWNER, &env).is_hit());
        assert!(!cert.validate(&d(6), &env).is_hit());
        let mut changed = cert.clone();
        changed.edit().reads.iter_mut().find(|r| r.kind == ReadKind::GuardedTarget).unwrap().fact = guard_fact(0x78);
        assert!(!changed.validate(&OWNER, &env).is_hit());
        assert!(cert.validate(&OWNER, &env).is_hit());
        let mut missing = cert;
        missing.edit().reads.retain(|r| r.kind != ReadKind::InlineCopy);
        assert!(!missing.validate(&OWNER, &env).is_hit());
        let mut blind = CertBuilder::new();
        blind.unknown(ReadKind::OwnLowering);
        assert_eq!(blind.seal_body(OWNER, Some(d(9))).unwrap().coverage(), Coverage::GraphEnv(d(9)));
        let mut forged = baseline();
        forged.read(ReadKind::Profile, Subject::SelfRef, d(7), Fact::SealedInputs(d(9)));
        assert!(matches!(forged.seal_body(OWNER, Some(d(9))), Err(CertError::Blind)));
    }

    #[test]
    fn projected_certificates_keep_one_body_and_require_each_apps_proof() {
        use super::super::pool_runtime::AppFactEnv;
        let inputs = |id| AppFactEnv { abi: d(8), environment: d(id) };
        let (scope, first, next) = (inputs(9), inputs(10), inputs(11));
        for blind in [false, true] {
            let mut reads = pgo();
            reads.read(ReadKind::NameLookup, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(12)));
            if blind {
                reads.reads.retain(|r| r.kind != ReadKind::OwnLowering);
                reads.unknown(ReadKind::OwnLowering);
            }
            let mut cert = reads.seal_body(OWNER, Some(scope.environment)).unwrap();
            cert.stamp(TargetArch::X86_64, 0).unwrap();
            let body = cert.record();
            let deps = cert.reload_deps(OWNER);
            assert!(cert.validate(&OWNER, &scope).is_hit());
            assert!(!cert.validate(&OWNER, &first).is_hit());
            assert!(cert.project(OWNER, d(7), first.environment).is_err());
            cert.project(OWNER, scope.environment, first.environment).unwrap();
            assert!(cert.project(OWNER, scope.environment, next.environment).is_err());
            let page = cert.record();
            assert!(page.bytes.ends_with(&body.bytes));
            assert_eq!(page.cert_digest, body.cert_digest);
            assert_eq!(page.summary_digest, body.summary_digest);
            assert!(StoredProof::open(&body.bytes, &body.cert_digest).is_err());
            assert!(StoredProof::open(&page.bytes, &d(7)).is_err());
            let stored = || StoredProof::open(&page.bytes, &body.cert_digest).unwrap();
            assert_eq!(relax_pool_wire::index::Identity::decode(&stored().identity().unwrap()).unwrap().payload, page.bytes);
            assert_eq!(cert.reload_deps(OWNER), deps);
            assert_eq!(Cert::decode(&page.bytes).unwrap().record(), page);
            let mapped = Fields::open(&page.bytes, &body.cert_digest).unwrap();
            assert!(mapped.validate_reads(&OWNER, &first, Some(&page.bytes)).is_hit());
            assert!(!mapped.validate_reads(&OWNER, &next, Some(&page.bytes)).is_hit());
            let mut opened = CertRecord::open(&page.bytes, &body.cert_digest).unwrap();
            assert_eq!(opened, cert);
            assert_eq!(opened.coverage(), if blind { Coverage::GraphEnv(scope.environment) } else { Coverage::Exact });
            assert!(opened.validate(&OWNER, &first).is_hit());
            assert!(!opened.validate(&d(6), &first).is_hit());
            assert!(!opened.validate(&OWNER, &next).is_hit());
            assert!(!opened.validate(&OWNER, &scope).is_hit());

            // Live item answers and demand's captured sealed answers both
            // keep their original override semantics.
            let mut answers = MapEnv::of(&opened, OWNER);
            answers.env = blind.then_some(scope.environment);
            assert!(opened.validate(&OWNER, &answers).is_hit());
            answers.set(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(false));
            assert!(matches!(opened.validate(&OWNER, &answers), Verdict::Miss(Miss::Changed { .. })));
            answers.env = blind.then_some(first.environment);
            answers.attests = blind;
            for answer in answers.facts.values_mut() { *answer = Fact::SealedInputs(first.environment); }
            assert!(opened.validate(&OWNER, &answers).is_hit());
            answers.set(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::SealedInputs(next.environment));
            assert!(!opened.validate(&OWNER, &answers).is_hit());

            for (owner, measured, source) in [(d(6), scope.environment, first.environment),
                (OWNER, d(7), first.environment), (OWNER, scope.environment, next.environment)] {
                assert!(stored().reproject(owner, measured, source, &next).is_err());
                assert!(opened.unproject(owner, measured, source).is_err());
                assert_eq!(opened.record(), page);
            }
            opened.unproject(OWNER, scope.environment, first.environment).unwrap();
            assert_eq!(opened.record(), body);
            assert!(opened.validate(&OWNER, &scope).is_hit());
            assert!(opened.unproject(OWNER, scope.environment, first.environment).is_err());
            opened.project(OWNER, scope.environment, next.environment).unwrap();
            let adopted = stored().reproject(OWNER, scope.environment, first.environment, &next).unwrap();
            assert!(std::ptr::eq(adopted.body, &page.bytes[Projection::LEN..]));
            assert_eq!(relax_pool_wire::index::Identity::decode(&adopted.identity().unwrap()).unwrap().payload, opened.encode());
            assert_eq!(adopted.cert(), &opened);
            assert!(opened.validate(&OWNER, &next).is_hit());
            assert!(!opened.validate(&OWNER, &first).is_hit());
            assert_ne!(opened.encode(), page.bytes);
            assert_eq!(opened.digest(), body.cert_digest);
            assert_eq!(opened.summary_digest(), body.summary_digest);
        }
    }

    #[test]
    fn a_compact_column_is_the_same_for_any_worker_count_and_expands_only_to_its_certificates() {
        let (scope, inputs, stamp) = (d(9), d(10), |cert: &mut Cert| cert.stamp(TargetArch::X86_64, 0).unwrap());
        let owner = |i: usize| Digest32([i as u8 + 100; 32]);
        let sealed: Vec<Cert> = (0..40).map(|i| {
            let mut b = if i % 3 == 0 { pgo() } else { baseline() };
            b.read(ReadKind::NameLookup, Subject::Code(owner(i / 2)), Digest32::ZERO, Fact::Digest(d(i as u8 + 1)));
            let projected = i % 4 != 0;
            let mut cert = b.seal_body(owner(i), Some(if projected { scope } else { inputs })).unwrap();
            if i % 5 != 0 { stamp(&mut cert); }
            if projected { cert.project(owner(i), scope, inputs).unwrap(); }
            cert
        }).collect();
        let records: Vec<_> = sealed.iter().map(Cert::record).collect();
        let certs: Vec<_> = records.iter().enumerate().map(|(i, r)| proofs::ProofCert { canonical: &r.bytes, owner: owner(i) }).collect();
        let stamps: Vec<_> = sealed[1].features().into_iter().collect();
        let slot_of = |sym: &Digest32| (0..40).find(|&i| owner(i) == *sym).map(|i| i as u32);
        let compact = |workers| {
            let c = compact_proofs(&certs, &stamps, inputs, &slot_of, workers).unwrap();
            (c.pieces.concat(), c.spans)
        };
        let (bytes, spans) = compact(1);
        for workers in [2, 3, 7, 8, 64] { assert_eq!(compact(workers), (bytes.clone(), spans.clone()), "{workers} workers"); }
        assert!(bytes.len() * 3 < records.iter().map(|r| r.bytes.len()).sum::<usize>(), "{} bytes", bytes.len());

        let mut stamp_bytes = Vec::new();
        for s in &stamps { relax_pool_wire::record::TableItem::put(s, &mut stamp_bytes).unwrap(); }
        let expand = |bytes: &[u8], i: usize, span: (u64, u32)| {
            let row = FastColdRow { sym: owner(i), cert_digest: records[i].cert_digest, proof_off: span.0, proof_len: span.1, ..Default::default() };
            let mut sym = |slot: u32| (slot < 40).then(|| owner(slot as usize)).ok_or(WireError::Invalid { field: "slot" });
            expand_proof(&ProofColumn::decode(bytes)?, &row, FastRows::decode(&stamp_bytes)?, &mut sym)
        };
        for (i, &span) in spans.iter().enumerate() {
            assert_eq!(expand(&bytes, i, span).unwrap().bytes, records[i].bytes, "certificate {i}");
            // Another slot's certificate never passes for this one.
            let other = expand(&bytes, i, spans[(i + 1) % spans.len()]);
            assert!(!other.is_ok_and(|p| Fields::open(&p.bytes, &records[i].cert_digest).is_ok()));
        }
        // A damaged or short column is refused, or gives a certificate the row or the app refuses.
        let env = super::super::pool_runtime::AppFactEnv { abi: d(8), environment: inputs };
        let check = |bytes: &[u8], what: &str, at: usize| for i in [0, 1, 3] {
            let Ok(ExpandedProof { bytes: got, made }) = expand(bytes, i, spans[i]) else { continue };
            let Ok(cert) = Fields::open(&got, &records[i].cert_digest) else { continue };
            let passes = cert.validate_reads(&owner(i), &env, Some(&got)).is_hit();
            assert_eq!(passes, cert.validate_made(&owner(i), &env, Some(&got), Some(made)).is_hit(), "{what} {at}, certificate {i}");
            assert!(!passes || got == records[i].bytes, "{what} {at}, certificate {i}");
        };
        let mut bad = bytes.clone();
        for at in 0..bytes.len() {
            bad[at] ^= 0x41;
            check(&bad, "byte", at);
            bad[at] ^= 0x41;
            check(&bytes[..at], "length", at);
        }
    }

    /// Reads of every use class, of lengths on both sides of what sharing pays for, and with equal
    /// hashes within and across workers, against the merge as one thread does it.
    #[test]
    fn merged_reads_are_those_of_one_thread_for_any_worker_count() {
        // (hash, form, shareable), one read per certificate.
        let mut state = 7u64;
        let mut random = |n: u64| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
            (state >> 33) % n
        };
        let certs: Vec<(u64, Vec<u8>, bool)> = (0..6000).map(|_| {
            // The lower a read's number, the more often it comes.
            let class = random(11);
            let id = random(1 << class);
            let form = [&id.to_le_bytes()[..], &class.to_le_bytes()].concat().repeat(5)[..1 + (id % 60) as usize + 2 * class as usize].to_vec();
            let hash = if id % 7 == 3 { id % 5 } else { proofs::read_hash(&form) };
            (hash, form, random(9) != 0)
        }).collect();

        // One map over all certificates, then a stable sort by use class.
        let mut known = HashMap::new();
        let mut rows: Vec<(&[u8], usize)> = Vec::new();
        let of: Vec<Option<usize>> = certs.iter().map(|(hash, form, shareable)| {
            if !shareable { return None; }
            let row = *known.entry(*hash).or_insert(rows.len());
            if row == rows.len() { rows.push((form, 0)); }
            if rows[row].0 != &form[..] { return None; }
            rows[row].1 += 1;
            Some(row)
        }).collect();
        let mut order: Vec<_> = (0..rows.len()).filter(|&r| proofs::shares(rows[r].1, rows[r].0.len())).collect();
        order.sort_by_key(|&r| std::cmp::Reverse(rows[r].1.ilog2()));
        let area = order.iter().flat_map(|&r| rows[r].0).copied().collect::<Vec<u8>>();
        let ends = order.iter().scan(0, |at, &r| { *at += rows[r].0.len() as u32; Some(*at) }).collect::<Vec<_>>();
        let number = |row: Option<usize>| row.and_then(|r| order.iter().position(|&o| o == r)).map_or(u32::MAX, |n| n as u32);
        let expected: Vec<_> = of.into_iter().map(number).collect();
        assert!(order.len() < rows.len(), "some reads are too rare or short to share");
        assert!(order.iter().map(|&r| rows[r].1.ilog2()).collect::<std::collections::BTreeSet<_>>().len() > 4, "several use classes");
        assert!(certs.iter().zip(&expected).any(|((hash, _, shareable), n)| *shareable && *hash < 5 && *n == u32::MAX), "a read that lost its hash");

        for workers in [1, 2, 3, 8, 64, 100] {
            let parts: Vec<_> = certs.chunks(certs.len().div_ceil(workers)).map(|certs| {
                let (mut part, mut known) = (SplitProofs::default(), Default::default());
                for (hash, form, shareable) in certs { part.read(&mut known, *hash, form, *shareable); }
                part.sort_shareable();
                part
            }).collect();
            let (got_area, got_ends, numbers, merged) = merge_reads(&parts, workers).unwrap();
            assert!(got_area == area && got_ends == ends, "{workers} workers");
            let got: Vec<_> = parts.iter().enumerate().flat_map(|(p, part)| {
                let numbers = part.numbers(p, &merged, &numbers);
                part.reads.iter().map(move |&i| numbers[i as usize]).collect::<Vec<_>>()
            }).collect();
            assert!(got == expected, "{workers} workers");
        }
    }

    #[test]
    fn projected_certificate_rejects_spliced_guards_and_stale_features() {
        let env = super::super::pool_runtime::AppFactEnv { abi: d(8), environment: d(9) };
        let scope = d(10);
        let mut cert = baseline().seal_body(OWNER, Some(scope)).unwrap();
        cert.stamp(TargetArch::Aarch64, 0).unwrap();
        let body = cert.record();
        cert.project(OWNER, scope, env.environment).unwrap();
        let mut page = cert.encode();
        let prefix = page.len() - body.bytes.len();
        for at in [2, prefix - 1] {
            page[at] ^= 1;
            let mut broken = CertRecord::open(&page, &body.cert_digest).unwrap();
            assert!(!broken.validate(&OWNER, &env).is_hit());
            assert!(broken.unproject(OWNER, scope, env.environment).is_err());
            page[at] ^= 1;
        }
        assert!(Cert::decode(&[&page[..prefix], &page].concat()).is_err());
        assert!(Cert::decode(&page[..prefix]).is_err());
        let other = pgo().seal_body(OWNER, Some(scope)).unwrap();
        let spliced = [&page[..prefix], &other.encode()].concat();
        assert!(CertRecord::open(&spliced, &body.cert_digest).is_err());
        assert!(!CertRecord::open(&spliced, &other.digest()).unwrap().validate(&OWNER, &env).is_hit());
        // Even a matching outer seal cannot replace the inner owner/scope
        // commitment or the receiver's current feature epochs.
        let mut wrong = cert.clone();
        wrong.make_mut().projection = Some(Projection::new(OWNER, d(7), env.environment, body.cert_digest).unwrap());
        assert!(!wrong.validate(&OWNER, &env).is_hit());
        assert!(!cert.retired() && features_current(cert.features().unwrap()));
        let mut stale = retire(&Cert::decode(&body.bytes).unwrap());
        assert!(stale.retired() && !features_current(stale.features().unwrap()));
        stale.project(OWNER, scope, env.environment).unwrap();
        assert_eq!(stale.validate(&OWNER, &env), Verdict::Miss(Miss::StaleEpoch));
        assert!(StoredProof::open(&stale.encode(), &stale.digest()).unwrap().reproject(OWNER, scope, env.environment, &env).is_err());
        assert!(StoredProof::open(&wrong.encode(), &body.cert_digest).unwrap().reproject(OWNER, d(7), env.environment, &env).is_err());
    }

    #[test]
    fn sealed_copy_proves_both_inputs() {
        let env = super::super::pool_runtime::AppFactEnv { abi: d(8), environment: d(9) };
        let build = |body, family| {
            let mut b = CertBuilder::new();
            b.read(ReadKind::OwnLowering, Subject::SelfRef, Digest32::ZERO, Fact::legacy(10));
            b.read(ReadKind::InlineCopy, inlinee(), inline_context(), Fact::legacy(body));
            b.read(ReadKind::InlineCopy, inlinee(), retained_context(), Fact::Digest(d(family)));
            b.read(ReadKind::InlineCopy, xcrate(), retained_context(), Fact::Digest(d(5)));
            b
        };
        let sealed = |body, family| build(body, family).seal_body(OWNER, Some(d(9))).unwrap();
        let base = sealed(11, 12);
        let deps = base.reload_deps(OWNER);
        assert_eq!(deps.len(), 2);
        assert_eq!(base.reads().len(), 3);
        assert!(base.reads().iter().any(|r| r.subject == inlinee() && r.context == inline_context()));
        assert!(base.reads().iter().any(|r| r.subject == xcrate() && r.fact == Fact::Digest(d(5))));
        assert!(Cert::decode(&base.encode()).unwrap().validate(&OWNER, &env).is_hit());
        for other in [sealed(13, 12), sealed(11, 13)] {
            assert_ne!(other.digest(), base.digest());
            assert_ne!(other.reload_deps(OWNER), deps);
            let mut changed = base.clone();
            for r in &mut changed.edit().reads {
                if r.subject == inlinee() { r.fact = other.reads().iter().find(|x| x.question() == r.question()).unwrap().fact; }
            }
            assert!(!changed.validate(&OWNER, &env).is_hit());
        }
        // Older sealed records retain the pair as separate questions.
        let mut separate = build(11, 12).seal_body(OWNER, None).unwrap();
        assert_eq!(separate.reads().len(), 4);
        let (index, guard) = separate.fields().replay(OWNER, d(9), None).unwrap();
        separate.edit().reads[index].context = guard;
        assert!(Cert::decode(&separate.encode()).unwrap().validate(&OWNER, &env).is_hit());
        let mut conflict = build(11, 12);
        conflict.read(ReadKind::InlineCopy, inlinee(), retained_context(), Fact::Digest(d(13)));
        assert!(matches!(conflict.seal_body(OWNER, Some(d(9))), Err(CertError::Conflict)));
    }

    #[test]
    fn every_changed_input_invalidates_the_certificate() {
        let cert = baseline().seal(None).unwrap();
        let env = MapEnv::of(&cert, OWNER);
        assert_eq!(cert.validate(&OWNER, &env), Verdict::Hit);
        let changes: [(&str, ReadKind, Subject, Digest32, Fact); 9] = [
            ("inlined callee", ReadKind::InlineCopy, inlinee(), inline_context(), Fact::legacy(99)),
            ("nounwind callee now unwinds", ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(false)),
            ("nocapture callee now captures", ReadKind::Nocapture, fact_callee(), context_of(b"arg", &[&[0]]), Fact::of(b"nocap", &[&[0]])),
            ("associated const", ReadKind::AssocConst, assoc(), Digest32::ZERO, Fact::of(b"value", &[&8u32.to_le_bytes()])),
            ("projected type", ReadKind::Projection, projected(), Digest32::ZERO, Fact::of(b"ty", &[b"u64"])),
            ("enum niche", ReadKind::Layout, niche(), Digest32::ZERO, Fact::of(b"layout", &[b"tagged"])),
            ("newly eligible impl", ReadKind::TraitImpl, impls(), Digest32::ZERO, Fact::of(b"impl", &[b"impl Kind for A"])),
            ("folded data", ReadKind::FoldedLoad, folded(), range_context(16, 8), Fact::of(b"bytes", &[&43u64.to_le_bytes()])),
            ("own lowering", ReadKind::OwnLowering, Subject::Code(OWNER), Digest32::ZERO, Fact::legacy(13)),
        ];
        for (what, kind, subject, context, fact) in changes {
            let mut e = env.clone();
            e.set(kind, subject, context, fact);
            assert!(matches!(cert.validate(&OWNER, &e), Verdict::Miss(Miss::Changed { .. })), "{what}");
            // an environment that cannot answer that read misses too
            let mut e = env.clone();
            e.facts.remove(&(kind, subject, context));
            assert!(matches!(cert.validate(&OWNER, &e), Verdict::Miss(Miss::Unanswered { .. })), "{what} unanswered");
        }
        // the self read is the owner's: another symbol's environment does not prove it
        assert!(matches!(cert.validate(&d(0xee), &env), Verdict::Miss(Miss::Unanswered { .. })));
    }

    /// An app whose digest covers the whole graph needs no answer to a certificate sealed under it.
    #[test]
    fn an_attested_environment_stands_in_for_reads_it_does_not_answer() {
        let graph = baseline().seal(Some(d(50))).unwrap();
        let mut env = MapEnv { env: Some(d(50)), attests: true, ..MapEnv::default() };
        assert_eq!(graph.validate(&OWNER, &env), Verdict::Hit);
        env.attests = false;
        assert!(matches!(graph.validate(&OWNER, &env), Verdict::Miss(Miss::Unanswered { .. })));
        env.attests = true;
        env.set(ReadKind::OwnLowering, Subject::Code(OWNER), Digest32::ZERO, Fact::legacy(99));
        assert!(matches!(graph.validate(&OWNER, &env), Verdict::Miss(Miss::Changed { .. })), "an answer that differs still counts");
        env = MapEnv { env: Some(d(51)), attests: true, ..MapEnv::default() };
        assert_eq!(graph.validate(&OWNER, &env), Verdict::Miss(Miss::EnvChanged));
        // a certificate that lists its reads in full is proved by them alone
        let exact = baseline().seal(None).unwrap();
        env.env = Some(d(50));
        assert!(matches!(exact.validate(&OWNER, &env), Verdict::Miss(Miss::Unanswered { .. })));
    }

    #[test]
    fn a_pgo_build_is_a_new_certificate_in_the_same_family_elected_per_app() {
        let own = OwnInputProof::new([(OwnPart::Body, d(20)), (OwnPart::Resolution, d(21))]).unwrap();
        let abi = d(30);
        let family = fn_code_key(&OWNER, &own, &abi, LoweringMode::Normal).unwrap();
        let base = baseline().seal(None).unwrap();
        let prof = pgo().seal(None).unwrap();
        assert_ne!(base.digest(), prof.digest());
        assert_ne!(base.summary_digest(), prof.summary_digest());
        // (the family key is computed before lowering: neither build changes it)
        assert_eq!(fn_code_key(&OWNER, &own, &abi, LoweringMode::Normal).unwrap(), family);
        let verdict = |rank, gen| TierVerdict { rank, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: rank == TierRank::O3Baseline,
            capped: false, profile_present: gen != 0, profile_gen: gen };
        let entry = |cert: &Cert, v: TierVerdict, object: u8| FunctionEntry { fn_code_key: family, cert_digest: cert.digest(), object_id: d(object), verdict: v,
            locator: FrameLocator { pack_id: relax_pool_wire::FileId16([1; 16]), frame_id: 0, raw_offset: 0, raw_len: 1 }, cert_locator: None, dep_summary_digest: cert.summary_digest() };
        let candidates = [entry(&base, verdict(TierRank::O3Baseline, 0), 40), entry(&prof, verdict(TierRank::O3Pgo, 1), 41)];
        let certs = [base.clone(), prof.clone()];
        let mut cert_of = |c: &FunctionEntry| certs.iter().find(|x| x.digest() == c.cert_digest);
        // app A has the guarded target and the cross-crate callee: O3+PGO wins
        let app_a = MapEnv::of(&prof, OWNER);
        let won = elect(&family, LoweringMode::Normal, &OWNER, &candidates, &mut cert_of, &app_a).unwrap().unwrap();
        assert_eq!(won.verdict.rank, TierRank::O3Pgo);
        // app B lacks that target: the PGO certificate does not prove, its valid baseline still wins
        let mut app_b = MapEnv::of(&base, OWNER);
        app_b.set(ReadKind::InlineCopy, xcrate(), inline_context(), Fact::legacy(12));
        app_b.set(ReadKind::GuardedTarget, target(), Digest32::ZERO, Fact::Absent);
        let won = elect(&family, LoweringMode::Normal, &OWNER, &candidates, &mut cert_of, &app_b).unwrap().unwrap();
        assert_eq!(won.verdict.rank, TierRank::O3Baseline);
        assert_eq!(won.cert_digest, base.digest());
        // an app where even the baseline's inputs changed elects nothing
        let mut app_c = app_b.clone();
        app_c.set(ReadKind::AssocConst, assoc(), Digest32::ZERO, Fact::of(b"value", &[&9u32.to_le_bytes()]));
        assert!(elect(&family, LoweringMode::Normal, &OWNER, &candidates, &mut cert_of, &app_c).unwrap().is_none());
        // an entry whose summary is not its certificate's never proves
        let mut forged = candidates;
        forged[1].dep_summary_digest = base.summary_digest();
        let won = elect(&family, LoweringMode::Normal, &OWNER, &forged, &mut cert_of, &app_a).unwrap().unwrap();
        assert_eq!(won.verdict.rank, TierRank::O3Baseline);
    }

    #[test]
    fn unknown_blind_and_empty_certificates_fail_closed() {
        // nothing read and nothing to stand in: never a certificate
        assert_eq!(CertBuilder::new().seal(None).unwrap_err(), CertError::Empty);
        // an unknown read without an environment digest
        let mut b = baseline();
        b.unknown(ReadKind::InlineCopy);
        assert!(b.is_blind());
        assert_eq!(b.seal(None).unwrap_err(), CertError::Blind);
        let mut b = baseline();
        b.incomplete();
        assert_eq!(b.seal(None).unwrap_err(), CertError::Blind);
        // with one, it proves only in exactly that environment, and its listed reads still hold
        let mut b = baseline();
        b.unknown(ReadKind::Layout);
        let coarse = b.seal(Some(d(0x60))).unwrap();
        let mut env = MapEnv::of(&coarse, OWNER);
        assert_eq!(coarse.validate(&OWNER, &env), Verdict::Miss(Miss::EnvUnavailable));
        env.env = Some(d(0x61));
        assert_eq!(coarse.validate(&OWNER, &env), Verdict::Miss(Miss::EnvChanged));
        env.env = Some(d(0x60));
        assert_eq!(coarse.validate(&OWNER, &env), Verdict::Hit);
        env.set(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(false));
        assert!(matches!(coarse.validate(&OWNER, &env), Verdict::Miss(Miss::Changed { .. })));
        // a forged empty exact record is refused on decode and misses if built by hand
        let mut empty = CERT_SCHEMA.to_le_bytes().to_vec();
        empty.push(0);
        empty.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(Cert::decode(&empty).unwrap_err(), CertError::Empty);
        let forged = Cert::new(vec![], Coverage::Exact, None);
        assert_eq!(forged.validate(&OWNER, &MapEnv::default()), Verdict::Miss(Miss::Empty));
        // an environment that answers nothing misses, never hits
        let exact = baseline().seal(None).unwrap();
        assert!(matches!(exact.validate(&OWNER, &MapEnv::default()), Verdict::Miss(Miss::Unanswered { read: 0 })));
        // two facts for one read, and zero digests, are refused
        let mut b = baseline();
        b.read(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(false));
        assert_eq!(b.seal(None).unwrap_err(), CertError::Conflict);
        let mut b = CertBuilder::new();
        b.read(ReadKind::Source, Subject::Key(Digest32::ZERO), Digest32::ZERO, Fact::Absent);
        assert_eq!(b.seal(None).unwrap_err(), CertError::Zero);
        assert_eq!(baseline().seal(Some(Digest32::ZERO)).unwrap_err(), CertError::Zero);
        // the unknown dependency sentinel has no subject
        assert_eq!(Subject::of(DepTarget::Unknown), None);
        assert_eq!(Subject::of(DepTarget::SelfRef), Some(Subject::SelfRef));
    }

    #[test]
    fn election_invalidates_only_the_body_with_the_changed_epoch() {
        use crate::cache_epoch::{IrFeature, FEATURE_EPOCHS_COMMON, FEATURE_EPOCHS_X86_64, FEATURE_EPOCHS_AARCH64};
        for (arch, mut epochs) in [(TargetArch::X86_64, FEATURE_EPOCHS_X86_64), (TargetArch::Aarch64, FEATURE_EPOCHS_AARCH64)] {
            let masks = [IrFeature::IntArith.bit(), IrFeature::IntArith.bit() | IrFeature::Int128.bit()];
            let original = masks.map(|mask| {
                let mut cert = baseline().seal(None).unwrap();
                let stamp = cert.stamp(arch, mask).unwrap();
                assert_eq!(stamp.ir_feature_mask, mask | IrFeature::CoreAbi.bit());
                CertRecord::open(&cert.encode(), &cert.digest()).unwrap()
            });
            let env = MapEnv::of(&original[0], OWNER);
            // Synthesize the other producer's record from the documented epoch
            // stream, and check its admission with this producer's actual tables.
            for change in [None, Some(IrFeature::Int128), Some(IrFeature::CoreAbi)] {
                if let Some(feature) = change { epochs[feature as usize] += 1; }
                let mut other = original.clone();
                for cert in &mut other {
                    let (_, stamp) = cert.edit().features.as_mut().unwrap();
                    let mut stream = b"relax-body-epochs-v1\0".to_vec();
                    stream.extend_from_slice(&(arch as u16).to_le_bytes());
                    stream.extend_from_slice(&stamp.ir_feature_mask.to_le_bytes());
                    for (i, &local) in epochs.iter().enumerate() {
                        if stamp.ir_feature_mask & (1 << i) == 0 { continue; }
                        stream.extend_from_slice(&local.to_le_bytes());
                        stream.extend_from_slice(&FEATURE_EPOCHS_COMMON[i].to_le_bytes());
                    }
                    stamp.feature_epoch = super::super::pool_pack::digest(&stream);
                    stamp.core_abi = (u32::from(FEATURE_EPOCHS_COMMON[0]) << 16) | u32::from(epochs[0]);
                }
                let accepted = other.map(|c| {
                    let row = FunctionEntry { fn_code_key: d(30), cert_digest: c.digest(), object_id: d(40),
                        verdict: super::super::pool_pack::tests::verdict(TierRank::O3Baseline),
                        locator: FrameLocator { pack_id: relax_pool_wire::FileId16([1; 16]), frame_id: 0, raw_offset: 0, raw_len: 1 },
                        cert_locator: None, dep_summary_digest: c.summary_digest() };
                    elect(&d(30), LoweringMode::Normal, &OWNER, &[row], &mut |_| Some(&c), &env).unwrap().is_some()
                });
                assert_eq!(accepted, [change != Some(IrFeature::CoreAbi), change.is_none()]);
            }
        }
    }

    #[test]
    fn reverse_edges_cover_every_installed_dependency_and_distinguish_its_proof() {
        let mut reads = CertBuilder::new();
        for kind in [ReadKind::InlineCopy, ReadKind::KeptCall, ReadKind::Nounwind, ReadKind::Nocapture,
            ReadKind::GuardedTarget, ReadKind::CoarseFile, ReadKind::AddressTaken,
            ReadKind::VtableMaker, ReadKind::Layout, ReadKind::IpSummary, ReadKind::ConstReader] {
            reads.read(kind, Subject::Code(OWNER), d(42), Fact::Bool(true));
        }
        let cert = reads.seal(None).unwrap();
        let edges = cert.reload_deps(OWNER);
        assert!(edges.iter().map(|r| r.kind).eq(ReloadKind::ALL));
        assert_eq!(edges.iter().find(|r| r.kind == ReloadKind::VtableMaker).unwrap().subject, d(42));
        let mut changed = cert.clone();
        let read = changed.edit().reads.iter_mut().find(|r| r.kind == ReadKind::Nounwind).unwrap();
        read.fact = Fact::Bool(false);
        let after = changed.reload_deps(OWNER);
        for (old, new) in edges.iter().zip(after) {
            assert_eq!(old.proof != new.proof, old.kind == ReloadKind::Nounwind);
        }
    }

    #[test]
    fn compact_body_contexts_preserve_questions_and_reload_proofs() {
        let mut builder = CertBuilder::new();
        for &context in common_contexts() {
            builder.read(ReadKind::InlineCopy, inlinee(), context, Fact::Digest(d(2)));
        }
        builder.read(ReadKind::Layout, niche(), d(20), Fact::Bool(true));
        let mut cert = builder.seal(None).unwrap();
        cert.stamp(TargetArch::X86_64, 0).unwrap();
        let compact = cert.record();
        cert.edit().compact = false;
        let legacy = cert.record();
        assert_eq!(legacy.bytes.len(), compact.bytes.len() + 32 * common_contexts().len());
        assert_eq!(compact.summary_digest, legacy.summary_digest);
        assert_ne!(compact.cert_digest, legacy.cert_digest);
        for record in [compact, legacy] {
            let decoded = CertRecord::open(&record.bytes, &record.cert_digest).unwrap();
            assert_eq!(decoded.record(), record);
            assert_eq!(decoded.reads(), cert.reads());
            assert_eq!(decoded.reload_deps(OWNER), cert.reload_deps(OWNER));
        }
    }

    #[test]
    fn compact_reads_refuse_unknown_tags_and_redundant_encodings() {
        let read = CertRead { kind: ReadKind::InlineCopy, subject: inlinee(), context: Digest32::ZERO, fact: Fact::Bool(true) };
        let mut wire = read.encoded();
        assert_eq!(CertRead::get(&mut WireReader::new(&wire), false).unwrap(), read);
        assert!(CertRead::get(&mut WireReader::new(&wire), true).is_err());
        wire.clear();
        read.put_compact(&mut wire).unwrap();
        assert_eq!(CertRead::get(&mut WireReader::new(&wire), true).unwrap(), read);
        assert!(CertRead::get(&mut WireReader::new(&wire), false).is_err());
        wire[0] |= 7 << 5;
        assert!(CertRead::get(&mut WireReader::new(&wire), true).is_err());
    }

    #[test]
    fn wire_hash_keeps_partial_blocks_across_small_and_large_writes() {
        let bytes = std::array::from_fn::<_, 2051, _>(|i| (i * 13 + i / 256) as u8);
        for size in [1, 55, 63, 64, 65, 255, 256, 257, 1024] {
            let mut hash = WireHash::new(&bytes[..1]);
            for chunk in bytes[1..].chunks(size) { hash.put(chunk).unwrap(); }
            assert_eq!(hash.finish(), sha(&[&bytes]));
        }
    }

    #[test]
    fn packed_read_order_breaks_prefix_ties_and_rejects_conflicting_facts() {
        let mut late = d(1);
        late.0[31] += 1;
        let mut reads = CertBuilder::new();
        for sym in [late, d(1)] {
            for context in [d(3), d(2)] {
                reads.read(ReadKind::Layout, Subject::Code(sym), context, Fact::Bool(true));
            }
        }
        let cert = reads.seal(None).unwrap();
        assert_eq!(cert.reads().len(), 4);
        assert!(cert.reads().windows(2).all(|pair| pair[0].question() < pair[1].question()));
        let mut conflict = CertBuilder::new();
        conflict.reads.extend_from_slice(cert.reads());
        conflict.read(ReadKind::Layout, Subject::Code(d(1)), d(2), Fact::Bool(false));
        assert_eq!(conflict.seal(None).unwrap_err(), CertError::Conflict);
    }

    #[test]
    fn streamed_digests_follow_wire_order_and_stamp_changes() {
        let subjects = [Subject::Code(d(1)), Subject::InlineOnly(d(2)), Subject::Symbolic(d(3)), Subject::SelfRef, Subject::Key(d(5))];
        for env in [None, Some(d(6))] {
            let mut builder = CertBuilder::new();
            for subject in subjects.into_iter().rev() {
                builder.read(ReadKind::Layout, subject, d(7), Fact::Bool(true));
            }
            let mut cert = builder.seal(env).unwrap();
            let mut summary = SUMMARY_DOMAIN.to_vec();
            summary.push(env.is_some() as u8);
            for tag in 1..=5 {
                summary.extend_from_slice(&[ReadKind::Layout as u8, tag]);
                if tag != 4 { summary.extend_from_slice(&d(tag).0); }
                summary.extend_from_slice(&d(7).0);
            }
            let expected = Digest32(makepad_core_util::sha256::sha256(&summary));
            assert_eq!(cert.summary_digest(), expected);
            let unstamped = cert.digest();
            cert.stamp(TargetArch::X86_64, 0).unwrap();
            assert_ne!(cert.digest(), unstamped);
            let rec = cert.record();
            assert_eq!(rec.cert_digest, sha(&[CERT_DOMAIN, &rec.bytes]));
            assert_eq!(rec.summary_digest, expected);

            let peak = crate::memstat::peak_start();
            let opened = CertRecord::open(&rec.bytes, &rec.cert_digest).unwrap();
            assert_eq!(opened.digest(), rec.cert_digest);
            assert_eq!(opened.summary_digest(), expected);
            // With allocator accounting on, only the returned reads need heap space.
            if crate::memstat::enabled() {
                assert_eq!(crate::memstat::peak_end(peak), std::mem::size_of_val(opened.reads()) as i64);
            }
            assert_eq!(opened, cert);
        }
    }

    #[test]
    fn records_round_trip_canonically_and_refuse_every_corruption() {
        let mut b = pgo();
        // order and repetition do not matter to the sealed set
        b.read(ReadKind::Nounwind, fact_callee(), Digest32::ZERO, Fact::Bool(true));
        let cert = b.seal(None).unwrap();
        let mut rev = CertBuilder::new();
        for r in cert.reads().iter().rev() { rev.read(r.kind, r.subject, r.context, r.fact); }
        assert_eq!(rev.seal(None).unwrap(), cert);
        let rec = cert.record();
        assert_eq!(CertRecord::open(&rec.bytes, &rec.cert_digest).unwrap(), cert);
        assert_eq!(Cert::decode(&rec.bytes).unwrap().encode(), rec.bytes);
        assert_eq!(CertRecord::open(&rec.bytes, &d(1)).unwrap_err(), CertError::Digest);
        let coarse = { let mut b = baseline(); b.incomplete(); b.seal(Some(d(9))).unwrap() };
        assert_eq!(Cert::decode(&coarse.encode()).unwrap(), coarse);
        assert_ne!(coarse.digest(), baseline().seal(None).unwrap().digest());
        // every truncation, a trailing byte, and every single-byte change: refused, or a different
        // certificate (a different digest)
        for n in 0..rec.bytes.len() { assert!(Cert::decode(&rec.bytes[..n]).is_err(), "prefix {n}"); }
        let mut long = rec.bytes.clone();
        long.push(0);
        assert!(Cert::decode(&long).is_err());
        for i in 0..rec.bytes.len() {
            let mut x = rec.bytes.clone();
            x[i] ^= 0x01;
            assert!(CertRecord::open(&x, &rec.cert_digest).is_err(), "byte {i}");
            if let Ok(c) = Cert::decode(&x) { assert_ne!(c.digest(), rec.cert_digest, "byte {i}"); }
        }
        // swapped reads are out of order
        let one = cert.reads()[0].encoded();
        let two = cert.reads()[1].encoded();
        let mut x = rec.bytes.clone();
        x[7..7 + one.len() + two.len()].copy_from_slice(&[two.clone(), one.clone()].concat());
        assert!(Cert::decode(&x).is_err());
        // Every assigned tag round-trips. All unassigned bytes are refused.
        for k in ReadKind::ALL { assert_eq!(ReadKind::from_u8(k as u8).unwrap(), k); }
        for tag in 0..=u8::MAX {
            assert_eq!(ReadKind::from_u8(tag).is_ok(), (1..=28).contains(&tag) && !(21..=22).contains(&tag));
        }
    }

    #[test]
    fn an_own_proof_hashes_its_parts_in_one_run_of_bytes() {
        for n in [1, 2, 9] {
            let parts = (1..=n).flat_map(|i| [(OwnPart::Body, Digest32([i; 32])), (OwnPart::Layout, Digest32([0x80 + i; 32]))]);
            let proof = OwnInputProof::new(parts).unwrap();
            let mut bytes = OWN_DOMAIN.to_vec();
            bytes.extend_from_slice(&(proof.parts().len() as u32).to_le_bytes());
            for (k, d) in proof.parts() {
                bytes.push(*k as u8);
                bytes.extend_from_slice(&d.0);
            }
            assert_eq!(proof.digest(), Digest32(makepad_core_util::sha256::sha256(&bytes)));
        }
    }

    #[test]
    fn family_keys_split_symbol_own_inputs_abi_and_mode() {
        let own = OwnInputProof::new([(OwnPart::Body, d(1)), (OwnPart::Layout, d(2))]).unwrap();
        let key = fn_code_key(&OWNER, &own, &d(3), LoweringMode::Normal).unwrap();
        let other_own = OwnInputProof::new([(OwnPart::Body, d(9)), (OwnPart::Layout, d(2))]).unwrap();
        let all = [key, fn_code_key(&d(4), &own, &d(3), LoweringMode::Normal).unwrap(), fn_code_key(&OWNER, &other_own, &d(3), LoweringMode::Normal).unwrap(),
            fn_code_key(&OWNER, &own, &d(5), LoweringMode::Normal).unwrap(), fn_code_key(&OWNER, &own, &d(3), LoweringMode::Ctfe).unwrap(),
            fn_code_key(&OWNER, &own, &d(3), LoweringMode::Plain).unwrap()];
        let mut u = all.to_vec();
        u.sort();
        u.dedup();
        assert_eq!(u.len(), all.len());
        // parts are a set; a proof without its source, or with an unknown part, is none
        assert_eq!(OwnInputProof::new([(OwnPart::Layout, d(2)), (OwnPart::Body, d(1)), (OwnPart::Body, d(1))]).unwrap(), own);
        assert_eq!(OwnInputProof::new([(OwnPart::Layout, d(2))]).unwrap_err(), CertError::Empty);
        assert_eq!(OwnInputProof::new([(OwnPart::Body, Digest32::ZERO)]).unwrap_err(), CertError::Zero);
        assert_eq!(fn_code_key(&Digest32::ZERO, &own, &d(3), LoweringMode::Normal).unwrap_err(), CertError::Zero);
    }

    #[test]
    fn ctfe_never_substitutes_and_a_borrowed_twin_never_records_as_its_base() {
        let mut arena = SymArena::new();
        let all = every_kind(&mut arena);
        let base = all[0];
        let ctfe = *all.iter().find(|r| arena.mode(**r) == LoweringMode::Ctfe).unwrap();
        let base_v = |rank, mode| TierVerdict { rank, mode, verified: true, provisional: false, counting_eligible: false, capped: false, profile_present: false, profile_gen: 0 };
        assert!(admit(LoweringMode::Ctfe, &base_v(TierRank::InternalBase, LoweringMode::Ctfe)).is_ok());
        for bad in [(LoweringMode::Ctfe, base_v(TierRank::O3Baseline, LoweringMode::Normal)), (LoweringMode::Ctfe, base_v(TierRank::InternalBase, LoweringMode::Normal)),
            (LoweringMode::Normal, base_v(TierRank::InternalBase, LoweringMode::Ctfe)), (LoweringMode::Ctfe, base_v(TierRank::O1, LoweringMode::Ctfe))] {
            assert!(admit(bad.0, &bad.1).is_err(), "{bad:?}");
        }
        // a Ctfe object offered to a normal binding is never elected, even under a matching key
        let own = OwnInputProof::new([(OwnPart::Body, d(1))]).unwrap();
        let family = fn_code_key(&arena.sym(base), &own, &d(3), LoweringMode::Normal).unwrap();
        assert_ne!(family, fn_code_key(&arena.sym(ctfe), &own, &d(3), LoweringMode::Ctfe).unwrap());
        let cert = baseline().seal(None).unwrap();
        let entry = FunctionEntry { fn_code_key: family, cert_digest: cert.digest(), object_id: d(8), verdict: base_v(TierRank::InternalBase, LoweringMode::Ctfe),
            locator: FrameLocator { pack_id: relax_pool_wire::FileId16([1; 16]), frame_id: 0, raw_offset: 0, raw_len: 1 }, cert_locator: None, dep_summary_digest: cert.summary_digest() };
        let env = MapEnv::of(&cert, arena.sym(base));
        let pool = [entry];
        let mut cert_of = |_: &FunctionEntry| Some(&cert);
        assert!(elect(&family, LoweringMode::Normal, &arena.sym(base), &pool, &mut cert_of, &env).unwrap().is_none());
        // a base running its borrowed Plain twin records as the twin, in the twin's family
        let k = crate_a();
        let f = arena.intern(k, Node::Instance { def: def("app::borrow"), args: vec![] }).unwrap();
        let twin = arena.intern(k, Node::Plain { base: f }).unwrap();
        let borrow = TwinBorrow::new(&arena, f, twin).unwrap();
        let (owner, fam) = record_family(&arena, f, Some(&borrow), &own, &d(3)).unwrap();
        assert_eq!(owner, twin);
        assert_eq!(fam, fn_code_key(&arena.sym(twin), &own, &d(3), LoweringMode::Plain).unwrap());
        assert_ne!(fam, record_family(&arena, f, None, &own, &d(3)).unwrap().1);
        // a borrow of another slot, and a symbol without code, record nothing
        assert_eq!(record_family(&arena, base, Some(&borrow), &own, &d(3)).unwrap_err(), CertError::Mode);
        let alias = *all.iter().find(|r| matches!(arena.node(**r), Node::Alias { .. })).unwrap();
        assert_eq!(record_family(&arena, alias, None, &own, &d(3)).unwrap_err(), CertError::NoCode);
    }

    #[test]
    fn gate_contexts_capture_copies_self_and_unknown() {
        use crate::gate::{CodeDigest, Dg};
        use crate::jit::Callee;
        let digest = |ctx: Vec<(Callee, Dg)>| CodeDigest { own: Dg::Resolved(5), ctx: ctx.into() };
        let resolve = |g: &Dg| match g { Dg::Resolved(x) => Some(*x), _ => None };
        let name = |c: Callee| c.as_slot().map(|s| Subject::InlineOnly(d(s as u8)));
        let full = digest(vec![(Callee::from_slot(3), Dg::Resolved(7)), (Callee::CTX_SELF, Dg::Resolved(8)), (Callee::from_slot(3), Dg::Resolved(7))]);
        let mut b = CertBuilder::new();
        crate::gate::cert_reads(&full, &mut { resolve }, &mut { name }, &mut b);
        assert!(!b.is_blind());
        let cert = b.seal(None).unwrap();
        assert_eq!(cert.reads().len(), 3, "own lowering, one copy (deduplicated), the self copy");
        assert!(cert.reads().iter().any(|r| r.kind == ReadKind::InlineCopy && r.subject == Subject::SelfRef));
        assert!(cert.reads().iter().any(|r| r.subject == Subject::InlineOnly(d(3)) && r.context == inline_context() && r.fact == Fact::legacy(7)));
        // a callee that cannot be named, a digest that does not resolve: blind
        for ctx in [vec![(Callee::NO_SLOT, Dg::Resolved(7))], vec![(Callee::from_slot(4), Dg::Unknown)]] {
            let mut b = CertBuilder::new();
            crate::gate::cert_reads(&digest(ctx), &mut { resolve }, &mut { name }, &mut b);
            assert!(b.is_blind());
            assert_eq!(b.seal(None).unwrap_err(), CertError::Blind);
        }
        let mut b = CertBuilder::new();
        crate::gate::cert_reads(&CodeDigest { own: Dg::Unknown, ctx: Box::new([]) }, &mut { resolve }, &mut { name }, &mut b);
        assert_eq!(b.unknown_kinds(), &[ReadKind::OwnLowering]);
    }

    #[test]
    fn fact_and_guard_captures_name_callees_canonically() {
        use relax_backend::rir::{Access, Callee, Cls, Func, IpSummary};
        let name = |c: &Callee| match c { Callee::Fn(s) if *s < 100 => Some(Subject::Code(d(*s as u8))), _ => None };
        let summary = IpSummary { flags: relax_backend::rir::IP_VALID, ret_bytes: 0, _pad: 0, nocapture_mask: 1, ret_lo: 0, ret_hi: u64::MAX };
        let capture = |nounwind: bool, extent: Option<Access>, s: IpSummary| {
            let mut b = CertBuilder::new();
            capture_facts(&[(1, nounwind)], &[(Callee::Fn(2), 0, true, extent)], &[(3, s)], &mut { name }, &mut b);
            b
        };
        let base = capture(true, None, summary).seal(None).unwrap();
        assert_eq!(base.reads().iter().map(|r| r.kind).collect::<Vec<_>>(), vec![ReadKind::Nounwind, ReadKind::Nocapture, ReadKind::IpSummary]);
        assert!(base.reads().iter().all(|r| r.proof_input().is_none()));
        let mut copied = CertBuilder::new();
        capture_facts(&[(1, true)], &[(Callee::Fn(2), 0, true, None)], &[(3, summary)], &mut |c| {
            let Subject::Code(sym) = name(c)? else { return None };
            Some(Subject::InlineOnly(sym))
        }, &mut copied);
        let copied = copied.seal(None).unwrap();
        assert!(copied.reads().iter().filter_map(CertRead::proof_input).eq([d(1), d(2), d(3)]));
        assert!(copied.reload_deps(OWNER).iter().map(|r| r.subject).eq([d(1), d(2), d(3)]));
        for other in [capture(false, None, summary), capture(true, Some(Access { read: (0, 8), write: (0, 0) }), summary),
            capture(true, None, IpSummary { nocapture_mask: 3, ..summary })] {
            assert_ne!(other.seal(None).unwrap().digest(), base.digest());
        }
        // a callee the namer cannot name (a host routine here) is an unknown read
        let mut b = CertBuilder::new();
        capture_facts(&[(500, true)], &[], &[], &mut { name }, &mut b);
        assert!(b.is_blind());
        // guards: each target once, by symbol, with its signature; a target without a body is unknown
        let callee = |cls: Cls| {
            let mut f = Func::new("target".into(), 0);
            let p = f.vreg(cls);
            f.params.push(p.into());
            f
        };
        let (int, float) = (callee(Cls::I), callee(Cls::F64));
        let body = |s: u32| match s { 5 => Some(&int), 6 => Some(&float), _ => None };
        let mut sym_of = |s: u32| Some(d(s as u8));
        let mut b = CertBuilder::new();
        capture_guards(&[5, 6, 5], &body, &mut sym_of, &mut b);
        let guards = b.seal(None).unwrap();
        assert_eq!(guards.reads().len(), 2);
        assert!(guards.reads().iter().all(|r| r.proof_input().is_none()));
        let facts: Vec<Fact> = guards.reads().iter().map(|r| r.fact).collect();
        assert_ne!(facts[0], facts[1], "signatures differ");
        let mut b = CertBuilder::new();
        capture_guards(&[7], &body, &mut sym_of, &mut b);
        assert_eq!(b.unknown_kinds(), &[ReadKind::GuardedTarget]);
    }

    #[test]
    fn resolution_reads_keep_absence_and_fall_back_coarsely() {
        let mut b = CertBuilder::new();
        name_read(&mut b, 7, 0x1234, None);
        name_read(&mut b, 7, 0x5678, Some(9));
        def_read(&mut b, Some(&b"def"[..]), Some(11), 7, Some(12));
        def_read(&mut b, Some(&b"sysroot def"[..]), None, 8, Some(13));
        let cert = b.seal(None).unwrap();
        assert!(cert.reads().iter().any(|r| r.kind == ReadKind::NameLookup && r.fact == Fact::Absent), "a negative answer is a read");
        assert!(cert.reads().iter().any(|r| r.kind == ReadKind::CoarseInterface && r.fact == Fact::legacy(13)));
        // a later item of the absent name changes the answer: a miss
        let mut env = MapEnv::of(&cert, OWNER);
        let absent = cert.reads().iter().find(|r| r.fact == Fact::Absent).unwrap();
        env.set(absent.kind, absent.subject, absent.context, Fact::legacy(1));
        assert!(matches!(cert.validate(&OWNER, &env), Verdict::Miss(Miss::Changed { .. })));
        // a definition without a portable identity, or with neither closure nor interface, is unknown
        for (bytes, closure, iface) in [(None, Some(1), Some(2)), (Some(&b"d"[..]), None, None)] {
            let mut b = CertBuilder::new();
            def_read(&mut b, bytes, closure, 7, iface);
            assert!(b.is_blind());
        }
    }

    #[test]
    fn own_source_parts_follow_body_and_interface_not_trivia() {
        let parts = |src: &str| {
            let session = std::sync::Arc::new(crate::Session::default());
            let pf = crate::parser::parse_owned(&session, src.as_bytes().to_vec(), 2021).unwrap();
            let dg = super::super::items::file_digest(&pf);
            super::super::items::own_input_parts(&pf, &dg, pf.ast.root_items[0]).unwrap()
        };
        let old = parts("fn f() -> u32 { 1 + 2 }\nstruct S;");
        assert_eq!(old.len(), 2);
        assert_eq!(old, parts("fn f() -> u32 {\n    1 + /* x */ 2\n}\n// c\nstruct S;"));
        let body = parts("fn f() -> u32 { 1 + 3 }\nstruct S;");
        assert_ne!(body[0], old[0]);
        assert_eq!(body[1], old[1]);
        let iface = parts("fn f() -> u32 { 1 + 2 }\nstruct S(u8);");
        assert_eq!(iface[0], old[0]);
        assert_ne!(iface[1], old[1]);
        let proof = |p: Vec<(OwnPart, u128)>| OwnInputProof::new(p.into_iter().map(|(k, x)| (k, widen(x)))).unwrap();
        assert_ne!(proof(old.clone()).digest(), proof(body).digest());
        assert_eq!(proof(old.clone()).digest(), proof(old).digest());
    }

    #[test]
    fn const_certificates_carry_bodies_entries_and_incompleteness() {
        use crate::jit::{ConstCert, FnKey};
        let key = FnKey::Inst(crate::program::DefId(1), vec![]);
        let mut body_of = |k: &FnKey| match k { FnKey::Inst(def_id, _) if def_id.0 == 1 => Some((d(1), Fact::legacy(77))), _ => None };
        let cert = ConstCert {
            keys: [key.clone()].into_iter().collect(),
            items: [(b"STATIC".to_vec(), 5)].into_iter().collect(),
            idents: Default::default(),
            complete: true,
        };
        let mut b = CertBuilder::new();
        capture_const_cert(&cert, d(9), &mut body_of, &mut b);
        let sealed = b.seal(None).unwrap();
        assert_eq!(sealed.reads().len(), 3);
        // a changed value or body read misses; an incomplete evaluation is blind
        let mut env = MapEnv::of(&sealed, OWNER);
        env.set(ReadKind::ConstValue, Subject::Code(OWNER), Digest32::ZERO, Fact::Digest(d(10)));
        assert!(matches!(sealed.validate(&OWNER, &env), Verdict::Miss(Miss::Changed { .. })));
        let mut b = CertBuilder::new();
        capture_const_cert(&ConstCert { complete: false, ..cert.clone() }, d(9), &mut body_of, &mut b);
        assert!(b.is_blind());
        let mut b = CertBuilder::new();
        capture_const_cert(&ConstCert { keys: [FnKey::Inst(crate::program::DefId(2), vec![])].into_iter().collect(), ..cert }, d(9), &mut body_of, &mut b);
        assert_eq!(b.unknown_kinds(), &[ReadKind::ConstReader]);
    }
}
