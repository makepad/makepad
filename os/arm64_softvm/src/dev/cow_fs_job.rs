//! Overlay file bodies in 4 KiB chunks ([`ChunkedFile`]), and file resizes in
//! bounded steps (Plan §3.4: no guest request does unbounded host work at
//! once).
//!
//! A body is full [`FILE_CHUNK`]-byte chunks and at most one shorter,
//! exact-sized tail chunk, so no resize ever reallocates or copies the bytes
//! a file already holds: growing it builds only its new chunks (and a new
//! copy of its partial tail chunk), and shrinking it frees whole chunks.
//!
//! A [`ResizeJob`] does the copying and zeroing in steps of the caller's
//! size: the `virtio-fs` device runs at most `FS_STEP_BYTES` per step and
//! charges each step against the poll budget, pausing between polls; the
//! overlay's own API runs every step at once. Until `commit_resize` nothing
//! anyone sees changes: the staged chunks live in the job, the file's
//! chunks and length stay as they were.
//!
//! Memory: every staged chunk is charged to `max_overlay_bytes` as it is
//! allocated, checked against the cap before the allocation, so the live
//! body and the staged chunks together never exceed it; the job checks up
//! front that all it will stage fits. A commit frees the replaced tail
//! chunk (a growth) or the chunks past the new end (a shrink, which stages
//! nothing), and a shrink's new partial tail chunk becomes an exact copy
//! when that copy fits the cap beside the old one (otherwise it is cut in
//! place, its capacity still charged). `cancel_resize` frees the staged
//! chunks and returns exactly their charge.
//!
//! The chunk table (one `Vec<u8>` per chunk, not charged) stays in
//! proportion to the body: a growth the live table cannot hold builds the
//! new table on the job, at least twice the old one (so appending moves
//! each entry O(1) times), and swaps it in at the commit, so a cancel leaves
//! the live table exactly as it was; a shrink to a quarter of the table or
//! less builds the table at its exact size before it changes anything (out
//! of memory, the shrink fails and the body stands as it was), and a shrink
//! to nothing frees it. So a nonempty body's table holds fewer than four
//! entries per chunk (an empty body's none): on a 64-bit host under 96
//! bytes per full 4 KiB chunk (about 2.3%) plus under 96 for the body's
//! partial tail chunk, if it has one.
use super::cow_fs::{errno::*, CowOverlayFs, FileData, InodeData};
use alloc::vec::Vec;

/// Bytes per body chunk.
pub(super) const FILE_CHUNK: usize = 4096;

/// An overlay file body: chunk `k` holds bytes `k * FILE_CHUNK ..` of the
/// file, every chunk but the last exactly [`FILE_CHUNK`] long and the last
/// `1..=FILE_CHUNK` bytes (no chunks for an empty file).
#[derive(Clone, Debug, Default)]
pub(super) struct ChunkedFile {
    pub chunks: Vec<Vec<u8>>,
    pub len: usize,
    /// Tests: building a new chunk table for this body fails, as on a
    /// host out of memory.
    #[cfg(test)]
    pub fail_alloc: bool,
}

/// Bytes chunk `k` holds in a body of `len` bytes.
fn chunk_len(len: usize, k: usize) -> usize {
    len.saturating_sub(k.saturating_mul(FILE_CHUNK)).min(FILE_CHUNK)
}

impl ChunkedFile {
    pub(super) const EMPTY: ChunkedFile = ChunkedFile {
        chunks: Vec::new(),
        len: 0,
        #[cfg(test)]
        fail_alloc: false,
    };

    /// An empty chunk table with room for `n` chunks (`ENOMEM` when the
    /// host is out of memory).
    fn new_table(&self, n: usize) -> Result<Vec<Vec<u8>>, i32> {
        #[cfg(test)]
        if self.fail_alloc {
            return Err(ENOMEM);
        }
        let mut t = Vec::new();
        t.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        Ok(t)
    }

    /// Copies the bytes from `offset` into `buf`; the bytes copied (fewer only at the end).
    pub(super) fn read_at(&self, offset: usize, buf: &mut [u8]) -> usize {
        let mut done = 0;
        while done < buf.len() {
            let pos = offset.saturating_add(done);
            let Some(c) = self.chunks.get(pos / FILE_CHUNK) else { break };
            let off = pos % FILE_CHUNK;
            let n = c.len().saturating_sub(off).min(buf.len() - done);
            if n == 0 {
                break;
            }
            buf[done..done + n].copy_from_slice(&c[off..off + n]);
            done += n;
        }
        done
    }

