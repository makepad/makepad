#![forbid(unsafe_code)]
use crate::{
    key::MAX_KEY_DEPTH, schema::{CodecResult, Reader, Writer}, IdbError, IdbKey, KeyPath,
};
use makepad_network::digest::sha256_hash;
use makepad_web_paged_store::{BlobId, BlobInfo, BlobPin, ReadSnapshot, WriteTx};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const EXTERNAL_BLOB_THRESHOLD: usize = 16 * 1024;
const HAS_EXTERNAL_BLOBS: u8 = 1;

/// A structured clone graph. Storage workers can retain sidecars with
/// `IdbValue<IdbBlob>` while self-contained values own every byte.
#[derive(Clone, Debug, PartialEq)]
pub struct IdbValue<B = Vec<u8>> {
    pub root: IdbAtom,
    pub nodes: Vec<IdbNode<B>>,
}

/// Blob payload returned by [`decode_pinned_value`]. A pin can be moved to a
/// reader independently of the snapshot and of the rest of the graph.
#[derive(Clone)]
pub enum IdbBlob {
    Inline(Vec<u8>),
    Paged(BlobPin),
}

impl From<Vec<u8>> for IdbBlob {
    fn from(bytes: Vec<u8>) -> Self { Self::Inline(bytes) }
}

