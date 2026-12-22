//! Revision 1 ext2. Every block group has a backup superblock and descriptor
//! table, followed by its two bitmaps, inode table and contiguous allocation
//! prefix. No journal, extents or resize-inode features are needed.
use crate::{invalid, regular, tree::{ino, Data, Entry, Node}};
use makepad_os_core::ota::Sha256;
use std::{fs::File, io::{self, Read, Seek, SeekFrom, Write}, path::Path};

pub const BLOCK: usize = 4096;
const INODE: usize = 256;
const PER_BLOCK: u32 = (BLOCK / INODE) as u32;
const FANOUT: u64 = (BLOCK / 4) as u64;
const LOGICAL_END: u64 = 12 + FANOUT + FANOUT * FANOUT + FANOUT * FANOUT * FANOUT;
const GROUP_LIMIT: u64 = (8 * BLOCK) as u64;
const BLOCKS_MIB: u64 = (1 << 20) / BLOCK as u64;

fn w16(b: &mut [u8], at: usize, n: u16) { b[at..at + 2].copy_from_slice(&n.to_le_bytes()); }
fn w32(b: &mut [u8], at: usize, n: u32) { b[at..at + 4].copy_from_slice(&n.to_le_bytes()); }
fn offset(block: u32) -> u64 { u64::from(block) * BLOCK as u64 }
fn put(file: &mut File, at: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.write_all(bytes)
}

#[derive(Clone, Copy)]
struct Layout {
    groups: u32,
    blocks: u32,
    inodes: u32,
    descriptors: u32,
    overhead: u32,
}

impl Layout {
    fn new(used: u32, occupied: u32, spare_mib: u64) -> io::Result<Self> {
        let large = || invalid("volume exceeds ext2 geometry");
        let spare = spare_mib.checked_mul(BLOCKS_MIB).ok_or_else(large)?;
        let blocks = spare.checked_add(used.into()).ok_or_else(large)?;
        // Cargo creates many small metadata files. Even the smallest target
        // can spend a MiB on single-block files. Larger volumes use one free
        // inode per 16 KiB. Read-only roots need no spare inodes.
        let free_inodes = (spare / 4).max(spare.min(BLOCKS_MIB));
        let inodes = u64::from(occupied) + free_inodes;
        let mut groups = blocks.max(inodes).div_ceil(GROUP_LIMIT).max(1);
        loop {
            if groups > u64::from(u16::MAX) + 1 { return Err(large()); }
            let descriptors = (groups * 32).div_ceil(BLOCK as u64);
            let inode_blocks = inodes.div_ceil(groups * u64::from(PER_BLOCK));
            let overhead = 3 + descriptors + inode_blocks;
            let per_group = (overhead + blocks.div_ceil(groups)).next_multiple_of(BLOCKS_MIB);
            if per_group <= GROUP_LIMIT {
                return Ok(Self {
                    groups: groups as u32, blocks: per_group as u32, inodes: inode_blocks as u32 * PER_BLOCK,
                    descriptors: descriptors as u32, overhead: overhead as u32,
                });
            }
            groups = blocks.div_ceil(GROUP_LIMIT - overhead);
        }
    }

    fn capacity(self) -> u32 { self.blocks - self.overhead }

    fn data(self, index: u32) -> io::Result<u32> {
        let group = index / self.capacity();
        if group >= self.groups { return Err(invalid("input grew while building image")); }
        Ok(group * self.blocks + self.overhead + index % self.capacity())
    }

    fn inode(self, ino: u32) -> u64 {
        let group = (ino - 1) / self.inodes;
        let index = (ino - 1) % self.inodes;
        offset(group * self.blocks + self.descriptors + 3) + u64::from(index) * INODE as u64
    }

