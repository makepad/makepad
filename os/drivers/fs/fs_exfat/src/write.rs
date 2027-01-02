//! Mutations. Every write goes straight to the device in dependency order (new
//! clusters before the entry set that names them, entry sets before the clusters
//! they release) under the VolumeDirty flag, which `sync` clears after a flush.
//! A device may reorder what it has not flushed, so an entry set that names other
//! clusters than before follows a flush of what it names.
//! On-disk fields follow the Microsoft exFAT specification, sections 3-7.
use crate::{
    bitmap::{push_run, Bitmap, Run},
    boot::Stream,
    dir::{
        self, Entry, Meta, Time, ATTR_ARCHIVE, ATTR_DIRECTORY, ATTR_READ_ONLY, ROOT_INO,
    },
    fs::{ExFatFs, MAX_DIR_BYTES},
};
use alloc::{string::String, vec, vec::Vec};
use fs_common::{
    cache::BlockCache, BlockWriter, FileKind, FsError, ReadOnlyFs, ReadWriteFs,
    Rename, MAX_NAME_BYTES, MAX_PATH_DEPTH,
};

const VOLUME_FLAGS: u64 = 106;
const VOLUME_DIRTY: u8 = 2;
const PERCENT_IN_USE: u64 = 112;
/// Synthetic inode numbers, above any byte address.
const SYNTHETIC_INO: u64 = 1 << 62;

pub struct Writer<F> {
    pub map: Bitmap,
    /// Clusters of the bitmap and up-case table, which no file may touch.
    system: Vec<Run>,
    was_dirty: bool,
    dirty: bool,
    /// Writes since the last flush that an entry set may depend on.
    unflushed: bool,
    /// Cluster chain of the last written file, so appends do not rewalk the FAT.
    chain: Option<(u64, Vec<Run>)>,
    synthetic: u64,
    /// Lets the reader-only `close_file` release an unlinked file.
    pub reclaim: fn(&mut F, u64) -> Result<(), FsError>,
}

fn cluster_total(runs: &[Run]) -> u32 {
    runs.iter().map(|r| r.len).sum()
}

/// Validates a name for a new entry and returns its UTF-16 code units.
fn name_units(name: &str) -> Result<Vec<u16>, FsError> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsError::InvalidArg);
    }
    // The VFS names entries in at most 255 UTF-8 bytes, which also keeps the
    // UTF-16 form within exFAT's 255 code units.
    if name.len() > MAX_NAME_BYTES {
        return Err(FsError::NameTooLong);
    }
    if name.chars().any(|c| c < ' ' || "\"*/:<>?\\|".contains(c)) {
        return Err(FsError::InvalidArg);
    }
    Ok(name.encode_utf16().collect())
}

impl<B: BlockWriter> ExFatFs<B> {
    /// Mounts for writing: checks the allocation state now rather than on the first
    /// mutation, so `statfs` and modes report a writable volume at once.
    pub fn mount_rw(cache: BlockCache<B>) -> Result<Self, FsError> {
        let mut fs = <Self as ReadOnlyFs<B>>::mount(cache)?;
        fs.prepare()?;
        Ok(fs)
    }

    /// Sets the time stamped on new and modified entries. The driver has no clock
    /// of its own: without one, new entries read 1980 and writes keep old times.
    pub fn set_clock(&mut self, unix_ns: i64) {
        self.now_ns = Some(unix_ns);
    }

    fn prepare(&mut self) -> Result<(), FsError> {
        if self.writer.is_some() {
            return Ok(());
        }
        // TexFAT and volumes opened from the backup boot region stay read-only.
        if !self.boot.writable {
            return Err(FsError::ReadOnly);
        }
        let mut system = Vec::new();
        for stream in [self.bitmap, self.table] {
            stream.check(&self.boot)?;
            system.extend(self.walk(stream)?);
        }
        let mut map = Bitmap::new(&self.runs(self.bitmap)?, self.boot.clusters);
        let root = self.walk(Meta::root(&self.boot).stream)?;
        for &run in system.iter().chain(&root) {
            if !map.all_used(&mut self.cache, run)? {
                return Err(FsError::Corrupt);
            }
        }
        let mut flags = [0];
        self.cache.read_meta_at(VOLUME_FLAGS, &mut flags)?;
        self.writer = Some(Writer {
            map,
            system,
            was_dirty: flags[0] & VOLUME_DIRTY != 0,
            dirty: false,
            unflushed: false,
            chain: None,
            synthetic: SYNTHETIC_INO,
            reclaim: Self::reclaim,
        });
        Ok(())
    }

    fn writer(&mut self) -> Result<&mut Writer<Self>, FsError> {
        self.writer.as_mut().ok_or(FsError::ReadOnly)
    }