impl std::fmt::Debug for IdbBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inline(bytes) => write!(f, "Inline({} bytes)", bytes.len()),
            Self::Paged(pin) => write!(f, "Paged({} bytes)", pin.len()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum IdbAtom {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(Vec<u16>),
    BigInt { negative: bool, bytes: Vec<u8> },
    Ref(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum IdbNode<B = Vec<u8>> {
    Object(Vec<(String, IdbAtom)>),
    Array { len: u32, entries: Vec<(u32, IdbAtom)>, props: Vec<(String, IdbAtom)> },
    Date(f64),
    Buffer(Vec<u8>),
    View { kind: Option<u8>, buffer: u32, offset: u32, len: u32 },
    Map(Vec<(IdbAtom, IdbAtom)>),
    Set(Vec<IdbAtom>),
    RegExp { pattern: String, flags: String },
    Boxed(IdbAtom),
    Error { name: String, message: String, cause: Option<IdbAtom> },
    Blob { mime: String, bytes: B, name: Option<String>, last_modified: i64 },
    Geometry { kind: u8, values: Vec<f64> },
    ImageData { width: u32, height: u32, space: String, pixels: u32 },
    FileList(Vec<u32>),
}

impl From<IdbAtom> for IdbValue {
    fn from(root: IdbAtom) -> Self { Self { root, nodes: Vec::new() } }
}

trait BlobSource {
    fn inline(&self) -> Option<&[u8]>;
    fn write_to(&self, out: &mut Writer) -> CodecResult<()>;
}

impl BlobSource for Vec<u8> {
    fn inline(&self) -> Option<&[u8]> { Some(self) }
    fn write_to(&self, out: &mut Writer) -> CodecResult<()> { out.bytes(self) }
}

impl BlobSource for IdbBlob {
    fn inline(&self) -> Option<&[u8]> { None }
    fn write_to(&self, out: &mut Writer) -> CodecResult<()> {
        match self {
            Self::Inline(bytes) => out.bytes(bytes),
            Self::Paged(pin) => {
                let len = usize::try_from(pin.len()).map_err(|_| IdbError::QuotaExceededError)?;
                out.count(len)?;
                let start = out.0.len();
                out.0.try_reserve(len).map_err(|_| IdbError::QuotaExceededError)?;
                out.0.resize(start + len, 0);
                pin.read_exact_at(&mut out.0[start..], 0)?;
                Ok(())
            }
        }
    }
}

/// Write directly into the IPC frame while holding the sidecar pins.
pub(crate) fn write_reply_value(value: &IdbValue<IdbBlob>, w: &mut Writer) -> CodecResult<()> {
    let start = w.0.len();
    w.u32(0);
    w.0.extend_from_slice(b"IDBV02\0");
    w.atom(&value.root)?;
    w.count(value.nodes.len())?;
    for node in &value.nodes { w.node(node, &mut |_| Ok(None))?; }
    let len = u32::try_from(w.0.len() - start - 4).map_err(|_| IdbError::QuotaExceededError)?;
    w.0[start..start + 4].copy_from_slice(&len.to_le_bytes());
    Ok(())
}

pub(crate) fn read_reply_value(bytes: &[u8]) -> CodecResult<IdbValue<IdbBlob>> {
    decode_record(bytes, |_, _| Err(IdbError::DataError))
}

impl Writer {
    fn atom(&mut self, a: &IdbAtom) -> CodecResult<()> {
        match a {
            IdbAtom::Undefined => self.u8(0),
            IdbAtom::Null => self.u8(1),
            IdbAtom::Bool(false) => self.u8(2),
            IdbAtom::Bool(true) => self.u8(3),
            IdbAtom::Number(n) => { self.u8(4); self.u64(n.to_bits()); }
            IdbAtom::String(s) => {
                self.u8(5);
                self.utf16(s)?;
            }
            IdbAtom::BigInt { negative, bytes } => {
                self.u8(6); self.u8((*negative).into()); self.bytes(bytes)?;
            }
            IdbAtom::Ref(i) => { self.u8(7); self.u32(*i); }
        }
        Ok(())
    }

    fn props(&mut self, props: &[(String, IdbAtom)]) -> CodecResult<()> {
        self.count(props.len())?;
        for (k, v) in props { self.bytes(k.as_bytes())?; self.atom(v)?; }
        Ok(())
    }

    fn node<B: BlobSource>(&mut self, node: &IdbNode<B>, external: &mut impl FnMut(&[u8]) -> CodecResult<Option<BlobId>>) -> CodecResult<()> {
        match node {
            IdbNode::Object(props) => { self.u8(0); self.props(props)?; }
            IdbNode::Array { len, entries, props } => {
                self.u8(1); self.u32(*len); self.count(entries.len())?;
                for (i, v) in entries { self.u32(*i); self.atom(v)?; }
                self.props(props)?;
            }
            IdbNode::Date(n) => { self.u8(2); self.u64(n.to_bits()); }
            IdbNode::Buffer(b) => { self.u8(3); self.bytes(b)?; }
            IdbNode::View { kind, buffer, offset, len } => {
                self.u8(4); self.u8(kind.unwrap_or(255)); self.u32(*buffer); self.u32(*offset); self.u32(*len);
            }
            IdbNode::Map(pairs) => {
                self.u8(5); self.count(pairs.len())?;
                for (k, v) in pairs { self.atom(k)?; self.atom(v)?; }
            }
            IdbNode::Set(values) => {
                self.u8(6); self.count(values.len())?;
                for v in values { self.atom(v)?; }
            }
            IdbNode::RegExp { pattern, flags } => {
                self.u8(7); self.bytes(pattern.as_bytes())?; self.bytes(flags.as_bytes())?;
            }
            IdbNode::Boxed(a) => { self.u8(8); self.atom(a)?; }
            IdbNode::Error { name, message, cause } => {
                self.u8(9); self.bytes(name.as_bytes())?; self.bytes(message.as_bytes())?;
                self.u8(cause.is_some().into());
                if let Some(v) = cause { self.atom(v)?; }
            }
            IdbNode::Geometry { kind, values } => {
                self.u8(12); self.u8(*kind); self.count(values.len())?;
                for value in values { self.u64(value.to_bits()); }
            }
            IdbNode::ImageData { width, height, space, pixels } => {
                self.u8(13); self.u32(*width); self.u32(*height); self.bytes(space.as_bytes())?; self.u32(*pixels);
            }
            IdbNode::FileList(files) => {
                self.u8(14); self.count(files.len())?;
                for &file in files { self.u32(file); }
            }
            IdbNode::Blob { mime, bytes, name, last_modified } => {
                let external_bytes = bytes.inline().filter(|b| b.len() > EXTERNAL_BLOB_THRESHOLD);
                let id = external_bytes.map(&mut *external).transpose()?.flatten();
                self.u8(if id.is_some() { 11 } else { 10 });
                self.bytes(mime.as_bytes())?;
                if let Some(id) = id {
                    self.0[6] |= HAS_EXTERNAL_BLOBS;
                    self.0.extend(id);
                    self.u64(external_bytes.unwrap().len() as u64);
                } else {
                    bytes.write_to(self)?;
                }
                self.u8(name.is_some().into());
                if let Some(s) = name { self.bytes(s.as_bytes())?; }
                self.u64(*last_modified as u64);
            }
        }
        Ok(())
    }
}

impl Reader<'_> {
    fn atom(&mut self) -> CodecResult<IdbAtom> {
        Ok(match self.u8()? {
            0 => IdbAtom::Undefined,
            1 => IdbAtom::Null,
            2 => IdbAtom::Bool(false),
            3 => IdbAtom::Bool(true),
            4 => IdbAtom::Number(f64::from_bits(self.u64()?)),
            5 => IdbAtom::String(self.utf16()?),
            6 => IdbAtom::BigInt { negative: self.bool()?, bytes: self.bytes()?.to_vec() },
            7 => IdbAtom::Ref(self.u32()?),
            _ => return Err(IdbError::DataError),
        })
    }

    fn props(&mut self) -> CodecResult<Vec<(String, IdbAtom)>> {
        self.list(|r| Ok((r.string()?, r.atom()?)))
    }

    fn node<B: From<Vec<u8>>>(
        &mut self, external: &mut impl FnMut(BlobId, u64) -> CodecResult<Option<B>>,
    ) -> CodecResult<IdbNode<B>> {
        Ok(match self.u8()? {
            0 => IdbNode::Object(self.props()?),
            1 => IdbNode::Array { len: self.u32()?, entries: self.list(|r| Ok((r.u32()?, r.atom()?)))?, props: self.props()? },
            2 => IdbNode::Date(f64::from_bits(self.u64()?)),
            3 => IdbNode::Buffer(self.bytes()?.to_vec()),
            4 => {
                let tag = self.u8()?;
                IdbNode::View { kind: (tag != 255).then_some(tag), buffer: self.u32()?, offset: self.u32()?, len: self.u32()? }
            }
            5 => IdbNode::Map(self.list(|r| Ok((r.atom()?, r.atom()?)))?),
            6 => IdbNode::Set(self.list(Self::atom)?),
            7 => IdbNode::RegExp { pattern: self.string()?, flags: self.string()? },
            8 => IdbNode::Boxed(self.atom()?),
            9 => IdbNode::Error { name: self.string()?, message: self.string()?, cause: self.bool()?.then(|| self.atom()).transpose()? },
            12 => IdbNode::Geometry { kind: self.u8()?, values: self.list(|r| Ok(f64::from_bits(r.u64()?)))? },
            13 => IdbNode::ImageData { width: self.u32()?, height: self.u32()?, space: self.string()?, pixels: self.u32()? },
            14 => IdbNode::FileList(self.list(Self::u32)?),
            tag @ (10 | 11) => {
                let mime = self.string()?;
                let (bytes, len) = if tag == 10 {
                    let bytes = self.bytes()?;
                    (Some(bytes.to_vec().into()), bytes.len() as u64)
                } else {
                    let id = self.take(32)?.try_into().unwrap();
                    let len = self.u64()?;
                    if len <= EXTERNAL_BLOB_THRESHOLD as u64 { return Err(IdbError::DataError); }
                    (external(id, len)?, len)
                };
                let name = self.bool()?.then(|| self.string()).transpose()?;
                let last_modified = self.u64()? as i64;
                if let Some(bytes) = bytes {
                    IdbNode::Blob { mime, bytes, name, last_modified }
                } else {
                    // Index maintenance only needs the properties observable by a key path.
                    let props = ["size", "type", "name", "lastModified"].into_iter().filter_map(|part| {
                        blob_property(part, len, &mime, name.as_deref(), last_modified).map(|value| (part.into(), value))
                    });
                    IdbNode::Object(props.collect())
                }
            }
            _ => return Err(IdbError::DataError),
        })
    }
}

fn blob_property(part: &str, len: u64, mime: &str, name: Option<&str>, last_modified: i64) -> Option<IdbAtom> {
    Some(match part {
        "size" => IdbAtom::Number(len as f64),
        "type" => IdbAtom::String(mime.encode_utf16().collect()),
        "name" => IdbAtom::String(name?.encode_utf16().collect()),
        "lastModified" if name.is_some() => IdbAtom::Number(last_modified as f64),
        _ => return None,
    })
}

fn encode_record(value: &IdbValue, mut external: impl FnMut(&[u8]) -> CodecResult<Option<BlobId>>) -> CodecResult<Vec<u8>> {
    value.validate()?;
    let mut w = Writer(b"IDBV02\0".to_vec());
    w.atom(&value.root)?;
    w.count(value.nodes.len())?;
    for node in &value.nodes { w.node(node, &mut external)?; }
    Ok(w.0)
}

fn decode_record<B: From<Vec<u8>>>(
    bytes: &[u8], mut external: impl FnMut(BlobId, u64) -> CodecResult<Option<B>>,
) -> CodecResult<IdbValue<B>> {
    let mut r = Reader(bytes);
    let flags = match r.take(6)? {
        b"IDBV01" => 0,
        b"IDBV02" => r.u8()?,
        _ => return Err(IdbError::DataError),
    };
    let mut observed = 0;
    let mut blob = |id, len| {
        if flags != HAS_EXTERNAL_BLOBS { return Err(IdbError::DataError); }
        observed = HAS_EXTERNAL_BLOBS;
        external(id, len)
    };
    let value = IdbValue { root: r.atom()?, nodes: r.list(|r| r.node(&mut blob))? };
    r.end()?;
    if flags != observed { return Err(IdbError::DataError); }
    value.validate()?;
    Ok(value)
}

/// A self-contained clone, independent of any database.
pub fn encode_value(value: &IdbValue) -> CodecResult<Vec<u8>> {
    encode_record(value, |_| Ok(None))
}

pub fn decode_value(bytes: &[u8]) -> CodecResult<IdbValue> {
    decode_record(bytes, |_, _| Err(IdbError::DataError))
}

fn check_pin(pin: &BlobPin, id: BlobId, len: u64) -> CodecResult<()> {
    if pin.id() != id || pin.len() != len { return Err(IdbError::UnknownError); }
    Ok(())
}

/// Decode a stored record on a storage worker, using the snapshot it came from.
/// Pinning verifies each distinct sidecar once. No payload vector is allocated
/// for a sidecar, and the pins keep it readable after the record is deleted.
pub fn decode_pinned_value(bytes: &[u8], snapshot: &ReadSnapshot) -> CodecResult<IdbValue<IdbBlob>> {
    pinned_value(bytes, |id| snapshot.pin_blob(id))
}

pub(crate) fn pinned_value(
    bytes: &[u8], mut pin: impl FnMut(BlobId) -> makepad_web_paged_store::Result<BlobPin>,
) -> CodecResult<IdbValue<IdbBlob>> {
    use std::collections::btree_map::Entry;
    let mut pins = BTreeMap::new();
    decode_record(bytes, |id, len| {
        let pin = match pins.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(pin(id)?),
        };
        check_pin(pin, id, len)?;
        Ok(Some(IdbBlob::Paged(pin.clone())))
    })
}

pub(crate) fn load_value(bytes: &[u8], mut pin: impl FnMut(BlobId) -> makepad_web_paged_store::Result<BlobPin>) -> CodecResult<IdbValue> {
    decode_record(bytes, |id, len| {
        let pin = pin(id)?;
        check_pin(&pin, id, len)?;
        let len = usize::try_from(len).map_err(|_| IdbError::QuotaExceededError)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| IdbError::QuotaExceededError)?;
        bytes.resize(len, 0);
        pin.read_exact_at(&mut bytes, 0)?;
        Ok(Some(bytes))
    })
}

