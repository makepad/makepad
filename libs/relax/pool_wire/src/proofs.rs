//! Compact certificates: the FastProofs stream of a schema-4 image ([`crate::image`]). Each one
//! expands to exactly one canonical certificate, so a reader checks it against the slot's
//! `cert_digest` as `SHA-256(CERT_DOMAIN || expanded)`.
//!
//! ```text
//! stream   shared_count: u32 | shared ends: shared_count x u32 | shared reads | certificates
//! cert     schema: u16 (1, 2 or 4) | stamp: u16 (schemas 2 and 4) | coverage | n: varint | n reads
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
//! digest fact; `owner` is the slot's symbol and the inputs FastLaunch's `sealed_inputs`.
//! Expanded schema-4 reads use the common context tags; schemas 1 and 2 have full reads.

use crate::fast::FastRows;
use crate::frame::Sha256;
use crate::index::{require, Identity};
use crate::record::{BodyFeatureStamp, TargetArch};
use crate::{Digest32, WireError, WireReader, WireWriter};
use alloc::collections::BTreeMap;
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

    fn len(&self) -> usize { if matches!(self, Subject::SelfRef) { 1 } else { 1 + Digest32::LEN } }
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

    fn len(&self) -> usize {
        match self { Fact::Absent => 1, Fact::Digest(_) => 1 + Digest32::LEN, Fact::Bool(_) => 2 }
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

    fn full_len(&self) -> usize { 1 + self.subject.len() + Digest32::LEN + self.fact.len() }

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

/// The replay guard of `reads`, None when the certificate has no replay commitment: inputs,
/// exact coverage and exactly one OwnLowering read, of SelfRef with a digest fact.
fn replay(reads: &[Read], coverage: Coverage, owner: &Digest32, inputs: &Digest32, sha: &dyn Sha256) -> Result<Option<(usize, Digest32)>, WireError> {
    if inputs.is_zero() || coverage != Coverage::Exact { return Ok(None); }
    let mut own = None;
    for (i, r) in reads.iter().enumerate() {
        if r.kind == OWN_LOWERING {
            if own.replace(i).is_some() || r.subject != Subject::SelfRef || !matches!(r.fact, Fact::Digest(_)) { return Ok(None); }
        }
    }
    let Some(index) = own else { return Ok(None) };
    let len: usize = reads.iter().map(Read::full_len).sum();
    let mut bytes = Vec::with_capacity(32 + 3 * 8 + 2 * Digest32::LEN + len);
    bytes.extend_from_slice(b"relax-body-inputs-v1");
    bytes.push(0);
    for part in [owner, inputs] {
        bytes.extend_from_slice(&32u64.to_le_bytes());
        bytes.extend_from_slice(&part.0);
    }
    bytes.extend_from_slice(&(len as u64).to_le_bytes());
    for (i, r) in reads.iter().enumerate() {
        let context = if i == index { Digest32::ZERO } else { r.context.ok_or(WireError::Invalid { field: "replay guard read" })? };
        r.put_full(&context, &mut bytes)?;
    }
    Ok(Some((index, sha.sha256(&bytes))))
}

/// What expanding a certificate needs from its image.
#[derive(Clone, Copy, Debug)]
pub struct ProofEnv<'a> {
    pub feature_stamps: FastRows<'a, (TargetArch, BodyFeatureStamp)>,
    pub sealed_inputs: Digest32,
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
        Ok(&self.area[if i == 0 { 0 } else { self.end(i - 1) }..self.end(i)])
    }
}

