//! One dictionary per frame. Strings and path fields refer to a trailer
//! of distinct byte strings. For paths, terms and signatures a zero defines
//! the next entry inline and a positive ID reuses it. All IDs follow first
//! use in wire order, independent of hash table order.
#![forbid(unsafe_code)]

use super::{codec::{bytes, put_bytes, Wire}, DefPath, Error, Signature, TermBytes, TermData};
use crate::cache::pool_symbols::DefBytes;
use relax_base::fxhash::{FxHasher, HashMap};
use relax_pool_wire::WireReader;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub(super) struct Pack {
    atoms: HashMap<Box<[u8]>, u32>,
    pub table: Vec<u8>,
    framed: bool,
    paths: HashMap<DefPath, u32>,
    terms: HashMap<TermBytes, u32>,
    signatures: HashMap<Arc<Signature>, u32>,
}

#[derive(Default)]
pub(super) struct Unpack {
    atoms: Option<Arc<Atoms>>,
    paths: Vec<DefPath>,
    terms: Vec<TermBytes>,
    signatures: Vec<Arc<Signature>>,
}

fn index(mut n: u32, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

#[inline]
fn reference<T: Clone>(r: &mut WireReader<'_>, table: &[T]) -> Result<Option<T>, Error> {
    let mut n = 0u32;
    for shift in (0..32).step_by(7) {
        let b = r.u8()?;
        if shift == 28 && b > 15 { return Err(Error::Overflow); }
        n |= u32::from(b & 127) << shift;
        if b < 128 {
            if shift != 0 && b == 0 { return Err(Error::Corrupt("noncanonical index")); }
            if n == 0 { return Ok(None); }
            return table.get(n as usize - 1).cloned().map(Some).ok_or(Error::Corrupt("dictionary index"));
        }
    }
    Err(Error::Overflow)
}

fn next(len: usize) -> Result<u32, Error> {
    u32::try_from(len).ok().and_then(|n| n.checked_add(1)).ok_or(Error::Overflow)
}

impl Pack {
    pub fn framed() -> Self { Self { framed: true, ..Self::default() } }

    fn intern(&mut self, value: &[u8]) -> Result<u32, Error> {
        if let Some(&id) = self.atoms.get(value) { return Ok(id); }
        let id = next(self.atoms.len())?;
        self.atoms.insert(value.into(), id);
        put_bytes(value, &mut self.table)?;
        Ok(id)
    }

    pub fn atom(&mut self, value: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        if !self.framed { return put_bytes(value, out); }
        index(self.intern(value)?, out);
        Ok(())
    }
}

struct Atoms {
    data: Box<[u8]>,
    ranges: Vec<std::ops::Range<usize>>,
    hashes: Vec<u64>,
}

impl Atoms {
    fn get(&self, id: usize) -> &[u8] { &self.data[self.ranges[id].clone()] }
}

impl Unpack {
    pub fn new(data: &[u8]) -> Result<Self, Error> {
        let mut r = WireReader::new(data);
        let mut ranges = Vec::new();
        let mut hashes = Vec::new();
        let mut unique = relax_base::fxhash::HashSet::default();
        while r.remaining() != 0 {
            let value = bytes(&mut r)?;
            if !unique.insert(value) { return Err(Error::DuplicateKey); }
            hashes.push(atom_hash(value));
            ranges.push(r.position() - value.len()..r.position());
        }
        Ok(Self { atoms: Some(Arc::new(Atoms { data: data.into(), ranges, hashes })), ..Self::default() })
    }

    pub fn atom<'a, 'b: 'a>(&'a self, r: &mut WireReader<'b>) -> Result<&'a [u8], Error> {
        let Some(atoms) = &self.atoms else { return bytes(r); };
        let range = reference(r, &atoms.ranges)?.ok_or(Error::Corrupt("dictionary index"))?;
        Ok(&atoms.data[range])
    }
}

/// Keep a cold path as its validated field operands. The pool spelling is
/// needed only for a structural comparison or binding outside the segment.
pub struct PathData {
    hash: u64,
    pool: OnceLock<DefBytes>,
    atoms: Option<Arc<Atoms>>,
    fields: Box<[u8]>,
}

fn field_id(field: &[u8]) -> usize {
    u32::from_le_bytes([field[1], field[2], field[3], field[4]]) as usize
}

fn atom_hash(value: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    value.hash(&mut h);
    h.finish()
}

impl PathData {
    pub fn from_pool(path: DefBytes) -> Result<Self, Error> {
        if path.0.is_empty() { return Err(Error::Corrupt("empty path")); }
        let hash = if path.0[0] == 0 {
            let mut r = WireReader::new(&path.0);
            let mut h = FxHasher::default();
            while r.remaining() != 0 {
                h.write_u8(r.u8()?);
                h.write_u64(atom_hash(bytes(&mut r)?));
            }
            h.finish()
        } else { atom_hash(&path.0) };
        Ok(Self { hash, pool: OnceLock::from(path), atoms: None, fields: Box::default() })
    }
}

impl std::ops::Deref for PathData {
    type Target = DefBytes;
    fn deref(&self) -> &DefBytes {
        self.pool.get_or_init(|| {
            let atoms = self.atoms.as_ref().unwrap();
            let mut path = Vec::new();
            for field in self.fields.chunks_exact(5) {
                let value = atoms.get(field_id(field));
                path.push(field[0]);
                path.extend_from_slice(&(value.len() as u64).to_le_bytes());
                path.extend_from_slice(value);
            }
            DefBytes(path.into())
        })
    }
}

impl std::fmt::Debug for PathData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}
impl PartialEq for PathData {
    fn eq(&self, other: &Self) -> bool {
        if self.hash != other.hash { return false; }
        // Each frame has exactly one ID per distinct atom. Only IDs in
        // the same frame are directly comparable.
        match (&self.atoms, &other.atoms) {
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => self.fields == other.fields,
            _ => self.0 == other.0,
        }
    }
}
impl Eq for PathData {}
impl PartialOrd for PathData {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}
impl Ord for PathData {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { self.0.cmp(&other.0) }
}
impl Hash for PathData {
    fn hash<H: Hasher>(&self, state: &mut H) { state.write_u64(self.hash); }
}

