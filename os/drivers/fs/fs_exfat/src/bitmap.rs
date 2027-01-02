//! The on-disk Allocation Bitmap, read a window at a time, and the cluster placement policy.
//! A volume may declare half a GiB of bitmap, so no copy of it is kept in memory.
use alloc::{vec, vec::Vec};
use fs_common::{cache::BlockCache, BlockReader, FsError};

/// Consecutive clusters `first .. first + len`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub first: u32,
    pub len: u32,
}

impl Run {
    pub fn end(self) -> u32 {
        self.first + self.len
    }

    pub fn overlaps(self, other: Run) -> bool {
        self.first < other.end() && other.first < self.end()
    }
}

/// Appends `run`, merging it with an adjacent last run.
pub fn push_run(runs: &mut Vec<Run>, run: Run) {
    match runs.last_mut() {
        Some(last) if last.end() == run.first => last.len += run.len,
        _ => runs.push(run),
    }
}

/// Bitmap bytes held at once.
const WINDOW: u64 = 4096;

pub struct Bitmap {
    /// Device byte runs with the bitmap offset each starts at, in order.
    extents: Vec<(u64, u64)>,
    clusters: u32,
    /// Every cluster below this one is allocated.
    low: u32,
    window: Vec<u8>,
    /// Bitmap offset of the window, once it holds one.
    at: Option<u64>,
}

impl Bitmap {
    /// `runs` are the device byte runs (address, length) of the bitmap in order.
    pub fn new(runs: &[(u64, u64)], clusters: u32) -> Self {
        let mut start = 0;
        let extents = runs
            .iter()
            .map(|&(at, len)| {
                start += len;
                (start - len, at)
            })
            .collect();
        Self {
            extents,
            clusters,
            low: 2,
            window: vec![0; WINDOW as usize],
            at: None,
        }
    }

    fn end(&self) -> u32 {
        self.clusters + 2
    }

    fn bytes(&self) -> u64 {
        u64::from(self.clusters).div_ceil(8)
    }

    /// Device address of bitmap byte `offset`, and how many bytes follow it there.
    fn locate(&self, offset: u64) -> Result<(u64, u64), FsError> {
        let next = self.extents.partition_point(|e| e.0 <= offset);
        let &(start, at) = next
            .checked_sub(1)
            .and_then(|i| self.extents.get(i))
            .ok_or(FsError::Corrupt)?;
        let end = self.extents.get(next).map_or(self.bytes(), |e| e.0);
        let left = end.checked_sub(offset).filter(|&n| n != 0).ok_or(FsError::Corrupt)?;
        Ok((at + offset - start, left))
    }