/// Appends the canonical certificate `compact` expands to for the slot whose symbol is `owner`.
/// `slot_sym` gives a slot's symbol.
pub fn expand_cert(compact: &[u8], owner: &Digest32, env: &ProofEnv<'_>, shared: &SharedReads<'_>,
    slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<(), WireError> {
    expand_cert_with(compact, owner, env, &mut |i| shared.get(i), slot_sym, sha, out)
}

/// Expand a certificate without pulling unrelated shared reads into memory.
pub fn expand_cert_with<B: AsRef<[u8]>>(compact: &[u8], owner: &Digest32, env: &ProofEnv<'_>,
    shared: &mut dyn FnMut(usize) -> Result<B, WireError>,
    slot_sym: &mut dyn FnMut(u32) -> Result<Digest32, WireError>, sha: &dyn Sha256, out: &mut Vec<u8>) -> Result<(), WireError> {
    let mut r = WireReader::new(compact);
    let schema = r.u16()?;
    let stamp = match schema {
        CERT => None,
        BODY | COMPACT_BODY => Some(env.feature_stamps.get(r.u16()? as usize).map_err(|_| WireError::Invalid { field: "stamp index" })?),
        found => return Err(WireError::BadVersion { found: found.into() }),
    };
    let coverage = Coverage::get(&mut r)?;
    let n = varint(&mut r)? as usize;
    // a read takes at least two bytes
    require(n <= r.remaining() / 2, "certificate reads")?;
    let mut reads = Vec::new();
    reads.try_reserve_exact(n).map_err(|_| WireError::NoRoom { at: 0, need: n })?;
    for _ in 0..n {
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
        reads.push(read);
    }
    r.finish()?;
    let guard = replay(&reads, coverage, owner, &env.sealed_inputs, sha)?;
    let derived = reads.iter().position(|r| r.context.is_none());
    match (guard, derived) {
        (Some((index, guard)), Some(at)) => {
            require(index == at, "replay guard read")?;
            reads[at].context = Some(guard);
        }
        (Some((index, guard)), None) => require(reads[index].context != Some(guard), "literal replay guard")?,
        (None, Some(_)) => return Err(WireError::Invalid { field: "replay guard read" }),
        (None, None) => {}
    }
    out.put_u16(schema)?;
    if let Some((arch, stamp)) = stamp {
        out.put_u16(arch as u16)?;
        stamp.encode(out)?;
    }
    coverage.put(out)?;
    out.put_u32(n as u32)?;
    for read in &reads {
        let context = read.context.ok_or(WireError::Invalid { field: "replay guard read" })?;
        if schema == COMPACT_BODY { read.put_canonical_compact(&context, &env.common, out)?; } else { read.put_full(&context, out)?; }
    }
    Ok(())
}

/// The certificate digest of canonical bytes.
pub fn cert_digest(canonical: &[u8], sha: &dyn Sha256) -> Digest32 {
    let mut bytes = Vec::with_capacity(Identity::CERT_DOMAIN.len() + canonical.len());
    bytes.extend_from_slice(Identity::CERT_DOMAIN);
    bytes.extend_from_slice(canonical);
    sha.sha256(&bytes)
}

/// One certificate to store: its canonical bytes (schema 1, 2 or 4) and its slot's symbol.
#[derive(Clone, Copy, Debug)]
pub struct ProofCert<'a> {
    pub canonical: &'a [u8],
    pub owner: Digest32,
}

struct Parsed {
    schema: u16,
    stamp: Option<u16>,
    coverage: Coverage,
    reads: Vec<Read>,
}

