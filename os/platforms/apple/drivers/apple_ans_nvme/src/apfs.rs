//! Read-only mount of the dedicated installer volume. See
//! os/docs/hw/apple/installer-data.md for the format and discovery constraints.
//! No path traversal API is exported to applications.
use alloc::{collections::BTreeSet, vec, vec::Vec};
use makepad_os_core::hal::HalError;

const BLOCK: usize = 4096;
const OBJECT_MASK: u64 = (1 << 60) - 1;
const ROOT_DIR: u64 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NoStub, Io, Bounds, Checksum, Container, Checkpoint, ObjectMap,
    EncryptedObject, EncryptedVolume, VolumeGroup, Tree, Directory, Missing, Inode, Extent,
}
use Error::*;
type Result<T> = core::result::Result<T, Error>;

fn bytes(b: &[u8], at: usize, n: usize) -> Result<&[u8]> {
    b.get(at..at.checked_add(n).ok_or(Bounds)?).ok_or(Bounds)
}

fn u16_at(b: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, at, 2)?.try_into().unwrap()))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, at, 4)?.try_into().unwrap()))
}

fn u64_at(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(b, at, 8)?.try_into().unwrap()))
}

fn checksum(payload: &[u8]) -> u64 {
    // At most 1022 words per metadata block. Both sums fit before reduction.
    let (mut sum, mut weighted) = (0u64, 0u64);
    for word in payload.chunks_exact(4) {
        sum += u32::from_le_bytes(word.try_into().unwrap()) as u64;
        weighted += sum;
    }
    const MOD: u64 = u32::MAX as u64;
    let lo = MOD - (sum + weighted) % MOD;
    let hi = MOD - (sum + lo) % MOD;
    (hi << 32) | lo
}

/// A single committed view of the installer's unencrypted Data volume.
pub struct DataVolume<F> {
    read: F,
    blocks: u64,
    xid: u64,
    map: u64,
    root: u64,
    hashed: bool,
}

impl<F: FnMut(u64, &mut [u8]) -> core::result::Result<(), HalError>> DataVolume<F> {
    fn block(&mut self, p: u64) -> Result<Vec<u8>> {
        if p >= self.blocks { return Err(Bounds); }
        let mut b = vec![0; BLOCK];
        (self.read)(p, &mut b).map_err(|_| Io)?;
        Ok(b)
    }

    fn metadata(&mut self, p: u64) -> Result<Vec<u8>> {
        let b = self.block(p)?;
        if checksum(&b[8..]) != u64_at(&b, 0)? { return Err(Checksum); }
        if u64_at(&b, 16)? > self.xid { return Err(Checkpoint); }
        Ok(b)
    }

    fn checkpoint(&mut self) -> Result<Vec<u8>> {
        let mut nx = self.metadata(0)?;
        if &nx[32..36] != b"NXSB" || u16_at(&nx, 24)? != 1
            || u32_at(&nx, 36)? != BLOCK as u32 || u64_at(&nx, 40)? != self.blocks {
            return Err(Container);
        }
        let base = u64_at(&nx, 112)?;
        let count = u32_at(&nx, 104)? as u64;
        if base == 0 || count == 0 || base.checked_add(count).is_none_or(|end| end > self.blocks) {
            return Err(Checkpoint);
        }
        // Block zero can lag the last committed checkpoint. A torn descriptor
        // isn't a valid transaction. Never mix maps from different checkpoints.
        let mut b = vec![0; BLOCK];
        for p in base..base + count {
            (self.read)(p, &mut b).map_err(|_| Io)?;
            if &b[32..36] != b"NXSB" || u16_at(&b, 24)? != 1 || b[72..88] != nx[72..88]
                || u64_at(&b, 16)? <= u64_at(&nx, 16)? || checksum(&b[8..]) != u64_at(&b, 0)? {
                continue;
            }
            if b[36..48] != nx[36..48] || b[104..120] != nx[104..120] { return Err(Checkpoint); }
            core::mem::swap(&mut b, &mut nx);
        }
        self.xid = u64_at(&nx, 16)?;
        Ok(nx)
    }

    fn map_root(&mut self, p: u64) -> Result<u64> {
        let b = self.metadata(p)?;
        if u16_at(&b, 24)? != 11 || u64_at(&b, 8)? != p { return Err(ObjectMap); }
        u64_at(&b, 48)
    }