    /// The single path to the device: flags the volume dirty before the first change.
    fn put(&mut self, at: u64, bytes: &[u8]) -> Result<(), FsError> {
        let writer = self.writer()?;
        if !writer.dirty {
            let was_dirty = writer.was_dirty;
            if !was_dirty {
                self.set_dirty(true)?;
            }
            self.writer()?.dirty = true;
        }
        self.writer()?.unflushed = true;
        self.cache.write_through_at(at, bytes)
    }

    /// Everything written so far is on the medium before anything written next.
    fn barrier(&mut self) -> Result<(), FsError> {
        if self.writer()?.unflushed {
            self.cache.dev_mut().flush()?;
            self.writer()?.unflushed = false;
        }
        Ok(())
    }

    /// Writes consecutive entry slots, the primary last. Slots in one sector change
    /// in one sector write, so its checksum never covers half an update.
    fn put_slots(&mut self, slots: &[u64], raw: &[[u8; 32]]) -> Result<(), FsError> {
        let sector = u64::from(self.cache.sector_size());
        // No entry set waits for another one.
        let unflushed = self.writer()?.unflushed;
        let mut end = slots.len();
        while end != 0 {
            let start = slots[..end]
                .iter()
                .rposition(|at| at / sector != slots[end - 1] / sector)
                .map_or(0, |other| other + 1);
            self.put(slots[start], raw[start..end].as_flattened())?;
            end = start;
        }
        self.writer()?.unflushed = unflushed;
        Ok(())
    }

    fn set_dirty(&mut self, dirty: bool) -> Result<(), FsError> {
        let mut flags = [0];
        self.cache.read_meta_at(VOLUME_FLAGS, &mut flags)?;
        flags[0] = flags[0] & !VOLUME_DIRTY | if dirty { VOLUME_DIRTY } else { 0 };
        self.cache.write_through_at(VOLUME_FLAGS, &flags)?;
        self.cache.dev_mut().flush()
    }

    /// Start of every mutation: cached read state may no longer hold afterwards.
    fn begin(&mut self) -> Result<(), FsError> {
        self.prepare()?;
        self.resume = None;
        self.allocations_verified = false;
        Ok(())
    }

    /// The clusters of a stream in logical order; the root runs to its end of chain.
    /// Links past the declared length, left by an interrupted append, are ignored.
    fn walk(&mut self, stream: Stream) -> Result<Vec<Run>, FsError> {
        let mut runs = Vec::new();
        if stream.length == 0 {
            return Ok(runs);
        }
        let count = stream.length.div_ceil(self.boot.cluster_bytes);
        if stream.contiguous {
            stream.check(&self.boot)?;
            runs.push(Run {
                first: stream.first,
                len: count as u32,
            });
            return Ok(runs);
        }
        let mut cluster = stream.first;
        self.boot.cluster_offset(cluster)?;
        let mut seen = 0u64;
        loop {
            push_run(
                &mut runs,
                Run {
                    first: cluster,
                    len: 1,
                },
            );
            seen += 1;
            // Only the root has no declared length. It is bounded like any directory.
            if seen > u64::from(self.boot.clusters)
                || (stream.length == u64::MAX && seen * self.boot.cluster_bytes > MAX_DIR_BYTES)
            {
                return Err(FsError::Corrupt);
            }
            if seen == count {
                break;
            }
            match self.boot.next(&mut self.cache, cluster)? {
                Some(next) => cluster = next,
                None if stream.length == u64::MAX => break,
                None => return Err(FsError::Corrupt),
            }
        }
        // A cycle shows up as a repeated cluster.
        let mut sorted = runs.clone();
        sorted.sort_unstable_by_key(|r| r.first);
        if sorted.windows(2).any(|w| w[0].overlaps(w[1])) {
            return Err(FsError::Corrupt);
        }
        Ok(runs)
    }

    /// `walk` for a stream that is about to change: every cluster must be allocated
    /// and belong to no system structure, or writing through it destroys data.
    fn chain(&mut self, stream: Stream) -> Result<Vec<Run>, FsError> {
        let runs = self.walk(stream)?;
        let root = Run {
            first: self.boot.root,
            len: 1,
        };
        let is_root = stream.first == self.boot.root;
        let writer = self.writer.as_mut().ok_or(FsError::ReadOnly)?;
        for &run in &runs {
            if !writer.map.all_used(&mut self.cache, run)?
                || writer.system.iter().any(|&s| s.overlaps(run))
                || (!is_root && root.overlaps(run))
            {
                return Err(FsError::Corrupt);
            }
        }
        Ok(runs)
    }

    fn file_chain(&mut self, ino: u64, stream: Stream) -> Result<Vec<Run>, FsError> {
        match self.writer()?.chain.take() {
            Some((cached, runs)) if cached == ino => Ok(runs),
            _ => self.chain(stream),
        }
    }

