use alloc::string::String;
use fs_common::binary::{read_u16_le as u16le, read_u32_le as u32le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError, FsKind, FsStatVfs, MAX_NAME_BYTES};

pub(crate) struct Superblock {
    pub stats: FsStatVfs,
    pub inode_size: u64,
    pub inodes_per_group: u64,
    desc_size: u64,
    pub file_types: bool,
    pub huge_files: bool,
    pub large_dirs: bool,
    pub unsigned_hash: bool,
    pub hash_seed: [u32; 4],
}

impl Superblock {
    pub fn read<B: BlockReader>(cache: &mut BlockCache<B>) -> Result<Self, FsError> {
        let mut sb = [0; 1024];
        cache.read_meta_at(1024, &mut sb)?;
        if u16le(&sb, 56)? != 0xef53 {
            return Err(FsError::Corrupt);
        }
        let log = u32le(&sb, 24)?;
        if log > 6 {
            return Err(FsError::Corrupt);
        }
        let block_size = 1024u64 << log;
        let compat = u32le(&sb, 92)?;
        let incompat = u32le(&sb, 96)?;
        let ro = u32le(&sb, 100)?;
        // FILETYPE, EXTENTS, 64BIT, FLEX_BG, EA_INODE, CSUM_SEED, LARGEDIR,
        // INLINE_DATA and ENCRYPT. Inodes using the last two are metadata-only.
        const SUPPORTED: u32 = 0x2 | 0x40 | 0x80 | 0x200 | 0x400 | 0x2000 | 0x4000 | 0x8000 | 0x10000;
        if incompat & !SUPPORTED != 0 {
            return Err(FsError::Unsupported);
        }
        let wide = incompat & 0x80 != 0;
        let count = |lo, hi| -> Result<u64, FsError> {
            let high = if wide { u64::from(u32le(&sb, hi)?) << 32 } else { 0 };
            Ok(high | u64::from(u32le(&sb, lo)?))
        };
        let total_blocks = count(4, 336)?;
        let free_blocks = count(12, 344)?;
        let total_inodes = u64::from(u32le(&sb, 0)?);
        let free_inodes = u64::from(u32le(&sb, 16)?);
        let first = u64::from(u32le(&sb, 20)?);
        let blocks_per_group = u64::from(u32le(&sb, 32)?);
        let inodes_per_group = u64::from(u32le(&sb, 40)?);
        let inode_size = if u32le(&sb, 76)? == 0 { 128 } else { u64::from(u16le(&sb, 88)?) };
        let desc_size = if wide { u64::from(u16le(&sb, 254)?) } else { 32 };
        if total_blocks > cache.volume_bytes() / block_size
            || first >= total_blocks
            || first != u64::from(block_size == 1024)
            || total_inodes < 2
            || free_blocks > total_blocks
            || free_inodes > total_inodes
            || inodes_per_group == 0
            || blocks_per_group == 0
            || !inode_size.is_power_of_two()
            || !(128..=block_size).contains(&inode_size)
            || (wide && (!desc_size.is_power_of_two() || !(64..=1024).contains(&desc_size)))
        {
            return Err(FsError::Corrupt);
        }
        let groups = (total_blocks - first).div_ceil(blocks_per_group);
        if total_inodes.div_ceil(inodes_per_group) > groups
            || groups > (total_blocks - first - 1) * block_size / desc_size
        {
            return Err(FsError::Corrupt);
        }
        let label = &sb[120..136];
        let label =
            String::from_utf8_lossy(&label[..label.iter().position(|&b| b == 0).unwrap_or(label.len())])
                .into_owned();
        let kind = if incompat & 0x02c0 != 0 || ro & 0x0478 != 0 {
            FsKind::Ext4
        } else if compat & 4 != 0 {
            FsKind::Ext3
        } else {
            FsKind::Ext2
        };
        let mut hash_seed = [0; 4];
        for (i, word) in hash_seed.iter_mut().enumerate() {
            *word = u32le(&sb, 236 + 4 * i)?;
        }
        if hash_seed == [0; 4] {
            hash_seed = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
        }
        Ok(Self {
            stats: FsStatVfs {
                block_size,
                total_blocks,
                free_blocks,
                total_inodes,
                free_inodes,
                max_name_len: MAX_NAME_BYTES as u32,
                read_only: true,
                kind,
                label,
            },
            inode_size,
            inodes_per_group,
            desc_size,
            hash_seed,
            file_types: incompat & 2 != 0,
            unsigned_hash: u32le(&sb, 352)? & 2 != 0,
            huge_files: ro & 8 != 0,
            large_dirs: incompat & 0x4000 != 0,
        })
    }

    pub fn block_offset(&self, block: u64) -> Result<u64, FsError> {
        if block == 0 || block >= self.stats.total_blocks {
            return Err(FsError::Corrupt);
        }
        Ok(block * self.stats.block_size)
    }

    pub fn inode_offset<B: BlockReader>(&self, dev: &mut BlockCache<B>, ino: u64) -> Result<u64, FsError> {
        if ino == 0 || ino > self.stats.total_inodes {
            return Err(FsError::NotFound);
        }
        let group = (ino - 1) / self.inodes_per_group;
        let first = if self.stats.block_size == 1024 { 2 } else { 1 };
        let desc = first * self.stats.block_size + group * self.desc_size;
        let mut buf = [0; 64];
        let len = self.desc_size.min(64) as usize;
        dev.read_meta_at(desc, &mut buf[..len])?;
        let table = u64::from(u32le(&buf, 8)?) | (u64::from(u32le(&buf, 40)?) << 32);
        let base = self.block_offset(table)?;
        let off = base
            .checked_add(((ino - 1) % self.inodes_per_group) * self.inode_size)
            .ok_or(FsError::Corrupt)?;
        if off > self.stats.total_blocks * self.stats.block_size - self.inode_size {
            return Err(FsError::Corrupt);
        }
        Ok(off)
    }
}