/// Only for key extraction. This projection never opens sidecar files.
pub(crate) fn index_value(bytes: &[u8]) -> CodecResult<IdbValue> {
    decode_record(bytes, |_, _| Ok(None))
}

/// Count each serialized Blob node once, regardless of the number of graph aliases.
pub(crate) fn count_blobs(bytes: &[u8], counts: &mut BTreeMap<BlobId, BlobInfo>) -> CodecResult<IdbValue> {
    decode_record(bytes, |id, byte_len| {
        let info = counts.entry(id).or_insert(BlobInfo { refcount: 0, byte_len });
        if info.byte_len != byte_len { return Err(IdbError::DataError); }
        info.refcount = info.refcount.checked_add(1).ok_or(IdbError::DataError)?;
        Ok(None)
    })
}

pub(crate) fn store_value(tx: &mut WriteTx<'_>, value: &IdbValue) -> CodecResult<Vec<u8>> {
    replace_value(tx, value, None, usize::MAX)
}

/// Must run in the same statement as the record and index mutations. Matching
/// digests keep their original references, so an overwrite needn't restage them.
pub(crate) fn replace_value(
    tx: &mut WriteTx<'_>, value: &IdbValue, old: Option<&[u8]>, mut remaining: usize,
) -> CodecResult<Vec<u8>> {
    let mut prior = BTreeMap::new();
    if let Some(bytes) = old.filter(|b| !b.starts_with(b"IDBV02\0")) {
        count_blobs(bytes, &mut prior)?;
    }
    let record = encode_record(value, |bytes| {
        // The inline-equivalent record has a u32 length and payload in place of
        // the digest and u64 length. Count every node against the record limit.
        remaining = remaining.checked_sub(bytes.len() - 36).ok_or(IdbError::QuotaExceededError)?;
        let id = sha256_hash(bytes);
        if let Some(info) = prior.get_mut(&id).filter(|info| info.refcount != 0) {
            if info.byte_len != bytes.len() as u64 { return Err(IdbError::DataError); }
            info.refcount -= 1;
        } else {
            tx.stage_blob_from(id, bytes.len() as u64, bytes)?;
        }
        Ok(Some(id))
    })?;
    if record.len() > remaining { return Err(IdbError::QuotaExceededError); }
    for (id, info) in prior {
        for _ in 0..info.refcount { tx.dec_blob_ref(id)?; }
    }
    Ok(record)
}