    fn mark(&mut self, mut run: Run, used: bool) -> Result<(), FsError> {
        while run.len != 0 {
            let writer = self.writer.as_mut().ok_or(FsError::ReadOnly)?;
            let (len, changed, at, bytes) = writer.map.set(&mut self.cache, run, used)?;
            let bytes = bytes.to_vec();
            if let Err(e) = self.put(at, &bytes) {
                self.writer()?.map.forget();
                self.free = None;
                return Err(e);
            }
            self.free = self.free.map(|free| if used { free - changed } else { free + changed });
            run.first += len;
            run.len -= len;
        }
        Ok(())
    }

    /// Marks `count` clusters allocated, preferably continuing at `hint`.
    fn allocate(&mut self, mut count: u32, hint: Option<u32>) -> Result<Vec<Run>, FsError> {
        if count > self.free_clusters()? {
            return Err(FsError::NoSpace);
        }
        let mut runs = Vec::new();
        if let Some(at) = hint {
            let map = &mut self.writer.as_mut().ok_or(FsError::ReadOnly)?.map;
            if let Some(run) = map.run_at(&mut self.cache, at, count)? {
                self.mark(run, true)?;
                count -= run.len;
                runs.push(run);
            }
        }
        if count != 0 {
            let map = &mut self.writer.as_mut().ok_or(FsError::ReadOnly)?.map;
            for run in map.plan(&mut self.cache, count)? {
                self.mark(run, true)?;
                push_run(&mut runs, run);
            }
        }
        Ok(runs)
    }

    /// Writes the FAT entries of `run` a bounded piece at a time.
    fn put_links(&mut self, run: Run, link: impl Fn(u32) -> u32) -> Result<(), FsError> {
        const ENTRIES: u32 = 16 << 10;
        let mut first = run.first;
        while first < run.end() {
            let end = run.end().min(first.saturating_add(ENTRIES));
            let links: Vec<u8> = (first..end).flat_map(|c| link(c).to_le_bytes()).collect();
            self.put(self.boot.fat + u64::from(first) * 4, &links)?;
            first = end;
        }
        Ok(())
    }

    /// Writes FAT links chaining `runs` in order, ending with end-of-chain.
    fn link_fat(&mut self, runs: &[Run]) -> Result<(), FsError> {
        for (i, &run) in runs.iter().enumerate() {
            let next = runs.get(i + 1).map_or(u32::MAX, |r| r.first);
            self.put_links(run, |c| if c + 1 == run.end() { next } else { c + 1 })?;
        }
        Ok(())
    }

    /// Appends freshly allocated `added` clusters to a stream. A stream keeps
    /// NoFatChain only while it stays one run.
    fn extend(
        &mut self,
        stream: &mut Stream,
        chain: &mut Vec<Run>,
        added: &[Run],
    ) -> Result<(), FsError> {
        let Some(&first_added) = added.first() else {
            return Ok(());
        };
        let tail = chain.last().map(|r| Run {
            first: r.end() - 1,
            len: 1,
        });
        for &run in added {
            push_run(chain, run);
        }
        match tail {
            None => {
                stream.first = first_added.first;
                stream.contiguous = chain.len() == 1;
                if !stream.contiguous {
                    self.link_fat(chain)?;
                }
            }
            Some(_) if stream.contiguous => {
                if chain.len() > 1 {
                    stream.contiguous = false;
                    self.link_fat(chain)?;
                }
            }
            Some(tail) => {
                let mut links = vec![tail];
                links.extend_from_slice(added);
                self.link_fat(&links)?;
            }
        }
        Ok(())
    }

    fn release(&mut self, runs: &[Run], chained: bool) -> Result<(), FsError> {
        for &run in runs {
            if chained {
                self.put_links(run, |_| 0)?;
            }
            self.mark(run, false)?;
        }
        Ok(())
    }

    /// Frees everything a stream owns and forgets it as a directory.
    fn release_stream(&mut self, stream: Stream) -> Result<(), FsError> {
        let runs = self.chain(stream)?;
        for run in &runs {
            for cluster in run.first..run.end() {
                self.owners.remove(&cluster);
            }
        }
        self.release(&runs, !stream.contiguous)
    }