fn parse_canonical(bytes: &[u8], owner: &Digest32, stamps: &[(TargetArch, BodyFeatureStamp)], inputs: &Digest32, common: &[Digest32; 5],
    sha: &dyn Sha256) -> Result<Parsed, WireError> {
    let mut r = WireReader::new(bytes);
    let schema = r.u16()?;
    let stamp = match schema {
        CERT => None,
        BODY | COMPACT_BODY => {
            let stamp = (TargetArch::from_u16(r.u16()?)?, BodyFeatureStamp::decode(&mut r)?);
            let at = stamps.iter().position(|s| *s == stamp).ok_or(WireError::Invalid { field: "certificate stamp" })?;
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
    if let Some((index, guard)) = replay(&reads, coverage, owner, inputs, sha)? {
        if reads[index].context == Some(guard) { reads[index].context = None; }
    }
    Ok(Parsed { schema, stamp, coverage, reads })
}

/// The decoded FastProofs stream of `certs` and each one's span in it ([`encode_sealed_proofs`]
/// without a sealed prefix).
pub fn encode_proofs(certs: &[ProofCert<'_>], stamps: &[(TargetArch, BodyFeatureStamp)], sealed_inputs: Digest32,
    slot_of: &dyn Fn(&Digest32) -> Option<u32>, sha: &dyn Sha256) -> Result<(Vec<u8>, Vec<(u64, u32)>), WireError> {
    encode_sealed_proofs(certs, 0, stamps, sealed_inputs, slot_of, sha)
}

/// The bytes a shared read adds to its table (its end) and to a certificate (marker and index).
const SHARED_END: usize = 4;
const SHARED_REF: usize = 4;

/// A read's key in the encoder's use counts. Colliding reads only lose sharing.
fn read_hash(bytes: &[u8]) -> u64 {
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
pub fn encode_sealed_proofs(certs: &[ProofCert<'_>], sealed: u32, stamps: &[(TargetArch, BodyFeatureStamp)], sealed_inputs: Digest32,
    slot_of: &dyn Fn(&Digest32) -> Option<u32>, sha: &dyn Sha256) -> Result<(Vec<u8>, Vec<(u64, u32)>), WireError> {
    let common = common_contexts(sha);
    let parse = |cert: &ProofCert<'_>| parse_canonical(cert.canonical, &cert.owner, stamps, &sealed_inputs, &common, sha);
    let near = |key: &Digest32| slot_of(key).filter(|&slot| slot < sealed);
    // How often each read is written, by the bytes a sealed certificate or a later one gives it.
    // Certificates are parsed one at a time: only counts, not reads, are held for the whole image.
    let mut uses: BTreeMap<u64, u32> = BTreeMap::new();
    let mut seen = BTreeMap::new();
    let mut firsts = Vec::with_capacity(certs.len());
    let mut bytes = Vec::new();
    for (i, cert) in certs.iter().enumerate() {
        let p = parse(cert)?;
        let key = (cert.canonical, p.reads.iter().any(|r| r.context.is_none()).then_some(cert.owner));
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
        p.coverage.put(&mut body)?;
        put_varint(p.reads.len() as u32, &mut body)?;
        for read in &p.reads {
            bytes.clear();
            read.put_image(&common, slot_of, &mut bytes)?;
            form.clear();
            if (i as u64) < u64::from(sealed) { read.put_image(&common, &near, &mut form)?; } else { form.extend_from_slice(&bytes); }
            let hash = read_hash(&bytes);
            let n = if read.context.is_some() { uses.get(&hash).copied().unwrap_or(0) as usize } else { 0 };
            if n < 2 || (n - 1) * form.len() <= SHARED_END + n * SHARED_REF {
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
                body.put_u8(SHARED)?;
                put_varint(at, &mut body)?;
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
    }

    impl Image {
        fn new() -> Self {
            Self { syms: (1..=6).map(|n| d(n * 16)).collect(), stamps: vec![stamp(1), stamp(7)], inputs: d(99) }
        }

        fn stamp_rows(&self) -> Vec<u8> {
            let mut out = Vec::new();
            for s in &self.stamps { crate::record::TableItem::put(s, &mut out).unwrap(); }
            out
        }

        fn expand_all(&self, stream: &[u8], spans: &[(u64, u32)], owners: &[Digest32]) -> Result<Vec<Digest32>, WireError> {
            let stamps = self.stamp_rows();
            let env = ProofEnv { feature_stamps: FastRows::decode(&stamps)?, sealed_inputs: self.inputs, common: common_contexts(&sha) };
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
        let (stream, spans) = encode_proofs(&input, &image.stamps, image.inputs, &slot_of, &sha).unwrap();
        let mut changed = stream.clone();
        let (reads, start) = SharedReads::decode(&stream).unwrap();
        assert!(!reads.is_empty());
        assert_eq!(spans[0], spans[5]);
        let stamps = image.stamp_rows();
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, common: common_contexts(&sha) };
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
        let (stream, spans) = encode_proofs(&input, &image.stamps, image.inputs, &slot_of, &sha).unwrap();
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
        let open = encode_proofs(&input, &image.stamps, image.inputs, &slot_of, &sha).unwrap();
        let sealed = encode_sealed_proofs(&input, 4, &image.stamps, image.inputs, &slot_of, &sha).unwrap();
        for (stream, spans) in [&open, &sealed] {
            assert_eq!(image.expand_all(stream, spans, &owners).unwrap(), expected);
            assert_eq!(SharedReads::decode(stream).unwrap().0.len(), 11, "each repeated read once, none used once");
        }
        // The cohort's shared read leads the table and names the slot past it by its symbol, so
        // replaying the cohort asks for no cold slot. Later certificates use the same copy.
        let (stream, spans) = &sealed;
        let stamps = image.stamp_rows();
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, common };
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
        let env = ProofEnv { feature_stamps: FastRows::decode(&stamps).unwrap(), sealed_inputs: image.inputs, common };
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
            v.extend_from_slice(&[0, n]);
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
        let (stream, spans) = encode_proofs(&[ProofCert { canonical: &guarded, owner: image.syms[0] }], &image.stamps, image.inputs,
            &slot_of, &sha).unwrap();
        let compact = &stream[spans[0].0 as usize..];
        assert_eq!(compact.len(), 2 + 2 + 1 + 1 + 3 + 32, "the guard is derived, not stored");
        assert_eq!(cert_digest(&expand(compact, &image.syms[0]).unwrap(), &sha), cert_digest(&guarded, &sha));
        let mut literal = compact.to_vec();
        literal[6] = OWN_LOWERING;
        let guard = replay(&[read(OWN_LOWERING, Subject::SelfRef, Digest32::ZERO, Fact::Digest(d(3)))], Coverage::Exact, &image.syms[0],
            &image.inputs, &sha).unwrap().unwrap().1;
        literal.splice(8..8, guard.0);
        assert!(fine(&literal).is_err(), "a literal context equal to the derived guard");
        let zero = ProofEnv { sealed_inputs: Digest32::ZERO, ..env };
        let mut out = Vec::new();
        let mut slot_sym = |s: u32| image.syms.get(s as usize).copied().ok_or(WireError::Invalid { field: "slot id" });
        assert!(expand_cert(compact, &image.syms[0], &zero, &shared, &mut slot_sym, &sha, &mut out).is_err(), "no inputs, no guard");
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
