//! A writable 4 KiB block device over one fully allocated file in offline Android userdata.
//! Opening walks the ext4 metadata read-only. Only the resulting file data runs survive
//! into the block I/O path. The caller must own the card exclusively until it is released.
#![forbid(unsafe_code)]

use alloc::{collections::BTreeMap, vec, vec::Vec};
use core::ops::Range;
use makepad_os_core::{
    hal::HalError,
    store::{BlockDevice, StoreSuperblock, STORE_BLOCK_SIZE},
};

use crate::dwmmc::{dho900_card, DwMmc, ParmTable, SECTOR};
use crate::mmio::MmioSpace;
use crate::{SocError, SocResult};

pub const EXT4_PINNED_MIN_BYTES: u64 = 512 * 1024 * 1024;
pub const EXT4_PINNED_FILENAME: &str = "makepad_store.img";

const BLOCK: usize = STORE_BLOCK_SIZE;
const SECTORS_PER_BLOCK: u64 = (BLOCK / SECTOR) as u64;
const EXTENTS_FL: u32 = 0x80000;
const UNSUPPORTED_INODE_FLAGS: u32 = 0x800 | 0x1000_0000 | 0x4; // encrypted, inline, compressed
const FILETYPE: u32 = 0x2;
const WIDE: u32 = 0x80;
const FLEX_BG: u32 = 0x200;
const SUPPORTED_INCOMPAT: u32 = FILETYPE | 0x40 | WIDE | FLEX_BG | 0x400 | 0x2000 | 0x4000 | 0x8000 | 0x10000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ext4PinnedError {
    InvalidParm,
    NoUserdataPartition,
    Io(SocError),
    BadSuperblock,
    UnsupportedBlockSize,
    DirtyJournal,
    FilesystemNotClean,
    UnsupportedFeature,
    FileNotFound,
    InvalidInode,
    FileTooSmall,
    UnalignedFileSize,
    UnwrittenOrSparse,
    ExtentOutOfBounds,
    MetadataOverlap,
    NotMakepadStore,
}

use Ext4PinnedError as Error;

