//! One canonical little-endian spelling. Counted containers have a nonzero
//! minimum wire width. Never reserve memory based on an unchecked count.

pub(super) use super::dictionary::{Pack, Unpack};
use makepad_core_util::sha256::sha256;
use relax_base::lz4;
use relax_pool_wire::{recipe::AppSeal, Digest32, WireError, WireReader, WireWriter};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    BadMagic,
    UnknownVersion(u32),
    Truncated,
    BadChecksum,
    Overflow,
    DuplicateKey,
    Corrupt(&'static str),
    Incompatible,
    Stale,
    /// Storage must keep both generations pinned until the outcome is known.
    Indeterminate,
    Storage,
}

impl From<WireError> for Error {
    fn from(error: WireError) -> Self {
        match error {
            WireError::Truncated { .. } => Self::Truncated,
            WireError::Overflow { .. } | WireError::NoRoom { .. } => Self::Overflow,
            WireError::Trailing { .. } => Self::Corrupt("trailing bytes"),
            _ => Self::Corrupt("pool field"),
        }
    }
}

pub(super) trait Wire: Sized {
    const MIN: usize;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error>;
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error>;

    fn put(&self, out: &mut Vec<u8>) -> Result<(), Error> { self.write(out, &mut Pack::default()) }
    fn get(r: &mut WireReader<'_>) -> Result<Self, Error> { Self::read(r, &mut Unpack::default()) }
}

// The field list defines both directions and the minimum width. Declaration
// order is wire order, including for fields which can be absent.
macro_rules! record {
    ($(#[$attr:meta])* $name:ident { $($(#[$doc:meta])* $field:ident: $ty:ty),+ $(,)? }) => {
        $(#[$attr])*
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct $name { $($(#[$doc])* pub $field: $ty),+ }

        impl super::codec::Wire for $name {
            const MIN: usize = 0 $(+ <$ty as super::codec::Wire>::MIN)+;
            fn write(&self, out: &mut Vec<u8>, dict: &mut super::codec::Pack) -> Result<(), super::Error> {
                $(super::codec::Wire::write(&self.$field, out, dict)?;)+
                Ok(())
            }
            fn read(r: &mut relax_pool_wire::WireReader<'_>, dict: &mut super::codec::Unpack) -> Result<Self, super::Error> {
                Ok(Self { $($field: super::codec::Wire::read(r, dict)?),+ })
            }
        }
    };
}

macro_rules! tagged {
    ($(#[$attr:meta])* $name:ident { $($tag:literal => $variant:ident $({ $($f:ident: $ty:ty),+ })?),+ $(,)? }) => {
        $(#[$attr])*
        #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
        pub enum $name { $($variant $({ $($f: $ty),+ })?),+ }

        impl super::codec::Wire for $name {
            const MIN: usize = 1;
            fn write(&self, out: &mut Vec<u8>, _dict: &mut super::codec::Pack) -> Result<(), super::Error> {
                match self {
                    $(Self::$variant $({ $($f),+ })? => {
                        out.push($tag);
                        $($(super::codec::Wire::write($f, out, _dict)?;)+)?
                    })+
                }
                Ok(())
            }
            fn read(r: &mut relax_pool_wire::WireReader<'_>, _dict: &mut super::codec::Unpack) -> Result<Self, super::Error> {
                match r.u8()? {
                    $($tag => Ok(Self::$variant $({ $($f: super::codec::Wire::read(r, _dict)?),+ })?),)+
                    _ => Err(super::Error::Corrupt(stringify!($name))),
                }
            }
        }
    };
}

macro_rules! integers {
    ($($t:ty),+) => {$(
        impl Wire for $t {
            const MIN: usize = size_of::<Self>();
            fn write(&self, out: &mut Vec<u8>, _dict: &mut Pack) -> Result<(), Error> {
                out.extend_from_slice(&self.to_le_bytes());
                Ok(())
            }
            fn read(r: &mut WireReader<'_>, _dict: &mut Unpack) -> Result<Self, Error> {
                Ok(Self::from_le_bytes(r.array()?))
            }
        }
    )+};
}
integers!(u8, u16, u32, u64, u128, i64);

impl Wire for bool {
    const MIN: usize = 1;
    fn write(&self, out: &mut Vec<u8>, _dict: &mut Pack) -> Result<(), Error> { u8::from(*self).write(out, _dict) }
    fn read(r: &mut WireReader<'_>, _dict: &mut Unpack) -> Result<Self, Error> {
        match r.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Corrupt("boolean")),
        }
    }
}

impl Wire for Digest32 {
    const MIN: usize = Self::LEN;
    fn write(&self, out: &mut Vec<u8>, _dict: &mut Pack) -> Result<(), Error> {
        out.extend_from_slice(&self.0);
        Ok(())
    }
    fn read(r: &mut WireReader<'_>, _dict: &mut Unpack) -> Result<Self, Error> { Ok(Self(r.array()?)) }
}

impl Wire for AppSeal {
    const MIN: usize = Self::LEN;
    fn write(&self, out: &mut Vec<u8>, _dict: &mut Pack) -> Result<(), Error> { Ok(self.encode(out)?) }
    fn read(r: &mut WireReader<'_>, _dict: &mut Unpack) -> Result<Self, Error> { Ok(Self::decode(r)?) }
}

fn count(r: &mut WireReader<'_>, width: usize) -> Result<usize, Error> {
    let n = usize::try_from(r.u64()?).map_err(|_| Error::Overflow)?;
    let bytes = n.checked_mul(width).ok_or(Error::Overflow)?;
    if bytes > isize::MAX as usize { return Err(Error::Overflow); }
    if bytes > r.remaining() { return Err(Error::Truncated); }
    Ok(n)
}

pub(super) fn bytes<'a>(r: &mut WireReader<'a>) -> Result<&'a [u8], Error> {
    let n = count(r, 1)?;
    Ok(r.take(n)?)
}

pub(super) fn put_bytes(b: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    out.put_u64(b.len() as u64)?;
    WireWriter::put(out, b)?;
    Ok(())
}

impl Wire for String {
    const MIN: usize = 1;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> { dict.atom(self.as_bytes(), out) }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        Ok(std::str::from_utf8(dict.atom(r)?).map_err(|_| Error::Corrupt("UTF-8"))?.to_owned())
    }
}

impl<T: Wire> Wire for Option<T> {
    const MIN: usize = 1;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        self.is_some().write(out, dict)?;
        if let Some(value) = self { value.write(out, dict)?; }
        Ok(())
    }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        bool::read(r, dict)?.then(|| T::read(r, dict)).transpose()
    }
}

impl<A: Wire, B: Wire> Wire for (A, B) {
    const MIN: usize = A::MIN + B::MIN;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        self.0.write(out, dict)?;
        self.1.write(out, dict)
    }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> { Ok((A::read(r, dict)?, B::read(r, dict)?)) }
}

impl<T: Wire> Wire for Vec<T> {
    const MIN: usize = 8;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        out.put_u64(self.len() as u64)?;
        for value in self { value.write(out, dict)?; }
        Ok(())
    }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let n = count(r, T::MIN)?;
        let mut values = Vec::new();
        values.try_reserve_exact(n).map_err(|_| Error::Overflow)?;
        for _ in 0..n { values.push(T::read(r, dict)?); }
        Ok(values)
    }
}