    /// The greatest (object, transaction) no later than our snapshot wins.
    /// A deletion at that position must never fall back to an older mapping.
    fn object(&mut self, map: u64, oid: u64) -> Result<Vec<u8>> {
        let mut p = map;
        let mut level = None;
        loop {
            let b = self.metadata(p)?;
            if u64_at(&b, 8)? != p { return Err(ObjectMap); }
            let node = Node::parse(&b, level, true)?;
            let mut selected = None;
            for i in 0..node.count {
                let (k, v) = node.record(i)?;
                let key = (u64_at(k, 0)?, u64_at(k, 8)?);
                if key > (oid, self.xid) { break; }
                selected = Some((key, v));
            }
            let ((id, xid), value) = selected.ok_or(ObjectMap)?;
            if node.level > 0 {
                level = Some(node.level - 1);
                p = u64_at(value, 0)?;
                continue;
            }
            let flags = u32_at(value, 0)?;
            if flags & 4 != 0 { return Err(EncryptedObject); }
            if id != oid || flags & 9 != 0 || u32_at(value, 4)? != BLOCK as u32 { return Err(ObjectMap); }
            let object = self.metadata(u64_at(value, 8)?)?;
            if u64_at(&object, 8)? != oid || u64_at(&object, 16)? != xid { return Err(ObjectMap); }
            return Ok(object);
        }
    }

    pub(crate) fn mount(blocks: u64, read: F) -> Result<Self> {
        let mut fs = Self { read, blocks, xid: u64::MAX, map: 0, root: 0, hashed: false };
        let nx = fs.checkpoint()?;
        let map = fs.map_root(u64_at(&nx, 160)?)?;
        let mut system = None;
        let mut data = None;
        for i in 0..100 {
            let id = u64_at(&nx, 184 + 8 * i)?;
            if id == 0 { continue; }
            let v = fs.object(map, id)?;
            if &v[32..36] != b"APSB" || u16_at(&v, 24)? != 13 || u32_at(&v, 36)? as usize != i {
                return Err(VolumeGroup);
            }
            let name = v[704..960].split(|c| *c == 0).next().ok_or(VolumeGroup)?;
            match (u16_at(&v, 964)?, name) {
                (1, b"MakepadOS") if system.is_none() => system = Some(v),
                (64, b"MakepadOS-Data") if data.is_none() => data = Some(v),
                (1 | 64, _) => return Err(VolumeGroup),
                _ => {}
            }
        }
        let system = system.ok_or(VolumeGroup)?;
        let data = data.ok_or(VolumeGroup)?;
        if data[1008..1024] == [0; 16] || system[1008..1024] != data[1008..1024] {
            return Err(VolumeGroup);
        }
        let encrypted = u64_at(&data, 264)? & 1 == 0;
        fs.hashed = u64_at(&data, 56)? & 9 != 0;
        fs.map = fs.map_root(u64_at(&data, 128)?)?;
        fs.root = u64_at(&data, 136)?;
        // The volume and its filesystem tree have independent crypto flags.
        // Object lookup checks the mapping before issuing any payload read.
        if encrypted {
            fs.object(fs.map, fs.root)?;
            return Err(EncryptedVolume);
        }
        Ok(fs)
    }

    /// Descend only branches containing this (object ID, record type) prefix.
    /// Directory records for a single parent can straddle two or more leaves.
    fn find(&mut self, id: u64, kind: u64, matches: impl Fn(&[u8]) -> Result<bool>) -> Result<Vec<u8>> {
        let target = (id, kind);
        let mut pending = vec![(self.root, None)];
        let mut seen = BTreeSet::new();
        let mut found = None;
        while let Some((oid, level)) = pending.pop() {
            if !seen.insert(oid) { return Err(Tree); }
            let b = self.object(self.map, oid)?;
            let node = Node::parse(&b, level, false)?;
            for i in 0..node.count {
                let (key, value) = node.record(i)?;
                let prefix = record_prefix(key)?;
                if prefix > target { break; }
                if node.level > 0 {
                    if i + 1 == node.count || record_prefix(node.record(i + 1)?.0)? >= target {
                        pending.push((u64_at(value, 0)?, Some(node.level - 1)));
                    }
                } else if prefix == target && matches(key)? {
                    if found.is_some() { return Err(Tree); }
                    found = Some(value.to_vec());
                }
            }
        }
        found.ok_or(Missing)
    }

