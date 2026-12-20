use crate::pvd::{both32, Names, Record, Volume};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use fs_common::binary::{
    civil_to_unix_secs, decode_utf16be, is_valid_entry_name, iso_recording_time_to_unix, read_slice,
};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FileKind, FsError, FsStat, MAX_NAME_BYTES, MAX_SYMLINK_LEN};

pub(crate) struct Section {
    pub disk: u64,
    pub end: u64, // exclusive logical end in the assembled file
}

pub(crate) struct Entry {
    pub stat: FsStat,
    pub name: String,
    pub sections: Vec<Section>,
    pub link: Vec<u8>,
}

fn timestamp(bytes: &[u8]) -> Result<i64, FsError> {
    if bytes.len() == 7 {
        return Ok(iso_recording_time_to_unix(bytes.try_into().map_err(|_| FsError::Corrupt)?));
    }
    let digits = |p: usize, n: usize| -> Result<i32, FsError> {
        read_slice(bytes, p, n)?.iter().try_fold(0, |v, b| {
            if b.is_ascii_digit() {
                Ok(v * 10 + i32::from(*b - b'0'))
            } else {
                Err(FsError::Corrupt)
            }
        })
    };
    Ok(civil_to_unix_secs(
        digits(0, 4)?,
        digits(4, 2)? as u8,
        digits(6, 2)? as u8,
        digits(8, 2)? as u8,
        digits(10, 2)? as u8,
        digits(12, 2)? as u8,
    ) - i64::from(bytes[16] as i8) * 900)
}

#[derive(Default)]
struct RockRidge {
    name: Vec<u8>,
    more_name: bool,
    more_sl: bool,
    more_component: bool,
}

impl RockRidge {
    fn symlink(&mut self, field: &[u8], link: &mut Vec<u8>) -> Result<(), FsError> {
        if field.len() < 7 || (!link.is_empty() && !self.more_sl) {
            return Err(FsError::Corrupt);
        }
        self.more_sl = field[4] & 1 != 0;
        let mut parts = &field[5..];
        while !parts.is_empty() {
            let flags = parts[0];
            let n = usize::from(*parts.get(1).ok_or(FsError::Corrupt)?);
            let value = read_slice(parts, 2, n)?;
            parts = &parts[2 + n..];
            let component: &[u8] = match flags {
                0 | 1 if !value.is_empty() && !value.contains(&b'/') && !value.contains(&0) => value,
                2 if n == 0 => b".",
                4 if n == 0 => b"..",
                8 if n == 0 && link.is_empty() => b"/",
                _ => return Err(FsError::Corrupt),
            };
            if !self.more_component && !link.is_empty() && link.last() != Some(&b'/') {
                link.push(b'/');
            }
            if link.len() + component.len() > MAX_SYMLINK_LEN {
                return Err(FsError::NameTooLong);
            }
            link.extend_from_slice(component);
            self.more_component = flags == 1;
        }
        Ok(())
    }

    fn parse<B: BlockReader>(
        &mut self,
        dev: &mut BlockCache<B>,
        volume: &Volume,
        system: &[u8],
        entry: &mut Entry,
    ) -> Result<(), FsError> {
        let mut area = system;
        let mut continuation = Vec::new();
        let mut visited = Vec::new();
        loop {
            let mut next = None;
            while !area.is_empty() && area != [0] {
                let header = read_slice(area, 0, 4)?;
                let n = usize::from(header[2]);
                if n < 4 {
                    return Err(FsError::Corrupt);
                }
                let field = read_slice(area, 0, n)?;
                area = &area[n..];
                if field[3] != 1 {
                    continue;
                }
                match &field[..2] {
                    b"ST" => break,
                    b"CE" => {
                        if next.is_some() || n != 28 {
                            return Err(FsError::Corrupt);
                        }
                        let block = u64::from(both32(field, 4)?);
                        let offset = u64::from(both32(field, 12)?);
                        let len = u64::from(both32(field, 20)?);
                        let start = block * volume.block + offset;
                        if len == 0
                            || offset >= volume.block
                            || start % 2048 + len > 2048
                            || start + len > volume.bytes
                        {
                            return Err(FsError::Corrupt);
                        }
                        next = Some((start, len as usize));
                    }
                    b"PX" => {
                        entry.stat.mode = both32(field, 4)?;
                        entry.stat.nlink = both32(field, 12)?;
                        entry.stat.uid = both32(field, 20)?;
                        entry.stat.gid = both32(field, 28)?;
                        entry.stat.kind = match entry.stat.mode & 0xf000 {
                            0x8000 => FileKind::Regular,
                            0x4000 => FileKind::Dir,
                            0xa000 => FileKind::Symlink,
                            _ => FileKind::Other,
                        };
                    }
                    b"NM" => {
                        let flags = *field.get(4).ok_or(FsError::Corrupt)?;
                        if flags & 6 != 0 && (entry.name == "." || entry.name == "..") {
                            continue;
                        }
                        if flags & !1 != 0 || (!self.name.is_empty() && !self.more_name) || n == 5 {
                            return Err(FsError::Corrupt);
                        }
                        if self.name.len() + n - 5 > MAX_NAME_BYTES {
                            return Err(FsError::NameTooLong);
                        }
                        self.name.extend_from_slice(&field[5..]);
                        self.more_name = flags == 1;
                    }
                    b"SL" => self.symlink(field, &mut entry.link)?,
                    b"TF" => {
                        let flags = *field.get(4).ok_or(FsError::Corrupt)?;
                        let width = if flags & 128 != 0 { 17 } else { 7 };
                        let mut off = 5;
                        for bit in 0..7 {
                            if flags & (1 << bit) != 0 {
                                let t = timestamp(read_slice(field, off, width)?)?;
                                match bit {
                                    1 => entry.stat.mtime_sec = t,
                                    2 => entry.stat.atime_sec = t,
                                    3 => entry.stat.ctime_sec = t,
                                    _ => (),
                                }
                                off += width;
                            }
                        }
                    }
                    _ => (),
                }
            }
            let Some((start, len)) = next else {
                break;
            };
            if visited.len() == 8 || visited.contains(&start) {
                return Err(FsError::Corrupt);
            }
            visited.push(start);
            continuation.resize(len, 0);
            dev.read_meta_at(start, &mut continuation)?;
            area = &continuation;
        }
        if self.more_name || self.more_sl || self.more_component {
            return Err(FsError::Corrupt);
        }
        if !self.name.is_empty() {
            entry.name =
                String::from_utf8(core::mem::take(&mut self.name)).map_err(|_| FsError::Unsupported)?;
        }
        if !entry.link.is_empty() {
            entry.stat.mode = (entry.stat.mode & 0xfff) | 0xa000;
            entry.stat.kind = FileKind::Symlink;
            entry.stat.size = entry.link.len() as u64;
        }
        Ok(())
    }
}