    /// Moves the window over bitmap byte `offset` and returns that byte's index in it.
    fn load<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        offset: u64,
    ) -> Result<usize, FsError> {
        let base = offset / WINDOW * WINDOW;
        if self.at != Some(base) {
            self.at = None;
            let end = (base + WINDOW).min(self.bytes());
            let mut pos = base;
            while pos < end {
                let (at, left) = self.locate(pos)?;
                let n = left.min(end - pos);
                let from = (pos - base) as usize;
                cache.read_meta_at(at, &mut self.window[from..from + n as usize])?;
                pos += n;
            }
            self.at = Some(base);
        }
        Ok((offset - base) as usize)
    }

    /// The first cluster in `from..end` that is allocated, or free, as `used` asks; else `end`.
    fn find<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        from: u32,
        end: u32,
        used: bool,
    ) -> Result<u32, FsError> {
        let mut cluster = from;
        while cluster < end {
            let bit = cluster - 2;
            let index = self.load(cache, u64::from(bit / 8))?;
            let byte = self.window[index];
            let hits = if used { byte } else { !byte } >> (bit % 8);
            if hits != 0 {
                return Ok((cluster + hits.trailing_zeros()).min(end));
            }
            cluster = cluster.saturating_add(8 - bit % 8);
        }
        Ok(end)
    }

    /// Allocated clusters on the volume. This reads the whole bitmap.
    pub fn count_used<B: BlockReader>(&mut self, cache: &mut BlockCache<B>) -> Result<u32, FsError> {
        let mut used = 0;
        let mut offset = 0;
        while offset < self.bytes() {
            self.load(cache, offset)?;
            let n = (self.bytes() - offset).min(WINDOW);
            let window = &self.window[..n as usize];
            used += window.iter().map(|b| b.count_ones()).sum::<u32>();
            offset += n;
            // Padding bits of the last byte are no clusters.
            if offset == self.bytes() && self.clusters % 8 != 0 {
                used -= (window[n as usize - 1] >> (self.clusters % 8)).count_ones();
            }
        }
        Ok(used)
    }

    pub fn all_used<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        run: Run,
    ) -> Result<bool, FsError> {
        match run.first.checked_add(run.len) {
            Some(end) if run.first >= 2 && end <= self.end() => {
                Ok(self.find(cache, run.first, end, false)? == end)
            }
            _ => Ok(false),
        }
    }

    /// Marks the clusters at the start of `run` whose bits lie together on the device.
    /// Returns how many that is, how many of them changed, and the bytes to write where.
    pub fn set<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        run: Run,
        used: bool,
    ) -> Result<(u32, u32, u64, &[u8]), FsError> {
        let first = run.first - 2;
        let offset = u64::from(first / 8);
        let from = self.load(cache, offset)?;
        let (at, left) = self.locate(offset)?;
        let room = left.min(WINDOW - from as u64) * 8 - u64::from(first % 8);
        let len = u64::from(run.len).min(room) as u32;
        let mut changed = 0;
        for bit in first % 8..first % 8 + len {
            let (index, mask) = (from + (bit / 8) as usize, 1 << (bit % 8));
            if (self.window[index] & mask != 0) != used {
                self.window[index] ^= mask;
                changed += 1;
            }
        }
        if !used {
            self.low = self.low.min(run.first);
        }
        let to = from + (first % 8 + len).div_ceil(8) as usize;
        Ok((len, changed, at, &self.window[from..to]))
    }

    /// Forgets the window after a failed write: the device decides what the bits are.
    pub fn forget(&mut self) {
        self.at = None;
    }

    /// The next free run at or after `from`, no longer than `max`.
    fn next_free<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        from: u32,
        max: u32,
    ) -> Result<Option<Run>, FsError> {
        let end = self.end();
        let first = self.find(cache, from, end, false)?;
        if first >= end {
            return Ok(None);
        }
        let len = self.find(cache, first, first.saturating_add(max).min(end), true)? - first;
        Ok(Some(Run { first, len }))
    }

    /// The free run starting exactly at `at`, to extend a chain in place.
    pub fn run_at<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        at: u32,
        max: u32,
    ) -> Result<Option<Run>, FsError> {
        if at < 2 || at >= self.end() {
            return Ok(None);
        }
        let end = at.saturating_add(max).min(self.end());
        let len = self.find(cache, at, end, true)? - at;
        Ok((len != 0).then_some(Run { first: at, len }))
    }

    /// Chooses `count` free clusters without marking them: one contiguous run
    /// if there is one, otherwise the lowest free clusters.
    pub fn plan<B: BlockReader>(
        &mut self,
        cache: &mut BlockCache<B>,
        count: u32,
    ) -> Result<Vec<Run>, FsError> {
        self.low = self.next_free(cache, self.low, 1)?.map_or(self.end(), |r| r.first);
        let mut from = self.low;
        while let Some(run) = self.next_free(cache, from, count)? {
            if run.len == count {
                return Ok(vec![run]);
            }
            from = run.end();
        }
        let mut runs = Vec::new();
        let mut need = count;
        from = self.low;
        while need > 0 {
            let run = self.next_free(cache, from, need)?.ok_or(FsError::NoSpace)?;
            from = run.end();
            need -= run.len;
            runs.push(run);
        }
        Ok(runs)
    }
}
