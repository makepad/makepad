//! Versioned values at exact /home keys. Cache values and vault envelopes never pass through here.
use super::*;

const MAGIC: &[u8; 8] = b"MKPF\x01\0\0\0";
const HEADER_LEN: usize = 48;
const QUARANTINE: &[u8] = b"user.makepad.quarantine";
const ENODATA: i32 = 61;
const XATTR_CREATE: i32 = 1;
const XATTR_REPLACE: i32 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Kind {
    InlineFile = 1,
    Directory = 3,
    Symlink = 4,
}

#[derive(Clone, Copy)]
pub(super) struct VfsHeader {
    pub kind: Kind,
    flags: u8,
    pub mode: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub btime_ns: i64,
}

impl VfsHeader {
    pub fn new(kind: Kind, mode: u32) -> Self {
        let now = next_ram_mtime();
        Self { kind, mode: mode & 0o7777, size: 0, mtime_ns: now, btime_ns: now, flags: 0 }
    }

    fn legacy(len: u64) -> Self {
        let boot = boot_secs().saturating_mul(NS_PER_SEC);
        Self { kind: Kind::InlineFile, mode: 0o644, size: len, mtime_ns: boot, btime_ns: boot, flags: 0 }
    }

    pub fn stat_mode(self) -> u32 {
        self.mode | match self.kind {
            Kind::Directory => 0o040000,
            Kind::InlineFile => 0o100000,
            Kind::Symlink => 0o120000,
        }
    }

    pub fn dirent(self) -> u8 {
        match self.kind {
            Kind::Directory => DT_DIR,
            Kind::InlineFile => DT_REG,
            Kind::Symlink => DT_LNK,
        }
    }

    // Decode fields explicitly. The wire format is little endian even on an unaligned buffer.
    fn decode(raw: &[u8], len: u64) -> Result<(Self, usize), i32> {
        if !raw.starts_with(MAGIC) {
            return Ok((Self::legacy(len), 0));
        }
        let h = raw.get(..HEADER_LEN).ok_or(EIO)?;
        let kind = match h[8] {
            1 => Kind::InlineFile,
            3 => Kind::Directory,
            4 => Kind::Symlink,
            _ => return Err(EOPNOTSUPP),
        };
        let size = u64::from_le_bytes(h[16..24].try_into().unwrap());
        let start = HEADER_LEN + u32::from_le_bytes(h[40..44].try_into().unwrap()) as usize;
        if size.checked_add(start as u64) != Some(len) || (kind == Kind::Directory && size != 0)
            || h[44..48] != [0; 4] {
            return Err(EIO);
        }
        Ok((Self {
            kind, flags: h[9],
            mode: u32::from_le_bytes(h[12..16].try_into().unwrap()) & 0o7777,
            size,
            mtime_ns: i64::from_le_bytes(h[24..32].try_into().unwrap()),
            btime_ns: i64::from_le_bytes(h[32..40].try_into().unwrap()),
        }, start))
    }
}

/// A stat or directory scan needs only a header, even for a large inline file.
pub(super) fn header(path: &[u8]) -> Result<Option<VfsHeader>, i32> {
    let snap = match fs_store_lazy::open(path) {
        Ok(snap) => snap,
        Err(ENOENT) => return Ok(None),
        Err(ENOMEM) => {
            let raw = stored_value(path).ok_or(EIO)?;
            LAZY_OPEN_FALLBACKS.note(raw.len());
            return VfsHeader::decode(&raw, raw.len() as u64).map(|(h, _)| Some(h));
        }
        Err(e) => return Err(e),
    };
    let mut raw = [0; HEADER_LEN];
    let n = fs_store_lazy::read_at(&snap, 0, &mut raw)?;
    if n as u64 != snap.len.min(HEADER_LEN as u64) { return Err(EIO); }
    VfsHeader::decode(&raw[..n], snap.len).map(|(h, _)| Some(h))
}

