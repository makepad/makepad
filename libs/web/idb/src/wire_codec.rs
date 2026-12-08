#![forbid(unsafe_code)]
use crate::{
    key::MAX_KEY_DEPTH, schema::{CodecResult, Reader, Writer}, IdbError, IdbKey, IdbLimits, KeyPath,
};
use std::borrow::Cow;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq)]
pub struct IdbValue {
    pub root: IdbAtom,
    pub nodes: Vec<IdbNode>,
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
pub enum IdbNode {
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
    Blob { mime: String, bytes: Vec<u8>, name: Option<String>, last_modified: i64 },
}

impl From<IdbAtom> for IdbValue {
    fn from(root: IdbAtom) -> Self { Self { root, nodes: Vec::new() } }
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
                self.count(s.len())?;
                for c in s { self.0.extend(c.to_le_bytes()); }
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

    fn node(&mut self, node: &IdbNode) -> CodecResult<()> {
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
            IdbNode::Blob { mime, bytes, name, last_modified } => {
                self.u8(10); self.bytes(mime.as_bytes())?; self.bytes(bytes)?;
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
            5 => {
                let n = self.count()?.checked_mul(2).ok_or(IdbError::DataError)?;
                IdbAtom::String(self.take(n)?.chunks_exact(2)
                    .map(|w| u16::from_le_bytes([w[0], w[1]])).collect())
            }
            6 => IdbAtom::BigInt { negative: self.bool()?, bytes: self.bytes()?.to_vec() },
            7 => IdbAtom::Ref(self.u32()?),
            _ => return Err(IdbError::DataError),
        })
    }

    fn props(&mut self) -> CodecResult<Vec<(String, IdbAtom)>> {
        self.list(|r| Ok((r.string()?, r.atom()?)))
    }

    fn node(&mut self) -> CodecResult<IdbNode> {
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
            10 => IdbNode::Blob {
                mime: self.string()?, bytes: self.bytes()?.into(), name: self.bool()?.then(|| self.string()).transpose()?,
                last_modified: self.u64()? as i64,
            },
            _ => return Err(IdbError::DataError),
        })
    }
}

pub fn encode_value(value: &IdbValue) -> Result<Vec<u8>, IdbError> {
    value.validate()?;
    let mut w = Writer(b"IDBV01".to_vec());
    w.atom(&value.root)?;
    w.count(value.nodes.len())?;
    for node in &value.nodes { w.node(node)?; }
    Ok(w.0)
}

pub fn decode_value(bytes: &[u8]) -> Result<IdbValue, IdbError> {
    let mut r = Reader(bytes);
    if r.take(6)? != b"IDBV01" { return Err(IdbError::DataError); }
    let value = IdbValue { root: r.atom()?, nodes: r.list(Reader::node)? };
    r.end()?;
    value.validate()?;
    Ok(value)
}

impl IdbValue {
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
                _ => true,
            };
            if !valid { return Err(IdbError::DataCloneError); }
        }
        Ok(())
    }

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

    fn key(&self, atom: &IdbAtom, ancestors: &mut Vec<u32>, remaining: &mut usize) -> CodecResult<IdbKey> {
        // A small graph can unfold into an exponentially large array key through aliases.
        // Charge the minimum bytes needed to store its expanded form before allocating it.
        let mut charge = |n: usize| {
            *remaining = remaining.checked_sub(n).ok_or(IdbError::QuotaExceededError)?;
            Ok::<_, IdbError>(())
        };
        charge(1)?;
        match atom {
            IdbAtom::Number(n) if !n.is_nan() => { charge(8)?; Ok(IdbKey::Number(*n)) }
            IdbAtom::String(s) => { charge(s.len().saturating_mul(2))?; Ok(IdbKey::String(s.clone())) }
            IdbAtom::Ref(id) => match self.nodes.get(*id as usize) {
                Some(IdbNode::Date(n)) if !n.is_nan() => { charge(8)?; Ok(IdbKey::Date(*n)) }
                Some(IdbNode::Buffer(b)) => { charge(b.len())?; Ok(IdbKey::Binary(b.clone())) }
                Some(IdbNode::View { kind, buffer, offset, len }) => {
                    let b = self.view_bytes(*kind, *buffer, *offset, *len).ok_or(IdbError::DataError)?;
                    charge(b.len())?;
                    Ok(IdbKey::Binary(b.to_vec()))
                }
                Some(IdbNode::Array { len, entries, .. }) if entries.len() == *len as usize
                    && ancestors.len() < MAX_KEY_DEPTH && !ancestors.contains(id) => {
                    ancestors.push(*id);
                    let keys = entries.iter().enumerate().map(|(i, (index, v))| {
                        if *index as usize != i { return Err(IdbError::DataError); }
                        self.key(v, ancestors, remaining)
                    }).collect::<CodecResult<Vec<_>>>();
                    ancestors.pop();
                    Ok(IdbKey::Array(keys?))
                }
                _ => Err(IdbError::DataError),
            },
            _ => Err(IdbError::DataError),
        }
    }

    pub fn to_key(&self) -> Result<IdbKey, IdbError> {
        self.key(&self.root, &mut Vec::new(), &mut IdbLimits::default().quota_bytes)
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
                IdbNode::Blob { bytes, .. } if part == "size" => Cow::Owned(IdbAtom::Number(bytes.len() as f64)),
                IdbNode::Blob { mime, .. } if part == "type" => Cow::Owned(IdbAtom::String(mime.encode_utf16().collect())),
                IdbNode::Blob { name: Some(s), .. } if part == "name" => Cow::Owned(IdbAtom::String(s.encode_utf16().collect())),
                IdbNode::Blob { name: Some(_), last_modified, .. } if part == "lastModified" => Cow::Owned(IdbAtom::Number(*last_modified as f64)),
                _ => return None,
            };
        }
        Some(atom)
    }

    pub fn extract_key(&self, path: &KeyPath) -> Result<Option<IdbKey>, IdbError> {
        let mut budget = IdbLimits::default().quota_bytes;
        let mut part = |p: &str| self.property(p).map(|a| self.key(a.as_ref(), &mut Vec::new(), &mut budget)).transpose();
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
                Ok(Some(key))
            }
        }
    }

    pub fn index_keys(&self, path: &KeyPath, multi_entry: bool) -> Vec<IdbKey> {
        if let (true, KeyPath::Single(p)) = (multi_entry, path) {
            if let Some(IdbAtom::Ref(id)) = self.property(p).as_deref() {
                if let Some(IdbNode::Array { entries, .. }) = self.nodes.get(*id as usize) {
                    return entries.iter().filter_map(|(_, a)| self.key(a, &mut vec![*id], &mut IdbLimits::default().quota_bytes).ok())
                        .collect::<BTreeSet<_>>().into_iter().collect();
                }
            }
        }
        self.extract_key(path).ok().flatten().into_iter().collect()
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