    /// Overwrites the bytes from `offset` with `data`, in place (never past
    /// the end); the bytes written.
    pub(super) fn write_at(&mut self, offset: usize, data: &[u8]) -> usize {
        let mut done = 0;
        while done < data.len() {
            let pos = offset.saturating_add(done);
            let Some(c) = self.chunks.get_mut(pos / FILE_CHUNK) else { break };
            let off = pos % FILE_CHUNK;
            let n = c.len().saturating_sub(off).min(data.len() - done);
            if n == 0 {
                break;
            }
            c[off..off + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
        done
    }

    /// The body's bytes, chunk by chunk.
    pub(super) fn parts(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.chunks.iter().map(Vec::as_slice)
    }
}

/// How a [`ResizeJob`] builds the new body.
#[derive(Debug)]
enum Plan {
    /// New chunks from chunk `first` on (an owned body's partial tail chunk
    /// rebuilt, then the chunks past it; a base body's every chunk), bytes
    /// below the job's `keep` copied from the old body, the rest zeroed.
    /// `filled` bytes of the new body are done; `staged_bytes` is what the
    /// staged chunks hold against the byte cap. `table` is an owned body's
    /// new chunk table when the live one cannot hold the new body.
    Stage {
        staged: Vec<Vec<u8>>,
        first: usize,
        filled: usize,
        staged_bytes: usize,
        from_base: Option<(u32, u64)>,
        table: Option<Vec<Vec<u8>>>,
    },
    /// Shrinks an owned body at commit: no copy, nothing staged.
    Cut,
}

/// One file resize in progress (see the module docs).
#[derive(Debug)]
pub(super) struct ResizeJob {
    ino: u64,
    /// The final length.
    target: usize,
    /// Bytes taken over from the old body.
    keep: usize,
    plan: Plan,
}

impl ResizeJob {
    /// No copying or zeroing left: the job can commit.
    pub(super) fn is_done(&self) -> bool {
        match &self.plan {
            Plan::Cut => true,
            Plan::Stage { filled, .. } => *filled >= self.target,
        }
    }
}

impl CowOverlayFs {
    /// `ino`'s current length (`EISDIR` for a directory, `EINVAL` for a symlink).
    pub(super) fn file_len(&mut self, i: usize) -> Result<usize, i32> {
        match &self.slot_at(i)?.data {
            InodeData::File(FileData::Base { len, .. }) => usize::try_from(*len).map_err(|_| EFBIG),
            InodeData::File(FileData::Owned(f)) => Ok(f.len),
            InodeData::Dir(_) => Err(EISDIR),
            InodeData::Symlink(_) => Err(EINVAL),
        }
    }

    /// Plans resizing `ino` to `target` bytes: checks both caps and builds
    /// the chunk tables on the job (see the module docs), changing nothing
    /// anyone sees.
    pub(super) fn begin_resize(&mut self, ino: u64, target: usize) -> Result<ResizeJob, i32> {
        let i = self.ensure_slot(ino)?;
        let cur = self.file_len(i)?;
        self.reserve_own(&[ino], 0)?;
        let (first, from_base) = match &self.slot_at(i)?.data {
            InodeData::File(FileData::Owned(_)) if target < cur => return Ok(ResizeJob { ino, target, keep: target, plan: Plan::Cut }),
            InodeData::File(FileData::Owned(_)) => (cur / FILE_CHUNK, None),
            InodeData::File(FileData::Base { base_id, len }) => (0, Some((*base_id, *len))),
            _ => return Err(EIO),
        };
        let chunks = target.div_ceil(FILE_CHUNK);
        let count = chunks.saturating_sub(first);
        self.quota_bytes(target - first * FILE_CHUNK)?;
        let mut staged = Vec::new();
        staged.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        let mut table = None;
        if let InodeData::File(FileData::Owned(f)) = &self.slot_at(i)?.data {
            // The live table stays untouched until the commit.
            let cap = f.chunks.capacity();
            if chunks > cap {
                table = Some(f.new_table(chunks.max(cap.saturating_mul(2)))?);
            }
        }
        let plan = Plan::Stage { staged, first, filled: first * FILE_CHUNK, staged_bytes: 0, from_base, table };
        Ok(ResizeJob { ino, target, keep: cur.min(target), plan })
    }

    /// Copies or zeroes at most `max_bytes` (at least one byte) of the job,
    /// allocating and charging each chunk as it starts and counting the
    /// bytes as work; `Ok(true)` once the new body is whole.
    pub(super) fn step_resize(&mut self, job: &mut ResizeJob, max_bytes: usize) -> Result<bool, i32> {
        let (target, keep) = (job.target, job.keep);
        let Plan::Stage { staged, first, filled, staged_bytes, from_base, .. } = &mut job.plan else { return Ok(true) };
        let i = *self.ino_to_slot.get(&job.ino).ok_or(EIO)?;
        let mut left = max_bytes.max(1);
        while *filled < target && left > 0 {
            let k = *filled / FILE_CHUNK;
            let size = chunk_len(target, k);
            if k - *first == staged.len() {
                self.quota_bytes(size)?;
                let mut chunk = Vec::new();
                chunk.try_reserve_exact(size).map_err(|_| ENOMEM)?;
                *staged_bytes += chunk.capacity();
                self.used_overlay_bytes += chunk.capacity();
                staged.push(chunk);
            }
            let chunk = &mut staged[k - *first];
            let off = *filled - k * FILE_CHUNK;
            let n = (size - off).min(left);
            let copy = keep.saturating_sub(*filled).min(n);
            chunk.resize(off + n, 0);
            let copied = match *from_base {
                _ if copy == 0 => Ok(0),
                Some((base_id, len)) => self.read_base(base_id, len, *filled as u64, &mut chunk[off..off + copy]),
                None => match self.inodes.get(i).and_then(Option::as_ref).map(|s| &s.data) {
                    Some(InodeData::File(FileData::Owned(f))) => Ok(f.read_at(*filled, &mut chunk[off..off + copy])),
                    _ => Err(EIO),
                },
            };
            if copied != Ok(copy) {
                chunk.truncate(off);
                return Err(copied.err().unwrap_or(EIO));
            }
            // A base read counts its own bytes.
            let counted = if from_base.is_some() { n - copy } else { n };
            self.work_bytes = self.work_bytes.saturating_add(counted as u64);
            *filled += n;
            left -= n;
        }
        Ok(*filled >= target)
    }

    /// Publishes a finished body and makes the inode persistent; the slot's
    /// index. A job that is not whole is dropped (`EIO`).
    pub(super) fn commit_resize(&mut self, job: ResizeJob) -> Result<usize, i32> {
        let i = *self.ino_to_slot.get(&job.ino).ok_or(EIO)?;
        let whole = match (&job.plan, self.inodes.get(i).and_then(Option::as_ref).map(|s| &s.data)) {
            (Plan::Cut, Some(InodeData::File(FileData::Owned(f)))) => job.target < f.len,
            (Plan::Stage { staged, first, from_base: None, table, .. }, Some(InodeData::File(FileData::Owned(f)))) => {
                let chunks = job.target.div_ceil(FILE_CHUNK);
                *first == f.len / FILE_CHUNK
                    && first + staged.len() == chunks
                    && table.as_ref().map_or(f.chunks.capacity(), Vec::capacity) >= chunks
            }
            (Plan::Stage { staged, from_base: Some(_), .. }, Some(InodeData::File(FileData::Base { .. }))) => {
                staged.len() == job.target.div_ceil(FILE_CHUNK)
            }
            _ => false,
        };
        if !whole || !job.is_done() {
            self.cancel_resize(job);
            return Err(EIO);
        }
        let room = self.limits.max_overlay_bytes.saturating_sub(self.used_overlay_bytes);
        let s = self.slot_at(i)?;
        let (freed, added) = match job.plan {
            Plan::Cut => {
                let InodeData::File(FileData::Owned(f)) = &mut s.data else { return Err(EIO) };
                let chunks = job.target.div_ceil(FILE_CHUNK);
                // The exact table first: out of memory, nothing has changed.
                let compact = match job.target {
                    0 => Some(Vec::new()),
                    _ if chunks <= f.chunks.capacity() / 4 => Some(f.new_table(chunks)?),
                    _ => None,
                };
                let mut freed = f.chunks.drain(chunks..).map(|c| c.capacity()).sum::<usize>();
                let mut added = 0;
                if let Some(mut t) = compact {
                    // Moves the kept chunks' handles, not their bytes.
                    t.append(&mut f.chunks);
                    f.chunks = t;
                }
                if let Some(tail) = f.chunks.last_mut() {
                    let rem = chunk_len(job.target, chunks - 1);
                    let mut exact = Vec::new();
                    if rem < tail.len() && rem <= room.saturating_add(freed) && exact.try_reserve_exact(rem).is_ok() {
                        exact.extend_from_slice(&tail[..rem]);
                        (freed, added) = (freed + tail.capacity(), exact.capacity());
                        *tail = exact;
                    } else {
                        tail.truncate(rem);
                    }
                }
                f.len = job.target;
                (freed, added)
            }
            Plan::Stage { staged, staged_bytes, from_base: Some(_), .. } => {
                s.data = InodeData::File(FileData::Owned(ChunkedFile { chunks: staged, len: job.target, ..ChunkedFile::EMPTY }));
                s.charged_bytes = s.charged_bytes.saturating_add(staged_bytes);
                (0, 0)
            }
            Plan::Stage { staged, staged_bytes, from_base: None, table, .. } => {
                let InodeData::File(FileData::Owned(f)) = &mut s.data else { return Err(EIO) };
                let freed = if f.len % FILE_CHUNK != 0 { f.chunks.pop().map_or(0, |c| c.capacity()) } else { 0 };
                // Room for the whole body checked above: no allocation.
                if let Some(mut t) = table {
                    t.append(&mut f.chunks);
                    f.chunks = t;
                }
                f.chunks.extend(staged);
                f.len = job.target;
                s.charged_bytes = s.charged_bytes.saturating_add(staged_bytes);
                (freed, 0)
            }
        };
        s.charged_bytes = s.charged_bytes.saturating_sub(freed).saturating_add(added);
        self.used_overlay_bytes = self.used_overlay_bytes.saturating_sub(freed).saturating_add(added);
        self.mark_owned(job.ino)
    }

    /// Drops an unfinished job: the published body stands, the staged
    /// chunks are freed and exactly their charge returned.
    pub(super) fn cancel_resize(&mut self, job: ResizeJob) {
        if let Plan::Stage { staged, staged_bytes, .. } = job.plan {
            drop(staged);
            self.used_overlay_bytes = self.used_overlay_bytes.saturating_sub(staged_bytes);
        }
    }

    /// The capacity of `ino`'s chunk table (0 unless its body is in the overlay).
    #[cfg(test)]
    pub(super) fn chunk_table_capacity(&self, ino: u64) -> usize {
        let slot = self.ino_to_slot.get(&ino).and_then(|&i| self.inodes.get(i)).and_then(Option::as_ref);
        match slot.map(|s| &s.data) {
            Some(InodeData::File(FileData::Owned(f))) => f.chunks.capacity(),
            _ => 0,
        }
    }

    /// Runs a whole job at once.
    pub(super) fn finish_resize(&mut self, mut job: ResizeJob) -> Result<usize, i32> {
        loop {
            match self.step_resize(&mut job, usize::MAX) {
                Ok(true) => return self.commit_resize(job),
                Ok(false) => {}
                Err(e) => {
                    self.cancel_resize(job);
                    return Err(e);
                }
            }
        }
    }

    /// The resize a `write(ino, offset, len)` needs before it copies in
    /// place: the body moves into the overlay and grows (zeroed) to the
    /// write's end. `None` when an owned body already reaches that end.
    pub(super) fn begin_write(&mut self, ino: u64, offset: u64, len: usize) -> Result<Option<ResizeJob>, i32> {
        let i = self.ensure_slot(ino)?;
        let cur = self.file_len(i)?;
        if len == 0 {
            return Ok(None);
        }
        let end = offset.checked_add(len as u64).and_then(|e| usize::try_from(e).ok()).ok_or(EFBIG)?;
        if end <= cur && matches!(&self.slot_at(i)?.data, InodeData::File(FileData::Owned(_))) {
            return Ok(None);
        }
        self.begin_resize(ino, cur.max(end)).map(Some)
    }

    /// The resize `SETATTR` with `FATTR_SIZE` needs; `None` when the length stays.
    pub(super) fn begin_truncate(&mut self, ino: u64, size: u64) -> Result<Option<ResizeJob>, i32> {
        let new_len = usize::try_from(size).map_err(|_| EFBIG)?;
        let i = self.ensure_slot(ino)?;
        if self.file_len(i)? == new_len {
            return Ok(None);
        }
        self.begin_resize(ino, new_len).map(Some)
    }
}
