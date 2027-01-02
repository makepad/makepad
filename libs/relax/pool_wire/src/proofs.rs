//! Compact certificates: the FastProofs stream of a schema-4 image ([`crate::image`]) and the
//! [`ProofColumn`] of a desktop page. Each one expands to exactly one canonical certificate, so
//! a reader checks it against the slot's `cert_digest` as `SHA-256(CERT_DOMAIN || expanded)`.
//!
//! ```text
//! stream   shared_count: u32 | shared ends: shared_count x u32 | shared reads | certificates
//! cert     schema: u16 (1, 2 or 4) | stamp: u16 (schemas 2 and 4) | scope: varint | coverage
//!          | n: varint | n reads
//! read     0xFF, index: varint            a shared read
//!          code | subject | context? | fact
//! code     kind | tag << 5: tag 0: a literal context follows the subject; 1..=5: a common
//!          context; 7: OwnLowering's replay guard, derived (6 is invalid)
//! subject  tag (1..=5) and its digest as in the canonical form, or tag | 0x80 and a u32 slot
//!          whose FastColdDigests symbol is the digest (not for SelfRef, tag 4)
//! fact     as in the canonical form
//! ```
//!
//! A stamp is an index into FastLaunch's feature stamps. Shared reads carry no derived context.
//! The replay guard is `key_of("relax-body-inputs-v1", owner, sealed inputs, reads)` over the
//! full wire form of every read with the lowering read's context zeroed, the commitment the
//! compiler gives an exact body certificate with exactly one OwnLowering read of SelfRef and a
//! digest fact; `owner` is the slot's symbol and the inputs those of the certificate's scope.
//! Expanded schema-4 reads use the common context tags; schemas 1 and 2 have full reads.
//!
//! Scope 0 is the image's own `sealed_inputs`. Scope n is row n - 1 of FastLaunch's certificate
//! scopes: the inputs of the crates the body can observe, which other apps can share. Such a
//! certificate expands behind its projection (schema 3), which binds the owner, scope and
//! certificate to this app. The certificate's digest never covers the projection.

use crate::fast::FastRows;
use crate::frame::Sha256;
use crate::index::{require, Identity};
use crate::record::{BodyFeatureStamp, TargetArch};
use crate::{Digest32, WireError, WireReader, WireWriter};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

/// A leading code byte naming a shared read.
pub const SHARED: u8 = 0xFF;
/// The OwnLowering read kind.
pub const OWN_LOWERING: u8 = 26;
const GUARD: u8 = 7;
const SLOT: u8 = 0x80;
const SELF_REF: u8 = 4;
const CERT: u16 = 1;
const BODY: u16 = 2;
/// The app-local prefix of a certificate proved against a crate scope.
pub const PROJECTED: u16 = 3;
const COMPACT_BODY: u16 = 4;

/// SHA-256 of `domain`, a zero byte, and each part behind its u64 length.
pub fn key_of(domain: &[u8], parts: &[&[u8]], sha: &dyn Sha256) -> Digest32 {
    let mut bytes = Vec::with_capacity(domain.len() + 1 + parts.iter().map(|p| 8 + p.len()).sum::<usize>());
    bytes.extend_from_slice(domain);
    bytes.push(0);
    for p in parts {
        bytes.extend_from_slice(&(p.len() as u64).to_le_bytes());
        bytes.extend_from_slice(p);
    }
    sha.sha256(&bytes)
}

/// The prefix of a projected certificate: schema, scope and seal.
pub const PROJECTION_LEN: usize = 2 + 2 * Digest32::LEN;

/// What binds the certificate `cert` of `owner`, proved in `scope`, to the app whose measured
/// inputs are `app`.
pub fn projection_seal(app: &Digest32, owner: &Digest32, scope: &Digest32, cert: &Digest32, sha: &dyn Sha256) -> Digest32 {
    key_of(b"relax-app-certificate-v1", &[&app.0, &owner.0, &scope.0, &cert.0], sha)
}

/// The scope and seal of a projected certificate, and the certificate itself.
pub fn split_projection(bytes: &[u8]) -> Result<(Option<(Digest32, Digest32)>, &[u8]), WireError> {
    let mut r = WireReader::new(bytes);
    if r.u16()? != PROJECTED { return Ok((None, bytes)); }
    let (scope, seal) = (Digest32(r.array()?), Digest32(r.array()?));
    require(!scope.is_zero() && !seal.is_zero(), "certificate projection")?;
    Ok((Some((scope, seal)), &bytes[PROJECTION_LEN..]))
}

/// The contexts the code tags 1..=5 stand for.
pub fn common_contexts(sha: &dyn Sha256) -> [Digest32; 5] {
    [Digest32::ZERO, key_of(b"relax-inline-ctx-v1", &[&[0]], sha), key_of(b"relax-inline-ctx-v1", &[&[1]], sha),
        key_of(b"relax-retained-input-v1", &[], sha), key_of(b"relax-summary-source-v1", &[], sha)]
}

pub(crate) fn varint(r: &mut WireReader<'_>) -> Result<u32, WireError> {
    let mut v = 0u64;
    for i in 0..5 {
        let b = r.u8()?;
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            require((i == 0 || b != 0) && v <= u64::from(u32::MAX), "varint")?;
            return Ok(v as u32);
        }
    }
    Err(WireError::Invalid { field: "varint" })
}

pub(crate) fn put_varint(mut v: u32, w: &mut impl WireWriter) -> Result<(), WireError> {
    while v >= 0x80 {
        w.put_u8(v as u8 | 0x80)?;
        v >>= 7;
    }
    w.put_u8(v as u8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subject {
    /// Tags 1, 2, 3 and 5.
    Digest(u8, Digest32),
    SelfRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fact {
    Absent,
    Digest(Digest32),
    Bool(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Read {
    kind: u8,
    subject: Subject,
    /// None: the replay guard.
    context: Option<Digest32>,
    fact: Fact,
}

impl Subject {
    fn get(r: &mut WireReader<'_>, slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>) -> Result<Self, WireError> {
        let tag = r.u8()?;
        let base = tag & !SLOT;
        if !(1..=5).contains(&base) { return Err(WireError::UnknownTag { field: "read subject", tag: tag.into() }); }
        if base == SELF_REF {
            require(tag == SELF_REF, "slot subject")?;
            return Ok(Subject::SelfRef);
        }
        let digest = if tag & SLOT != 0 { slot_sym(r.u32()?)? } else { Digest32(r.array()?) };
        require(!digest.is_zero(), "read subject")?;
        Ok(Subject::Digest(base, digest))
    }

    fn put_full(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Subject::Digest(tag, d) => {
                w.put_u8(*tag)?;
                w.put(&d.0)
            }
            Subject::SelfRef => w.put_u8(SELF_REF),
        }
    }

    fn put_compact(&self, w: &mut impl WireWriter, slot_of: &dyn Fn(&Digest32) -> Option<u32>) -> Result<(), WireError> {
        match self {
            Subject::Digest(tag, d) => match slot_of(d) {
                Some(slot) => {
                    w.put_u8(tag | SLOT)?;
                    w.put_u32(slot)
                }
                None => self.put_full(w),
            },
            Subject::SelfRef => w.put_u8(SELF_REF),
        }
    }
}

impl Fact {
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => Fact::Absent,
            1 => {
                let d = Digest32(r.array()?);
                require(!d.is_zero(), "read fact")?;
                Fact::Digest(d)
            }
            2 => match r.u8()? {
                b @ (0 | 1) => Fact::Bool(b),
                tag => return Err(WireError::UnknownTag { field: "fact bool", tag: tag.into() }),
            },
            tag => return Err(WireError::UnknownTag { field: "fact", tag: tag.into() }),
        })
    }

    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Fact::Absent => w.put_u8(0),
            Fact::Digest(d) => {
                w.put_u8(1)?;
                w.put(&d.0)
            }
            Fact::Bool(b) => w.put(&[2, *b]),
        }
    }
}