pub(crate) fn release_value(tx: &mut WriteTx<'_>, bytes: &[u8]) -> CodecResult<()> {
    if bytes.starts_with(b"IDBV02\0") { return Ok(()); }
    decode_record::<Vec<u8>>(bytes, |id, _| {
        tx.dec_blob_ref(id)?;
        Ok(None)
    })?;
    Ok(())
}

impl<B> IdbValue<B> {
    fn view_bytes(&self, kind: Option<u8>, buffer: u32, offset: u32, len: u32) -> Option<&[u8]> {
        let IdbNode::Buffer(bytes) = self.nodes.get(buffer as usize)? else { return None };
        let width = match kind {
            None | Some(0..=2) => 1,
            Some(3 | 4 | 11) => 2,
            Some(5..=7) => 4,
            Some(8..=10) => 8,
            _ => return None,
        };
        let offset = offset as usize;
        if offset % width != 0 { return None; }
        bytes.get(offset..offset.checked_add((len as usize).checked_mul(width)?)?)
    }

    fn validate(&self) -> CodecResult<()> {
        let atom = |a: &IdbAtom| !matches!(a, IdbAtom::Ref(i) if *i as usize >= self.nodes.len());
        let properties = |props: &[(String, IdbAtom)]| {
            let mut names = BTreeSet::new();
            props.iter().all(|(name, value)| names.insert(name) && atom(value))
        };
        if !atom(&self.root) { return Err(IdbError::DataCloneError); }
        for n in &self.nodes {
            let valid = match n {
                IdbNode::Array { len, entries, props } => {
                    properties(props) && entries.windows(2).all(|p| p[0].0 < p[1].0)
                        && entries.iter().all(|(i, v)| i < len && atom(v))
                        && props.iter().all(|(k, _)| k != "length" && !array_index(k))
                }
                IdbNode::Object(props) => properties(props),
                IdbNode::View { kind, buffer, offset, len } => self.view_bytes(*kind, *buffer, *offset, *len).is_some(),
                IdbNode::Map(pairs) => pairs.iter().all(|(k, v)| atom(k) && atom(v)),
                IdbNode::Set(values) => values.iter().all(&atom),
                IdbNode::Boxed(value) => matches!(value, IdbAtom::Bool(_) | IdbAtom::Number(_) | IdbAtom::String(_) | IdbAtom::BigInt { .. }),
                IdbNode::Error { cause, .. } => cause.as_ref().is_none_or(&atom),
                IdbNode::Geometry { kind, values } => match kind {
                    0..=3 => values.len() == 4,
                    4 => values.len() == 16,
                    5 | 6 => (values.len() == 7 && values[0] == 1.) || (values.len() == 17 && values[0] == 0.),
                    _ => false,
                },
                IdbNode::ImageData { width, height, pixels, .. } => {
                    let count = width.checked_mul(*height).and_then(|n| n.checked_mul(4));
                    matches!(self.nodes.get(*pixels as usize), Some(IdbNode::View { kind: Some(2 | 11), len, .. })
                        if *len != 0 && Some(*len) == count)
                }
                // During index maintenance external files can be represented by
                // just their key-path properties. Recheck the File brand on restore.
                IdbNode::FileList(files) => files.iter().all(|&id| matches!(self.nodes.get(id as usize),
                    Some(IdbNode::Blob { name: Some(_), .. } | IdbNode::Object(_)))),
                _ => true,
            };
            if !valid { return Err(IdbError::DataCloneError); }
        }
        Ok(())
    }
}

