#![forbid(unsafe_code)]
use crate::IdbError;
use std::cmp::Ordering;

pub(crate) const MAX_KEY_DEPTH: usize = 64;

#[derive(Clone, Debug)]
pub enum IdbKey {
    Number(f64),
    Date(f64),
    String(Vec<u16>),
    Binary(Vec<u8>),
    Array(Vec<IdbKey>),
}

impl IdbKey {
    fn tag(&self) -> u8 {
        match self {
            Self::Number(_) => 0x10,
            Self::Date(_) => 0x20,
            Self::String(_) => 0x30,
            Self::Binary(_) => 0x40,
            Self::Array(_) => 0x50,
        }
    }

    pub fn validate(&self) -> Result<(), IdbError> {
        fn visit(key: &IdbKey, depth: usize) -> Result<(), IdbError> {
            match key {
                IdbKey::Number(n) | IdbKey::Date(n) if n.is_nan() => Err(IdbError::DataError),
                IdbKey::Array(_) if depth >= MAX_KEY_DEPTH => Err(IdbError::DataError),
                IdbKey::Array(items) => items.iter().try_for_each(|k| visit(k, depth + 1)),
                _ => Ok(()),
            }
        }
        visit(self, 0)
    }
}

// Maps IEEE-754 to lexicographically sortable bits, identifying both zeroes.
fn sortable_bits(n: f64) -> u64 {
    let bits = if n == 0.0 { 0 } else { n.to_bits() };
    if bits >> 63 != 0 {
        !bits
    } else {
        bits ^ (1 << 63)
    }
}

impl Ord for IdbKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) | (Self::Date(a), Self::Date(b)) => {
                sortable_bits(*a).cmp(&sortable_bits(*b))
            }
            (Self::String(a), Self::String(b)) => a.cmp(b),
            (Self::Binary(a), Self::Binary(b)) => a.cmp(b),
            (Self::Array(a), Self::Array(b)) => a.cmp(b),
            _ => self.tag().cmp(&other.tag()),
        }
    }
}
impl PartialOrd for IdbKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for IdbKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for IdbKey {}

pub fn encode_key(key: &IdbKey) -> Vec<u8> {
    let mut out = Vec::new();
    append_key(&mut out, key);
    out
}

pub(crate) fn append_key(out: &mut Vec<u8>, key: &IdbKey) {
    fn escaped(out: &mut Vec<u8>, bytes: impl IntoIterator<Item = u8>) {
        for b in bytes {
            out.push(b);
            if b == 0 {
                out.push(0xff);
            }
        }
        out.extend([0, 0]);
    }

    out.push(key.tag());
    match key {
        IdbKey::Number(n) | IdbKey::Date(n) => out.extend(sortable_bits(*n).to_be_bytes()),
        IdbKey::String(s) => escaped(out, s.iter().flat_map(|u| u.to_be_bytes())),
        IdbKey::Binary(bytes) => escaped(out, bytes.iter().copied()),
        IdbKey::Array(items) => {
            for item in items {
                append_key(out, item);
            }
            out.push(0);
        }
    }
}

pub fn decode_key(mut bytes: &[u8]) -> Result<IdbKey, IdbError> {
    let key = decode_key_prefix(&mut bytes)?;
    if bytes.is_empty() {
        Ok(key)
    } else {
        Err(IdbError::DataError)
    }
}

/// Consume one prefix-free key, leaving the primary key of an index entry.
pub fn decode_key_prefix(bytes: &mut &[u8]) -> Result<IdbKey, IdbError> {
    fn byte(src: &mut &[u8]) -> Result<u8, IdbError> {
        let (&first, rest) = src.split_first().ok_or(IdbError::DataError)?;
        *src = rest;
        Ok(first)
    }

    fn read_key(src: &mut &[u8], depth: usize) -> Result<IdbKey, IdbError> {
        let tag = byte(src)?;
        match tag {
            0x10 | 0x20 => {
                let (head, rest) = src.split_at_checked(8).ok_or(IdbError::DataError)?;
                *src = rest;
                let enc = u64::from_be_bytes(head.try_into().unwrap());
                let bits = if enc >> 63 != 0 { enc ^ (1 << 63) } else { !enc };
                let n = f64::from_bits(bits);
                if n.is_nan() || bits == 1 << 63 {
                    return Err(IdbError::DataError);
                }
                Ok(if tag == 0x10 { IdbKey::Number(n) } else { IdbKey::Date(n) })
            }
            0x30 | 0x40 => {
                let mut buf = Vec::new();
                loop {
                    let b = byte(src)?;
                    if b == 0 {
                        match byte(src)? {
                            0 => break,
                            0xff => (),
                            _ => return Err(IdbError::DataError),
                        }
                    }
                    buf.push(b);
                }
                if tag == 0x40 {
                    return Ok(IdbKey::Binary(buf));
                }
                if buf.len() % 2 != 0 {
                    return Err(IdbError::DataError);
                }
                Ok(IdbKey::String(buf.chunks_exact(2).map(|w| u16::from_be_bytes([w[0], w[1]])).collect()))
            }
            0x50 if depth < MAX_KEY_DEPTH => {
                let mut items = Vec::new();
                while src.first() != Some(&0) {
                    items.push(read_key(src, depth + 1)?);
                }
                byte(src)?;
                Ok(IdbKey::Array(items))
            }
            _ => Err(IdbError::DataError),
        }
    }
    read_key(bytes, 0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdbKeyRange {
    pub lower: Option<IdbKey>,
    pub upper: Option<IdbKey>,
    pub lower_open: bool,
    pub upper_open: bool,
}

impl IdbKeyRange {
    pub fn only(v: IdbKey) -> Self {
        Self { lower: Some(v.clone()), upper: Some(v), lower_open: false, upper_open: false }
    }
    pub fn lower_bound(lower: IdbKey, open: bool) -> Self {
        Self { lower: Some(lower), upper: None, lower_open: open, upper_open: true }
    }
    pub fn upper_bound(upper: IdbKey, open: bool) -> Self {
        Self { lower: None, upper: Some(upper), lower_open: true, upper_open: open }
    }
    pub fn bound(lower: IdbKey, upper: IdbKey, lower_open: bool, upper_open: bool) -> Result<Self, IdbError> {
        lower.validate()?;
        upper.validate()?;
        if lower > upper || lower == upper && (lower_open || upper_open) {
            return Err(IdbError::DataError);
        }
        Ok(Self { lower: Some(lower), upper: Some(upper), lower_open, upper_open })
    }
    pub fn includes(&self, key: &IdbKey) -> bool {
        self.lower.as_ref().is_none_or(|l| key > l || key == l && !self.lower_open)
            && self.upper.as_ref().is_none_or(|u| key < u || key == u && !self.upper_open)
    }
}