impl Read {
    /// The full wire form, the context resolved.
    fn put_full(&self, context: &Digest32, w: &mut impl WireWriter) -> Result<(), WireError> {
        w.put_u8(self.kind)?;
        self.subject.put_full(w)?;
        w.put(&context.0)?;
        self.fact.put(w)
    }

    /// The longest full wire form.
    const MAX_LEN: usize = 1 + 3 * Digest32::LEN + 2;

    /// The canonical compact (schema 4) form, the context resolved.
    fn put_canonical_compact(&self, context: &Digest32, common: &[Digest32; 5], w: &mut impl WireWriter) -> Result<(), WireError> {
        let tag = common.iter().position(|c| c == context).map_or(0, |n| n as u8 + 1);
        w.put_u8(self.kind | tag << 5)?;
        self.subject.put_full(w)?;
        if tag == 0 { w.put(&context.0)?; }
        self.fact.put(w)
    }

    /// The image's compact form.
    fn put_image(&self, common: &[Digest32; 5], slot_of: &dyn Fn(&Digest32) -> Option<u32>, w: &mut impl WireWriter) -> Result<(), WireError> {
        let tag = match self.context {
            None => GUARD,
            Some(c) => common.iter().position(|x| *x == c).map_or(0, |n| n as u8 + 1),
        };
        w.put_u8(self.kind | tag << 5)?;
        self.subject.put_compact(w, slot_of)?;
        if let (0, Some(c)) = (tag, self.context) { w.put(&c.0)?; }
        self.fact.put(w)
    }

    fn get_image(r: &mut WireReader<'_>, common: &[Digest32; 5], slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>)
        -> Result<Self, WireError> {
        let code = r.u8()?;
        let kind = code & 31;
        require((1..=30).contains(&kind), "read kind")?;
        let subject = Subject::get(r, slot_sym)?;
        let context = match code >> 5 {
            0 => {
                let c = Digest32(r.array()?);
                require(!common.contains(&c), "long read context")?;
                Some(c)
            }
            GUARD => {
                require(kind == OWN_LOWERING, "replay guard read")?;
                None
            }
            6 => return Err(WireError::UnknownTag { field: "read context", tag: 6 }),
            n => Some(common[n as usize - 1]),
        };
        Ok(Self { kind, subject, context, fact: Fact::get(r)? })
    }

    fn get_canonical(r: &mut WireReader<'_>, compact: bool, common: &[Digest32; 5]) -> Result<Self, WireError> {
        let code = r.u8()?;
        let kind = if compact { code & 31 } else { code };
        require((1..=30).contains(&kind), "read kind")?;
        let subject = Subject::get(r, &mut |_| Err(WireError::Invalid { field: "slot subject" }))?;
        let context = match if compact { code >> 5 } else { 0 } {
            0 => {
                let c = Digest32(r.array()?);
                require(!compact || !common.contains(&c), "long read context")?;
                c
            }
            n => *common.get(n as usize - 1).ok_or(WireError::UnknownTag { field: "read context", tag: n.into() })?,
        };
        Ok(Self { kind, subject, context: Some(context), fact: Fact::get(r)? })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage {
    Exact,
    GraphEnv(Digest32),
}

impl Coverage {
    fn get(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(Coverage::Exact),
            1 => {
                let e = Digest32(r.array()?);
                require(!e.is_zero(), "graph environment")?;
                Ok(Coverage::GraphEnv(e))
            }
            tag => Err(WireError::UnknownTag { field: "coverage", tag: tag.into() }),
        }
    }

    fn put(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        match self {
            Coverage::Exact => w.put_u8(0),
            Coverage::GraphEnv(e) => {
                w.put_u8(1)?;
                w.put(&e.0)
            }
        }
    }
}

/// The replay commitment of a certificate as its reads come by: inputs, exact coverage and
/// exactly one OwnLowering read, of SelfRef with a digest fact.
struct Replay {
    message: Vec<u8>,
    /// The commitment's read, by index, and whether it is still the only one.
    own: Option<usize>,
    count: usize,
    valid: bool,
}

impl Replay {
    const HEAD: usize = 20 + 1 + 2 * (8 + Digest32::LEN) + 8;

    fn new(coverage: Coverage, owner: &Digest32, inputs: &Digest32, reads: usize) -> Result<Self, WireError> {
        let valid = !inputs.is_zero() && coverage == Coverage::Exact;
        let mut message = Vec::new();
        let need = Self::HEAD + if valid { reads.saturating_mul(Read::MAX_LEN) } else { 0 };
        message.try_reserve_exact(need).map_err(|_| WireError::NoRoom { at: 0, need })?;
        message.extend_from_slice(b"relax-body-inputs-v1\0");
        for part in [owner, inputs] {
            message.extend_from_slice(&32u64.to_le_bytes());
            message.extend_from_slice(&part.0);
        }
        message.extend_from_slice(&[0; 8]);
        Ok(Self { message, own: None, count: 0, valid })
    }

    /// The commitment covers the read that holds it with a zero context.
    fn read(&mut self, r: &Read) -> Result<(), WireError> {
        let at = self.count;
        self.count += 1;
        if !self.valid { return Ok(()); }
        let context = if r.kind == OWN_LOWERING {
            self.valid = self.own.replace(at).is_none() && r.subject == Subject::SelfRef && matches!(r.fact, Fact::Digest(_));
            Digest32::ZERO
        } else { r.context.ok_or(WireError::Invalid { field: "replay guard read" })? };
        r.put_full(&context, &mut self.message)
    }

    /// The commitment's read and value, None when the certificate has none.
    fn finish(mut self, sha: &dyn Sha256) -> Option<(usize, Digest32)> {
        let own = self.own.filter(|_| self.valid)?;
        let len = (self.message.len() - Self::HEAD) as u64;
        self.message[Self::HEAD - 8..Self::HEAD].copy_from_slice(&len.to_le_bytes());
        Some((own, sha.sha256(&self.message)))
    }
}

/// The replay guard of `reads` ([`Replay`]).
fn replay(reads: &[Read], coverage: Coverage, owner: &Digest32, inputs: &Digest32, sha: &dyn Sha256) -> Result<Option<(usize, Digest32)>, WireError> {
    let mut guard = Replay::new(coverage, owner, inputs, reads.len())?;
    for r in reads { guard.read(r)?; }
    Ok(guard.finish(sha))
}

/// What expanding a certificate needs from its image.
#[derive(Clone, Copy, Debug)]
pub struct ProofEnv<'a> {
    pub feature_stamps: FastRows<'a, (TargetArch, BodyFeatureStamp)>,
    pub sealed_inputs: Digest32,
    pub cert_scopes: FastRows<'a, Digest32>,
    pub common: [Digest32; 5],
}

/// The shared reads at the start of a decoded FastProofs stream.
#[derive(Clone, Copy, Debug)]
pub struct SharedReads<'a> {
    ends: &'a [u8],
    area: &'a [u8],
}