    fn child(&mut self, parent: u64, name: &[u8], kind: u16) -> Result<u64> {
        let hashed = self.hashed;
        let record = self.find(parent, 9, |key| {
            let (at, n) = if hashed {
                (12, (u32_at(key, 8)? & 0x3ff) as usize)
            } else {
                (10, u16_at(key, 8)? as usize)
            };
            let component = bytes(key, at, n)?.strip_suffix(&[0]).ok_or(Directory)?;
            Ok(component == name)
        })?;
        if u16_at(&record, 16)? & 15 != kind { return Err(Directory); }
        u64_at(&record, 0)
    }

    fn small_file(&mut self, dir: u64, name: &[u8]) -> Result<Vec<u8>> {
        let id = self.child(dir, name, 8)?;
        let inode = self.find(id, 3, |_| Ok(true))?;
        if u64_at(&inode, 0)? != dir || u16_at(&inode, 80)? & 0o170000 != 0o100000
            || u32_at(&inode, 68)? & 0x20 != 0 || u32_at(&inode, 56)? != 1 {
            return Err(Inode);
        }
        let length = stream_length(&inode)?;
        let stream = u64_at(&inode, 8)?;
        let extent = self.find(stream, 8, |key| Ok(u64_at(key, 8)? == 0))?;
        let p = u64_at(&extent, 8)?;
        if p == 0 || u64_at(&extent, 0)? != BLOCK as u64 { return Err(Extent); }
        let mut data = self.block(p)?;
        data.truncate(length);
        Ok(data)
    }

    /// The only payloads consumed by the pairing fallback. Keep them on device.
    pub fn bluetooth(&mut self) -> Result<(Vec<u8>, Option<[u8; 6]>)> {
        let etc = self.child(ROOT_DIR, b"etc", 4)?;
        let bt = self.child(etc, b"bt", 4)?;
        let blob = self.small_file(bt, b"paired.bin")?;
        let addr = match self.small_file(bt, b"bd_addr") {
            Ok(raw) => Some(raw.try_into().map_err(|_| Inode)?),
            Err(Missing) => None,
            Err(e) => return Err(e),
        };
        Ok((blob, addr))
    }
}

fn record_prefix(key: &[u8]) -> Result<(u64, u64)> {
    let v = u64_at(key, 0)?;
    Ok((v & OBJECT_MASK, v >> 60))
}

fn stream_length(inode: &[u8]) -> Result<usize> {
    let count = u16_at(inode, 92)? as usize;
    let mut at = 96 + 4 * count;
    for i in 0..count {
        let field = bytes(inode, 96 + 4 * i, 4)?;
        let size = u16_at(field, 2)? as usize;
        let value = bytes(inode, at, size)?;
        if field[0] == 8 {
            let n = u64_at(value, 0)?;
            if size != 40 || !(1..=BLOCK as u64).contains(&n) { return Err(Inode); }
            return Ok(n as usize);
        }
        at += size.next_multiple_of(8);
    }
    Err(Inode)
}

struct Node<'a> {
    b: &'a [u8],
    level: u16,
    count: usize,
    toc: usize,
    keys: usize,
    end: usize,
    fixed: bool,
}

impl<'a> Node<'a> {
    fn parse(b: &'a [u8], expected: Option<u16>, fixed: bool) -> Result<Self> {
        let flags = u16_at(b, 32)?;
        let level = u16_at(b, 34)?;
        let root = expected.is_none();
        if (flags & 1 != 0) != root || (flags & 2 != 0) != (level == 0) || (flags & 4 != 0) != fixed
            || flags & 0x18 != 0 || expected.is_some_and(|n| n != level)
            || u16_at(b, 24)? != if root { 2 } else { 3 }
            || u16_at(b, 28)? != if fixed { 11 } else { 14 } {
            return Err(Tree);
        }
        let count = u32_at(b, 36)? as usize;
        let toc = 56 + u16_at(b, 40)? as usize;
        let size = u16_at(b, 42)? as usize;
        let keys = toc + size;
        let end = if root { BLOCK - 40 } else { BLOCK };
        if keys > end || count > size / if fixed { 4 } else { 8 } { return Err(Tree); }
        Ok(Self { b, level, count, toc, keys, end, fixed })
    }

