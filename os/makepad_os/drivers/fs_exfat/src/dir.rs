use crate::boot::{Boot, Cursor, Stream};
use alloc::string::String;
use fs_common::binary::{
    dos_datetime_to_unix, is_valid_entry_name, read_u16_le, read_u32_le, read_u64_le,
};
use fs_common::{cache::BlockCache, BlockReader, FileKind, FsError, FsStat};

pub const ROOT_INO: u64 = 1;
pub const MAX_SECONDARIES: usize = 18;

#[derive(Clone, Copy)]
pub struct Meta {
    pub stream: Stream,
    pub stat: FsStat,
}

pub struct Entry {
    pub meta: Meta,
    pub name: String,
    pub hash: u16,
}

impl Meta {
    pub fn root(boot: &Boot) -> Self {
        Self {
            stream: Stream {
                first: boot.root,
                contiguous: false,
                length: u64::MAX,
                valid: u64::MAX,
            },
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
}

pub fn system_stream(slot: &[u8; 32]) -> Result<Stream, FsError> {
    let length = read_u64_le(slot, 24)?;
    Ok(Stream {
        first: read_u32_le(slot, 20)?,
        contiguous: false,
        length,
        valid: length,
    })
}

fn timestamp(slot: &[u8; 32], off: usize, tz: u8, centis: u8) -> Result<i64, FsError> {
    // Sign-extend the lower seven bits of a valid quarter-hour offset.
    let zone = (tz & 0x80 != 0).then_some(((tz << 1) as i8) >> 1);
    Ok(
        dos_datetime_to_unix(read_u16_le(slot, off + 2)?, read_u16_le(slot, off)?, zone)
            + i64::from(centis / 100),
    )
}

pub fn parse(
    boot: &Boot,
    ino: u64,
    primary: &[u8; 32],
    rest: &[[u8; 32]],
) -> Result<Option<Entry>, FsError> {
    let Some((s, names)) = rest.split_first() else {
        return Ok(None);
    };
    if primary[0] != 0x85
        || usize::from(primary[1]) != rest.len()
        || s[0] != 0xc0
        || s[1] & 1 == 0
        || names.iter().any(|slot| slot[0] != 0xc1)
    {
        return Ok(None);
    }
    let sum = primary[..2]
        .iter()
        .chain(&primary[4..])
        .chain(rest.iter().flatten())
        .fold(0u16, |sum, b| {
            sum.rotate_right(1).wrapping_add(u16::from(*b))
        });
    let name_len = usize::from(s[3]);
    if sum != read_u16_le(primary, 2)? || name_len == 0 || name_len.div_ceil(15) != names.len() {
        return Ok(None);
    }
    let mut units = [0; 255];
    for (unit, bytes) in units
        .iter_mut()
        .zip(names.iter().flat_map(|slot| slot[2..].chunks_exact(2)))
    {
        *unit = u16::from_le_bytes([bytes[0], bytes[1]]);
    }
    let Ok(name) = String::from_utf16(&units[..name_len]) else {
        return Ok(None);
    };
    if !is_valid_entry_name(&name) {
        return Ok(None);
    }
    let size = read_u64_le(s, 24)?;
    let dir = primary[4] & 0x10 != 0;
    let stream = Stream {
        first: read_u32_le(s, 20)?,
        contiguous: s[1] & 2 != 0,
        length: size,
        valid: read_u64_le(s, 8)?.min(size),
    };
    stream.check(boot)?;
    if dir && (size == 0 || size % boot.cluster_bytes != 0 || stream.valid != size) {
        return Err(FsError::Corrupt);
    }
    let stat = FsStat {
        ino,
        size,
        kind: if dir {
            FileKind::Dir
        } else {
            FileKind::Regular
        },
        mode: if dir { 0o40555 } else { 0o100444 },
        uid: 0,
        gid: 0,
        nlink: 1,
        blocks_512: size.div_ceil(boot.cluster_bytes) * (boot.cluster_bytes / 512),
        ctime_sec: timestamp(primary, 8, primary[22], primary[20])?,
        mtime_sec: timestamp(primary, 12, primary[23], primary[21])?,
        atime_sec: timestamp(primary, 16, primary[24], 0)?,
    };
    Ok(Some(Entry {
        meta: Meta { stream, stat },
        name,
        hash: read_u16_le(s, 4)?,
    }))
}

pub struct Walker {
    pub dir: Meta,
    pub offset: u64,
    cursor: Cursor,
    ended: bool,
}

impl Walker {
    pub fn new(dir: Meta, offset: u64) -> Result<Self, FsError> {
        if dir.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        Ok(Self {
            dir,
            cursor: Cursor::new(dir.stream),
            offset,
            ended: false,
        })
    }

    pub fn slot<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        boot: &Boot,
    ) -> Result<Option<(u64, [u8; 32])>, FsError> {
        if self.ended || self.offset >= self.dir.stream.length / 32 {
            return Ok(None);
        }
        let at = self.cursor.address(cache, boot, self.offset * 32, 65_536)?;
        let Some(at) = at else {
            return if self.dir.stat.ino == ROOT_INO {
                Ok(None)
            } else {
                Err(FsError::Corrupt)
            };
        };
        let mut raw = [0; 32];
        cache.read_meta_at(at, &mut raw)?;
        if raw[0] == 0 {
            self.ended = true;
            return Ok(None);
        }
        self.offset += 1;
        Ok(Some((at, raw)))
    }

    pub fn entry<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        boot: &Boot,
    ) -> Result<Option<Entry>, FsError> {
        while let Some((ino, p)) = self.slot(cache, boot)? {
            let count = usize::from(p[1]);
            if p[0] != 0x85 || !(2..=MAX_SECONDARIES).contains(&count) {
                continue;
            }
            let mut slots = [[0; 32]; MAX_SECONDARIES];
            let mut complete = true;
            for dst in &mut slots[..count] {
                let Some((_, s)) = self.slot(cache, boot)? else {
                    return Ok(None);
                };
                // A damaged count must not consume the next file primary.
                if s[0] & 0xc0 != 0xc0 {
                    self.offset -= 1;
                    complete = false;
                    break;
                }
                *dst = s;
            }
            if complete {
                if let Some(entry) = parse(boot, ino, &p, &slots[..count])? {
                    return Ok(Some(entry));
                }
            }
        }
        Ok(None)
    }
}
