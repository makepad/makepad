use fs_common::binary::{read_u32_le, read_u64_le};
use fs_common::cache::BlockCache;
use fs_common::{BlockReader, FsError, CACHE_PAGE_SIZE};

pub struct Boot {
    pub cluster_bytes: u64,
    pub clusters: u32,
    pub root: u32,
    pub active: u8,
    /// Loaded from the main boot region of a single-FAT volume.
    pub writable: bool,
    pub fat: u64,
    pub heap: u64,
}

impl Boot {
    pub fn load<B: BlockReader>(cache: &mut BlockCache<B>) -> Result<Self, FsError> {
        let mut last_error = FsError::Corrupt;
        // A damaged primary shift cannot tell us where its backup lives.
        // Probe the supported logical sector sizes, preferring the device geometry.
        let preferred = cache.sector_size().trailing_zeros() as u8;
        for (region, shift) in core::iter::once((0, None))
            .chain(core::iter::once((12, Some(preferred))))
            .chain((9..=12).filter(|s| *s != preferred).map(|s| (12, Some(s))))
        {
            match Self::region(cache, region, shift) {
                Ok(boot) => return Ok(boot),
                Err(FsError::DeviceGone) => return Err(FsError::DeviceGone),
                Err(FsError::Io) => last_error = FsError::Io,
                Err(_) => {}
            }
        }
        Err(last_error)
    }

    fn region<B: BlockReader>(
        cache: &mut BlockCache<B>,
        region: u64,
        expected: Option<u8>,
    ) -> Result<Self, FsError> {
        let start = region << expected.unwrap_or(9);
        let mut b = [0; 512];
        cache.read_meta_at(start, &mut b)?;
        let shift = b[108];
        let cluster_shift = b[109];
        if &b[3..11] != b"EXFAT   "
            || b[11..64].iter().any(|b| *b != 0)
            || b[510..] != [0x55, 0xaa]
            || !(9..=12).contains(&shift)
            || expected.is_some_and(|s| s != shift)
            || cluster_shift > 25 - shift
            || b[105] != 1
        {
            return Err(FsError::Corrupt);
        }
        let sector = 1u64 << shift;
        let region_data = cache.read_meta_vec(start, (sector * 12) as usize)?;
        let (body, sums) = region_data.split_at((sector * 11) as usize);
        let mut sum = 0u32;
        for (i, &byte) in body.iter().enumerate() {
            if !matches!(i, 106 | 107 | 112) {
                sum = sum.rotate_right(1).wrapping_add(u32::from(byte));
            }
        }
        let valid_extensions = body
            .chunks_exact(sector as usize)
            .skip(1)
            .take(8)
            .all(|s| s.ends_with(&[0, 0, 0x55, 0xaa]));
        if !valid_extensions || sums.chunks_exact(4).any(|s| s != sum.to_le_bytes()) {
            return Err(FsError::Corrupt);
        }
        let total = read_u64_le(&b, 72)?;
        let fat = u64::from(read_u32_le(&b, 80)?);
        let fat_len = u64::from(read_u32_le(&b, 84)?);
        let heap = u64::from(read_u32_le(&b, 88)?);
        let clusters = read_u32_le(&b, 92)?;
        let root = read_u32_le(&b, 96)?;
        let copies = b[110];
        if !(1..=2).contains(&copies)
            || fat < 24
            || fat + fat_len * u64::from(copies) > heap
            || !(1..=0xffff_fff5).contains(&clusters)
            || (u64::from(clusters) + 2) * 4 > fat_len * sector
            || !(2..=clusters + 1).contains(&root)
            || total > cache.volume_bytes() / sector
            || heap + (u64::from(clusters) << cluster_shift) > total
        {
            return Err(FsError::Corrupt);
        }
        let active = if copies == 2 { b[106] & 1 } else { 0 };
        Ok(Self {
            cluster_bytes: sector << cluster_shift,
            clusters,
            root,
            active,
            writable: region == 0 && copies == 1,
            heap: heap * sector,
            fat: (fat + u64::from(active) * fat_len) * sector,
        })
    }

    pub fn cluster_offset(&self, cluster: u32) -> Result<u64, FsError> {
        if !(2..=self.clusters + 1).contains(&cluster) {
            return Err(FsError::Corrupt);
        }
        u64::from(cluster - 2)
            .checked_mul(self.cluster_bytes)
            .and_then(|offset| self.heap.checked_add(offset))
            .ok_or(FsError::Corrupt)
    }

    /// Cluster containing the heap byte address `at`.
    pub fn cluster_at(&self, at: u64) -> u32 {
        (at.saturating_sub(self.heap) / self.cluster_bytes) as u32 + 2
    }

    pub fn next<B: BlockReader>(
        &self,
        cache: &mut BlockCache<B>,
        cluster: u32,
    ) -> Result<Option<u32>, FsError> {
        self.cluster_offset(cluster)?;
        let mut raw = [0; 4];
        cache.read_meta_at(self.fat + u64::from(cluster) * 4, &mut raw)?;
        let n = u32::from_le_bytes(raw);
        if n == u32::MAX {
            return Ok(None);
        }
        self.cluster_offset(n)?;
        Ok(Some(n))
    }
}

