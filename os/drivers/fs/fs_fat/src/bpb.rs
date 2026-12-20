use alloc::string::String;
use fs_common::binary::{read_u16_le, read_u32_le};
use fs_common::cache::{is_valid_sector_size, BlockCache};
use fs_common::{BlockReader, FsError, FsKind};

pub(crate) struct Bpb {
    pub kind: FsKind,
    pub cluster_bytes: u64,
    pub clusters: u32,
    pub fat_start: u64,
    pub root_start: u64,
    pub root_entries: u16,
    pub root_cluster: u32,
    pub data_start: u64,
    pub free_hint: Option<u32>,
    pub label: String,
}

impl Bpb {
    pub fn parse<B: BlockReader>(cache: &mut BlockCache<B>) -> Result<Self, FsError> {
        let mut b = [0; 512];
        cache.read_meta_at(0, &mut b)?;
        let sector = u32::from(read_u16_le(&b, 11)?);
        let spc = b[13];
        let reserved = u64::from(read_u16_le(&b, 14)?);
        let copies = b[16];
        if !(b[0] == 0xe9 || (b[0] == 0xeb && b[2] == 0x90))
            || b[510..] != [0x55, 0xaa]
            || !is_valid_sector_size(sector)
            || !spc.is_power_of_two()
            || reserved == 0
            || !(1..=2).contains(&copies)
        {
            return Err(FsError::Corrupt);
        }
        let sector = u64::from(sector);
        let cluster_bytes = sector * u64::from(spc);
        let small_total = read_u16_le(&b, 19)?;
        let sectors = if small_total == 0 {
            u64::from(read_u32_le(&b, 32)?)
        } else {
            u64::from(small_total)
        };
        let fat16_len = read_u16_le(&b, 22)?;
        let fat_sectors = if fat16_len == 0 {
            u64::from(read_u32_le(&b, 36)?)
        } else {
            u64::from(fat16_len)
        };
        let root_entries = read_u16_le(&b, 17)?;
        // All sector fields are at most 32 bits. Scale to bytes only in u64.
        let root_sector = reserved + u64::from(copies) * fat_sectors;
        let data_sector = root_sector + (u64::from(root_entries) * 32).div_ceil(sector);
        if sectors <= data_sector || sectors * sector > cache.volume_bytes() {
            return Err(FsError::Corrupt);
        }
        let clusters = ((sectors - data_sector) / u64::from(spc)) as u32;
        let entries = u64::from(clusters) + 2;
        let (kind, fat_bytes) = match clusters {
            0 => return Err(FsError::Corrupt),
            1..=4084 => (FsKind::Fat12, (entries * 3).div_ceil(2)),
            4085..=65524 => (FsKind::Fat16, entries * 2),
            65525..=0x0fff_ffee => (FsKind::Fat32, entries * 4),
            _ => return Err(FsError::Corrupt),
        };
        if fat_bytes > fat_sectors * sector {
            return Err(FsError::Corrupt);
        }
        let mut fat_sector = reserved;
        let mut free_hint = None;
        let mut root_cluster = 0;
        let label_at = if kind == FsKind::Fat32 {
            root_cluster = read_u32_le(&b, 44)?;
            if root_entries != 0
                || fat16_len != 0
                || !(2..=clusters + 1).contains(&root_cluster)
                || read_u16_le(&b, 42)? != 0
            {
                return Err(FsError::Corrupt);
            }
            let flags = read_u16_le(&b, 40)?;
            if flags & 0x80 != 0 {
                let active = flags & 0xf;
                if active >= u16::from(copies) {
                    return Err(FsError::Corrupt);
                }
                fat_sector += u64::from(active) * fat_sectors;
            }
            let info = u64::from(read_u16_le(&b, 48)?);
            if info > 0 && info < reserved {
                let mut buf = [0; 512];
                cache.read_meta_at(info * sector, &mut buf)?;
                if read_u32_le(&buf, 0)? == 0x4161_5252
                    && read_u32_le(&buf, 484)? == 0x6141_7272
                    && read_u32_le(&buf, 508)? == 0xaa55_0000
                {
                    let free = read_u32_le(&buf, 488)?;
                    free_hint = (free <= clusters).then_some(free);
                }
            }
            71
        } else {
            if root_entries == 0 || fat16_len == 0 {
                return Err(FsError::Corrupt);
            }
            43
        };
        let mut label = String::new();
        if b[label_at - 5] == 0x29 {
            label = crate::lfn::label(&b[label_at..label_at + 11]);
            if label == "NO NAME" {
                label.clear();
            }
        }
        Ok(Self {
            kind,
            cluster_bytes,
            clusters,
            fat_start: fat_sector * sector,
            root_start: root_sector * sector,
            root_entries,
            root_cluster,
            data_start: data_sector * sector,
            free_hint,
            label,
        })
    }

    pub fn cluster_offset(&self, cluster: u32) -> Result<u64, FsError> {
        if !(2..=self.clusters + 1).contains(&cluster) {
            return Err(FsError::Corrupt);
        }
        u64::from(cluster - 2)
            .checked_mul(self.cluster_bytes)
            .and_then(|offset| self.data_start.checked_add(offset))
            .ok_or(FsError::Corrupt)
    }
}