    /// Writes `data`, or `len` zero bytes, at a logical offset of an allocated chain.
    fn put_chain(
        &mut self,
        chain: &[Run],
        mut offset: u64,
        data: Option<&[u8]>,
        len: u64,
    ) -> Result<(), FsError> {
        let zeros = if data.is_none() && len != 0 {
            vec![0; len.min(64 * 1024) as usize]
        } else {
            Vec::new()
        };
        let mut done = 0;
        for run in chain {
            let bytes = u64::from(run.len) * self.boot.cluster_bytes;
            if offset >= bytes {
                offset -= bytes;
                continue;
            }
            let mut at = self.boot.cluster_offset(run.first)? + offset;
            let mut room = bytes - offset;
            offset = 0;
            while room != 0 && done < len {
                let n = room.min(len - done);
                let n = match data {
                    Some(data) => {
                        self.put(at, &data[done as usize..(done + n) as usize])?;
                        n
                    }
                    None => {
                        let n = n.min(zeros.len() as u64);
                        self.put(at, &zeros[..n as usize])?;
                        n
                    }
                };
                at += n;
                room -= n;
                done += n;
            }
        }
        if done == len {
            Ok(())
        } else {
            Err(FsError::Corrupt)
        }
    }

    /// Stores a changed entry set, or the in-memory node of an unlinked file, and
    /// brings open handles up to date. `times` are (field, Unix ns).
    fn commit(&mut self, ino: u64, mut meta: Meta, times: &[(Time, i64)]) -> Result<(), FsError> {
        let stream = meta.stream;
        meta.stat.size = stream.length;
        meta.stat.blocks_512 = stream.length.div_ceil(self.boot.cluster_bytes)
            * (self.boot.cluster_bytes / 512);
        for &(time, ns) in times {
            let secs = ns.div_euclid(1_000_000_000);
            match time {
                Time::Create => meta.stat.ctime_sec = secs,
                Time::Modify => meta.stat.mtime_sec = secs,
                Time::Access => meta.stat.atime_sec = secs,
            }
        }
        if let Some(orphan) = self.orphans.get_mut(&ino) {
            *orphan = meta;
        } else {
            let at = self.address(ino)?;
            let (slots, mut raw) = self.read_set(at)?;
            raw[0][4..6].copy_from_slice(&meta.attributes.to_le_bytes());
            for &(time, ns) in times {
                dir::put_timestamp(&mut raw[0], time, ns);
            }
            let named = raw[1];
            raw[1][1] = 1 | if stream.contiguous { 2 } else { 0 };
            raw[1][8..16].copy_from_slice(&stream.valid.to_le_bytes());
            raw[1][20..24].copy_from_slice(&stream.first.to_le_bytes());
            raw[1][24..32].copy_from_slice(&stream.length.to_le_bytes());
            let sum = dir::set_checksum(&raw[0], &raw[1..]);
            raw[0][2..4].copy_from_slice(&sum.to_le_bytes());
            if raw[1] != named {
                self.barrier()?;
            }
            self.put_slots(&slots[..2], &raw[..2])?;
        }
        if meta.stat.kind == FileKind::Dir {
            self.dirs.insert(ino, stream);
        }
        for (_, cursor) in self.handles.iter_mut().flatten().filter(|h| h.0 == ino) {
            cursor.update(stream);
        }
        Ok(())
    }

    /// Modification time and archive bit of a file whose contents changed.
    fn commit_data(&mut self, ino: u64, mut meta: Meta) -> Result<(), FsError> {
        meta.attributes |= ATTR_ARCHIVE;
        match self.now_ns {
            Some(now) => self.commit(ino, meta, &[(Time::Modify, now)]),
            None => self.commit(ino, meta, &[]),
        }
    }

    fn writable_file(&mut self, ino: u64) -> Result<Meta, FsError> {
        let meta = self.meta(ino)?;
        if meta.stat.kind == FileKind::Dir {
            return Err(FsError::IsADir);
        }
        Ok(meta)
    }

    fn clusters_for(&self, length: u64) -> Result<u32, FsError> {
        let count = length.div_ceil(self.boot.cluster_bytes);
        if count > u64::from(self.boot.clusters) {
            return Err(FsError::NoSpace);
        }
        Ok(count as u32)
    }

    /// Makes `[.., length)` allocated and zero from the old valid length up to
    /// `zero_to`, updating `meta` but not the entry set.
    fn grow(
        &mut self,
        meta: &mut Meta,
        chain: &mut Vec<Run>,
        length: u64,
        zero_to: u64,
    ) -> Result<(), FsError> {
        let need = self.clusters_for(length)?;
        let have = cluster_total(chain);
        if need > have {
            let hint = chain.last().map(|r| r.end());
            let added = self.allocate(need - have, hint)?;
            self.extend(&mut meta.stream, chain, &added)?;
        }
        meta.stream.length = length;
        let valid = meta.stream.valid;
        if zero_to > valid {
            self.put_chain(chain, valid, None, zero_to - valid)?;
            meta.stream.valid = zero_to;
        }
        Ok(())
    }