#[derive(Clone, Copy)]
pub struct Stream {
    pub first: u32,
    pub contiguous: bool,
    pub length: u64,
    pub valid: u64,
}

impl Stream {
    pub fn check(&self, boot: &Boot) -> Result<(), FsError> {
        if self.length == 0 {
            return if self.first == 0 {
                Ok(())
            } else {
                Err(FsError::Corrupt)
            };
        }
        boot.cluster_offset(self.first)?;
        let count = self.length.div_ceil(boot.cluster_bytes);
        let available = if self.contiguous {
            boot.clusters + 2 - self.first
        } else {
            boot.clusters
        };
        if count > u64::from(available) {
            return Err(FsError::Corrupt);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Cursor {
    stream: Stream,
    index: u32,
    cluster: u32,
    hare: Option<u32>,
}

impl Cursor {
    /// Follows a change of the stream, keeping the position when the chain only grew.
    pub fn update(&mut self, stream: Stream) {
        let old = self.stream;
        if stream.first == old.first
            && stream.contiguous == old.contiguous
            && stream.length >= old.length
        {
            self.stream = stream;
        } else {
            *self = Self::new(stream);
        }
    }

    pub fn new(stream: Stream) -> Self {
        Self {
            stream,
            index: 0,
            cluster: stream.first,
            hare: Some(stream.first),
        }
    }

    // None marks the end of a FAT chain (the root directory has no declared length).
    pub fn address<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        boot: &Boot,
        pos: u64,
        limit: u32,
    ) -> Result<Option<u64>, FsError> {
        let index = u32::try_from(pos / boot.cluster_bytes).map_err(|_| FsError::Corrupt)?;
        let physical = if self.stream.contiguous {
            self.stream
                .first
                .checked_add(index)
                .ok_or(FsError::Corrupt)?
        } else {
            if index < self.index {
                *self = Self::new(self.stream);
            }
            while self.index < index {
                let Some(next) = boot.next(cache, self.cluster)? else {
                    return Ok(None);
                };
                if self.index + 1 >= limit.min(boot.clusters) {
                    return Err(FsError::Corrupt);
                }
                let mut hare = self.hare;
                for _ in 0..2 {
                    if let Some(h) = hare {
                        hare = boot.next(cache, h)?;
                    }
                }
                if hare == Some(next) {
                    return Err(FsError::Corrupt);
                }
                self.cluster = next;
                self.hare = hare;
                self.index += 1;
            }
            self.cluster
        };
        Ok(Some(
            boot.cluster_offset(physical)? + pos % boot.cluster_bytes,
        ))
    }

    pub fn read<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        boot: &Boot,
        offset: u64,
        dst: &mut [u8],
        metadata: bool,
    ) -> Result<usize, FsError> {
        let length = self
            .stream
            .length
            .saturating_sub(offset)
            .min(dst.len() as u64) as usize;
        let valid = self.stream.valid.saturating_sub(offset).min(length as u64) as usize;
        let mut done = 0;
        while done < valid {
            let pos = offset + done as u64;
            let at = self
                .address(cache, boot, pos, 4_194_304)?
                .ok_or(FsError::Corrupt)?;
            let chunk = if self.stream.contiguous {
                valid - done
            } else {
                (valid - done).min((boot.cluster_bytes - pos % boot.cluster_bytes) as usize)
            };
            let out = &mut dst[done..done + chunk];
            if metadata {
                cache.read_meta_at(at, out)?;
            } else if self.stream.valid < self.stream.length {
                // Cache fills read whole pages. For a partially initialized
                // stream, read only the sectors covering the requested data.
                read_initialized(cache, at, out)?;
            } else {
                cache.read_data_at(at, out)?;
            }
            done += chunk;
        }
        dst[valid..length].fill(0);
        Ok(length)
    }
}

fn read_initialized<B: BlockReader>(
    cache: &mut BlockCache<B>,
    at: u64,
    mut out: &mut [u8],
) -> Result<(), FsError> {
    let sector = cache.sector_size() as usize;
    let mut lba = at / sector as u64;
    let within = (at % sector as u64) as usize;
    let mut edge = [0; CACHE_PAGE_SIZE];
    if within != 0 {
        cache.dev_mut().read_sectors(lba, &mut edge[..sector])?;
        let n = out.len().min(sector - within);
        out[..n].copy_from_slice(&edge[within..within + n]);
        out = &mut out[n..];
        lba += 1;
    }
    let full = out.len() / sector * sector;
    let (middle, tail) = out.split_at_mut(full);
    for chunk in middle.chunks_mut(64 * 1024) {
        cache.dev_mut().read_sectors(lba, chunk)?;
        lba += (chunk.len() / sector) as u64;
    }
    if !tail.is_empty() {
        cache.dev_mut().read_sectors(lba, &mut edge[..sector])?;
        tail.copy_from_slice(&edge[..tail.len()]);
    }
    Ok(())
}