fn ascending<K: Ord>(previous: Option<&K>, key: &K) -> Result<(), Error> {
    match previous {
        Some(prev) if prev == key => Err(Error::DuplicateKey),
        Some(prev) if prev > key => Err(Error::Corrupt("key order")),
        _ => Ok(()),
    }
}

impl<K: Ord + Wire, V: Wire> Wire for BTreeMap<K, V> {
    const MIN: usize = 8;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        out.put_u64(self.len() as u64)?;
        for (k, v) in self { k.write(out, dict)?; v.write(out, dict)?; }
        Ok(())
    }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let n = count(r, K::MIN + V::MIN)?;
        let mut map = Self::new();
        for _ in 0..n {
            let key = K::read(r, dict)?;
            ascending(map.last_key_value().map(|(k, _)| k), &key)?;
            map.insert(key, V::read(r, dict)?);
        }
        Ok(map)
    }
}

impl<K: Ord + Wire> Wire for BTreeSet<K> {
    const MIN: usize = 8;
    fn write(&self, out: &mut Vec<u8>, dict: &mut Pack) -> Result<(), Error> {
        out.put_u64(self.len() as u64)?;
        for k in self { k.write(out, dict)?; }
        Ok(())
    }
    fn read(r: &mut WireReader<'_>, dict: &mut Unpack) -> Result<Self, Error> {
        let n = count(r, K::MIN)?;
        let mut set = Self::new();
        for _ in 0..n {
            let key = K::read(r, dict)?;
            ascending(set.last(), &key)?;
            set.insert(key);
        }
        Ok(set)
    }
}

