use crate::blocks;
use crate::inode::{ExtInode, INDEX};
use crate::superblock::Superblock;
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{is_valid_entry_name, read_slice, read_u16_le as u16le, read_u32_le as u32le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FileKind, FsDirEntry, FsError};

fn half_md4(state: &mut [u32; 4], words: &[u32; 8]) {
    let mut v = *state;
    for (round, order, shifts, constant) in [
        (0, [0, 1, 2, 3, 4, 5, 6, 7], [3, 7, 11, 19], 0u32),
        (1, [1, 3, 5, 7, 0, 2, 4, 6], [3, 5, 9, 13], 0x5a827999),
        (2, [3, 7, 2, 6, 1, 5, 0, 4], [3, 9, 11, 15], 0x6ed9eba1),
    ] {
        for (i, word) in order.into_iter().enumerate() {
            let a = (4 - (i % 4)) % 4;
            let (b, c, d) = (v[(a + 1) % 4], v[(a + 2) % 4], v[(a + 3) % 4]);
            let mix = match round {
                0 => d ^ (b & (c ^ d)),
                1 => (b & c) | ((b | c) & d),
                _ => b ^ c ^ d,
            };
            v[a] = v[a]
                .wrapping_add(mix)
                .wrapping_add(words[word])
                .wrapping_add(constant)
                .rotate_left(shifts[i % 4]);
        }
    }
    for (old, value) in state.iter_mut().zip(v) {
        *old = old.wrapping_add(value);
    }
}

fn tea(state: &mut [u32; 4], words: &[u32; 8]) {
    let (mut x, mut y) = (state[0], state[1]);
    let mut sum = 0u32;
    for _ in 0..16 {
        sum = sum.wrapping_add(0x9e3779b9);
        x = x.wrapping_add(
            (y << 4).wrapping_add(words[0]) ^ y.wrapping_add(sum) ^ (y >> 5).wrapping_add(words[1]),
        );
        y = y.wrapping_add(
            (x << 4).wrapping_add(words[2]) ^ x.wrapping_add(sum) ^ (x >> 5).wrapping_add(words[3]),
        );
    }
    state[0] = state[0].wrapping_add(x);
    state[1] = state[1].wrapping_add(y);
}

fn name_hash(sb: &Superblock, version: u8, mut name: &[u8]) -> Option<u32> {
    let md4 = match version {
        1 | 4 => true,
        2 | 5 => false,
        _ => return None,
    };
    let unsigned = sb.unsigned_hash || version >= 3;
    let chunk = if md4 { 32 } else { 16 };
    let mut state = sb.hash_seed;
    while !name.is_empty() {
        let pad = (name.len() as u32).wrapping_mul(0x01010101);
        let mut words = [pad; 8];
        let n = name.len().min(chunk);
        for (word, bytes) in words.iter_mut().zip(name[..n].chunks(4)) {
            for &b in bytes {
                let value = if unsigned { u32::from(b) } else { (b as i8 as i32) as u32 };
                *word = (*word << 8).wrapping_add(value);
            }
        }
        if md4 {
            half_md4(&mut state, &words);
        } else {
            tea(&mut state, &words);
        }
        name = &name[n..];
    }
    let h = state[usize::from(md4)] & !1;
    Some(if h == 0xfffffffe { 0xfffffffc } else { h })
}

pub(crate) struct Directory<'a, B: BlockReader> {
    cache: &'a mut BlockCache<B>,
    sb: &'a Superblock,
    inode: &'a ExtInode,
    buf: Vec<u8>,
}

impl<'a, B: BlockReader> Directory<'a, B> {
    pub fn new(
        cache: &'a mut BlockCache<B>,
        sb: &'a Superblock,
        inode: &'a ExtInode,
    ) -> Result<Self, FsError> {
        if inode.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        inode.readable()?;
        let size = sb.stats.block_size;
        if inode.stat.size % size != 0 || inode.stat.size / size > 65536 {
            return Err(FsError::Corrupt);
        }
        Ok(Self { cache, sb, inode, buf: vec![0; size as usize] })
    }

    fn load(&mut self, block: u64) -> Result<(), FsError> {
        let size = self.sb.stats.block_size;
        if block >= self.inode.stat.size / size {
            return Err(FsError::Corrupt);
        }
        blocks::read(self.cache, self.sb, self.inode, block * size, &mut self.buf)?;
        Ok(())
    }