impl<'a> SharedReads<'a> {
    /// The table and where the certificates start in `stream`.
    pub fn decode(stream: &'a [u8]) -> Result<(Self, usize), WireError> {
        let mut r = WireReader::new(stream);
        let count = r.u32()? as usize;
        let ends = r.take(count.checked_mul(4).ok_or(WireError::Overflow { field: "shared reads" })?)?;
        let mut prev = 0;
        for end in ends.chunks_exact(4) {
            let end = u32::from_le_bytes(end.try_into().unwrap()) as usize;
            require(end > prev, "shared read end")?;
            prev = end;
        }
        let area = r.take(prev)?;
        Ok((Self { ends, area }, r.position()))
    }

    pub fn len(&self) -> usize { self.ends.len() / 4 }
    pub fn is_empty(&self) -> bool { self.ends.is_empty() }

    fn end(&self, i: usize) -> usize { u32::from_le_bytes(self.ends[i * 4..i * 4 + 4].try_into().unwrap()) as usize }

    pub fn get(&self, i: usize) -> Result<&'a [u8], WireError> {
        require(i < self.len(), "shared read index")?;
        self.area.get(if i == 0 { 0 } else { self.end(i - 1) }..self.end(i)).ok_or(WireError::Invalid { field: "shared read end" })
    }
}