impl IdbValue {
    fn push(&mut self, node: IdbNode) -> IdbAtom {
        let idx = self.nodes.len() as u32;
        self.nodes.push(node);
        IdbAtom::Ref(idx)
    }

    fn add_key(&mut self, key: &IdbKey) -> IdbAtom {
        match key {
            IdbKey::Number(n) => IdbAtom::Number(*n),
            IdbKey::Date(n) => self.push(IdbNode::Date(*n)),
            IdbKey::String(s) => IdbAtom::String(s.clone()),
            IdbKey::Binary(bytes) => self.push(IdbNode::Buffer(bytes.clone())),
            IdbKey::Array(keys) => {
                let entries = keys.iter().enumerate().map(|(i, k)| (i as u32, self.add_key(k))).collect();
                self.push(IdbNode::Array { len: keys.len() as u32, entries, props: Vec::new() })
            }
        }
    }

    pub fn from_key(key: &IdbKey) -> Self {
        let mut v = Self::from(IdbAtom::Undefined);
        v.root = v.add_key(key);
        v
    }

    fn key(&self, atom: &IdbAtom, seen: &mut BTreeSet<u32>, depth: usize, remaining: &mut usize) -> CodecResult<IdbKey> {
        // Charge before copying each alias. Strings and binary keys escape every zero
        // byte, in addition to the tag and the two-byte terminator.
        let mut charge = |n: usize| {
            *remaining = remaining.checked_sub(n).ok_or(IdbError::QuotaExceededError)?;
            Ok::<_, IdbError>(())
        };
        let binary = |b: &[u8]| 3 + b.len() + b.iter().filter(|&&byte| byte == 0).count();
        match atom {
            IdbAtom::Number(n) if !n.is_nan() => { charge(9)?; Ok(IdbKey::Number(*n)) }
            IdbAtom::String(s) => {
                let zeros = s.iter().flat_map(|u| u.to_be_bytes()).filter(|&b| b == 0).count();
                charge(3 + 2 * s.len() + zeros)?;
                Ok(IdbKey::String(s.clone()))
            }
            IdbAtom::Ref(id) => match self.nodes.get(*id as usize) {
                Some(IdbNode::Date(n)) if !n.is_nan() => { charge(9)?; Ok(IdbKey::Date(*n)) }
                Some(IdbNode::Buffer(b)) => { charge(binary(b))?; Ok(IdbKey::Binary(b.clone())) }
                Some(IdbNode::View { kind, buffer, offset, len }) => {
                    let b = self.view_bytes(*kind, *buffer, *offset, *len).ok_or(IdbError::DataError)?;
                    charge(binary(b))?;
                    Ok(IdbKey::Binary(b.to_vec()))
                }
                // IndexedDB §7.4 keeps arrays in the seen set across siblings.
                Some(IdbNode::Array { len, entries, .. }) if depth < MAX_KEY_DEPTH && seen.insert(*id) => {
                    if entries.len() != *len as usize { return Err(IdbError::DataError); }
                    charge(2)?;
                    let keys = entries.iter().enumerate().map(|(i, (index, v))| {
                        if *index as usize != i { return Err(IdbError::DataError); }
                        self.key(v, seen, depth + 1, remaining)
                    }).collect::<CodecResult<Vec<_>>>();
                    Ok(IdbKey::Array(keys?))
                }
                _ => Err(IdbError::DataError),
            },
            _ => Err(IdbError::DataError),
        }
    }

