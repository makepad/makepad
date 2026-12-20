use alloc::string::String;
use fs_common::binary::{decode_utf16be, read_u16_be, read_u16_le, read_u32_be, read_u32_le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError};

pub(crate) fn both32(buf: &[u8], off: usize) -> Result<u32, FsError> {
    let n = read_u32_le(buf, off)?;
    if n != read_u32_be(buf, off + 4)? {
        return Err(FsError::Corrupt);
    }
    Ok(n)
}

fn both16(buf: &[u8], off: usize) -> Result<u16, FsError> {
    let n = read_u16_le(buf, off)?;
    if n != read_u16_be(buf, off + 2)? {
        return Err(FsError::Corrupt);
    }
    Ok(n)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Names {
    Base,
    Joliet,
    RockRidge { skip: usize },
}

pub(crate) struct Volume {
    pub block: u64,
    pub bytes: u64,
    pub root: u64,
    pub root_len: u64,
    pub label: String,
    pub names: Names,
}

pub(crate) struct Record<'a> {
    pub id: &'a [u8],
    pub system: &'a [u8],
    pub extent: u64,
    pub size: u64,
    pub flags: u8,
    pub time: [u8; 7],
}

impl<'a> Record<'a> {
    pub fn parse(buf: &'a [u8], block: u64, bytes: u64) -> Result<Self, FsError> {
        if buf.len() < 34 || usize::from(buf[0]) != buf.len() {
            return Err(FsError::Corrupt);
        }
        let n = usize::from(buf[32]);
        if n == 0 {
            return Err(FsError::Corrupt);
        }
        let id = buf.get(33..33 + n).ok_or(FsError::Corrupt)?;
        let system = buf.get(33 + n + usize::from(n % 2 == 0)..).ok_or(FsError::Corrupt)?;
        let extent = (u64::from(both32(buf, 2)?) + u64::from(buf[1])) * block;
        let size = u64::from(both32(buf, 10)?);
        if extent + size > bytes {
            return Err(FsError::Corrupt);
        }
        if buf[26] != 0 || buf[27] != 0 || both16(buf, 28)? != 1 {
            return Err(FsError::Unsupported);
        }
        Ok(Self {
            id,
            system,
            extent,
            size,
            flags: buf[25],
            time: buf[18..25].try_into().map_err(|_| FsError::Corrupt)?,
        })
    }
}

impl Volume {
    fn descriptor(buf: &[u8; 2048], names: Names, device_bytes: u64) -> Result<Self, FsError> {
        let block = u64::from(both16(buf, 128)?);
        if !matches!(block, 512 | 1024 | 2048) {
            return Err(FsError::Corrupt);
        }
        let bytes = u64::from(both32(buf, 80)?) * block;
        if bytes > device_bytes {
            return Err(FsError::Corrupt);
        }
        let root = Record::parse(&buf[156..190], block, bytes)?;
        if root.id != [0] || root.flags & 0x82 != 2 || root.size < 34 {
            return Err(FsError::Corrupt);
        }
        let label = if names == Names::Joliet {
            decode_utf16be(&buf[40..72])
        } else {
            String::from_utf8_lossy(&buf[40..72]).into_owned()
        };
        Ok(Self {
            block,
            bytes,
            root: root.extent,
            root_len: root.size,
            names,
            label: label.trim_end_matches([' ', '\0']).into(),
        })
    }

    fn rock_ridge<B: BlockReader>(&self, dev: &mut BlockCache<B>) -> Result<Option<usize>, FsError> {
        let mut len = [0];
        dev.read_meta_at(self.root, &mut len)?;
        if u64::from(len[0]) > self.root_len {
            return Err(FsError::Corrupt);
        }
        let data = dev.read_meta_vec(self.root, usize::from(len[0]))?;
        let root = Record::parse(&data, self.block, self.bytes)?;
        if root.id != [0] || root.extent != self.root || root.size != self.root_len || root.flags & 2 == 0 {
            return Err(FsError::Corrupt);
        }
        let system = root.system;
        // XA discs may place the SUSP indicator after an application prefix.
        if let Some(pos) = system.windows(6).position(|w| w == b"SP\x07\x01\xbe\xef") {
            return Ok(Some(usize::from(*system.get(pos + 6).ok_or(FsError::Corrupt)?)));
        }
        let mut rest = system;
        while rest.len() >= 4 {
            let n = usize::from(rest[2]);
            if n < 4 || n > rest.len() || rest[3] != 1 {
                break;
            }
            if matches!(&rest[..2], b"RR" | b"NM" | b"PX") {
                return Ok(Some(0));
            }
            rest = &rest[n..];
        }
        Ok(None)
    }

    pub fn read<B: BlockReader>(dev: &mut BlockCache<B>) -> Result<Self, FsError> {
        let mut primary = None;
        let mut joliet = None;
        let mut highest = 0;
        let mut buf = [0; 2048];
        for i in 0..64 {
            dev.read_meta_at((16 + i) * 2048, &mut buf)?;
            if &buf[1..6] != b"CD001" {
                return Err(FsError::Corrupt);
            }
            // An enhanced (version 2) descriptor can accompany a version 1 PVD.
            if buf[6] != 1 {
                continue;
            }
            match buf[0] {
                1 if primary.is_none() => {
                    primary = Some(Self::descriptor(&buf, Names::Base, dev.volume_bytes())?)
                }
                2 if &buf[88..90] == b"%/" && matches!(buf[90], b'@' | b'C' | b'E') && buf[90] > highest => {
                    joliet = Some(Self::descriptor(&buf, Names::Joliet, dev.volume_bytes()));
                    highest = buf[90];
                }
                255 => {
                    let mut volume = primary.ok_or(FsError::Corrupt)?;
                    if let Some(skip) = volume.rock_ridge(dev)? {
                        volume.names = Names::RockRidge { skip };
                    } else if let Some(svd) = joliet {
                        volume = svd?;
                    }
                    return Ok(volume);
                }
                _ => (),
            }
        }
        Err(FsError::Corrupt)
    }
}