    // Visit one block, stopping at an entry boundary for paged iteration or lookup.
    fn visit(
        &mut self,
        block: u64,
        mut off: usize,
        visit: &mut impl FnMut(u64, Option<FileKind>, &str) -> bool,
    ) -> Result<(usize, bool), FsError> {
        self.load(block)?;
        while off < self.buf.len() {
            let entry = &self.buf[off..];
            let ino = u64::from(u32le(entry, 0)?);
            let mut len = usize::from(u16le(entry, 4)?);
            if self.buf.len() == 65536 && (len == 65535 || len == 0) {
                len = 65536;
            }
            if len < 8 || len % 4 != 0 || len > entry.len() {
                return Err(FsError::Corrupt);
            }
            let (name_len, ty) = if self.sb.file_types {
                (usize::from(entry[6]), entry[7])
            } else {
                (usize::from(u16le(entry, 6)?), 0)
            };
            let name = read_slice(&entry[..len], 8, name_len)?;
            off += len;
            if ino == 0 || ty == 0xde || name == b"." || name == b".." {
                continue;
            }
            let name = core::str::from_utf8(name).map_err(|_| FsError::Unsupported)?;
            if !is_valid_entry_name(name) || ino > self.sb.stats.total_inodes {
                return Err(FsError::Corrupt);
            }
            let kind = match ty {
                0 => None,
                1 => Some(FileKind::Regular),
                2 => Some(FileKind::Dir),
                7 => Some(FileKind::Symlink),
                _ => Some(FileKind::Other),
            };
            if visit(ino, kind, name) {
                return Ok((off, true));
            }
        }
        Ok((off, false))
    }

    fn index_leaf(&mut self, name: &str) -> Result<Option<(u64, bool)>, FsError> {
        self.load(0)?;
        let Some(hash) = name_hash(self.sb, self.buf[28], name.as_bytes()) else {
            return Ok(None);
        };
        let depth = self.buf[30];
        if depth > 3 || self.buf[29] != 8 {
            return Ok(None);
        }
        let mut visited = [0; 5];
        let mut collision = false;
        for level in 0..=usize::from(depth) {
            let at = if level == 0 { 32 } else { 8 };
            let limit = usize::from(u16le(&self.buf, at)?);
            let count = usize::from(u16le(&self.buf, at + 2)?);
            if count == 0 || count > limit || at + 8 * limit > self.buf.len() {
                return Ok(None);
            }
            let mut lo = 1;
            let mut hi = count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if u32le(&self.buf, at + 8 * mid)? <= hash {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo < count && u32le(&self.buf, at + lo * 8)? == hash | 1 {
                collision = true;
            }
            let block = u64::from(u32le(&self.buf, at + (lo - 1) * 8 + 4)? & 0x0fffffff);
            if visited[..=level].contains(&block) || block >= self.inode.stat.size / self.sb.stats.block_size
            {
                return Ok(None);
            }
            if level == usize::from(depth) {
                return Ok(Some((block, collision)));
            }
            visited[level + 1] = block;
            self.load(block)?;
        }
        Ok(None)
    }

    pub fn lookup(&mut self, name: &str) -> Result<u64, FsError> {
        let mut found = None;
        let mut check = |ino, _, candidate: &str| {
            if candidate != name {
                return false;
            }
            found = Some(ino);
            true
        };
        if self.inode.flags & INDEX != 0 {
            if let Some((block, collision)) = self.index_leaf(name)? {
                if self.visit(block, 0, &mut check)?.1 {
                    return found.ok_or(FsError::Corrupt);
                }
                if !collision {
                    return Err(FsError::NotFound);
                }
            }
        }
        for block in 0..self.inode.stat.size / self.sb.stats.block_size {
            if self.visit(block, 0, &mut check)?.1 {
                return found.ok_or(FsError::Corrupt);
            }
        }
        Err(FsError::NotFound)
    }

    pub fn list(&mut self, mut pos: u64, max: usize, out: &mut Vec<FsDirEntry>) -> Result<u64, FsError> {
        if pos >= self.inode.stat.size {
            return Ok(u64::MAX);
        }
        if max == 0 {
            return Ok(pos);
        }
        let size = self.sb.stats.block_size;
        let mut remaining = max;
        while pos < self.inode.stat.size {
            let block = pos / size;
            let mut unknown = Vec::new();
            let (end, stop) = self.visit(block, (pos % size) as usize, &mut |ino, kind, name| {
                if kind.is_none() {
                    unknown.push(out.len());
                }
                out.push(FsDirEntry { ino, kind: kind.unwrap_or(FileKind::Other), name: name.into() });
                remaining -= 1;
                remaining == 0
            })?;
            for i in unknown {
                out[i].kind = ExtInode::read(self.cache, self.sb, out[i].ino)?.stat.kind;
            }
            pos = block * size + end as u64;
            if stop && pos < self.inode.stat.size {
                return Ok(pos);
            }
        }
        Ok(u64::MAX)
    }
}
