//! In-memory copy of the Allocation Bitmap and the cluster placement policy.
use alloc::vec::Vec;
use fs_common::FsError;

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

pub struct Bitmap {
    bytes: Vec<u8>,
    clusters: u32,
    free: u32,
    /// Every cluster below this one is allocated.
    low: u32,
}

impl Bitmap {
    pub fn new(mut bytes: Vec<u8>, clusters: u32) -> Self {
        // Padding bits of the last byte never count as free space.
        if clusters % 8 != 0 {
            if let Some(last) = bytes.last_mut() {
                *last &= (1 << (clusters % 8)) - 1;
            }
        }
        let used: u32 = bytes.iter().map(|b| b.count_ones()).sum();
        Self {
            bytes,
            clusters,
            free: clusters - used,
            low: 2,
        }
    }

    pub fn free(&self) -> u32 {
        self.free
    }

    fn end(&self) -> u32 {
        self.clusters + 2
    }

    fn used(&self, cluster: u32) -> bool {
        let bit = cluster - 2;
        self.bytes[(bit / 8) as usize] & (1 << (bit % 8)) != 0
    }

    pub fn all_used(&self, run: Run) -> bool {
        run.first >= 2
            && run
                .first
                .checked_add(run.len)
                .is_some_and(|end| end <= self.end())
            && (run.first..run.end()).all(|c| self.used(c))
    }

    /// Marks `run` and returns the byte offset and new contents of the changed range.
    pub fn set(&mut self, run: Run, used: bool) -> (u64, &[u8]) {
        for cluster in run.first..run.end() {
            if self.used(cluster) != used {
                let bit = cluster - 2;
                self.bytes[(bit / 8) as usize] ^= 1 << (bit % 8);
                self.free = if used { self.free - 1 } else { self.free + 1 };
            }
        }
        if !used {
            self.low = self.low.min(run.first);
        }
        let from = ((run.first - 2) / 8) as usize;
        let to = ((run.end() - 2).div_ceil(8)) as usize;
        (from as u64, &self.bytes[from..to])
    }

    /// The next free run at or after `from`, no longer than `max`.
    fn next_free(&self, mut from: u32, max: u32) -> Option<Run> {
        while from < self.end() {
            let bit = from - 2;
            if bit % 8 == 0 && self.bytes[(bit / 8) as usize] == 0xff {
                from = from.saturating_add(8);
            } else if self.used(from) {
                from += 1;
            } else {
                let mut len = 1;
                while len < max && from + len < self.end() && !self.used(from + len) {
                    len += 1;
                }
                return Some(Run { first: from, len });
            }
        }
        None
    }

    /// The free run starting exactly at `at`, to extend a chain in place.
    pub fn run_at(&self, at: u32, max: u32) -> Option<Run> {
        (at >= 2 && at < self.end() && !self.used(at))
            .then(|| self.next_free(at, max))
            .flatten()
    }

    /// Chooses `count` free clusters without marking them: one contiguous run
    /// if there is one, otherwise the lowest free clusters.
    pub fn plan(&mut self, count: u32) -> Result<Vec<Run>, FsError> {
        if count > self.free {
            return Err(FsError::NoSpace);
        }
        self.low = self.next_free(self.low, 1).map_or(self.end(), |r| r.first);
        let mut from = self.low;
        while let Some(run) = self.next_free(from, count) {
            if run.len == count {
                return Ok(alloc::vec![run]);
            }
            from = run.end();
        }
        let mut runs = Vec::new();
        let mut need = count;
        from = self.low;
        while need > 0 {
            let run = self.next_free(from, need).ok_or(FsError::NoSpace)?;
            from = run.end();
            need -= run.len;
            runs.push(run);
        }
        Ok(runs)
    }
}