// Segments of version 4 state the same rows whatever app they were written for.
// A new segment version needs a new root magic too: a root must not select
// segments its readers refuse.
pub(super) fn version(magic: &[u8; 8]) -> u32 {
    if magic == super::schema::CRATE_MAGIC { 4 } else { 2 }
}
pub(super) const HEADER: usize = 8 + 4 + 8;

// Emit the dictionary last so the writer visits the rows just once. The
// fixed-width trailer locates it before the reader touches any row.
pub(super) fn payload<T: Wire>(record: &T) -> Result<Vec<u8>, Error> {
    let mut raw = Vec::new();
    let mut dict = Pack::framed();
    record.write(&mut raw, &mut dict)?;
    raw.extend_from_slice(&dict.table);
    raw.extend_from_slice(&(dict.table.len() as u64).to_le_bytes());
    Ok(raw)
}

pub(super) fn encode<T: Wire>(magic: &[u8; 8], record: &T) -> Result<Vec<u8>, Error> {
    Ok(frame(magic, &payload(record)?))
}

pub(super) fn frame(magic: &[u8; 8], raw: &[u8]) -> Vec<u8> {
    let segment = magic == super::schema::CRATE_MAGIC;
    // A sub-page segment already fits one small read. Skip the match table.
    let block = (segment && raw.len() >= 4096).then(|| lz4::compress_framed(raw)).filter(|b| b.len() < raw.len());
    let data = block.as_deref().unwrap_or(raw);
    let len = data.len() + usize::from(segment);
    let mut out = Vec::with_capacity(HEADER + len + Digest32::LEN);
    out.extend_from_slice(magic);
    out.extend_from_slice(&version(magic).to_le_bytes());
    out.extend_from_slice(&(len as u64).to_le_bytes());
    if segment { out.push(u8::from(block.is_some())); }
    out.extend_from_slice(data);
    out.extend_from_slice(&sha256(&out));
    out
}

/// Authenticate the entire frame even when the caller only needs a prefix.
pub(super) fn read_frame<T>(magic: &[u8; 8], input: &[u8],
    read: impl FnOnce(WireReader<'_>, &mut Unpack) -> Result<T, Error>) -> Result<T, Error> {
    let mut r = WireReader::new(input);
    if r.take(8)? != magic { return Err(Error::BadMagic); }
    let found = r.u32()?;
    if found != version(magic) { return Err(Error::UnknownVersion(found)); }
    let payload = bytes(&mut r)?;
    let covered = r.position();
    let checksum: [u8; 32] = r.array()?;
    r.finish()?;
    if checksum != sha256(&input[..covered]) { return Err(Error::BadChecksum); }
    let raw;
    let payload = if magic == super::schema::CRATE_MAGIC {
        match payload.split_first() {
            Some((0, data)) => data,
            Some((1, block)) => {
                raw = lz4::decompress_framed(block, isize::MAX as usize).ok_or(Error::Corrupt("LZ4 segment"))?;
                raw.as_slice()
            }
            _ => return Err(Error::Corrupt("segment encoding")),
        }
    } else { payload };
    let (data, trailer) = payload.split_last_chunk::<8>().ok_or(Error::Truncated)?;
    let len = usize::try_from(u64::from_le_bytes(*trailer)).map_err(|_| Error::Overflow)?;
    let (rows, atoms) = data.split_at(data.len().checked_sub(len).ok_or(Error::Truncated)?);
    read(WireReader::new(rows), &mut Unpack::new(atoms)?)
}

pub(super) fn decode<T: Wire>(magic: &[u8; 8], input: &[u8]) -> Result<T, Error> {
    read_frame(magic, input, |mut fields, dict| {
        let value = T::read(&mut fields, dict)?;
        fields.finish()?;
        Ok(value)
    })
}