impl From<SocError> for Ext4PinnedError {
    fn from(error: SocError) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedExtent {
    pub logical_block: u64,
    pub physical_lba: u64,
    pub block_count: u64,
}

pub struct Ext4PinnedFileDevice<M: MmioSpace> {
    mmc: DwMmc<M>,
    extents: Vec<PinnedExtent>,
    total_blocks: u64,
    writable: bool,
}

// All offsets passed here are inside fixed-size on-disk structures, or inside entries
// whose count and size have already been checked against the containing block.
fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn pair(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

fn userdata_bounds(table: &ParmTable, card_sectors: Option<u64>) -> Result<(u64, u64), Error> {
    table.verify_dho900().map_err(|_| Error::InvalidParm)?;
    let part = table.find("userdata").ok_or(Error::NoUserdataPartition)?;
    let card_sectors = card_sectors.ok_or(SocError::NoDevice)?;
    let available = card_sectors.checked_sub(part.lba).ok_or(Error::InvalidParm)?;
    let sectors = part.sectors.unwrap_or(available);
    if part.lba < dho900_card::USERDATA_LBA || sectors > available || sectors < SECTORS_PER_BLOCK {
        return Err(Error::InvalidParm);
    }
    // A replacement card may move userdata later to make room for a dedicated store.
    // Recheck isolation even for a table assembled in memory rather than parsed from PARM.
    for p in &table.parts {
        if core::ptr::eq(p, part) {
            continue;
        }
        let end = match p.sectors {
            Some(n) => p.lba.checked_add(n).ok_or(Error::InvalidParm)?,
            None => card_sectors,
        };
        if p.name == "userdata" || (p.lba < part.lba + sectors && part.lba < end) {
            return Err(Error::InvalidParm);
        }
    }
    Ok((part.lba, sectors))
}

struct Inode {
    mode: u16,
    links: u16,
    flags: u32,
    size: u64,
    map: [u8; 60],
}

/// Temporary state for the read-only walk. Each claimed interval is disjoint from all
/// previous ones, so a later tree node cannot alias even an earlier leaf of the same file.
struct Filesystem<'a, M: MmioSpace> {
    mmc: &'a mut DwMmc<M>,
    first_lba: u64,
    blocks: u64,
    inodes: u32,
    inodes_per_group: u32,
    inode_size: usize,
    inode_tables: Vec<u64>,
    occupied: BTreeMap<u64, u64>, // filesystem block -> exclusive end
    filetype: bool,
}

impl<'a, M: MmioSpace> Filesystem<'a, M> {
    fn open(mmc: &'a mut DwMmc<M>, first_lba: u64, sectors: u64) -> Result<Self, Error> {
        let mut sb = [0; 1024];
        mmc.read_sectors(first_lba + 2, &mut sb)?;
        if le16(&sb, 56) != 0xef53 || le32(&sb, 20) != 0 {
            return Err(Error::BadSuperblock);
        }
        if le32(&sb, 24) != 2 {
            return Err(Error::UnsupportedBlockSize);
        }
        let compat = le32(&sb, 92);
        let incompat = le32(&sb, 96);
        let ro_compat = le32(&sb, 100);
        if incompat & 4 != 0 {
            return Err(Error::DirtyJournal);
        }
        // In particular META_BG moves the GDT, BIGALLOC changes bitmap geometry and
        // shared blocks can give the same physical data to multiple files.
        const SUPPORTED_RO_COMPAT: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x400 | 0x2000;
        if incompat & !SUPPORTED_INCOMPAT != 0 || ro_compat & !SUPPORTED_RO_COMPAT != 0 {
            return Err(Error::UnsupportedFeature);
        }
        if le16(&sb, 58) & 3 != 1 {
            return Err(Error::FilesystemNotClean);
        }
        let wide = incompat & WIDE != 0;
        let blocks = pair(le32(&sb, 4), if wide { le32(&sb, 336) } else { 0 });
        let blocks_per_group = u64::from(le32(&sb, 32));
        let inodes = le32(&sb, 0);
        let inodes_per_group = le32(&sb, 40);
        let inode_size = if le32(&sb, 76) == 0 { 128 } else { usize::from(le16(&sb, 88)) };
        let desc_size = if wide { usize::from(le16(&sb, 254)) } else { 32 };
        if blocks < 2
            || blocks > sectors / SECTORS_PER_BLOCK
            || !(1..=8 * BLOCK as u64).contains(&blocks_per_group)
            || inodes < 2
            || !(1..=8 * BLOCK as u32).contains(&inodes_per_group)
            || !inode_size.is_power_of_two()
            || !(128..=BLOCK).contains(&inode_size)
            || (wide && (!desc_size.is_power_of_two() || !(64..=BLOCK).contains(&desc_size)))
        {
            return Err(Error::BadSuperblock);
        }
        let groups = blocks.div_ceil(blocks_per_group);
        let gdt_blocks = groups.div_ceil((BLOCK / desc_size) as u64);
        let table_blocks = (u64::from(inodes_per_group) * inode_size as u64).div_ceil(BLOCK as u64);
        if u64::from(inodes).div_ceil(u64::from(inodes_per_group)) > groups || gdt_blocks >= blocks {
            return Err(Error::BadSuperblock);
        }
        let mut fs = Self {
            mmc,
            first_lba,
            blocks,
            inodes,
            inodes_per_group,
            inode_size,
            inode_tables: Vec::new(),
            occupied: BTreeMap::new(),
            filetype: incompat & FILETYPE != 0,
        };

        // Include backup superblocks and reserved GDT expansion blocks as well as the
        // live GDT. FLEX_BG allows bitmap/table addresses outside their nominal group.
        let reserved_gdt = if compat & 0x10 != 0 { u64::from(le16(&sb, 206)) } else { 0 };
        let mut descriptors = vec![0; BLOCK];
        for group in 0..groups {
            let group_start = group * blocks_per_group;
            let group_end = (group_start + blocks_per_group).min(blocks);
            if has_super_copy(group, compat, ro_compat, &sb) {
                let len = 1 + gdt_blocks + reserved_gdt;
                if len > group_end - group_start {
                    return Err(Error::BadSuperblock);
                }
                fs.claim(group_start, len)?;
            }
            let per_block = (BLOCK / desc_size) as u64;
            let offset = (group % per_block) as usize * desc_size;
            if offset == 0 {
                fs.read_block(1 + group / per_block, &mut descriptors)?;
            }
            let desc = &descriptors[offset..offset + desc_size];
            let addr = |lo| pair(le32(desc, lo), if wide { le32(desc, lo + 32) } else { 0 });
            let table = addr(8);
            for (start, len) in [(addr(0), 1), (addr(4), 1), (table, table_blocks)] {
                if start == 0
                    || (incompat & FLEX_BG == 0
                        && (start < group_start || start.checked_add(len).is_none_or(|end| end > group_end)))
                {
                    return Err(Error::BadSuperblock);
                }
                fs.claim(start, len)?;
            }
            fs.inode_tables.push(table);
        }
        // A clean internal journal is still ext4 metadata. Protect its tree and its
        // data even if a damaged target inode claims part of the journal as file data.
        if compat & 4 != 0 {
            if le32(&sb, 228) != 0 || le32(&sb, 224) == 0 {
                return Err(Error::UnsupportedFeature);
            }
            let journal = fs.inode(le32(&sb, 224))?;
            if journal.mode & 0xf000 != 0x8000 {
                return Err(Error::InvalidInode);
            }
            fs.map_inode(&journal)?;
        }
        Ok(fs)
    }