    fn record(&self, i: usize) -> Result<(&'a [u8], &'a [u8])> {
        let at = self.toc + i * if self.fixed { 4 } else { 8 };
        let get = |off| u16_at(self.b, at + off).map(usize::from);
        let (key_len, back, value_len) = if self.fixed {
            (16, get(2)?, if self.level == 0 { 16 } else { 8 })
        } else {
            (get(2)?, get(4)?, get(6)?)
        };
        let value = self.end.checked_sub(back).ok_or(Tree)?;
        let key = self.keys + get(0)?;
        if key + key_len > value || value_len > back { return Err(Tree); }
        Ok((bytes(self.b, key, key_len)?, bytes(self.b, value, value_len)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(oid: u64, ty: u16) -> Vec<u8> {
        let mut b = vec![0; BLOCK];
        b[8..16].copy_from_slice(&oid.to_le_bytes());
        b[16..24].copy_from_slice(&1u64.to_le_bytes());
        b[24..26].copy_from_slice(&ty.to_le_bytes());
        b
    }

    fn seal(b: &mut [u8]) {
        let sum = checksum(&b[8..]);
        b[..8].copy_from_slice(&sum.to_le_bytes());
    }

    fn map(p: u64, mappings: &[(u64, u64, u32)]) -> Vec<u8> {
        let mut b = metadata(p, 2);
        b[28] = 11;
        b[32] = 7;
        b[36] = mappings.len() as u8;
        b[42] = 16;
        for (i, &(oid, block, flags)) in mappings.iter().enumerate() {
            let key = 72 + 16 * i;
            let back = (i + 1) * 16;
            let value = BLOCK - 40 - back;
            b[56 + 4*i] = (16*i) as u8;
            b[58 + 4*i] = back as u8;
            b[key..key + 8].copy_from_slice(&oid.to_le_bytes());
            b[key + 8] = 1;
            b[value..value + 4].copy_from_slice(&flags.to_le_bytes());
            b[value + 4..value + 8].copy_from_slice(&(BLOCK as u32).to_le_bytes());
            b[value + 8..value + 16].copy_from_slice(&block.to_le_bytes());
        }
        b
    }

    #[test]
    fn encrypted_data_root_is_rejected_before_reading_its_payload() {
        let mut disk = vec![vec![0; BLOCK]; 8];
        let mut nx = metadata(1, 1);
        nx[32..36].copy_from_slice(b"NXSB");
        nx[36..40].copy_from_slice(&(BLOCK as u32).to_le_bytes());
        nx[40] = 9;
        nx[104] = 1;
        nx[112] = 1;
        nx[160] = 2;
        nx[184] = 40;
        nx[192] = 41;
        disk[0] = nx;
        for p in [2, 6] {
            disk[p] = metadata(p as u64, 11);
            disk[p][48] = (p + 1) as u8;
        }
        disk[3] = map(3, &[(40, 4, 0), (41, 5, 0)]);
        for (i, name) in [b"MakepadOS".as_slice(), b"MakepadOS-Data"].into_iter().enumerate() {
            let mut v = metadata(40 + i as u64, 13);
            v[32..36].copy_from_slice(b"APSB");
            v[36] = i as u8;
            v[704..704 + name.len()].copy_from_slice(name);
            v[964] = if i == 0 { 1 } else { 64 };
            v[1008] = 24;
            disk[i + 4] = v;
        }
        disk[5][128] = 6;
        disk[5][136] = 77;
        disk[7] = map(7, &[(77, 8, 4)]);
        for b in &mut disk { seal(b); }
        let mount = |d: &[Vec<u8>]| DataVolume::mount(9, |p, out| {
            assert!(p < 8, "read of encrypted content");
            out.copy_from_slice(&d[p as usize]);
            Ok(())
        }).err();
        assert_eq!(mount(&disk), Some(EncryptedObject));
        disk[5][1008] ^= 1;
        assert_eq!(mount(&disk), Some(Checksum));
        seal(&mut disk[5]);
        assert_eq!(mount(&disk), Some(VolumeGroup));
    }

    #[test]
    fn rejects_record_offsets_outside_the_node() {
        let mut b = map(3, &[(42, 4, 0)]);
        b[58..60].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(Node::parse(&b, None, true).unwrap().record(0), Err(Tree));
        b[42] = 0;
        assert!(matches!(Node::parse(&b, None, true), Err(Tree)));
    }
}