#[derive(Clone)]
pub(super) struct Metadata {
    pub header: VfsHeader,
    attrs: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Metadata {
    pub fn new(kind: Kind, mode: u32) -> Self {
        Self { header: VfsHeader::new(kind, mode), attrs: BTreeMap::new() }
    }

    pub fn load(path: &[u8]) -> Result<(Self, Vec<u8>), i32> {
        let mut raw = stored_value(path).ok_or(EIO)?;
        let (header, start) = VfsHeader::decode(&raw, raw.len() as u64)?;
        let mut attrs = BTreeMap::new();
        if start != 0 {
            let mut tlv = &raw[HEADER_LEN..start];
            while !tlv.is_empty() {
                let lens = tlv.get(..6).ok_or(EIO)?;
                let k = u16::from_le_bytes(lens[..2].try_into().unwrap()) as usize;
                let v = u32::from_le_bytes(lens[2..].try_into().unwrap()) as usize;
                let key = tlv.get(6..6 + k).ok_or(EIO)?;
                let value = tlv.get(6 + k..6 + k + v).ok_or(EIO)?;
                if key.is_empty() || key.contains(&0) || attrs.insert(key.to_vec(), value.to_vec()).is_some() {
                    return Err(EIO);
                }
                tlv = &tlv[6 + k + v..];
            }
            raw.drain(..start);
        }
        Ok((Self { header, attrs }, raw))
    }

    pub fn encode(&self, bytes: &[u8]) -> Result<Vec<u8>, i32> {
        let attr_len: usize = self.attrs.iter().map(|(k, v)| 6 + k.len() + v.len()).sum();
        let len = HEADER_LEN + attr_len + bytes.len();
        if len > u32::MAX as usize { return Err(ENOSPC); }
        let mut raw = Vec::new();
        raw.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        let h = self.header;
        raw.extend_from_slice(MAGIC);
        raw.extend_from_slice(&[h.kind as u8, h.flags, 0, 0]);
        raw.extend_from_slice(&h.mode.to_le_bytes());
        raw.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        raw.extend_from_slice(&h.mtime_ns.to_le_bytes());
        raw.extend_from_slice(&h.btime_ns.to_le_bytes());
        raw.extend_from_slice(&(attr_len as u32).to_le_bytes());
        raw.extend_from_slice(&[0; 4]); // reserved for the chunk count
        for (key, value) in &self.attrs {
            raw.extend_from_slice(&(key.len() as u16).to_le_bytes());
            raw.extend_from_slice(&(value.len() as u32).to_le_bytes());
            raw.extend_from_slice(key);
            raw.extend_from_slice(value);
        }
        raw.extend_from_slice(bytes);
        Ok(raw)
    }

    pub fn get(&self, name: &[u8]) -> Result<&[u8], i32> {
        self.attrs.get(name).map(Vec::as_slice).ok_or(ENODATA)
    }

    pub fn names(&self) -> Vec<u8> {
        let mut names = Vec::new();
        for name in self.attrs.keys() {
            names.extend_from_slice(name);
            names.push(0);
        }
        names
    }

    pub fn set(&mut self, name: &[u8], value: Option<&[u8]>, flags: i32) -> Result<(), i32> {
        if name.is_empty() || name.len() > u16::MAX as usize { return Err(ERANGE); }
        match flags {
            XATTR_CREATE if self.attrs.contains_key(name) => return Err(EEXIST),
            XATTR_REPLACE if !self.attrs.contains_key(name) => return Err(ENODATA),
            0 | XATTR_CREATE | XATTR_REPLACE => {}
            _ => return Err(EINVAL),
        }
        if let Some(value) = value {
            self.attrs.insert(name.to_vec(), value.to_vec());
        } else {
            self.attrs.remove(name).ok_or(ENODATA)?;
        }
        if name == QUARANTINE {
            self.header.flags = (self.header.flags & !1) | u8::from(value.is_some());
        }
        Ok(())
    }
}