/// Appends the certificate `compact` expands to for the slot whose symbol is `owner`, behind its
/// projection when it has a scope of its own. `slot_sym` gives a slot's symbol.
pub fn expand_cert(compact: &[u8], owner: &Digest32, env: &ProofEnv<'_>, shared: &SharedReads<'_>,
    slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<(), WireError> {
    expand_cert_with(compact, owner, env, &mut |i| shared.get(i), slot_sym, sha, out)
}

/// Expand a certificate without pulling unrelated shared reads into memory.
pub fn expand_cert_with<B: AsRef<[u8]>>(compact: &[u8], owner: &Digest32, env: &ProofEnv<'_>,
    shared: &mut dyn FnMut(usize) -> Result<B, WireError>,
    slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<(), WireError> {
    expand_known(compact, owner, None, env, shared, slot_sym, sha, out).map(|_| ())
}

/// `digest`: the one the reader requires of the expanded certificate. The seal is made for it, and
/// the reader's own check of the bytes then covers both. Returns whether the replay guard was
/// derived rather than read.
fn expand_known<B: AsRef<[u8]>>(compact: &[u8], owner: &Digest32, digest: Option<&Digest32>, env: &ProofEnv<'_>,
    shared: &mut dyn FnMut(usize) -> Result<B, WireError>,
    slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<bool, WireError> {
    let mut r = WireReader::new(compact);
    let schema = r.u16()?;
    let stamp = match schema {
        CERT => None,
        BODY | COMPACT_BODY => Some(env.feature_stamps.get(r.u16()? as usize).map_err(|_| WireError::Invalid { field: "stamp index" })?),
        found => return Err(WireError::BadVersion { found: found.into() }),
    };
    let scope = match varint(&mut r)? {
        0 => None,
        n => Some(env.cert_scopes.get(n as usize - 1).map_err(|_| WireError::Invalid { field: "certificate scope" })?),
    };
    let coverage = Coverage::get(&mut r)?;
    let n = varint(&mut r)? as usize;
    // a read takes at least two bytes
    require(n <= r.remaining() / 2, "certificate reads")?;
    let start = out.len();
    if scope.is_some() { out.resize(start + PROJECTION_LEN, 0); }
    let body = out.len();
    out.put_u16(schema)?;
    if let Some((arch, stamp)) = stamp {
        out.put_u16(arch as u16)?;
        stamp.encode(out)?;
    }
    coverage.put(out)?;
    out.put_u32(n as u32)?;
    let mut guard = Replay::new(coverage, owner, &scope.unwrap_or(env.sealed_inputs), n)?;
    // The read the guard was left out of, and where its context lies in `out`.
    let mut derived = None;
    // A literal context of an OwnLowering read.
    let mut literal = None;
    for i in 0..n {
        let read = if compact.get(r.position()) == Some(&SHARED) {
            r.u8()?;
            let bytes = shared(varint(&mut r)? as usize)?;
            let mut s = WireReader::new(bytes.as_ref());
            let read = Read::get_image(&mut s, &env.common, slot_sym)?;
            s.finish()?;
            require(read.context.is_some(), "shared replay guard")?;
            read
        } else {
            Read::get_image(&mut r, &env.common, slot_sym)?
        };
        guard.read(&read)?;
        let at = out.len();
        // Any value written in full keeps the place.
        let context = read.context.unwrap_or(Digest32([0xff; Digest32::LEN]));
        if schema == COMPACT_BODY { read.put_canonical_compact(&context, &env.common, out)?; } else { read.put_full(&context, out)?; }
        if read.kind == OWN_LOWERING {
            match read.context {
                None => require(derived.replace((i, at)).is_none(), "replay guard read")?,
                Some(context) => literal = Some((i, context)),
            }
        }
    }
    r.finish()?;
    match (guard.finish(sha), derived) {
        (Some((index, guard)), Some((i, at))) => {
            require(index == i, "replay guard read")?;
            // after the kind and the SelfRef subject
            out[at + 2..at + 2 + Digest32::LEN].copy_from_slice(&guard.0);
        }
        (Some(guard), None) => require(literal != Some(guard), "literal replay guard")?,
        (None, Some(_)) => return Err(WireError::Invalid { field: "replay guard read" }),
        (None, None) => {}
    }
    if let Some(scope) = scope {
        require(!env.sealed_inputs.is_zero(), "projected app")?;
        let digest = digest.copied().unwrap_or_else(|| cert_digest(&out[body..], sha));
        let seal = projection_seal(&env.sealed_inputs, owner, &scope, &digest, sha);
        let head = &mut out[start..body];
        head[..2].copy_from_slice(&PROJECTED.to_le_bytes());
        head[2..34].copy_from_slice(&scope.0);
        head[34..].copy_from_slice(&seal.0);
    }
    Ok(derived.is_some())
}

/// The certificate digest of canonical bytes. A projection in front of them is not covered.
pub fn cert_digest(bytes: &[u8], sha: &dyn Sha256) -> Digest32 {
    let canonical = split_projection(bytes).map_or(bytes, |(_, canonical)| canonical);
    let mut bytes = Vec::with_capacity(Identity::CERT_DOMAIN.len() + canonical.len());
    bytes.extend_from_slice(Identity::CERT_DOMAIN);
    bytes.extend_from_slice(canonical);
    sha.sha256(&bytes)
}

/// One certificate to store: its bytes (schema 1, 2 or 4, or 3 in front of one of them) and its
/// slot's symbol.
#[derive(Clone, Copy, Debug)]
pub struct ProofCert<'a> {
    pub canonical: &'a [u8],
    pub owner: Digest32,
}

/// The scopes `certs` were proved in beside the image's own, ascending: its launch table.
pub fn cert_scopes(certs: &[ProofCert<'_>]) -> Result<Vec<Digest32>, WireError> {
    let mut scopes = BTreeSet::new();
    for c in certs { scopes.extend(split_projection(c.canonical)?.0.map(|p| p.0)); }
    Ok(scopes.into_iter().collect())
}

/// What the certificates of one image are stored against.
#[derive(Clone, Copy)]
pub struct ProofInputs<'a> {
    pub stamps: &'a [(TargetArch, BodyFeatureStamp)],
    /// Ascending ([`cert_scopes`]).
    pub scopes: &'a [Digest32],
    pub sealed_inputs: Digest32,
}

struct Parsed {
    schema: u16,
    stamp: Option<u16>,
    scope: u32,
    coverage: Coverage,
    reads: Vec<Read>,
}

fn parse_canonical(bytes: &[u8], owner: &Digest32, inputs: &ProofInputs<'_>, common: &[Digest32; 5], sha: &dyn Sha256) -> Result<Parsed, WireError> {
    let (projection, bytes) = split_projection(bytes)?;
    let (scope, env) = match projection {
        None => (0, inputs.sealed_inputs),
        Some((scope, seal)) => {
            require(seal == projection_seal(&inputs.sealed_inputs, owner, &scope, &cert_digest(bytes, sha), sha), "certificate projection")?;
            let at = inputs.scopes.binary_search(&scope).map_err(|_| WireError::Invalid { field: "certificate scope" })?;
            (u32::try_from(at + 1).map_err(|_| WireError::Overflow { field: "certificate scope" })?, scope)
        }
    };
    let mut r = WireReader::new(bytes);
    let schema = r.u16()?;
    let stamp = match schema {
        CERT => None,
        BODY | COMPACT_BODY => {
            let stamp = (TargetArch::from_u16(r.u16()?)?, BodyFeatureStamp::decode(&mut r)?);
            let at = inputs.stamps.iter().position(|s| *s == stamp).ok_or(WireError::Invalid { field: "certificate stamp" })?;
            Some(u16::try_from(at).map_err(|_| WireError::Overflow { field: "stamp index" })?)
        }
        found => return Err(WireError::BadVersion { found: found.into() }),
    };
    let coverage = Coverage::get(&mut r)?;
    let n = r.u32()? as usize;
    require(n <= r.remaining() / 3, "certificate reads")?;
    let mut reads = Vec::with_capacity(n);
    for _ in 0..n { reads.push(Read::get_canonical(&mut r, schema == COMPACT_BODY, common)?); }
    r.finish()?;
    if let Some((index, guard)) = replay(&reads, coverage, owner, &env, sha)? {
        if reads[index].context == Some(guard) { reads[index].context = None; }
    }
    Ok(Parsed { schema, stamp, scope, coverage, reads })
}

/// The decoded FastProofs stream of `certs` and each one's span in it ([`encode_sealed_proofs`]
/// without a sealed prefix).
pub fn encode_proofs(certs: &[ProofCert<'_>], inputs: &ProofInputs<'_>, slot_of: &dyn Fn(&Digest32) -> Option<u32>, sha: &dyn Sha256)
    -> Result<(Vec<u8>, Vec<(u64, u32)>), WireError> {
    encode_sealed_proofs(certs, 0, inputs, slot_of, sha)
}

/// The bytes a shared read adds to its table (its end) and to a certificate (marker and index).
const SHARED_END: usize = 4;
const SHARED_REF: usize = 4;

/// A read's key in the encoder's use counts. Colliding reads only lose sharing.
pub fn read_hash(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ bytes.len() as u64;
    for c in bytes.chunks(8) {
        let mut w = [0; 8];
        w[..c.len()].copy_from_slice(c);
        h = (h ^ u64::from_le_bytes(w)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= h >> 32;
    }
    h
}

/// The decoded FastProofs stream of `certs` and each one's span in it. `slot_of` gives the slot
/// of a symbol the image has; equal certificates of one owner (or without a derived guard) share
/// a span, and a read is shared where that is shorter than its copies.
///
/// Shared reads are in the order certificates first use them, so neighbouring certificates find
/// theirs together. The first `sealed` certificates are a startup cohort's, at slots
/// `0..sealed`: their reads name any later slot by its symbol, so replaying them reads no cold
/// digests, and what they share comes before every other shared read.
pub fn encode_sealed_proofs(certs: &[ProofCert<'_>], sealed: u32, inputs: &ProofInputs<'_>, slot_of: &dyn Fn(&Digest32) -> Option<u32>,
    sha: &dyn Sha256) -> Result<(Vec<u8>, Vec<(u64, u32)>), WireError> {
    let common = common_contexts(sha);
    let parse = |cert: &ProofCert<'_>| parse_canonical(cert.canonical, &cert.owner, inputs, &common, sha);
    let near = |key: &Digest32| slot_of(key).filter(|&slot| slot < sealed);
    // How often each read is written, by the bytes a sealed certificate or a later one gives it.
    // Certificates are parsed one at a time: only counts, not reads, are held for the whole image.
    let mut uses: BTreeMap<u64, u32> = BTreeMap::new();
    let mut seen = BTreeMap::new();
    let mut firsts = Vec::with_capacity(certs.len());
    let mut bytes = Vec::new();
    for (i, cert) in certs.iter().enumerate() {
        let p = parse(cert)?;
        let key = (split_projection(cert.canonical)?.1, p.scope, p.reads.iter().any(|r| r.context.is_none()).then_some(cert.owner));
        let first = *seen.entry(key).or_insert(i);
        firsts.push(first);
        if first != i { continue; }
        for read in p.reads.iter().filter(|r| r.context.is_some()) {
            bytes.clear();
            read.put_image(&common, slot_of, &mut bytes)?;
            *uses.entry(read_hash(&bytes)).or_default() += 1;
        }
    }
    drop(seen);
    let mut placed: BTreeMap<u64, u32> = BTreeMap::new();
    let (mut ends, mut area, mut body) = (Vec::<u32>::new(), Vec::new(), Vec::new());
    let mut spans: Vec<(u64, u32)> = Vec::with_capacity(certs.len());
    let mut form = Vec::new();
    for (i, cert) in certs.iter().enumerate() {
        if firsts[i] != i {
            spans.push(spans[firsts[i]]);
            continue;
        }
        let p = parse(cert)?;
        let start = body.len();
        body.put_u16(p.schema)?;
        if let Some(stamp) = p.stamp { body.put_u16(stamp)?; }
        put_varint(p.scope, &mut body)?;
        p.coverage.put(&mut body)?;
        put_varint(p.reads.len() as u32, &mut body)?;
        for read in &p.reads {
            bytes.clear();
            read.put_image(&common, slot_of, &mut bytes)?;
            form.clear();
            if (i as u64) < u64::from(sealed) { read.put_image(&common, &near, &mut form)?; } else { form.extend_from_slice(&bytes); }
            let hash = read_hash(&bytes);
            let n = if read.context.is_some() { uses.get(&hash).copied().unwrap_or(0) as usize } else { 0 };
            if !shares(n, form.len()) {
                body.extend_from_slice(&form);
                continue;
            }
            let at = match placed.get(&hash) {
                Some(&at) => at,
                None => {
                    let at = ends.len() as u32;
                    area.extend_from_slice(&form);
                    ends.push(u32::try_from(area.len()).map_err(|_| WireError::Overflow { field: "shared reads" })?);
                    placed.insert(hash, at);
                    at
                }
            };
            // The table may hold the read in its sealed form, or another read of the same hash.
            let lo = at.checked_sub(1).map_or(0, |prev| ends[prev as usize] as usize);
            let held = &area[lo..ends[at as usize] as usize];
            let same = held == form.as_slice() || {
                bytes.clear();
                read.put_image(&common, &near, &mut bytes)?;
                held == bytes.as_slice()
            };
            if same {
                put_shared(at, &mut body)?;
            } else { body.extend_from_slice(&form); }
        }
        spans.push((start as u64, u32::try_from(body.len() - start).map_err(|_| WireError::Overflow { field: "certificate length" })?));
    }
    let mut stream = Vec::with_capacity(4 + ends.len() * 4 + area.len() + body.len());
    stream.put_u32(ends.len() as u32)?;
    for end in &ends { stream.put_u32(*end)?; }
    stream.extend_from_slice(&area);
    let base = stream.len() as u64;
    stream.extend_from_slice(&body);
    for (off, _) in &mut spans { *off += base; }
    Ok((stream, spans))
}

/// The certificates of a desktop page, after its launch plan:
///
/// ```text
/// column   certificates | shared reads | shared ends: shared x u32 | scopes: scopes x Digest32
///          | sealed inputs: Digest32 | shared: u32 | scopes: u32
/// ```
///
/// Certificates and shared reads have the forms of the image stream. Nothing here has a hash of
/// its own: the digest in a slot's row authenticates what its certificate expands to.
#[derive(Clone, Copy, Debug)]
pub struct ProofColumn<'a> {
    pub certs: &'a [u8],
    shared: SharedReads<'a>,
    scopes: FastRows<'a, Digest32>,
    /// The measured inputs of the app the certificates were proved for.
    pub sealed_inputs: Digest32,
}

impl<'a> ProofColumn<'a> {
    const FOOT: usize = Digest32::LEN + 8;

    /// Takes constant time. A shared read's extent is checked when a certificate names it.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, WireError> {
        let split = |bytes: &'a [u8], tail: usize| bytes.len().checked_sub(tail).map(|at| bytes.split_at(at))
            .ok_or(WireError::Invalid { field: "proof column" });
        let (rest, foot) = split(bytes, Self::FOOT)?;
        let mut r = WireReader::new(foot);
        let sealed_inputs = Digest32(r.array()?);
        let (shared, scopes) = (r.u32()? as usize, r.u32()? as usize);
        let size = |n: usize, width: usize| n.checked_mul(width).ok_or(WireError::Overflow { field: "proof column" });
        let (rest, scopes) = split(rest, size(scopes, Digest32::LEN)?)?;
        let (rest, ends) = split(rest, size(shared, 4)?)?;
        let area = ends.last_chunk::<4>().map_or(0, |end| u32::from_le_bytes(*end) as usize);
        let (certs, area) = split(rest, area)?;
        Ok(Self { certs, shared: SharedReads { ends, area }, scopes: FastRows::decode(scopes)?, sealed_inputs })
    }

    pub fn shared_count(&self) -> usize { self.shared.len() }

    /// Appends the canonical certificate of `row`. The caller checks it against the row's digest.
    /// If it passes, its projection was sealed for `row` and [`Self::sealed_inputs`]; where this
    /// returns true, so was its replay guard, under the projection's scope if it has one.
    pub fn expand(&self, row: &crate::fast::FastColdRow, feature_stamps: FastRows<'_, (TargetArch, BodyFeatureStamp)>, common: &[Digest32; 5],
        slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<bool, WireError> {
        let compact = crate::fast::FastExterns(self.certs).bytes(row.proof_off, row.proof_len)?;
        let env = ProofEnv { feature_stamps, sealed_inputs: self.sealed_inputs, cert_scopes: self.scopes, common: *common };
        expand_known(compact, &row.sym, Some(&row.cert_digest), &env, &mut |i| self.shared.get(i), slot_sym, sha, out)
    }

    /// The bytes after the certificates of a column, whose shared reads end at `ends` in `area`.
    pub fn encode_tail(area: &[u8], ends: &[u32], scopes: &[Digest32], sealed_inputs: &Digest32, w: &mut impl WireWriter) -> Result<(), WireError> {
        require(ends.last().map_or(0, |&end| end as usize) == area.len(), "shared read end")?;
        let count = |n: usize| u32::try_from(n).map_err(|_| WireError::Overflow { field: "proof column" });
        w.put(area)?;
        for end in ends { w.put_u32(*end)?; }
        for scope in scopes { w.put(&scope.0)?; }
        w.put(&sealed_inputs.0)?;
        w.put_u32(count(ends.len())?)?;
        w.put_u32(count(scopes.len())?)
    }
}

/// Takes `cert` apart for a [`ProofColumn`]: appends what precedes its reads to `head`, and gives
/// `each` the compact form of every read, with whether another certificate may share it.
pub fn split_cert(cert: &ProofCert<'_>, inputs: &ProofInputs<'_>, common: &[Digest32; 5], slot_of: &dyn Fn(&Digest32) -> Option<u32>,
    sha: &dyn Sha256, head: &mut Vec<u8>, each: &mut dyn FnMut(&[u8], bool)) -> Result<(), WireError> {
    let p = parse_canonical(cert.canonical, &cert.owner, inputs, common, sha)?;
    head.put_u16(p.schema)?;
    if let Some(stamp) = p.stamp { head.put_u16(stamp)?; }
    put_varint(p.scope, head)?;
    p.coverage.put(head)?;
    put_varint(p.reads.len() as u32, head)?;
    let mut form = Vec::with_capacity(2 * (1 + Digest32::LEN));
    for read in &p.reads {
        form.clear();
        read.put_image(common, slot_of, &mut form)?;
        each(&form, read.context.is_some());
    }
    Ok(())
}

/// Whether `count` certificates name a read of `len` bytes in less room than they repeat it in.
pub fn shares(count: usize, len: usize) -> bool { count >= 2 && (count - 1) * len > SHARED_END + count * SHARED_REF }

/// A certificate's reference to shared read `index`.
pub fn put_shared(index: u32, w: &mut impl WireWriter) -> Result<(), WireError> {
    w.put_u8(SHARED)?;
    put_varint(index, w)
}

#[derive(Clone, Copy)]
pub enum ProofSpan {
    SharedRead,
    Certificate { shared_count: u32 },
}

/// Where a compact certificate's reads start, and how many it has.
fn cert_head(bytes: &[u8], env: &ProofEnv<'_>) -> Result<(usize, u32), WireError> {
    let mut r = WireReader::new(bytes);
    match r.u16()? {
        CERT => {}
        BODY | COMPACT_BODY => { env.feature_stamps.get(r.u16()? as usize)?; }
        found => return Err(WireError::BadVersion { found: found.into() }),
    }
    require(varint(&mut r)? as usize <= env.cert_scopes.len(), "certificate scope")?;
    Coverage::get(&mut r)?;
    let n = varint(&mut r)?;
    Ok((r.position(), n))
}

/// Gives `each` the index of every shared read a compact certificate names.
pub fn shared_refs(bytes: &[u8], env: &ProofEnv<'_>, mut each: impl FnMut(u32)) -> Result<(), WireError> {
    let (at, n) = cert_head(bytes, env)?;
    let mut r = WireReader::new(bytes);
    r.take(at)?;
    for _ in 0..n {
        if bytes.get(r.position()) == Some(&SHARED) {
            r.u8()?;
            each(varint(&mut r)?);
        } else {
            // The slot's symbol does not matter here, only that a digest stands for it.
            Read::get_image(&mut r, &env.common, &mut |_| Ok(Digest32([1; 32])))?;
        }
    }
    r.finish()
}

/// Change only the fixed-width slot operands. Shared indices, certificate
/// offsets and replay guards are independent of the physical slot order.
pub fn remap_slots(bytes: &mut [u8], span: ProofSpan, env: &ProofEnv<'_>,
    slot: &impl Fn(u32) -> Result<(u32, Digest32), WireError>) -> Result<(), WireError> {
    let shared = matches!(span, ProofSpan::SharedRead);
    let (mut at, n) = if shared { (0, 1) } else { cert_head(bytes, env)? };
    for _ in 0..n {
        let mut r = WireReader::new(&bytes[at..]);
        if bytes.get(at) == Some(&SHARED) {
            let ProofSpan::Certificate { shared_count } = span else { return Err(WireError::Invalid { field: "nested shared read" }) };
            r.u8()?;
            require(varint(&mut r)? < shared_count, "shared read index")?;
            at += r.position();
            continue;
        }
        let mut replacement = None;
        let read = Read::get_image(&mut r, &env.common, &mut |id| {
            let (new, sym) = slot(id)?;
            replacement = Some(new);
            Ok(sym)
        })?;
        require(!shared || read.context.is_some(), "shared replay guard")?;
        let next = at + r.position();
        if let Some(id) = replacement { bytes[at + 2..at + 6].copy_from_slice(&id.to_le_bytes()); }
        at = next;
    }
    require(at == bytes.len(), "proof extent")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::sha256;
    use crate::NeverCancel;
    use alloc::vec;

    fn sha(bytes: &[u8]) -> Digest32 { sha256(bytes, &NeverCancel).unwrap() }
    fn d(n: u8) -> Digest32 { Digest32([n; 32]) }

    fn stamp(n: u8) -> (TargetArch, BodyFeatureStamp) {
        (TargetArch::Aarch64, BodyFeatureStamp { ir_feature_mask: 1, feature_epoch: d(n), core_abi: 3 })
    }

    /// A canonical certificate of `schema` with `reads`; the OwnLowering read's context is its
    /// replay guard for `owner` when `guard`.
    fn cert(schema: u16, coverage: Coverage, mut reads: Vec<Read>, owner: &Digest32, inputs: &Digest32, guard: bool) -> Vec<u8> {
        let common = common_contexts(&sha);
        if guard {
            let (i, g) = replay(&reads, coverage, owner, inputs, &sha).unwrap().unwrap();
            reads[i].context = Some(g);
        }
        let mut out = Vec::new();
        out.put_u16(schema).unwrap();
        if schema != CERT {
            let (arch, s) = stamp(7);
            out.put_u16(arch as u16).unwrap();
            s.encode(&mut out).unwrap();
        }
        coverage.put(&mut out).unwrap();
        out.put_u32(reads.len() as u32).unwrap();
        for r in &reads {
            let c = r.context.unwrap();
            if schema == COMPACT_BODY { r.put_canonical_compact(&c, &common, &mut out).unwrap(); } else { r.put_full(&c, &mut out).unwrap(); }
        }
        out
    }

    fn read(kind: u8, subject: Subject, context: Digest32, fact: Fact) -> Read {
        Read { kind, subject, context: Some(context), fact }
    }

    struct Image {
        syms: Vec<Digest32>,
        stamps: Vec<(TargetArch, BodyFeatureStamp)>,
        inputs: Digest32,
        scopes: Vec<Digest32>,
        scope_bytes: Vec<u8>,
    }

    impl Image {
        fn new() -> Self {
            Self { syms: (1..=6).map(|n| d(n * 16)).collect(), stamps: vec![stamp(1), stamp(7)], inputs: d(99),
                scopes: Vec::new(), scope_bytes: Vec::new() }
        }

        fn stamp_rows(&self) -> Vec<u8> {
            let mut out = Vec::new();
            for s in &self.stamps { crate::record::TableItem::put(s, &mut out).unwrap(); }
            out
        }

        fn proof_inputs(&self) -> ProofInputs<'_> {
            ProofInputs { stamps: &self.stamps, scopes: &self.scopes, sealed_inputs: self.inputs }
        }

        fn scope_rows(&self) -> FastRows<'_, Digest32> { FastRows::decode(&self.scope_bytes).unwrap() }

        fn set_scopes(&mut self, certs: &[ProofCert<'_>]) {
            self.scopes = cert_scopes(certs).unwrap();
            self.scope_bytes = self.scopes.iter().flat_map(|s| s.0).collect();
        }

        fn expand_all(&self, stream: &[u8], spans: &[(u64, u32)], owners: &[Digest32]) -> Result<Vec<Digest32>, WireError> {
            let stamps = self.stamp_rows();
            let env = ProofEnv { feature_stamps: FastRows::decode(&stamps)?, sealed_inputs: self.inputs, cert_scopes: self.scope_rows(), common: common_contexts(&sha) };
            let (shared, start) = SharedReads::decode(stream)?;
            let syms = self.syms.clone();
            let mut slot_sym = |s: u32| syms.get(s as usize).copied().ok_or(WireError::Invalid { field: "slot id" });
            spans.iter().zip(owners).map(|(&(off, len), owner)| {
                require(off as usize >= start, "certificate span")?;
                let mut out = Vec::new();
                expand_cert(&stream[off as usize..][..len as usize], owner, &env, &shared, &mut slot_sym, &sha, &mut out)?;
                Ok(cert_digest(&out, &sha))
            }).collect()
        }
    }

    fn corpus(image: &Image) -> (Vec<Vec<u8>>, Vec<Digest32>) {
        let common = common_contexts(&sha);
        let s = &image.syms;
        let shared_read = read(9, Subject::Digest(2, s[2]), common[1], Fact::Digest(d(5)));
        let mut certs = Vec::new();
        let mut owners = Vec::new();
        for (i, owner) in s.iter().enumerate().take(4) {
            let reads = vec![
                read(1, Subject::Digest(5, d(200 + i as u8)), d(70), Fact::Absent),
                read(7, Subject::Digest(1, s[(i + 1) % s.len()]), Digest32::ZERO, Fact::Bool(1)),
                shared_read,
                read(11, Subject::Digest(3, d(201)), common[4], Fact::Digest(d(6))),
                read(OWN_LOWERING, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(40 + i as u8))),
            ];
            let schema = [COMPACT_BODY, BODY, COMPACT_BODY, CERT][i];
            certs.push(cert(schema, Coverage::Exact, reads, owner, &image.inputs, i != 3));
            owners.push(*owner);
        }
        // a coarse certificate: no replay guard, a literal lowering context
        let coarse = vec![shared_read, read(OWN_LOWERING, Subject::SelfRef, d(33), Fact::Digest(d(34)))];
        certs.push(cert(COMPACT_BODY, Coverage::GraphEnv(d(12)), coarse, &s[4], &image.inputs, false));
        owners.push(s[4]);
        // the same certificate as the first slot's, at another slot with the same owner
        certs.push(certs[0].clone());
        owners.push(s[0]);
        (certs, owners)
    }

    #[test]
    fn remap_preserves_shared_reads_and_duplicate_certificate_spans() {
        let mut image = Image::new();
        let (certs, owners) = corpus(&image);
        let input: Vec<_> = certs.iter().zip(&owners).map(|(c, o)| ProofCert { canonical: c, owner: *o }).collect();
        let slot_of = |sym: &Digest32| image.syms.iter().position(|s| s == sym).map(|p| p as u32);
        let (stream, spans) = encode_proofs(&input, &image.proof_inputs(), &slot_of, &sha).unwrap();
        let mut changed = stream.clone();
        let (reads, start) = SharedReads::decode(&stream).unwrap();
        assert!(!reads.is_empty());
        assert_eq!(spans[0], spans[5]);
        let stamps = image.stamp_rows();
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, cert_scopes: FastRows::decode(&image.scope_bytes).unwrap(), common: common_contexts(&sha) };
        let reverse = |id: u32| Ok((image.syms.len() as u32 - 1 - id, image.syms[id as usize]));
        let mut at = 4 + reads.len() * 4;
        for i in 0..reads.len() {
            let n = reads.get(i).unwrap().len();
            remap_slots(&mut changed[at..at + n], ProofSpan::SharedRead, &env, &reverse).unwrap();
            at += n;
        }
        assert_eq!(at, start);
        let kind = ProofSpan::Certificate { shared_count: reads.len() as u32 };
        for &(off, n) in &spans[..5] {
            assert_eq!(off as usize, at);
            remap_slots(&mut changed[at..at + n as usize], kind, &env, &reverse).unwrap();
            at += n as usize;
        }
        assert_eq!(at, stream.len());
        let mut named = alloc::collections::BTreeSet::new();
        for &(off, n) in &spans { shared_refs(&stream[off as usize..][..n as usize], &env, |i| { named.insert(i); }).unwrap(); }
        assert!(named.into_iter().eq(0..reads.len() as u32), "every shared read is one a certificate names");
        assert_ne!(stream, changed);
        let expected = image.expand_all(&stream, &spans, &owners).unwrap();
        image.syms.reverse();
        assert_eq!(image.expand_all(&changed, &spans, &owners).unwrap(), expected);
        let (off, n) = spans[0];
        let bad = ProofSpan::Certificate { shared_count: 0 };
        assert!(remap_slots(&mut changed[off as usize..][..n as usize], bad, &env, &|id| Ok((id, d(1)))).is_err());
    }

    #[test]
    fn compact_certificates_expand_to_the_canonical_digest() {
        let image = Image::new();
        let (certs, owners) = corpus(&image);
        let slot_of = |sym: &Digest32| image.syms.iter().position(|s| s == sym).map(|p| p as u32);
        let input: Vec<_> = certs.iter().zip(&owners).map(|(c, o)| ProofCert { canonical: c, owner: *o }).collect();
        let (stream, spans) = encode_proofs(&input, &image.proof_inputs(), &slot_of, &sha).unwrap();
        let expected: Vec<_> = certs.iter().map(|c| cert_digest(c, &sha)).collect();
        assert_eq!(image.expand_all(&stream, &spans, &owners).unwrap(), expected);
        // the shared read, one span for the repeated certificate, slot subjects and derived guards
        let (shared, _) = SharedReads::decode(&stream).unwrap();
        assert!(!shared.is_empty());
        assert_eq!(spans[5], spans[0]);
        let literal: usize = certs.iter().map(Vec::len).sum();
        assert!(stream.len() < literal * 2 / 3, "{} of {literal}", stream.len());
        // the guard depends on its owner: another slot's symbol expands to another digest
        let swapped = image.expand_all(&stream, &spans[..1], &owners[1..2]).unwrap();
        assert_ne!(swapped[0], expected[0]);
        // and on the image's sealed inputs
        let other = Image { inputs: d(98), ..Image::new() };
        assert_ne!(other.expand_all(&stream, &spans[..1], &owners[..1]).unwrap()[0], expected[0]);
        // every flipped bit is refused or changes the digest
        for at in 0..stream.len() {
            for bit in [0x01, 0x80] {
                let mut bad = stream.clone();
                bad[at] ^= bit;
                assert!(image.expand_all(&bad, &spans, &owners).map_or(true, |got| got != expected), "byte {at} bit {bit:#x}");
            }
        }
    }

    #[test]
    fn one_shared_table_serves_a_sealed_cohort_first_and_every_later_certificate() {
        let mut image = Image::new();
        image.syms = (1..=200).map(d).collect();
        let far = image.syms[150];
        let common = common_contexts(&sha);
        let owners = image.syms[..100].to_vec();
        let certs: Vec<_> = owners.iter().enumerate().map(|(i, owner)| {
            let mut reads = vec![read(7, Subject::Digest(1, far), Digest32::ZERO, Fact::Digest(d(5)))];
            // read by the later certificates only, in groups of ten
            if i >= 4 { reads.push(read(9, Subject::Digest(2, image.syms[100 + i / 10]), common[1], Fact::Digest(d(6)))); }
            // used once each: stays in its certificate
            reads.push(read(11, Subject::Digest(3, d(201)), d(i as u8 + 1), Fact::Digest(d(7))));
            cert(COMPACT_BODY, Coverage::Exact, reads, owner, &image.inputs, false)
        }).collect();
        let input: Vec<_> = certs.iter().zip(&owners).map(|(c, o)| ProofCert { canonical: c, owner: *o }).collect();
        let slot_of = |sym: &Digest32| image.syms.iter().position(|s| s == sym).map(|p| p as u32);
        let expected: Vec<_> = certs.iter().map(|c| cert_digest(c, &sha)).collect();
        let open = encode_proofs(&input, &image.proof_inputs(), &slot_of, &sha).unwrap();
        let sealed = encode_sealed_proofs(&input, 4, &image.proof_inputs(), &slot_of, &sha).unwrap();
        for (stream, spans) in [&open, &sealed] {
            assert_eq!(image.expand_all(stream, spans, &owners).unwrap(), expected);
            assert_eq!(SharedReads::decode(stream).unwrap().0.len(), 11, "each repeated read once, none used once");
        }
        // The cohort's shared read leads the table and names the slot past it by its symbol, so
        // replaying the cohort asks for no cold slot. Later certificates use the same copy.
        let (stream, spans) = &sealed;
        let stamps = image.stamp_rows();
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, cert_scopes: image.scope_rows(), common };
        let (shared, _) = SharedReads::decode(stream).unwrap();
        for (i, &(off, n)) in spans.iter().enumerate() {
            let compact = &stream[off as usize..][..n as usize];
            let mut refs = Vec::new();
            shared_refs(compact, &env, |r| refs.push(r)).unwrap();
            assert_eq!(refs[0], 0, "certificate {i}");
            let mut slot = |s: u32| if i < 4 { Err(WireError::Invalid { field: "cold slot" }) } else { Ok(image.syms[s as usize]) };
            expand_cert(compact, &owners[i], &env, &shared, &mut slot, &sha, &mut Vec::new()).unwrap();
        }
    }

    #[test]
    fn compact_certificates_refuse_out_of_range_references_and_noncanonical_forms() {
        let image = Image::new();
        let common = common_contexts(&sha);
        let stamps = image.stamp_rows();
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, cert_scopes: image.scope_rows(), common };
        let empty = [0u8; 4];
        let (shared, _) = SharedReads::decode(&empty).unwrap();
        let expand = |bytes: &[u8], owner: &Digest32| {
            let mut slot_sym = |s: u32| image.syms.get(s as usize).copied().ok_or(WireError::Invalid { field: "slot id" });
            let mut out = Vec::new();
            expand_cert(bytes, owner, &env, &shared, &mut slot_sym, &sha, &mut out).map(|()| out)
        };
        let head = |schema: u16, stamp: u16, n: u8| {
            let mut v = schema.to_le_bytes().to_vec();
            if schema != CERT { v.extend_from_slice(&stamp.to_le_bytes()); }
            v.extend_from_slice(&[0, 0, n]);
            v
        };
        // a slot subject, a shared reference, a stamp: in range and out of it
        let fine = |v: &[u8]| expand(v, &image.syms[0]);
        let mut ok = head(BODY, 1, 1);
        ok.extend_from_slice(&[1 | 1 << 5, 1 | SLOT, 5, 0, 0, 0, 0]);
        assert!(fine(&ok).is_ok());
        let mut far = ok.clone();
        let n = far.len();
        far[n - 5] = 6;
        assert!(fine(&far).is_err(), "slot id out of range");
        let mut stamp = ok.clone();
        stamp[2] = 2;
        assert!(fine(&stamp).is_err(), "stamp index out of range");
        let mut self_slot = ok.clone();
        let n = self_slot.len();
        self_slot[n - 6] = SELF_REF | SLOT;
        assert!(fine(&self_slot).is_err(), "SelfRef has no slot form");
        let mut tag6 = ok.clone();
        let n = tag6.len();
        tag6[n - 7] = 1 | 6 << 5;
        assert!(fine(&tag6).is_err(), "context tag 6");
        let mut guard_kind = ok.clone();
        let n = guard_kind.len();
        guard_kind[n - 7] = 1 | GUARD << 5;
        assert!(fine(&guard_kind).is_err(), "a derived context on another kind");
        let mut shared_ref = head(BODY, 1, 1);
        shared_ref.extend_from_slice(&[SHARED, 0]);
        assert!(fine(&shared_ref).is_err(), "shared index out of range");
        let mut literal_common = head(BODY, 1, 1);
        literal_common.extend_from_slice(&[1, 4, 0]);
        literal_common.splice(literal_common.len() - 1..literal_common.len() - 1, common[2].0);
        assert!(fine(&literal_common).is_err(), "a literal common context");
        assert!(fine(&head(3, 0, 0)).is_err(), "projected schema");
        let mut trailing = ok.clone();
        trailing.push(0);
        assert!(fine(&trailing).is_err());
        for cut in 0..ok.len() { assert!(fine(&ok[..cut]).is_err(), "cut {cut}"); }
        // a derived guard where the certificate has none, and a literal one where it has
        let guarded = cert(BODY, Coverage::Exact, vec![read(OWN_LOWERING, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(3)))],
            &image.syms[0], &image.inputs, true);
        let slot_of = |sym: &Digest32| image.syms.iter().position(|s| s == sym).map(|p| p as u32);
        let (stream, spans) = encode_proofs(&[ProofCert { canonical: &guarded, owner: image.syms[0] }], &image.proof_inputs(),
            &slot_of, &sha).unwrap();
        let compact = &stream[spans[0].0 as usize..];
        assert_eq!(compact.len(), 2 + 2 + 1 + 1 + 1 + 3 + 32, "the guard is derived, not stored");
        assert_eq!(cert_digest(&expand(compact, &image.syms[0]).unwrap(), &sha), cert_digest(&guarded, &sha));
        let mut literal = compact.to_vec();
        literal[7] = OWN_LOWERING;
        let guard = replay(&[read(OWN_LOWERING, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(3)))], Coverage::Exact, &image.syms[0],
            &image.inputs, &sha).unwrap().unwrap().1;
        literal.splice(9..9, guard.0);
        assert!(fine(&literal).is_err(), "a literal context equal to the derived guard");
        let zero = ProofEnv { sealed_inputs: Digest32::ZERO, ..env };
        let mut out = Vec::new();
        let mut slot_sym = |s: u32| image.syms.get(s as usize).copied().ok_or(WireError::Invalid { field: "slot id" });
        assert!(expand_cert(compact, &image.syms[0], &zero, &shared, &mut slot_sym, &sha, &mut out).is_err(), "no inputs, no guard");
    }

    #[test]
    fn one_scoped_certificate_serves_two_apps_and_binds_each() {
        let owner = d(16);
        let scope = d(50);
        let body = |scope: &Digest32| cert(COMPACT_BODY, Coverage::Exact,
            vec![read(OWN_LOWERING, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(3)))], &owner, scope, true);
        let inner = body(&scope);
        let projected = |app: &Digest32, scope: &Digest32, inner: &[u8]| {
            let mut out = PROJECTED.to_le_bytes().to_vec();
            out.extend_from_slice(&scope.0);
            out.extend_from_slice(&projection_seal(app, &owner, scope, &cert_digest(inner, &sha), &sha).0);
            out.extend_from_slice(inner);
            out
        };
        let slot_of = |_: &Digest32| None;
        let expand = |image: &Image, stream: &[u8], span: (u64, u32)| {
            let stamps = image.stamp_rows();
            let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs,
                cert_scopes: image.scope_rows(), common: common_contexts(&sha) };
            let (shared, _) = SharedReads::decode(stream).unwrap();
            let mut out = Vec::new();
            expand_cert(&stream[span.0 as usize..][..span.1 as usize], &owner, &env, &shared,
                &mut |_| Err(WireError::Invalid { field: "slot id" }), &sha, &mut out).map(|()| out)
        };
        let mut streams = Vec::new();
        for app in [d(98), d(99)] {
            let mut image = Image { inputs: app, ..Image::new() };
            // The app's own certificate stays scope 0 beside the shared one.
            let (own, shared) = (body(&app), projected(&app, &scope, &inner));
            let certs = [ProofCert { canonical: &own, owner }, ProofCert { canonical: &shared, owner }];
            image.set_scopes(&certs);
            assert_eq!(image.scopes, [scope]);
            let (stream, spans) = encode_proofs(&certs, &image.proof_inputs(), &slot_of, &sha).unwrap();
            assert_eq!(expand(&image, &stream, spans[0]).unwrap(), own);
            assert_eq!(expand(&image, &stream, spans[1]).unwrap(), shared);
            assert_eq!(cert_digest(&shared, &sha), cert_digest(&inner, &sha), "one identity in every app");
            // Without its scope row the certificate cannot expand; under another it is a different one.
            image.scope_bytes = d(51).0.to_vec();
            assert_ne!(cert_digest(&expand(&image, &stream, spans[1]).unwrap(), &sha), cert_digest(&inner, &sha));
            image.scope_bytes.clear();
            assert!(expand(&image, &stream, spans[1]).is_err());
            streams.push(stream);
        }
        assert_ne!(cert_digest(&body(&d(51)), &sha), cert_digest(&inner, &sha));
        // Another app's projection is refused, and so is a scope the image does not list.
        let image = Image { inputs: d(99), scopes: vec![scope], ..Image::new() };
        let foreign = projected(&d(98), &scope, &inner);
        assert!(encode_proofs(&[ProofCert { canonical: &foreign, owner }], &image.proof_inputs(), &slot_of, &sha).is_err());
        let unlisted = projected(&d(99), &d(51), &body(&d(51)));
        assert!(encode_proofs(&[ProofCert { canonical: &unlisted, owner }], &image.proof_inputs(), &slot_of, &sha).is_err());
        assert_eq!(streams[0], streams[1], "the stream names no app");
    }

    #[test]
    fn varints_are_minimal_and_fit_u32() {
        for v in [0, 1, 127, 128, 300, u32::MAX] {
            let mut out = Vec::new();
            put_varint(v, &mut out).unwrap();
            assert_eq!(varint(&mut WireReader::new(&out)), Ok(v));
        }
        assert!(varint(&mut WireReader::new(&[0x80, 0])).is_err());
        assert!(varint(&mut WireReader::new(&[0xff, 0xff, 0xff, 0xff, 0x1f])).is_err());
        assert!(varint(&mut WireReader::new(&[0x80, 0x80, 0x80, 0x80, 0x80, 1])).is_err());
    }
}