    fn claim(&mut self, start: u64, count: u64) -> Result<(), Error> {
        let end = start.checked_add(count).filter(|&e| e <= self.blocks).ok_or(Error::ExtentOutOfBounds)?;
        if self.occupied.range(..end).next_back().is_some_and(|(_, &prior_end)| prior_end > start) {
            return Err(Error::MetadataOverlap);
        }
        self.occupied.insert(start, end);
        Ok(())
    }

    fn read_block(&mut self, block: u64, buf: &mut [u8]) -> Result<(), Error> {
        if block >= self.blocks {
            return Err(Error::ExtentOutOfBounds);
        }
        self.mmc.read_sectors(self.first_lba + block * SECTORS_PER_BLOCK, buf)?;
        Ok(())
    }

    fn inode(&mut self, ino: u32) -> Result<Inode, Error> {
        if ino == 0 || ino > self.inodes {
            return Err(Error::InvalidInode);
        }
        let idx = ino - 1;
        let table = self.inode_tables[(idx / self.inodes_per_group) as usize];
        let offset = u64::from(idx % self.inodes_per_group) * self.inode_size as u64;
        let mut block = vec![0; BLOCK];
        self.read_block(table + offset / BLOCK as u64, &mut block)?;
        let at = (offset % BLOCK as u64) as usize;
        let inode = &block[at..at + self.inode_size];
        Ok(Inode {
            mode: le16(inode, 0),
            links: le16(inode, 26),
            flags: le32(inode, 32),
            size: pair(le32(inode, 4), le32(inode, 108)),
            map: inode[40..100].try_into().unwrap(),
        })
    }

    fn map_inode(&mut self, inode: &Inode) -> Result<Vec<PinnedExtent>, Error> {
        if inode.flags & UNSUPPORTED_INODE_FLAGS != 0 || inode.size == 0 || inode.size % BLOCK as u64 != 0 {
            return Err(Error::InvalidInode);
        }
        let mut map = FileMap { runs: Vec::new(), next: 0, total: inode.size / BLOCK as u64 };
        if map.total > self.blocks {
            return Err(Error::ExtentOutOfBounds);
        }
        if inode.flags & EXTENTS_FL != 0 {
            let depth = le16(&inode.map, 6);
            if depth > 5 {
                return Err(Error::InvalidInode);
            }
            self.extent_node(&inode.map, depth, &mut map)?;
        } else {
            // Twelve direct addresses, then single, double and triple indirection.
            for (i, ptr) in inode.map.chunks_exact(4).enumerate() {
                if map.next == map.total {
                    break;
                }
                self.legacy_pointer(u64::from(le32(ptr, 0)), i.saturating_sub(11), &mut map)?;
            }
        }
        if map.next != map.total {
            return Err(Error::UnwrittenOrSparse);
        }
        Ok(map.runs)
    }

    fn extent_node(&mut self, node: &[u8], depth: u16, map: &mut FileMap) -> Result<(), Error> {
        let count = usize::from(le16(node, 2));
        let capacity = usize::from(le16(node, 4));
        if le16(node, 0) != 0xf30a || le16(node, 6) != depth || count > capacity || 12 + capacity * 12 > node.len() {
            return Err(Error::InvalidInode);
        }
        if count == 0 {
            return Err(Error::UnwrittenOrSparse);
        }
        for entry in node[12..12 + count * 12].chunks_exact(12) {
            if u64::from(le32(entry, 0)) != map.next {
                return Err(Error::UnwrittenOrSparse);
            }
            if depth == 0 {
                let len = le16(entry, 4);
                if !(1..=0x8000).contains(&len) {
                    return Err(Error::UnwrittenOrSparse);
                }
                self.data_run(pair(le32(entry, 8), u32::from(le16(entry, 6))), u64::from(len), map)?;
            } else {
                let block = pair(le32(entry, 4), u32::from(le16(entry, 8)));
                let child = self.pointer_block(block)?;
                self.extent_node(&child, depth - 1, map)?;
            }
        }
        Ok(())
    }

    fn pointer_block(&mut self, block: u64) -> Result<Vec<u8>, Error> {
        if block == 0 {
            return Err(Error::ExtentOutOfBounds);
        }
        self.claim(block, 1)?;
        let mut buf = vec![0; BLOCK];
        self.read_block(block, &mut buf)?;
        Ok(buf)
    }