    fn metadata(self, file: &mut File, label: &str, nodes: &[Node], data: u32) -> io::Result<()> {
        let occupied = nodes.len() as u32 + 9;
        let mut superblock = [0u8; 1024];
        let sb = &mut superblock[..];
        w32(sb, 0, self.groups * self.inodes);
        w32(sb, 4, self.groups * self.blocks);
        w32(sb, 12, self.groups * self.capacity() - data);
        w32(sb, 16, self.groups * self.inodes - occupied);
        w32(sb, 24, 2); // 1024 << 2 bytes per block and fragment
        w32(sb, 28, 2);
        w32(sb, 32, self.blocks);
        w32(sb, 36, self.blocks);
        w32(sb, 40, self.inodes);
        w16(sb, 54, u16::MAX); // no mount-count expiry
        w16(sb, 56, 0xef53);
        w16(sb, 58, 1); // clean
        w16(sb, 60, 2); // remount read-only on error
        w32(sb, 76, 1); // dynamic revision
        w32(sb, 84, 11);
        w16(sb, 88, INODE as u16);
        w32(sb, 96, 2); // directory entry file types
        w32(sb, 100, 2); // high file size word
        sb[104..120].copy_from_slice(&Sha256::digest(label.as_bytes())[..16]);
        sb[120..120 + label.len()].copy_from_slice(label.as_bytes());
        let mut dirs = vec![0u16; self.groups as usize];
        for (index, node) in nodes.iter().enumerate() {
            if matches!(node.data, Data::Dir(_)) { dirs[((ino(index) - 1) / self.inodes) as usize] += 1; }
        }
        let mut table = vec![0; self.groups as usize * 32];
        for group in 0..self.groups {
            let map = group * self.blocks + 1 + self.descriptors;
            let allocated = data.saturating_sub(group * self.capacity()).min(self.capacity()) + self.overhead;
            let used = occupied.saturating_sub(group * self.inodes).min(self.inodes);
            let descriptor = &mut table[group as usize * 32..];
            w32(descriptor, 0, map);
            w32(descriptor, 4, map + 1);
            w32(descriptor, 8, map + 2);
            w16(descriptor, 12, (self.blocks - allocated) as u16);
            w16(descriptor, 14, (self.inodes - used) as u16);
            w16(descriptor, 16, dirs[group as usize]);
            put(file, offset(map), &bitmap(allocated, self.blocks))?;
            put(file, offset(map + 1), &bitmap(used, self.inodes))?;
        }
        for group in 0..self.groups {
            w16(sb, 90, group as u16);
            let base = offset(group * self.blocks);
            put(file, base + if group == 0 { 1024 } else { 0 }, sb)?;
            put(file, base + BLOCK as u64, &table)?;
        }
        Ok(())
    }
}

fn bitmap(used: u32, count: u32) -> [u8; BLOCK] {
    let mut bits = [0xff; BLOCK];
    // Bits outside the group's usable range must remain unavailable.
    for bit in used..count { bits[bit as usize / 8] &= !(1 << (bit % 8)); }
    bits
}

/// The sizing pass uses the same allocation order as the emitting pass.
/// A missing disk uses nonzero placeholder addresses for indirect blocks.
struct Blocks<'a> {
    disk: Option<(&'a mut File, Layout)>,
    used: u32,
}

impl Blocks<'_> {
    fn reserve(&mut self) -> io::Result<u32> {
        let index = self.used;
        self.used = index.checked_add(1).ok_or_else(|| invalid("ext2 block count overflow"))?;
        match &self.disk { Some((_, layout)) => layout.data(index), None => Ok(self.used) }
    }

    fn put(&mut self, block: u32, bytes: &[u8]) -> io::Result<()> {
        if let Some((file, _)) = &mut self.disk { put(file, offset(block), bytes)?; }
        Ok(())
    }
}

#[derive(Default)]
struct Indirect {
    block: u32,
    bytes: Vec<u8>,
}

/// Ascending logical block numbers only. At most one unfinished pointer
/// block per depth survives, including for a sparse multi-gigabyte file.
struct Map {
    roots: [u8; 60],
    path: [Indirect; 3],
}

impl Map {
    fn new() -> Self { Self { roots: [0; 60], path: Default::default() } }

    fn append(&mut self, out: &mut Blocks<'_>, logical: u64, bytes: &[u8]) -> io::Result<()> {
        if logical >= LOGICAL_END { return Err(invalid("file exceeds ext2 indirect tree")); }
        if bytes == &[0u8; BLOCK][..bytes.len()] { return Ok(()); }
        let (mut slot, mut rest, mut span, mut depth) = (logical as usize, 0, 1, 0);
        if logical >= 12 {
            (slot, rest, span, depth) = (12, logical - 12, FANOUT, 1);
            while rest >= span {
                rest -= span;
                span *= FANOUT;
                slot += 1;
                depth += 1;
            }
        }
        let mut map = &mut self.roots[..];
        for pointer in self.path.iter_mut().take(depth) {
            if map[slot * 4..slot * 4 + 4] == [0; 4] {
                if pointer.block != 0 { out.put(pointer.block, &pointer.bytes)?; }
                pointer.block = out.reserve()?;
                pointer.bytes.clear();
                pointer.bytes.resize(BLOCK, 0);
                w32(map, slot * 4, pointer.block);
            }
            map = &mut pointer.bytes;
            span /= FANOUT;
            slot = (rest / span) as usize;
            rest %= span;
        }
        let address = out.reserve()?;
        w32(map, slot * 4, address);
        out.put(address, bytes)
    }

    fn finish(self, out: &mut Blocks<'_>) -> io::Result<[u8; 60]> {
        for pointer in self.path {
            if pointer.block != 0 { out.put(pointer.block, &pointer.bytes)?; }
        }
        Ok(self.roots)
    }

