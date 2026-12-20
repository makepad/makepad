use crate::{
    bpb::Bpb,
    fat::ClusterCursor,
    lfn::{short_name, LongName},
};
use alloc::string::String;
use fs_common::{
    binary::{dos_datetime_to_unix, is_valid_entry_name, read_u16_le, read_u32_le},
    cache::BlockCache,
    BlockReader, FileKind, FsError, FsKind, FsStat,
};

pub const ROOT_INO: u64 = 1;

#[derive(Clone, Copy)]
pub struct Meta {
    pub stat: FsStat,
    pub first: u32,
}

impl Meta {
    pub fn root(bpb: &Bpb) -> Self {
        Self {
            first: bpb.root_cluster,
            stat: FsStat {
                ino: ROOT_INO,
                kind: FileKind::Dir,
                mode: 0o40555,
                nlink: 1,
                uid: 0,
                gid: 0,
                size: 0,
                blocks_512: 0,
                atime_sec: 0,
                mtime_sec: 0,
                ctime_sec: 0,
            },
        }
    }

    pub fn parse(bpb: &Bpb, ino: u64, slot: &[u8; 32]) -> Result<Self, FsError> {
        if matches!(slot[0], 0 | 0xe5 | b'.') || slot[11] & 0xc8 != 0 {
            return Err(FsError::NotFound);
        }
        let mut first = u32::from(read_u16_le(slot, 26)?);
        if bpb.kind == FsKind::Fat32 {
            first |= u32::from(read_u16_le(slot, 20)? & 0xfff) << 16;
        }
        let dir = slot[11] & 0x10 != 0;
        let size = u64::from(read_u32_le(slot, 28)?);
        if dir || size > 0 || first != 0 {
            bpb.cluster_offset(first)?;
        }
        let timestamp = |date, time| -> Result<i64, FsError> {
            Ok(dos_datetime_to_unix(
                read_u16_le(slot, date)?,
                read_u16_le(slot, time)?,
                None,
            ))
        };
        Ok(Self {
            first,
            stat: FsStat {
                ino,
                size,
                kind: if dir {
                    FileKind::Dir
                } else {
                    FileKind::Regular
                },
                mode: if dir { 0o40555 } else { 0o100444 },
                nlink: 1,
                uid: 0,
                gid: 0,
                blocks_512: size.div_ceil(bpb.cluster_bytes) * (bpb.cluster_bytes / 512),
                atime_sec: dos_datetime_to_unix(read_u16_le(slot, 18)?, 0, None),
                mtime_sec: timestamp(24, 22)?,
                ctime_sec: timestamp(16, 14)? + i64::from(slot[13] / 100),
            },
        })
    }
}

pub struct Walker {
    pub ino: u64,
    pub offset: u64,
    fixed: bool,
    chain: ClusterCursor,
}

impl Walker {
    pub fn new(meta: Meta, offset: u64) -> Result<Self, FsError> {
        if meta.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        Ok(Self {
            ino: meta.stat.ino,
            offset,
            fixed: meta.stat.ino == ROOT_INO && meta.first == 0,
            chain: ClusterCursor::new(meta.first),
        })
    }

    pub fn slot<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        bpb: &Bpb,
    ) -> Result<Option<(u64, [u8; 32])>, FsError> {
        let at = if self.fixed {
            if self.offset >= u64::from(bpb.root_entries) {
                return Ok(None);
            }
            bpb.root_start + self.offset * 32
        } else {
            let per_cluster = bpb.cluster_bytes / 32;
            let Some(start) = self
                .chain
                .seek(cache, bpb, self.offset / per_cluster, 65_536)?
            else {
                return Ok(None);
            };
            start + (self.offset % per_cluster) * 32
        };
        let mut raw = [0; 32];
        cache.read_meta_at(at, &mut raw)?;
        if raw[0] == 0 {
            return Ok(None);
        }
        self.offset += 1;
        Ok(Some((at, raw)))
    }

    pub fn entry<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        bpb: &Bpb,
    ) -> Result<Option<(Meta, String, String)>, FsError> {
        let mut long = LongName::new();
        while let Some((ino, slot)) = self.slot(cache, bpb)? {
            if slot[0] == 0xe5 {
                long.clear();
                continue;
            }
            if slot[11] == 0xf {
                long.push(&slot);
                continue;
            }
            let name = long.take(&slot[..11]);
            if slot[11] & 0xc8 != 0 || slot[0] == b'.' {
                continue;
            }
            let short = short_name(&slot);
            if !is_valid_entry_name(&short) {
                continue;
            }
            return Ok(Some((
                Meta::parse(bpb, ino, &slot)?,
                name.unwrap_or_else(|| short.clone()),
                short,
            )));
        }
        Ok(None)
    }
}
