use crate::bpb::Bpb;
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError, FsKind};

impl Bpb {
    pub fn entry<B: BlockReader>(
        &self,
        cache: &mut BlockCache<B>,
        cluster: u32,
    ) -> Result<u32, FsError> {
        self.cluster_offset(cluster)?;
        let c = u64::from(cluster);
        if self.kind == FsKind::Fat32 {
            let mut raw = [0; 4];
            cache.read_meta_at(self.fat_start + c * 4, &mut raw)?;
            return Ok(u32::from_le_bytes(raw) & 0x0fff_ffff);
        }
        let fat12 = self.kind == FsKind::Fat12;
        let pos = if fat12 { c + c / 2 } else { c * 2 };
        let mut raw = [0; 2];
        cache.read_meta_at(self.fat_start + pos, &mut raw)?;
        let word = u32::from(u16::from_le_bytes(raw));
        Ok(if !fat12 {
            word
        } else if c & 1 == 0 {
            word & 0xfff
        } else {
            word >> 4
        })
    }

    fn next<B: BlockReader>(
        &self,
        cache: &mut BlockCache<B>,
        cluster: u32,
    ) -> Result<Option<u32>, FsError> {
        let value = self.entry(cache, cluster)?;
        let reserved = match self.kind {
            FsKind::Fat12 => 0xff0,
            FsKind::Fat16 => 0xfff0,
            _ => 0x0fff_fff0,
        };
        if value >= reserved + 8 {
            return Ok(None);
        }
        if value >= reserved {
            return Err(FsError::Corrupt);
        }
        self.cluster_offset(value)?;
        Ok(Some(value))
    }
}

/// The logical position and both Floyd pointers move together across calls.
#[derive(Clone, Copy)]
pub struct ClusterCursor {
    first: u32,
    logical: u32,
    physical: u32,
    hare: Option<u32>,
}

impl ClusterCursor {
    pub fn new(first: u32) -> Self {
        Self {
            first,
            logical: 0,
            physical: first,
            hare: Some(first),
        }
    }

    pub fn seek<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        bpb: &Bpb,
        target: u64,
        limit: u32,
    ) -> Result<Option<u64>, FsError> {
        if target < u64::from(self.logical) {
            *self = Self::new(self.first);
        }
        while u64::from(self.logical) < target {
            let Some(next) = bpb.next(cache, self.physical)? else {
                return Ok(None);
            };
            if self.logical + 1 >= bpb.clusters.min(limit) {
                return Err(FsError::Corrupt);
            }
            let mut hare = self.hare;
            for _ in 0..2 {
                if let Some(h) = hare {
                    hare = bpb.next(cache, h)?;
                }
            }
            if hare == Some(next) {
                return Err(FsError::Corrupt);
            }
            self.hare = hare;
            self.physical = next;
            self.logical += 1;
        }
        bpb.cluster_offset(self.physical).map(Some)
    }
}