    fn legacy_pointer(&mut self, block: u64, depth: usize, map: &mut FileMap) -> Result<(), Error> {
        if block == 0 {
            return Err(Error::UnwrittenOrSparse);
        }
        if depth == 0 {
            return self.data_run(block, 1, map);
        }
        for ptr in self.pointer_block(block)?.chunks_exact(4) {
            if map.next == map.total {
                break;
            }
            self.legacy_pointer(u64::from(le32(ptr, 0)), depth - 1, map)?;
        }
        Ok(())
    }

    fn data_run(&mut self, block: u64, count: u64, map: &mut FileMap) -> Result<(), Error> {
        if block == 0 {
            return Err(Error::ExtentOutOfBounds);
        }
        if count > map.total - map.next {
            return Err(Error::UnwrittenOrSparse);
        }
        self.claim(block, count)?;
        let lba = self.first_lba + block * SECTORS_PER_BLOCK;
        if let Some(last) = map.runs.last_mut().filter(|r| r.physical_lba + r.block_count * SECTORS_PER_BLOCK == lba) {
            last.block_count += count;
        } else {
            map.runs.push(PinnedExtent { logical_block: map.next, physical_lba: lba, block_count: count });
        }
        map.next += count;
        Ok(())
    }

    fn find_file(&mut self) -> Result<Inode, Error> {
        let root = self.inode(2)?;
        if root.mode & 0xf000 != 0x4000 {
            return Err(Error::InvalidInode);
        }
        let mut buf = vec![0; BLOCK];
        let mut found = None;
        for run in self.map_inode(&root)? {
            for i in 0..run.block_count {
                self.mmc.read_sectors(run.physical_lba + i * SECTORS_PER_BLOCK, &mut buf)?;
                let mut entries = &buf[..];
                while !entries.is_empty() {
                    if entries.len() < 8 {
                        return Err(Error::InvalidInode);
                    }
                    let ino = le32(entries, 0);
                    let len = usize::from(le16(entries, 4));
                    let name_len = if self.filetype { usize::from(entries[6]) } else { usize::from(le16(entries, 6)) };
                    if len < 8 || len % 4 != 0 || len > entries.len() || name_len > 255 || name_len > len - 8 {
                        return Err(Error::InvalidInode);
                    }
                    if ino != 0 && &entries[8..8 + name_len] == EXT4_PINNED_FILENAME.as_bytes() {
                        if found.is_some() {
                            return Err(Error::InvalidInode);
                        }
                        found = Some(ino);
                    }
                    entries = &entries[len..];
                }
            }
        }
        self.inode(found.ok_or(Error::FileNotFound)?)
    }
}

struct FileMap {
    runs: Vec<PinnedExtent>,
    next: u64,
    total: u64,
}

fn has_super_copy(group: u64, compat: u32, ro: u32, sb: &[u8]) -> bool {
    if group == 0 {
        return true;
    }
    if compat & 0x200 != 0 {
        // SPARSE_SUPER2
        return [le32(sb, 588), le32(sb, 592)].map(u64::from).contains(&group);
    }
    if ro & 1 == 0 || group == 1 {
        return true;
    }
    [3, 5, 7].into_iter().any(|base| {
        let mut n = group;
        while n % base == 0 {
            n /= base;
        }
        n == 1
    })
}

impl<M: MmioSpace> Ext4PinnedFileDevice<M> {
    pub fn open_verified(mmc: DwMmc<M>, table: &ParmTable) -> Result<Self, Error> {
        Self::open_verified_with_min_bytes(mmc, table, EXT4_PINNED_MIN_BYTES)
    }

    pub(crate) fn open_verified_with_min_bytes(
        mut mmc: DwMmc<M>,
        table: &ParmTable,
        min_bytes: u64,
    ) -> Result<Self, Error> {
        let (first, sectors) = userdata_bounds(table, mmc.card.map(|card| card.sectors))?;
        let mut fs = Filesystem::open(&mut mmc, first, sectors)?;
        let file = fs.find_file()?;
        if file.mode & 0xf000 != 0x8000
            || file.links != 1
            || file.flags & EXTENTS_FL == 0
            || file.flags & UNSUPPORTED_INODE_FLAGS != 0
        {
            return Err(Error::InvalidInode);
        }
        if file.size < min_bytes {
            return Err(Error::FileTooSmall);
        }
        if file.size % BLOCK as u64 != 0 {
            return Err(Error::UnalignedFileSize);
        }
        let total_blocks = file.size / BLOCK as u64;
        if total_blocks < 2 {
            return Err(Error::NotMakepadStore);
        }
        let extents = fs.map_inode(&file)?;
        drop(fs);
        let mut device = Self { mmc, extents, total_blocks, writable: false };
        let mut buf = vec![0; BLOCK];
        let mut valid = false;
        for slot in 0..2 {
            device.read_file_blocks(slot, &mut buf)?;
            // Bound the bitmap end before calling the shared on-disk decoder, including
            // when a corrupt sector has a matching CRC.
            let bitmap = pair(le32(&buf, 32), le32(&buf, 36));
            if bitmap.checked_add(u64::from(le32(&buf, 40))).is_none() {
                if buf[..8] == makepad_os_core::abi::STORE_MAGIC
                    && le32(&buf, 80) == makepad_os_core::abi::crc32_ieee(&buf[..80])
                {
                    return Err(Error::NotMakepadStore);
                }
                continue;
            }
            if StoreSuperblock::decode(&buf, slot, total_blocks).is_some() {
                valid = true;
            }
        }
        if !valid {
            return Err(Error::NotMakepadStore);
        }
        device.writable = true;
        Ok(device)
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }
    pub fn extents(&self) -> &[PinnedExtent] {
        &self.extents
    }
    pub fn host(&self) -> &DwMmc<M> { &self.mmc }