fn base_name(id: &[u8], names: Names) -> Result<String, FsError> {
    if id == [0] {
        return Ok(".".into());
    }
    if id == [1] {
        return Ok("..".into());
    }
    let mut name = if names == Names::Joliet {
        if id.len() % 2 != 0 {
            return Err(FsError::Corrupt);
        }
        decode_utf16be(id)
    } else {
        String::from_utf8_lossy(id).into_owned()
    };
    if let Some((base, version)) = name.rsplit_once(';') {
        if !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) {
            name.truncate(base.len());
        }
    }
    if name.ends_with('.') {
        name.pop();
    }
    Ok(name)
}

// Skip zero padding at the end of a directory block. A record never crosses the boundary.
fn raw<B: BlockReader>(
    dev: &mut BlockCache<B>,
    vol: &Volume,
    mut pos: u64,
    end: u64,
) -> Result<Option<(u64, Vec<u8>)>, FsError> {
    while pos < end {
        let mut byte = [0];
        dev.read_meta_at(pos, &mut byte)?;
        let n = u64::from(byte[0]);
        let remaining = vol.block - pos % vol.block;
        if n == 0 {
            pos += remaining;
            continue;
        }
        if n < 34 || n > remaining || n > end - pos {
            return Err(FsError::Corrupt);
        }
        return Ok(Some((pos, dev.read_meta_vec(pos, n as usize)?)));
    }
    Ok(None)
}

pub(crate) fn next<B: BlockReader>(
    dev: &mut BlockCache<B>,
    vol: &Volume,
    pos: u64,
    end: u64,
) -> Result<Option<(Entry, u64)>, FsError> {
    let Some((ino, data)) = raw(dev, vol, pos, end)? else { return Ok(None) };
    let first = Record::parse(&data, vol.block, vol.bytes)?;
    let dir = first.flags & 2 != 0;
    let time = iso_recording_time_to_unix(&first.time);
    let mut entry = Entry {
        stat: FsStat {
            ino,
            kind: if dir { FileKind::Dir } else { FileKind::Regular },
            mode: if dir { 0o40555 } else { 0o100444 },
            uid: 0,
            gid: 0,
            nlink: 1,
            size: first.size,
            blocks_512: first.size.div_ceil(512),
            mtime_sec: time,
            ctime_sec: time,
            atime_sec: time,
        },
        name: base_name(first.id, vol.names)?,
        sections: vec![Section { disk: first.extent, end: first.size }],
        link: Vec::new(),
    };
    if let Names::RockRidge { skip } = vol.names {
        let sys = if ino == vol.root {
            let at = first.system.windows(6).position(|w| w == b"SP\x07\x01\xbe\xef").unwrap_or(skip);
            first.system.get(at..)
        } else {
            first.system.get(skip..)
        };
        if let Some(area) = sys {
            RockRidge::default().parse(dev, vol, area, &mut entry)?;
        }
    }
    if first.id != [0] && first.id != [1] && !is_valid_entry_name(&entry.name) {
        return Err(FsError::Corrupt);
    }
    let mut cursor = ino + data.len() as u64;
    let mut flags = first.flags;
    while flags & 0x80 != 0 {
        if entry.stat.kind != FileKind::Regular || entry.sections.len() >= 256 {
            return Err(FsError::Corrupt);
        }
        // Sections have consecutive directory records. Only the unused end
        // of the current block can intervene, including on an inode cache miss.
        let next_block_end = cursor.div_ceil(vol.block) * vol.block + vol.block;
        let (at, more) = raw(dev, vol, cursor, end.min(next_block_end))?.ok_or(FsError::Corrupt)?;
        let part = Record::parse(&more, vol.block, vol.bytes)?;
        if part.id != first.id || part.flags & !0x80 != first.flags & !0x80 {
            return Err(FsError::Corrupt);
        }
        flags = part.flags;
        entry.stat.size += part.size;
        entry.stat.blocks_512 += part.size.div_ceil(512);
        entry.sections.push(Section { disk: part.extent, end: entry.stat.size });
        cursor = at + more.len() as u64;
    }
    Ok(Some((entry, cursor)))
}