macro_rules! shared {
    ($value:ty, $table:ident) => {
        impl Wire for Arc<$value> {
            const MIN: usize = 1;

            fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
                use std::collections::hash_map::Entry;
                let len = dict.$table.len();
                match dict.$table.entry(self.clone()) {
                    Entry::Occupied(entry) => {
                        index(*entry.get(), out);
                        return Ok(());
                    }
                    Entry::Vacant(entry) => { entry.insert(next(len)?); }
                }
                out.push(0);
                self.as_ref().write(out, dict)
            }

            fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
                if let Some(value) = reference(r, &dict.$table)? { return Ok(value); }
                let value = Self::new(<$value>::read(r, dict)?);
                dict.$table.push(value.clone());
                Ok(value)
            }
        }
    }
}

shared!(PathData, paths);
shared!(TermData, terms);
shared!(Signature, signatures);

impl Wire for PathData {
    const MIN: usize = 9;

    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        if !dict.framed { return put_bytes(&self.0, out); }
        // DefPathId is a sequence of (tag, counted bytes). Keep every tag,
        // literal boundary, impl twin and block ordinal. An opaque pool leaf
        // has no domain field and is one atom.
        if self.0[0] != 0 {
            out.extend_from_slice(&0u64.to_le_bytes());
            return dict.atom(&self.0, out);
        }
        let start = out.len();
        out.extend_from_slice(&0u64.to_le_bytes());
        let mut fields = WireReader::new(&self.0);
        while fields.remaining() != 0 {
            out.push(fields.u8()?);
            let id = dict.intern(bytes(&mut fields)?)?;
            out.extend_from_slice(&(id - 1).to_le_bytes());
        }
        let n = (out.len() - start - 8) as u64;
        out[start..start + 8].copy_from_slice(&n.to_le_bytes());
        Ok(())
    }

    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let fields = bytes(r)?;
        let Some(atoms) = &dict.atoms else { return Self::from_pool(DefBytes(fields.into())); };
        if fields.is_empty() {
            let atom = dict.atom(r)?;
            if atom.is_empty() || atom[0] == 0 { return Err(Error::Corrupt("opaque path")); }
            return Self::from_pool(DefBytes(atom.into()));
        }
        if fields.len() % 5 != 0 || fields[0] != 0 { return Err(Error::Corrupt("path fields")); }
        let mut len = 0usize;
        let mut hash = FxHasher::default();
        for field in fields.chunks_exact(5) {
            let id = field_id(field);
            let value = atoms.ranges.get(id).ok_or(Error::Corrupt("path index"))?;
            hash.write_u8(field[0]);
            hash.write_u64(atoms.hashes[id]);
            len = len.checked_add(9 + value.len()).ok_or(Error::Overflow)?;
        }
        if len > isize::MAX as usize { return Err(Error::Overflow); }
        Ok(Self { hash: hash.finish(), pool: OnceLock::new(), atoms: Some(atoms.clone()), fields: fields.into() })
    }
}

impl Wire for TermData {
    const MIN: usize = 17;

    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        if self.code.is_empty() { return Err(Error::Corrupt("empty term")); }
        put_bytes(&self.code, out)?;
        self.paths.write(out, dict)
    }

    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let code = bytes(r)?;
        if code.is_empty() { return Err(Error::Corrupt("empty term")); }
        Ok(Self { code: code.into(), paths: Vec::read(r, dict)? })
    }
}