    fn directory(&mut self, out: &mut Blocks<'_>, entries: &[Entry]) -> io::Result<u64> {
        let mut block = [0u8; BLOCK];
        let (mut logical, mut pos, mut last) = (0, 0, 0);
        for entry in entries {
            let record = (8 + entry.name.len()).next_multiple_of(4);
            if pos + record > BLOCK {
                w16(&mut block, last + 4, (BLOCK - last) as u16);
                self.append(out, logical, &block)?;
                logical += 1;
                block.fill(0);
                pos = 0;
            }
            w32(&mut block, pos, entry.ino);
            w16(&mut block, pos + 4, record as u16);
            block[pos + 6] = entry.name.len() as u8;
            block[pos + 7] = entry.ty;
            block[pos + 8..pos + 8 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            last = pos;
            pos += record;
        }
        w16(&mut block, last + 4, (BLOCK - last) as u16);
        self.append(out, logical, &block)?;
        let size = (logical + 1) * BLOCK as u64;
        if size > u32::MAX as u64 { return Err(invalid("directory exceeds ext2 size")); }
        Ok(size)
    }
}

fn encode(nodes: &[Node], disk: Option<(&mut File, Layout)>) -> io::Result<u32> {
    let mut out = Blocks { disk, used: 0 };
    let mut buf = vec![0; 64 * BLOCK];
    for (index, node) in nodes.iter().enumerate() {
        let before = out.used;
        let mut map = Map::new();
        let size = match &node.data {
            Data::Dir(entries) => map.directory(&mut out, entries)?,
            Data::Link(target) => {
                if target.len() < map.roots.len() { map.roots[..target.len()].copy_from_slice(target.as_bytes()); }
                else { map.append(&mut out, 0, target.as_bytes())?; }
                target.len() as u64
            }
            Data::File(path, len) => {
                let mut file = regular(path)?;
                if file.metadata()?.len() != *len { return Err(invalid(format!("changed input {}", path.display()))); }
                if *len > LOGICAL_END * BLOCK as u64 { return Err(invalid("file exceeds ext2 size")); }
                let mut at = 0;
                while at < *len {
                    let n = (*len - at).min(buf.len() as u64) as usize;
                    file.read_exact(&mut buf[..n])?;
                    for (i, chunk) in buf[..n].chunks(BLOCK).enumerate() {
                        map.append(&mut out, at / BLOCK as u64 + i as u64, chunk)?;
                    }
                    at += n as u64;
                }
                *len
            }
        };
        let roots = map.finish(&mut out)?;
        let sectors = (out.used - before).checked_mul((BLOCK / 512) as u32).ok_or_else(|| invalid("ext2 i_blocks overflow"))?;
        if let Some((file, layout)) = &mut out.disk {
            let mut inode = [0u8; INODE];
            w16(&mut inode, 0, node.mode);
            w32(&mut inode, 4, size as u32);
            w16(&mut inode, 26, node.links);
            w32(&mut inode, 28, sectors);
            inode[40..100].copy_from_slice(&roots);
            w32(&mut inode, 108, (size >> 32) as u32);
            put(file, layout.inode(ino(index)), &inode)?;
        }
    }
    Ok(out.used)
}

pub fn write(dir: &Path, label: &str, nodes: Vec<Node>, spare_mib: u64) -> io::Result<()> {
    let data = encode(&nodes, None)?;
    let layout = Layout::new(data, nodes.len() as u32 + 9, spare_mib)?;
    let mut file = File::create_new(dir.join(label))?;
    file.set_len(offset(layout.groups * layout.blocks))?;
    if encode(&nodes, Some((&mut file, layout)))? != data { return Err(invalid("input allocation changed")); }
    layout.metadata(&mut file, label, &nodes, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_indirect_holes_need_only_the_touched_branches() {
        let mut map = Map::new();
        let mut blocks = Blocks { disk: None, used: 0 };
        let first = 12 + FANOUT + FANOUT * FANOUT;
        assert!(offset(first as u32) > u32::MAX as u64);
        map.append(&mut blocks, first, &[1]).unwrap();
        assert_eq!(blocks.used, 4);
        map.append(&mut blocks, first + 1, &[0]).unwrap();
        assert_eq!(blocks.used, 4);
        map.append(&mut blocks, LOGICAL_END - 1, &[2]).unwrap();
        assert_eq!(blocks.used, 7);
        assert!(map.append(&mut blocks, LOGICAL_END, &[3]).is_err());
        let roots = map.finish(&mut blocks).unwrap();
        assert_eq!(&roots[..56], &[0; 56]);
        assert_eq!(&roots[56..], &1u32.to_le_bytes());
    }
}
