use crate::superblock::Superblock;
use fs_common::binary::{read_u16_le as u16le, read_u32_le as u32le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FileKind, FsError, FsStat};

pub(crate) const EXTENTS: u32 = 0x80000;
pub(crate) const INDEX: u32 = 0x1000;

pub(crate) struct ExtInode {
    pub stat: FsStat,
    pub flags: u32,
    pub map: [u8; 60],
}

impl ExtInode {
    pub fn read<B: BlockReader>(dev: &mut BlockCache<B>, sb: &Superblock, ino: u64) -> Result<Self, FsError> {
        let off = sb.inode_offset(dev, ino)?;
        let mut buf = [0; 144];
        let len = sb.inode_size.min(buf.len() as u64) as usize;
        dev.read_meta_at(off, &mut buf[..len])?;
        let flags = u32le(&buf, 32)?;
        let mode = u32::from(u16le(&buf, 0)?);
        let nlink = u32::from(u16le(&buf, 26)?);
        if mode == 0 || nlink == 0 {
            return Err(FsError::NotFound);
        }
        let kind = match mode & 0xf000 {
            0x8000 => FileKind::Regular,
            0x4000 => FileKind::Dir,
            0xa000 => FileKind::Symlink,
            _ => FileKind::Other,
        };
        let mut size = u64::from(u32le(&buf, 4)?);
        if kind == FileKind::Regular || (kind == FileKind::Dir && sb.large_dirs) {
            size |= u64::from(u32le(&buf, 108)?) << 32;
        }
        let mut blocks_512 = u64::from(u32le(&buf, 28)?);
        if sb.huge_files {
            blocks_512 |= u64::from(u16le(&buf, 116)?) << 32;
            if flags & 0x40000 != 0 {
                blocks_512 *= sb.stats.block_size / 512;
            }
        }
        let extra_end = 128 + u64::from(u16le(&buf, 128)?);
        if extra_end > sb.inode_size {
            return Err(FsError::Corrupt);
        }
        let time = |lo, extra: usize| -> Result<i64, FsError> {
            let epoch = if extra_end >= extra as u64 + 4 { u32le(&buf, extra)? & 3 } else { 0 };
            Ok(i64::from(u32le(&buf, lo)? as i32) + (i64::from(epoch) << 32))
        };
        let id = |lo, hi| -> Result<u32, FsError> {
            Ok(u32::from(u16le(&buf, lo)?) | (u32::from(u16le(&buf, hi)?) << 16))
        };
        let mut map = [0; 60];
        map.copy_from_slice(&buf[40..100]);
        Ok(Self {
            stat: FsStat {
                ino,
                kind,
                mode,
                nlink,
                uid: id(2, 120)?,
                gid: id(24, 122)?,
                size,
                blocks_512,
                atime_sec: time(8, 140)?,
                mtime_sec: time(16, 136)?,
                ctime_sec: time(12, 132)?,
            },
            map,
            flags,
        })
    }

    pub fn readable(&self) -> Result<(), FsError> {
        if self.flags & (0x800 | 0x10000000) != 0 {
            Err(FsError::Unsupported)
        } else {
            Ok(())
        }
    }
}