    /// Finds `count` consecutive free slots in a directory, growing it if needed.
    fn free_slots(&mut self, dir: u64, count: usize) -> Result<Vec<u64>, FsError> {
        let mut meta = self.meta(dir)?;
        if meta.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        let mut chain = self.chain(meta.stream)?;
        let mut free = Vec::with_capacity(count);
        let mut ended = false;
        let per_cluster = self.boot.cluster_bytes / 32;
        for &run in &chain {
            let first = self.boot.cluster_offset(run.first)?;
            for i in 0..u64::from(run.len) * per_cluster {
                let at = first + i * 32;
                let mut kind = [0];
                self.cache.read_meta_at(at, &mut kind)?;
                ended |= kind[0] == 0;
                if ended || kind[0] < 0x80 {
                    free.push(at);
                    if free.len() == count {
                        return Ok(free);
                    }
                } else {
                    free.clear();
                }
            }
        }
        let missing = (count - free.len()) as u64;
        let add = self.clusters_for(missing * 32)?;
        let length = u64::from(cluster_total(&chain) + add) * self.boot.cluster_bytes;
        if length > MAX_DIR_BYTES {
            return Err(FsError::NoSpace);
        }
        let hint = chain.last().map(|r| r.end());
        let added = self.allocate(add, hint)?;
        // Zero before the chain or length makes the clusters part of the directory.
        self.put_chain(
            &added,
            0,
            None,
            u64::from(add) * self.boot.cluster_bytes,
        )?;
        self.extend(&mut meta.stream, &mut chain, &added)?;
        if dir == ROOT_INO {
            self.dirs.insert(dir, meta.stream);
        } else {
            meta.stream.length = length;
            meta.stream.valid = length;
            self.commit(dir, meta, &[])?;
        }
        for run in added {
            let first = self.boot.cluster_offset(run.first)?;
            let slots = u64::from(run.len) * per_cluster;
            free.extend((0..slots).take(count - free.len()).map(|i| first + i * 32));
        }
        Ok(free)
    }

    /// Writes `raw` (primary first) with a fresh name hash and checksum into `slots`.
    fn put_set(
        &mut self,
        dir: u64,
        slots: &[u64],
        raw: &mut [[u8; 32]],
    ) -> Result<(), FsError> {
        let (primary, rest) = raw.split_first_mut().ok_or(FsError::InvalidArg)?;
        let sum = dir::set_checksum(primary, rest);
        primary[2..4].copy_from_slice(&sum.to_le_bytes());
        self.barrier()?;
        self.put_slots(slots, raw)?;
        let dir = self.meta(dir)?;
        self.note(&dir, slots[0]);
        Ok(())
    }

    /// The entry set for `name` taking all other fields from `raw`.
    fn renamed(&self, raw: &[[u8; 32]], name: &str, units: &[u16]) -> Vec<[u8; 32]> {
        let mut set = vec![[0; 32]; 2 + units.len().div_ceil(15)];
        set[0] = raw[0];
        set[0][1] = (set.len() - 1) as u8;
        set[1] = raw[1];
        set[1][3] = units.len() as u8;
        set[1][4..6].copy_from_slice(&self.upcase.hash(name).to_le_bytes());
        for (slot, part) in set[2..].iter_mut().zip(units.chunks(15)) {
            slot[0] = 0xc1;
            for (bytes, unit) in slot[2..].chunks_exact_mut(2).zip(part) {
                bytes.copy_from_slice(&unit.to_le_bytes());
            }
        }
        set
    }

    /// Marks slots deleted by clearing the in-use bit, primary first.
    fn delete_slots(&mut self, slots: &[u64]) -> Result<(), FsError> {
        for &at in slots {
            let mut kind = [0];
            self.cache.read_meta_at(at, &mut kind)?;
            self.put(at, &[kind[0] & 0x7f])?;
        }
        Ok(())
    }

    fn assign(&mut self, ino: u64, at: u64) {
        if ino != at {
            self.moved.insert(ino, at);
            self.alias.insert(at, ino);
        }
    }

    fn unassign(&mut self, ino: u64, at: u64) {
        self.moved.remove(&ino);
        self.alias.remove(&at);
    }

    /// The inode number of a new set at `at`, avoiding numbers still in use.
    fn new_ino(&mut self, at: u64) -> Result<u64, FsError> {
        if !self.moved.contains_key(&at) && !self.orphans.contains_key(&at) {
            return Ok(at);
        }
        let writer = self.writer()?;
        writer.synthetic += 1;
        let ino = writer.synthetic;
        self.assign(ino, at);
        Ok(ino)
    }