    pub fn host_mut(&mut self) -> &mut DwMmc<M> { &mut self.mmc }

    pub fn into_mmc(self) -> DwMmc<M> {
        self.mmc
    }

    fn read_file_blocks(&mut self, start: u64, buf: &mut [u8]) -> SocResult<()> {
        transfer_runs(&self.extents, self.total_blocks, start, buf.len(), |lba, range| {
            self.mmc.read_sectors(lba, &mut buf[range])
        })
    }
}

/// Validate the entire request before the first transfer, find the first run in O(log E),
/// and visit each subsequent contiguous run once.
fn transfer_runs(
    extents: &[PinnedExtent],
    total: u64,
    start: u64,
    bytes: usize,
    mut transfer: impl FnMut(u64, Range<usize>) -> SocResult<()>,
) -> SocResult<()> {
    let count = (bytes / BLOCK) as u64;
    let end = start.checked_add(count).filter(|&n| n <= total).ok_or(SocError::InvalidArg)?;
    if bytes % BLOCK != 0 {
        return Err(SocError::InvalidArg);
    }
    if start == end {
        return Ok(());
    }

    let first = extents.partition_point(|r| r.logical_block <= start) - 1;
    let mut pos = start;
    for run in &extents[first..] {
        let offset = pos - run.logical_block;
        let blocks = (end - pos).min(run.block_count - offset);
        let begin = (pos - start) as usize * BLOCK;
        transfer(run.physical_lba + offset * SECTORS_PER_BLOCK, begin..begin + blocks as usize * BLOCK)?;
        pos += blocks;
        if pos == end {
            break;
        }
    }
    Ok(())
}

impl<M: MmioSpace> BlockDevice for Ext4PinnedFileDevice<M> {
    fn block_count(&self) -> u64 {
        self.total_blocks
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.read_file_blocks(start_block, buf).map_err(Into::into)
    }

    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.writable {
            return Err(HalError::Unsupported);
        }
        transfer_runs(&self.extents, self.total_blocks, start_block, buf.len(), |lba, range| {
            self.mmc.write_sectors(lba, &buf[range])
        })
        .map_err(Into::into)
    }

    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwmmc::{
        dho900_card::USERDATA_LBA,
        tests::{stock_card, stock_host, Card},
        CMD, SDMMC_BASE,
    };
    use crate::mmio::MockMmio;
    use makepad_os_core::store::{workspace_len, Store, EXTENT_KIND_JIT_CACHE};

    // Two 64-block groups. The file inode is in the second group's inode table.
    // Its two leaf nodes map logical blocks 0..8 and 8..32 into separate groups.
    const FILE_INO: u32 = 44;
    const FILE_BLOCKS: u64 = 32;
    const FILE_OFFSET: usize = 11 * 128;
    const FIRST_RUN: u64 = 32;
    const SECOND_RUN: u64 = 80;

    fn lba(block: u64) -> u64 {
        USERDATA_LBA + SECTORS_PER_BLOCK * block
    }