    pub fn to_key(&self, mut budget: usize) -> Result<IdbKey, IdbError> {
        self.key(&self.root, &mut BTreeSet::new(), 0, &mut budget)
    }

    fn property<'a>(&'a self, path: &str) -> Option<Cow<'a, IdbAtom>> {
        let mut atom = Cow::Borrowed(&self.root);
        if path.is_empty() { return Some(atom); }
        for part in path.split('.') {
            let node = match atom.as_ref() {
                IdbAtom::String(s) if part == "length" => {
                    atom = Cow::Owned(IdbAtom::Number(s.len() as f64));
                    continue;
                }
                IdbAtom::Ref(i) => self.nodes.get(*i as usize)?,
                _ => return None,
            };
            atom = match node {
                IdbNode::Array { len, .. } if part == "length" => Cow::Owned(IdbAtom::Number(*len as f64)),
                IdbNode::Object(props) | IdbNode::Array { props, .. } =>
                    Cow::Borrowed(&props.iter().find(|(k, _)| k == part)?.1),
                IdbNode::Blob { bytes, mime, name, last_modified } => Cow::Owned(
                    blob_property(part, bytes.len() as u64, mime, name.as_deref(), *last_modified)?
                ),
                _ => return None,
            };
        }
        Some(atom)
    }

    pub fn extract_key(&self, path: &KeyPath, mut budget: usize) -> Result<Option<IdbKey>, IdbError> {
        let mut part = |p: &str| self.property(p).map(|a| self.key(a.as_ref(), &mut BTreeSet::new(), 0, &mut budget)).transpose();
        match path {
            KeyPath::Single(p) => part(p),
            KeyPath::Sequence(parts) => {
                let mut keys = Vec::new();
                for p in parts {
                    let Some(key) = part(p)? else { return Ok(None) };
                    keys.push(key);
                }
                let key = IdbKey::Array(keys);
                key.validate()?;
                if budget < 2 { return Err(IdbError::QuotaExceededError); }
                Ok(Some(key))
            }
        }
    }

    pub fn index_keys(&self, path: &KeyPath, multi_entry: bool, mut budget: usize) -> CodecResult<Vec<IdbKey>> {
        if let (true, KeyPath::Single(p)) = (multi_entry, path) {
            if let Some(IdbAtom::Ref(id)) = self.property(p).as_deref() {
                if let Some(IdbNode::Array { entries, .. }) = self.nodes.get(*id as usize) {
                    let mut seen = BTreeSet::from([*id]);
                    let mut keys = BTreeSet::new();
                    for (_, atom) in entries {
                        match self.key(atom, &mut seen, 0, &mut budget) {
                            Ok(key) => { keys.insert(key); }
                            Err(IdbError::DataError) => continue,
                            Err(error) => return Err(error),
                        }
                    }
                    return Ok(keys.into_iter().collect());
                }
            }
        }
        match self.extract_key(path, budget) {
            Ok(Some(key)) => Ok(vec![key]),
            Ok(None) | Err(IdbError::DataError) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    /// Find the first missing component or the final writable property. This also lets
    /// the request binding validate an inline generated key without copying the record.
    fn injection_site<'a>(&self, path: &'a KeyPath) -> Result<(u32, std::str::Split<'a, char>), IdbError> {
        let KeyPath::Single(path) = path else { return Err(IdbError::DataError) };
        if path.is_empty() { return Err(IdbError::DataError); }
        let IdbAtom::Ref(mut parent) = self.root else { return Err(IdbError::DataError) };
        let mut parts = path.split('.');
        loop {
            let remaining = parts.clone();
            let part = parts.next().ok_or(IdbError::DataError)?;
            let props = match self.nodes.get(parent as usize) {
                Some(IdbNode::Object(props)) => props,
                Some(IdbNode::Array { props, .. }) if part != "length" => props,
                _ => return Err(IdbError::DataError),
            };
            let next = props.iter().find(|(name, _)| name == part);
            if parts.clone().next().is_none() || next.is_none() { return Ok((parent, remaining)); }
            let Some((_, IdbAtom::Ref(child))) = next else { return Err(IdbError::DataError) };
            parent = *child;
        }
    }

    pub fn can_inject_key(&self, path: &KeyPath) -> bool { self.injection_site(path).is_ok() }

    pub fn inject_key(&mut self, path: &KeyPath, key: &IdbKey) -> Result<(), IdbError> {
        key.validate()?;
        let (mut parent, parts) = self.injection_site(path)?;
        let mut parts = parts.peekable();
        while let Some(part) = parts.next() {
            let value = if parts.peek().is_none() { self.add_key(key) } else { self.push(IdbNode::Object(Vec::new())) };
            let child = match &value { IdbAtom::Ref(i) => *i, _ => 0 };
            let props = match &mut self.nodes[parent as usize] {
                IdbNode::Object(props) | IdbNode::Array { props, .. } => props,
                _ => unreachable!(),
            };
            if let Some((_, v)) = props.iter_mut().find(|(name, _)| name == part) { *v = value; }
            else { props.push((part.to_owned(), value)); }
            parent = child;
        }
        Ok(())
    }
}

fn array_index(k: &str) -> bool {
    k.parse::<u32>().is_ok_and(|i| i < u32::MAX && i.to_string() == k)
}