    fn insert(
        &mut self,
        dir: u64,
        name: &str,
        attributes: u16,
        stream: Stream,
    ) -> Result<u64, FsError> {
        let units = name_units(name)?;
        let mut raw = [[0; 32]; 2];
        raw[0][0] = 0x85;
        raw[0][4..6].copy_from_slice(&attributes.to_le_bytes());
        for time in [Time::Create, Time::Modify, Time::Access] {
            dir::put_timestamp(&mut raw[0], time, self.now_ns.unwrap_or(0));
        }
        raw[1][0] = 0xc0;
        raw[1][1] = 1 | if stream.contiguous { 2 } else { 0 };
        raw[1][8..16].copy_from_slice(&stream.valid.to_le_bytes());
        raw[1][20..24].copy_from_slice(&stream.first.to_le_bytes());
        raw[1][24..32].copy_from_slice(&stream.length.to_le_bytes());
        let mut set = self.renamed(&raw, name, &units);
        let slots = self.free_slots(dir, set.len())?;
        self.put_set(dir, &slots, &mut set)?;
        self.new_ino(slots[0])
    }

    /// Checks that a new entry may be created, before anything is allocated.
    fn vacant(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        name_units(name)?;
        match self.find(dir, name)? {
            Some(_) => Err(FsError::Exists),
            None => Ok(()),
        }
    }

    fn existing(&mut self, dir: u64, name: &str) -> Result<(u64, Entry), FsError> {
        if name == "." || name == ".." {
            return Err(FsError::InvalidArg);
        }
        self.find(dir, name)?.ok_or(FsError::NotFound)
    }