    fn set16(buf: &mut [u8], at: usize, n: u16) {
        buf[at..at + 2].copy_from_slice(&n.to_le_bytes());
    }
    fn set32(buf: &mut [u8], at: usize, n: u32) {
        buf[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }

    fn extent_header(buf: &mut [u8], count: u16, depth: u16) {
        set16(buf, 0, 0xf30a);
        set16(buf, 2, count);
        set16(buf, 4, ((buf.len() - 12) / 12) as u16);
        set16(buf, 6, depth);
    }

    fn leaf(logical: u32, physical: u32, count: u16) -> [u8; BLOCK] {
        let mut out = [0; BLOCK];
        extent_header(&mut out, 1, 0);
        set32(&mut out, 12, logical);
        set16(&mut out, 16, count);
        set32(&mut out, 20, physical);
        out
    }

    fn image() -> MockMmio<Card> {
        let m = stock_card();
        let mut card = m.dev.borrow_mut();
        let mut sb = [0; 1024];
        set32(&mut sb, 0, 64);
        set32(&mut sb, 4, 128);
        set32(&mut sb, 24, 2);
        set32(&mut sb, 28, 2);
        set32(&mut sb, 32, 64);
        set32(&mut sb, 36, 64);
        set32(&mut sb, 40, 32);
        set16(&mut sb, 56, 0xef53);
        set16(&mut sb, 58, 1);
        set32(&mut sb, 76, 1);
        set16(&mut sb, 88, 128);
        set32(&mut sb, 92, 4); // HAS_JOURNAL
        set32(&mut sb, 96, FILETYPE | 0x40 | WIDE);
        set32(&mut sb, 224, 8);
        set16(&mut sb, 254, 64);
        card.write_bytes(USERDATA_LBA + 2, &sb);
        card.write_bytes(lba(64), &sb);

        let mut gdt = [0; BLOCK];
        for (off, group) in [(0, 0), (64, 64)] {
            set32(&mut gdt, off, group + 2);
            set32(&mut gdt, off + 4, group + 3);
            set32(&mut gdt, off + 8, group + 4);
        }
        card.write_bytes(lba(1), &gdt);
        card.write_bytes(lba(65), &gdt);
        let mut tables = [[0; BLOCK]; 2];
        let root = &mut tables[0][128..256];
        set16(root, 0, 0x41ed);
        set32(root, 4, BLOCK as u32);
        set16(root, 26, 2);
        set32(root, 40, 6); // legacy direct block
        let journal = &mut tables[0][7 * 128..8 * 128];
        set16(journal, 0, 0x8180);
        set32(journal, 4, BLOCK as u32);
        set32(journal, 40, 9);
        let file = &mut tables[1][FILE_OFFSET..FILE_OFFSET + 128];
        set16(file, 0, 0x8180);
        set32(file, 4, (FILE_BLOCKS as usize * BLOCK) as u32);
        set16(file, 26, 1);
        set32(file, 32, EXTENTS_FL);
        let tree = &mut file[40..100];
        extent_header(tree, 2, 1);
        set32(tree, 16, 7);
        set32(tree, 24, 8);
        set32(tree, 28, 11);
        card.write_bytes(lba(4), &tables[0]);
        card.write_bytes(lba(68), &tables[1]);
        card.write_bytes(lba(7), &leaf(0, FIRST_RUN as u32, 8));
        card.write_bytes(lba(11), &leaf(8, SECOND_RUN as u32, 24));
        let mut directory = [0; BLOCK];
        set32(&mut directory, 0, FILE_INO);
        set16(&mut directory, 4, BLOCK as u16);
        directory[6] = EXT4_PINNED_FILENAME.len() as u8;
        directory[7] = 1;
        directory[8..8 + EXT4_PINNED_FILENAME.len()].copy_from_slice(EXT4_PINNED_FILENAME.as_bytes());
        card.write_bytes(lba(6), &directory);
        card.write_bytes(lba(9), &[0xc8; BLOCK]);
        for block in [2, 3, 66, 67] {
            card.write_bytes(lba(block), &[0xff; BLOCK]);
        }
        drop(card);
        m
    }

    fn expected_runs() -> Vec<PinnedExtent> {
        vec![
            PinnedExtent { logical_block: 0, physical_lba: lba(FIRST_RUN), block_count: 8 },
            PinnedExtent { logical_block: 8, physical_lba: lba(SECOND_RUN), block_count: 24 },
        ]
    }

    fn open(m: &MockMmio<Card>) -> Result<Ext4PinnedFileDevice<&MockMmio<Card>>, Error> {
        let mut host = stock_host(m);
        let table = host.read_parm_table().unwrap();
        Ext4PinnedFileDevice::open_verified_with_min_bytes(host, &table, 2 * BLOCK as u64)
    }

    fn assert_rejected(m: &MockMmio<Card>, expected: Error) {
        m.clear_writes();
        assert_eq!(open(m).err(), Some(expected));
        assert!(
            m.writes_to(SDMMC_BASE + CMD).iter().all(|cmd| !matches!(cmd & 63, 24 | 25)),
            "open must perform zero writes"
        );
    }

    #[test]
    fn rejects_dirty_journal_incompat_recover() {
        let m = image();
        let s = USERDATA_LBA + 2;
        let mut sb = m.dev.borrow().sector(s);
        let incompat = le32(&sb, 96);
        for (flag, error) in
            [(4, Error::DirtyJournal), (0x10, Error::UnsupportedFeature), (1 << 31, Error::UnsupportedFeature)]
        {
            set32(&mut sb, 96, incompat | flag);
            m.dev.borrow_mut().write_bytes(s, &sb);
            assert_rejected(&m, error);
        }
        set32(&mut sb, 96, incompat);
        for state in [0, 3] {
            set16(&mut sb, 58, state);
            m.dev.borrow_mut().write_bytes(s, &sb);
            assert_rejected(&m, Error::FilesystemNotClean);
        }
    }

    #[test]
    fn rejects_unwritten_extent_and_sparse_hole() {
        let m = image();
        for (logical, count) in [(8, 0x8001), (8, 0), (9, 23), (7, 24), (8, 23), (8, 25)] {
            m.dev.borrow_mut().write_bytes(lba(11), &leaf(logical, SECOND_RUN as u32, count));
            assert_rejected(&m, Error::UnwrittenOrSparse);
        }
    }

    #[test]
    fn rejects_metadata_aliases_in_both_groups_and_across_extent_subtrees() {
        let m = image();
        // Including the not-yet-visited second leaf (11) and the clean journal (9).
        for physical in [1, 2, 3, 4, 6, 7, 9, 11, 64, 65, 66, 67, 68] {
            m.dev.borrow_mut().write_bytes(lba(7), &leaf(0, physical, 8));
            assert_rejected(&m, Error::MetadataOverlap);
        }
        m.dev.borrow_mut().write_bytes(lba(7), &leaf(0, FIRST_RUN as u32, 8));
        m.dev.borrow_mut().write_bytes(lba(11), &leaf(8, FIRST_RUN as u32 + 7, 24));
        assert_rejected(&m, Error::MetadataOverlap);
        for physical in [0, 105] {
            m.dev.borrow_mut().write_bytes(lba(11), &leaf(8, physical, 24));
            assert_rejected(&m, Error::ExtentOutOfBounds);
        }
    }

    #[test]
    fn rejects_missing_mkpstr01_magic() {
        let m = image();
        assert_rejected(&m, Error::NotMakepadStore);
        m.dev.borrow_mut().write_bytes(lba(FIRST_RUN), b"MKPSTR01");
        assert_rejected(&m, Error::NotMakepadStore);
        let mut host = stock_host(&m);
        let table = host.read_parm_table().unwrap();
        assert_eq!(Ext4PinnedFileDevice::open_verified(host, &table).err(), Some(Error::FileTooSmall));
    }

    #[test]
    fn rejects_invalid_file_inode_or_out_of_card_geometry() {
        let m = image();
        let sector = lba(68) + (FILE_OFFSET / SECTOR) as u64;
        let file = FILE_OFFSET % SECTOR;
        let original = m.dev.borrow().sector(sector);
        for flags in [0, EXTENTS_FL | 0x800, EXTENTS_FL | 0x1000_0000, EXTENTS_FL | 4] {
            let mut sec = original;
            set32(&mut sec, file + 32, flags);
            m.dev.borrow_mut().write_bytes(sector, &sec);
            assert_rejected(&m, Error::InvalidInode);
        }
        for (offset, value) in [(0, 0x41ed), (26, 2)] {
            let mut sec = original;
            set16(&mut sec, file + offset, value);
            m.dev.borrow_mut().write_bytes(sector, &sec);
            assert_rejected(&m, Error::InvalidInode);
        }
        let mut sec = original;
        set32(&mut sec, file + 4, (FILE_BLOCKS * BLOCK as u64 + 1) as u32);
        m.dev.borrow_mut().write_bytes(sector, &sec);
        assert_rejected(&m, Error::UnalignedFileSize);
        let mut host = stock_host(&m);
        let mut table = host.read_parm_table().unwrap();
        table.parts.iter_mut().find(|p| p.name == "userdata").unwrap().sectors = Some(u64::MAX);
        assert_eq!(Ext4PinnedFileDevice::open_verified(host, &table).err(), Some(Error::InvalidParm));
    }

    #[test]
    fn root_directory_can_use_extents_or_indirect_blocks() {
        let m = image();
        let original = m.dev.borrow().sector(lba(4));
        let mut sec = original;
        let root = &mut sec[128..256];
        set32(root, 32, EXTENTS_FL);
        root[40..100].copy_from_slice(&leaf(0, 6, 1)[..60]);
        set16(root, 44, 4); // inode-resident extent header capacity
        m.dev.borrow_mut().write_bytes(lba(4), &sec);
        assert_rejected(&m, Error::NotMakepadStore); // found the file through the root's extent

        let mut sec = original;
        let root = &mut sec[128..256];
        set32(root, 4, 13 * BLOCK as u32);
        let mut unused = [0; BLOCK];
        set16(&mut unused, 4, BLOCK as u16);
        for index in 0..12 {
            let block = 12 + index;
            set32(root, 40 + index * 4, block as u32);
            m.dev.borrow_mut().write_bytes(lba(block as u64), &unused);
        }
        set32(root, 40 + 12 * 4, 24);
        m.dev.borrow_mut().write_bytes(lba(24), &6u32.to_le_bytes());
        m.dev.borrow_mut().write_bytes(lba(4), &sec);
        assert_rejected(&m, Error::NotMakepadStore); // entry was in the thirteenth block
        m.dev.borrow_mut().write_bytes(lba(6), &unused);
        assert_rejected(&m, Error::FileNotFound);
    }

    #[test]
    fn clean_pinned_file_roundtrips_store_without_touching_ext4_metadata() {
        let m = image();
        // Seed the file with a real formatted store, using the fixture's known LBAs.
        let seed = Ext4PinnedFileDevice {
            mmc: stock_host(&m),
            extents: expected_runs(),
            total_blocks: FILE_BLOCKS,
            writable: true,
        };
        let mut workspace = vec![0; workspace_len(FILE_BLOCKS)];
        Store::format(seed, &mut workspace).unwrap();
        let before = m.dev.borrow().sectors.clone();

        let mut dev = open(&m).unwrap(); // freshly formatted store has only a valid B superblock
        assert!(dev.is_writable());
        assert_eq!(dev.extents(), expected_runs());
        assert_eq!(dev.block_count(), FILE_BLOCKS);
        m.clear_writes();
        assert_eq!(dev.write_blocks(FILE_BLOCKS - 1, &[0; 2 * BLOCK]), Err(HalError::InvalidArg));
        assert_eq!(dev.write_blocks(u64::MAX, &[0; BLOCK]), Err(HalError::InvalidArg));
        assert_eq!(dev.write_blocks(0, &[0; 1]), Err(HalError::InvalidArg));
        assert_eq!(dev.write_blocks(FILE_BLOCKS, &[]), Ok(()));
        assert!(m.writes_to(SDMMC_BASE + CMD).iter().all(|cmd| !matches!(cmd & 63, 24 | 25)));

        // A single caller buffer crosses the discontinuity in physical LBAs.
        let mut pair = [0x51; 2 * BLOCK];
        pair[BLOCK..].fill(0xa6);
        dev.write_blocks(7, &pair).unwrap();
        assert_eq!(m.dev.borrow().sector(lba(FIRST_RUN + 7)), [0x51; SECTOR]);
        assert_eq!(m.dev.borrow().sector(lba(SECOND_RUN)), [0xa6; SECTOR]);
        let mut read = [0; 2 * BLOCK];
        dev.read_blocks(7, &mut read).unwrap();
        assert_eq!(read, pair);

        let mut store = Store::mount(dev, &mut workspace).unwrap();
        store.stage_put_kv(b"/boot/source", b"internal").unwrap();
        store.stage_put_kv(b"/cache/name", b"jit").unwrap();
        let extent = store.stage_alloc_extent(19, BLOCK as u64, false, EXTENT_KIND_JIT_CACHE).unwrap();
        store.write_extent(&extent, 0, &[0xd2; BLOCK]).unwrap();
        store.commit().unwrap();
        let mut mmc = store.into_device().into_mmc();
        let table = mmc.read_parm_table().unwrap();
        let dev = Ext4PinnedFileDevice::open_verified_with_min_bytes(mmc, &table, 2 * BLOCK as u64).unwrap();
        let mut store = Store::mount(dev, &mut workspace).unwrap();
        for (key, value) in [(b"/boot/source".as_slice(), b"internal".as_slice()), (b"/cache/name", b"jit")] {
            let n = store.get_kv(key, &mut read).unwrap();
            assert_eq!(&read[..n], value);
        }
        assert_eq!(store.find_extent(19).unwrap(), Some(extent));
        store.read_extent(&extent, 0, &mut read[..BLOCK]).unwrap();
        assert_eq!(read[..BLOCK], [0xd2; BLOCK]);

        // Compare both sparse maps outside the file. This also catches writes of zeroes
        // to previously absent sectors anywhere on the card.
        let outside_file = |s: &u64| {
            !(lba(FIRST_RUN)..lba(FIRST_RUN + 8)).contains(s) && !(lba(SECOND_RUN)..lba(SECOND_RUN + 24)).contains(s)
        };
        let after = m.dev.borrow();
        assert!(before
            .iter()
            .filter(|(s, _)| outside_file(s))
            .eq(after.sectors.iter().filter(|(s, _)| outside_file(s))));
    }
}