    fn require_empty(&mut self, meta: &Meta) -> Result<(), FsError> {
        let runs = self.chain(meta.stream)?;
        for run in runs {
            let first = self.boot.cluster_offset(run.first)?;
            for i in 0..u64::from(run.len) * (self.boot.cluster_bytes / 32) {
                let mut kind = [0];
                self.cache.read_meta_at(first + i * 32, &mut kind)?;
                match kind[0] {
                    0 => return Ok(()),
                    // Any entry in use, even one this driver cannot parse.
                    0x80.. => return Err(FsError::NotEmpty),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Disposes of the contents of an entry whose set is already gone.
    fn discard(&mut self, meta: Meta) -> Result<(), FsError> {
        let ino = meta.stat.ino;
        self.writer()?.chain = None;
        if meta.stat.kind == FileKind::Dir {
            self.dirs.remove(&ino);
            self.release_stream(meta.stream)
        } else if self.handles.iter().flatten().any(|h| h.0 == ino) {
            self.orphans.insert(ino, meta);
            Ok(())
        } else {
            self.release_stream(meta.stream)
        }
    }

    /// Frees an unlinked file once its last handle is closed.
    fn reclaim(&mut self, ino: u64) -> Result<(), FsError> {
        if self.handles.iter().flatten().any(|h| h.0 == ino) {
            return Ok(());
        }
        let Some(&meta) = self.orphans.get(&ino) else {
            return Ok(());
        };
        self.begin()?;
        self.writer()?.chain = None;
        self.release_stream(meta.stream)?;
        self.orphans.remove(&ino);
        Ok(())
    }

    /// Refuses to move directory `moving` into itself or a descendant.
    fn require_outside(&mut self, mut dir: u64, moving: u64) -> Result<(), FsError> {
        for _ in 0..=MAX_PATH_DEPTH * 2 {
            if dir == moving {
                return Err(FsError::InvalidArg);
            }
            if dir == ROOT_INO {
                return Ok(());
            }
            let at = self.address(dir)?;
            dir = self.owner(at)?;
        }
        Err(FsError::NameTooLong)
    }

    fn exchange(&mut self, from: u64, a: (u64, Entry), to: u64, b: (u64, Entry)) -> Result<(), FsError> {
        let ((a_at, a), (b_at, b)) = (a, b);
        let (a_ino, b_ino) = (a.meta.stat.ino, b.meta.stat.ino);
        if a.meta.stat.kind == FileKind::Dir {
            self.require_outside(to, a_ino)?;
        }
        if b.meta.stat.kind == FileKind::Dir {
            self.require_outside(from, b_ino)?;
        }
        // Names stay where they are; everything else changes places.
        let (a_slots, a_raw) = self.read_set(a_at)?;
        let (b_slots, b_raw) = self.read_set(b_at)?;
        let units: Vec<u16> = a.name.encode_utf16().collect();
        let mut to_a = self.renamed(&b_raw, &a.name, &units);
        let units: Vec<u16> = b.name.encode_utf16().collect();
        let mut to_b = self.renamed(&a_raw, &b.name, &units);
        self.put_set(from, &a_slots, &mut to_a)?;
        self.put_set(to, &b_slots, &mut to_b)?;
        self.unassign(a_ino, a_at);
        self.unassign(b_ino, b_at);
        self.assign(a_ino, b_at);
        self.assign(b_ino, a_at);
        Ok(())
    }

    fn check_ino(&mut self, ino: u64) -> Result<(), FsError> {
        self.meta(ino).map(|_| ())
    }
}

impl<B: BlockWriter> ReadWriteFs<B> for ExFatFs<B> {
    fn create(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError> {
        self.begin()?;
        self.vacant(dir, name)?;
        let mut attributes = ATTR_ARCHIVE;
        if mode & 0o222 == 0 {
            attributes |= ATTR_READ_ONLY;
        }
        let empty = Stream {
            first: 0,
            contiguous: false,
            length: 0,
            valid: 0,
        };
        self.insert(dir, name, attributes, empty)
    }

    fn mkdir(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError> {
        self.begin()?;
        self.vacant(dir, name)?;
        let mut attributes = ATTR_DIRECTORY;
        if mode & 0o222 == 0 {
            attributes |= ATTR_READ_ONLY;
        }
        let runs = self.allocate(1, None)?;
        let bytes = self.boot.cluster_bytes;
        let stream = Stream {
            first: runs[0].first,
            contiguous: true,
            length: bytes,
            valid: bytes,
        };
        let result = self
            .put_chain(&runs, 0, None, bytes)
            .and_then(|()| self.insert(dir, name, attributes, stream));
        if result.is_err() {
            self.release(&runs, false)?;
        }
        result
    }

    fn write_at(&mut self, ino: u64, offset: u64, src: &[u8]) -> Result<usize, FsError> {
        self.begin()?;
        let mut meta = self.writable_file(ino)?;
        if src.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(src.len() as u64)
            .ok_or(FsError::TooLarge)?;
        let mut chain = self.file_chain(ino, meta.stream)?;
        let length = end.max(meta.stream.length);
        self.grow(&mut meta, &mut chain, length, offset)?;
        self.put_chain(&chain, offset, Some(src), src.len() as u64)?;
        meta.stream.valid = meta.stream.valid.max(end);
        self.commit_data(ino, meta)?;
        self.writer()?.chain = Some((ino, chain));
        Ok(src.len())
    }

    fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        self.begin()?;
        let mut meta = self.writable_file(ino)?;
        if size == meta.stream.length {
            return Ok(());
        }
        let old = meta.stream;
        let mut chain = self.file_chain(ino, old)?;
        if size > old.length {
            self.grow(&mut meta, &mut chain, size, size)?;
            self.commit_data(ino, meta)?;
        } else {
            let mut keep = self.clusters_for(size)?;
            meta.stream.length = size;
            meta.stream.valid = old.valid.min(size);
            if keep == 0 {
                meta.stream.first = 0;
                meta.stream.contiguous = false;
            }
            let mut kept = Vec::new();
            let mut freed = Vec::new();
            for run in chain {
                let n = run.len.min(keep);
                keep -= n;
                if n != 0 {
                    kept.push(Run { len: n, ..run });
                }
                if n != run.len {
                    freed.push(Run {
                        first: run.first + n,
                        len: run.len - n,
                    });
                }
            }
            // Drop the reference first, then the clusters.
            self.commit_data(ino, meta)?;
            if let Some(last) = kept.last().filter(|_| !old.contiguous) {
                self.link_fat(&[Run {
                    first: last.end() - 1,
                    len: 1,
                }])?;
            }
            self.release(&freed, !old.contiguous)?;
            chain = kept;
        }
        self.writer()?.chain = Some((ino, chain));
        Ok(())
    }

    fn unlink(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        self.begin()?;
        let (at, entry) = self.existing(dir, name)?;
        if entry.meta.stat.kind == FileKind::Dir {
            return Err(FsError::IsADir);
        }
        let (slots, _) = self.read_set(at)?;
        self.delete_slots(&slots)?;
        self.unassign(entry.meta.stat.ino, at);
        self.discard(entry.meta)
    }

    fn rmdir(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        self.begin()?;
        let (at, entry) = self.existing(dir, name)?;
        if entry.meta.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        self.require_empty(&entry.meta)?;
        let (slots, _) = self.read_set(at)?;
        self.delete_slots(&slots)?;
        self.unassign(entry.meta.stat.ino, at);
        self.discard(entry.meta)
    }

    fn rename(
        &mut self,
        from: u64,
        name: &str,
        to: u64,
        new: &str,
        mode: Rename,
    ) -> Result<(), FsError> {
        self.begin()?;
        let units = name_units(new)?;
        let (at, source) = self.existing(from, name)?;
        let ino = source.meta.stat.ino;
        let target = self.find(to, new)?;
        let same = target.as_ref().is_some_and(|t| t.0 == at);
        if same {
            if source.name == new {
                return match mode {
                    Rename::NoReplace => Err(FsError::Exists),
                    _ => Ok(()),
                };
            }
            if mode == Rename::Exchange {
                return Ok(());
            }
        }
        let target = target.filter(|_| !same);
        if mode == Rename::Exchange {
            let target = target.ok_or(FsError::NotFound)?;
            return self.exchange(from, (at, source), to, target);
        }
        let is_dir = source.meta.stat.kind == FileKind::Dir;
        if is_dir {
            self.require_outside(to, ino)?;
        }
        let (slots, raw) = self.read_set(at)?;
        let mut set = self.renamed(&raw, new, &units);
        if let Some((target_at, target)) = target {
            if mode == Rename::NoReplace {
                return Err(FsError::Exists);
            }
            match (is_dir, target.meta.stat.kind == FileKind::Dir) {
                (true, false) => return Err(FsError::NotADir),
                (false, true) => return Err(FsError::IsADir),
                (true, true) => self.require_empty(&target.meta)?,
                _ => {}
            }
            // Equal names up to case have equal set sizes, so the target's slots
            // are reused and replacing never needs space.
            let (target_slots, _) = self.read_set(target_at)?;
            if target_slots.len() != set.len() {
                return Err(FsError::Corrupt);
            }
            self.put_set(to, &target_slots, &mut set)?;
            self.delete_slots(&slots)?;
            self.unassign(ino, at);
            self.unassign(target.meta.stat.ino, target_at);
            self.assign(ino, target_at);
            return self.discard(target.meta);
        }
        let new_at = if from == to && set.len() <= slots.len() {
            self.put_set(to, &slots[..set.len()], &mut set)?;
            self.delete_slots(&slots[set.len()..])?;
            at
        } else {
            let free = self.free_slots(to, set.len())?;
            self.put_set(to, &free, &mut set)?;
            self.delete_slots(&slots)?;
            free[0]
        };
        self.unassign(ino, at);
        self.assign(ino, new_at);
        Ok(())
    }

    fn link(&mut self, _: u64, _: u64, _: &str) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }

    fn symlink(&mut self, _: u64, _: &str, _: &str) -> Result<u64, FsError> {
        Err(FsError::Unsupported)
    }

    fn chmod(&mut self, ino: u64, mode: u32) -> Result<(), FsError> {
        self.begin()?;
        if ino == ROOT_INO {
            return Err(FsError::Unsupported);
        }
        let mut meta = self.meta(ino)?;
        meta.attributes &= !ATTR_READ_ONLY;
        if mode & 0o222 == 0 {
            meta.attributes |= ATTR_READ_ONLY;
        }
        self.commit(ino, meta, &[])
    }

    fn utimens(&mut self, ino: u64, atime_ns: i64, mtime_ns: i64) -> Result<(), FsError> {
        self.begin()?;
        if ino == ROOT_INO {
            return Err(FsError::Unsupported);
        }
        let meta = self.meta(ino)?;
        self.commit(
            ino,
            meta,
            &[(Time::Access, atime_ns), (Time::Modify, mtime_ns)],
        )
    }

    fn getxattr(&mut self, ino: u64, _: &str) -> Result<Vec<u8>, FsError> {
        self.check_ino(ino)?;
        Err(FsError::NoData)
    }

    fn setxattr(&mut self, ino: u64, _: &str, _: &[u8]) -> Result<(), FsError> {
        self.check_ino(ino)?;
        Err(FsError::Unsupported)
    }

    fn removexattr(&mut self, ino: u64, _: &str) -> Result<(), FsError> {
        self.check_ino(ino)?;
        Err(FsError::NoData)
    }

    fn listxattr(&mut self, ino: u64) -> Result<Vec<String>, FsError> {
        self.check_ino(ino)?;
        Ok(Vec::new())
    }

    fn try_close_file(&mut self, handle: u64) -> Result<(), FsError> {
        let closed = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
            .and_then(Option::take);
        match closed {
            Some((ino, _)) if self.writer.is_some() => self.reclaim(ino),
            Some(_) => Ok(()),
            None => Err(FsError::InvalidArg),
        }
    }

    fn sync(&mut self) -> Result<(), FsError> {
        let orphans: Vec<u64> = self.orphans.keys().copied().collect();
        for ino in orphans {
            self.reclaim(ino)?;
        }
        self.cache.dev_mut().flush()?;
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        // An open unlinked file still owns clusters no entry names.
        if !writer.dirty || !self.orphans.is_empty() {
            return Ok(());
        }
        let was_dirty = writer.was_dirty;
        let used = u64::from(self.boot.clusters - self.free_clusters()?);
        let percent = (used * 100 / u64::from(self.boot.clusters)) as u8;
        self.cache.write_through_at(PERCENT_IN_USE, &[percent])?;
        if was_dirty {
            // It was not ours to clear: the volume still needs checking.
            self.cache.dev_mut().flush()?;
        } else {
            self.set_dirty(false)?;
        }
        self.writer()?.dirty = false;
        Ok(())
    }
}
