use crate::{
    boot::{Boot, Cursor, Stream},
    dir::{self, Entry, Meta, Walker, ATTR_READ_ONLY, MAX_SECONDARIES, ROOT_INO},
    upcase::Upcase,
    write::Writer,
};
use alloc::{collections::BTreeMap, string::String, vec, vec::Vec};
use fs_common::{
    binary::{decode_utf16le, is_valid_entry_name, read_u32_le, read_u64_le},
    cache::BlockCache,
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs,
    MAX_NAME_BYTES, MAX_OPEN_HANDLES, MAX_PATH_DEPTH,
};

// exFAT section 9.5, including the root's implicit FAT length.
pub(crate) const MAX_DIR_BYTES: u64 = 256 << 20;

/// A file handle's inode and read position.
pub(crate) type Handle = (u64, Cursor);

pub struct ExFatFs<B: BlockReader> {
    pub(crate) cache: BlockCache<B>,
    pub(crate) boot: Boot,
    pub(crate) upcase: Upcase,
    label: String,
    pub(crate) bitmap: Stream,
    pub(crate) table: Stream,
    pub(crate) allocations_verified: bool,
    free: Option<u32>,
    /// Owning directory of each directory cluster that holds a seen entry set.
    pub(crate) owners: BTreeMap<u32, u64>,
    /// Current streams of those directories.
    pub(crate) dirs: BTreeMap<u64, Stream>,
    /// An inode number is its entry set's first byte address until a rename
    /// moves the set; `moved` (inode to address) and `alias` (the reverse) keep it.
    pub(crate) moved: BTreeMap<u64, u64>,
    pub(crate) alias: BTreeMap<u64, u64>,
    /// Unlinked files that still have open handles.
    pub(crate) orphans: BTreeMap<u64, Meta>,
    pub(crate) handles: Vec<Option<Handle>>,
    pub(crate) resume: Option<Walker>,
    /// Present once the volume has been prepared for writing.
    pub(crate) writer: Option<Writer<Self>>,
    pub(crate) now_ns: Option<i64>,
}

impl<B: BlockReader> ExFatFs<B> {
    /// Partition-relative byte runs in logical file order, excluding cluster slack.
    /// Raw I/O must never expose an uninitialized tail. Keep exclusive ownership
    /// of the volume while using these mappings (including the cached metadata).
    pub fn file_extents(&mut self, path: &str) -> Result<Vec<(u64, u64)>, FsError> {
        let stat = fs_common::path::resolve_path(self, path, true)?;
        if stat.kind == FileKind::Dir {
            return Err(FsError::IsADir);
        }
        let stream = self.meta(stat.ino)?.stream;
        if stream.valid != stream.length {
            return Err(FsError::Unsupported);
        }
        if !self.allocations_verified {
            self.verify_allocations()?;
            self.allocations_verified = true;
        }
        self.runs(stream)
    }

    /// Gives the block device back. `sync` first: open unlinked files are not freed.
    pub fn into_device(self) -> B {
        self.cache.into_inner()
    }

    pub(crate) fn runs(&mut self, stream: Stream) -> Result<Vec<(u64, u64)>, FsError> {
        if stream.length == 0 {
            return Ok(Vec::new());
        }
        if stream.contiguous {
            stream.check(&self.boot)?;
            return Ok(vec![(self.boot.cluster_offset(stream.first)?, stream.length)]);
        }
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let mut cursor = Cursor::new(stream);
        let mut pos = 0;
        let cluster = self.boot.cluster_bytes;
        // Only the root directory has no declared length. Walk through EOC,
        // including the last link, to reject short, overlong and cyclic chains.
        while let Some(at) = cursor.address(&mut self.cache, &self.boot, pos, self.boot.clusters)? {
            if pos >= stream.length || (stream.length == u64::MAX && pos >= MAX_DIR_BYTES) {
                return Err(FsError::Corrupt);
            }
            let bytes = cluster.min(stream.length - pos);
            if let Some((_, len)) = runs.last_mut().filter(|(off, len)| *off + *len == at) {
                *len += bytes;
            } else {
                runs.push((at, bytes));
            }
            pos += cluster;
        }
        if pos < stream.length && stream.length != u64::MAX {
            return Err(FsError::Corrupt);
        }
        Ok(runs)
    }

    // The bitmap alone cannot prove ownership. Before exposing writable runs,
    // check every allocation, including directories and the system FAT chains.
    // This is paid once per read-only mount. NoFatChain files use one range each.
    fn verify_allocations(&mut self) -> Result<(), FsError> {
        let mut claimed = BTreeMap::new();
        let mut claim = |fs: &mut Self, stream: Stream| -> Result<(), FsError> {
            for (off, bytes) in fs.runs(stream)? {
                let first = (off - fs.boot.heap) / fs.boot.cluster_bytes;
                let end = first + bytes.div_ceil(fs.boot.cluster_bytes);
                if claimed.range(..end).next_back().is_some_and(|(_, &limit)| limit > first) {
                    return Err(FsError::Corrupt);
                }
                claimed.insert(first, end);
            }
            Ok(())
        };
        let root = Meta::root(&self.boot);
        claim(self, root.stream)?;
        let mut stack = vec![Walker::new(root, 0)?];
        while let Some(dir) = stack.last_mut() {
            let Some((ino, p)) = dir.slot(&mut self.cache, &self.boot)? else {
                stack.pop();
                continue;
            };
            match p[0] {
                0x00..=0x7f => continue,
                0x81 | 0x82 if dir.dir.stat.ino == ROOT_INO => {
                    let stream = dir::system_stream(&p)?;
                    stream.check(&self.boot)?;
                    claim(self, stream)?;
                }
                0x83 if dir.dir.stat.ino == ROOT_INO => {}
                0xa0 if dir.dir.stat.ino == ROOT_INO && p[1] == 0 && p[4] & 1 == 0 => {}
                0x85 => {
                    // Walker::entry skips malformed sets for best-effort reads.
                    // A skipped stream could hide a cross-link, so fail closed.
                    let mut slots = [[0; 32]; MAX_SECONDARIES];
                    let count = usize::from(p[1]);
                    let rest = slots.get_mut(..count).ok_or(FsError::Unsupported)?;
                    for slot in &mut *rest {
                        *slot = dir.slot(&mut self.cache, &self.boot)?.ok_or(FsError::Corrupt)?.1;
                    }
                    let entry = dir::parse(&self.boot, ino, &p, rest)?.ok_or(FsError::Corrupt)?;
                    let m = entry.meta;
                    if read_u64_le(&rest[0], 8)? > m.stream.length
                        || (m.stat.kind == FileKind::Dir && m.stream.length > MAX_DIR_BYTES)
                        || entry.hash != self.upcase.hash(&entry.name)
                    {
                        return Err(FsError::Corrupt);
                    }
                    claim(self, m.stream)?;
                    if m.stat.kind == FileKind::Dir {
                        if stack.len() >= MAX_PATH_DEPTH {
                            return Err(FsError::NameTooLong);
                        }
                        stack.push(Walker::new(m, 0)?);
                    }
                }
                _ => return Err(FsError::Unsupported),
            }
        }
        // Process ranges in disk order so even a fragmented bitmap is read forward.
        let mut cursor = Cursor::new(self.bitmap);
        let mut buf = [0; 4096];
        for (mut bit, end) in claimed {
            while bit < end {
                let start = bit / 8;
                let n = (end.div_ceil(8) - start).min(buf.len() as u64) as usize;
                if cursor.read(&mut self.cache, &self.boot, start, &mut buf[..n], true)? != n {
                    return Err(FsError::Corrupt);
                }
                let next = end.min((start + n as u64) * 8);
                buf[0] |= ((1u16 << (bit % 8)) - 1) as u8;
                if next % 8 != 0 {
                    buf[n - 1] |= 0xff << (next % 8);
                }
                if buf[..n].iter().any(|&b| b != 0xff) {
                    return Err(FsError::Corrupt);
                }
                bit = next;
            }
        }
        Ok(())
    }

    /// Records which directory holds the entry set at `at`.
    pub(crate) fn note(&mut self, dir: &Meta, at: u64) {
        self.owners.insert(self.boot.cluster_at(at), dir.stat.ino);
        self.dirs.insert(dir.stat.ino, dir.stream);
    }

    pub(crate) fn address(&self, ino: u64) -> Result<u64, FsError> {
        match self.moved.get(&ino) {
            Some(&at) => Ok(at),
            None if self.alias.contains_key(&ino) => Err(FsError::NotFound),
            None => Ok(ino),
        }
    }

    pub(crate) fn ino_at(&self, at: u64) -> u64 {
        self.alias.get(&at).copied().unwrap_or(at)
    }

    /// The directory holding the entry set that starts at `at`.
    pub(crate) fn owner(&mut self, at: u64) -> Result<u64, FsError> {
        let cluster = self.boot.cluster_at(at);
        if !self.owners.contains_key(&cluster) {
            self.find_in_tree(at)?;
        }
        self.owners.get(&cluster).copied().ok_or(FsError::NotFound)
    }

    /// The slot addresses and contents of the file entry set starting at `at`.
    pub(crate) fn read_set(&mut self, at: u64) -> Result<(Vec<u64>, Vec<[u8; 32]>), FsError> {
        let rel = at.checked_sub(self.boot.heap).ok_or(FsError::NotFound)?;
        if rel % 32 != 0 || rel / self.boot.cluster_bytes >= u64::from(self.boot.clusters) {
            return Err(FsError::NotFound);
        }
        let mut primary = [0; 32];
        self.cache.read_meta_at(at, &mut primary)?;
        let count = usize::from(primary[1]);
        if primary[0] != 0x85 || !(2..=MAX_SECONDARIES).contains(&count) {
            return Err(FsError::NotFound);
        }
        // Only the owning directory knows whether the slot after a cluster
        // boundary follows the FAT chain or the contiguous extent.
        let contiguous = if rel % self.boot.cluster_bytes + (1 + count as u64) * 32
            > self.boot.cluster_bytes
        {
            let dir = self.owner(at)?;
            self.dirs.get(&dir).ok_or(FsError::NotFound)?.contiguous
        } else {
            false
        };
        let mut slots = vec![at];
        let mut raw = vec![primary];
        let mut at = at;
        for _ in 0..count {
            if (at + 32 - self.boot.heap) % self.boot.cluster_bytes != 0 {
                at += 32;
            } else {
                let cluster = self.boot.cluster_at(at);
                let next = if contiguous {
                    cluster.checked_add(1).ok_or(FsError::Corrupt)?
                } else {
                    self.boot
                        .next(&mut self.cache, cluster)?
                        .ok_or(FsError::Corrupt)?
                };
                at = self.boot.cluster_offset(next)?;
            }
            let mut slot = [0; 32];
            self.cache.read_meta_at(at, &mut slot)?;
            slots.push(at);
            raw.push(slot);
        }
        Ok((slots, raw))
    }

    pub(crate) fn meta(&mut self, ino: u64) -> Result<Meta, FsError> {
        if ino == ROOT_INO {
            return Ok(Meta::root(&self.boot));
        }
        if let Some(&meta) = self.orphans.get(&ino) {
            return Ok(meta);
        }
        let at = self.address(ino)?;
        let (_, raw) = self.read_set(at)?;
        Ok(dir::parse(&self.boot, ino, &raw[0], &raw[1..])?
            .ok_or(FsError::NotFound)?
            .meta)
    }

    /// Stat as published: writable volumes expose the read-only attribute as mode bits.
    pub(crate) fn publish(&self, meta: &Meta) -> FsStat {
        let mut stat = meta.stat;
        if self.writer.is_some() && meta.attributes & ATTR_READ_ONLY == 0 {
            stat.mode |= 0o200;
        }
        stat
    }

    /// Case-insensitive search; the entry carries its published inode number.
    pub(crate) fn find(&mut self, dir: u64, name: &str) -> Result<Option<(u64, Entry)>, FsError> {
        let hash = self.upcase.hash(name);
        let dir = self.meta(dir)?;
        let mut w = Walker::new(dir, 0)?;
        while let Some(mut e) = w.entry(&mut self.cache, &self.boot)? {
            if e.hash == hash && self.upcase.matches(name, &e.name) {
                let at = e.meta.stat.ino;
                self.note(&dir, at);
                e.meta.stat.ino = self.ino_at(at);
                return Ok(Some((at, e)));
            }
        }
        Ok(None)
    }

    fn find_in_tree(&mut self, at: u64) -> Result<(), FsError> {
        let mut stack = vec![Walker::new(Meta::root(&self.boot), 0)?];
        // Disjoint directories on a valid volume cannot consume more slots than
        // the entire heap. Bound traversal even if damaged parents cross-link.
        let mut slots_left = u64::from(self.boot.clusters) * (self.boot.cluster_bytes / 32);

        while let Some(walker) = stack.last_mut() {
            let start = walker.offset;
            let entry = walker.entry(&mut self.cache, &self.boot)?;
            slots_left = slots_left
                .checked_sub(walker.offset - start)
                .ok_or(FsError::Corrupt)?;
            let Some(entry) = entry else {
                stack.pop();
                continue;
            };
            let mut m = entry.meta;
            let found = m.stat.ino;
            let dir = walker.dir;
            m.stat.ino = self.ino_at(found);
            self.note(&dir, found);
            if found == at {
                return Ok(());
            }
            if m.stat.kind == FileKind::Dir
                && stack.len() <= MAX_PATH_DEPTH
                && !stack.iter().any(|w| w.dir.stream.first == m.stream.first)
            {
                stack.push(Walker::new(m, 0)?);
            }
        }
        Err(FsError::NotFound)
    }
}

impl<B: BlockReader> ReadOnlyFs<B> for ExFatFs<B> {
    fn mount(mut cache: BlockCache<B>) -> Result<Self, FsError> {
        let boot = Boot::load(&mut cache)?;
        let mut root = Walker::new(Meta::root(&boot), 0)?;
        let mut table = None;
        let mut bitmap = None;
        let mut label = String::new();
        while let Some((_, s)) = root.slot(&mut cache, &boot)? {
            match s[0] {
                0x81 if s[1] & 1 == boot.active => {
                    let stream = dir::system_stream(&s)?;
                    stream.check(&boot)?;
                    if bitmap.is_some() || stream.length != u64::from(boot.clusters).div_ceil(8) {
                        return Err(FsError::Corrupt);
                    }
                    bitmap = Some(stream);
                }
                0x82 => {
                    if table.is_some() {
                        return Err(FsError::Corrupt);
                    }
                    table = Some((dir::system_stream(&s)?, read_u32_le(&s, 4)?));
                }
                0x83 if s[1] <= 11 => label = decode_utf16le(&s[2..2 + usize::from(s[1]) * 2]),
                _ => {}
            }
        }
        let (table, checksum) = table.ok_or(FsError::Corrupt)?;
        let upcase = Upcase::load(&mut cache, &boot, table, checksum)?;
        Ok(Self {
            cache,
            boot,
            upcase,
            bitmap: bitmap.ok_or(FsError::Corrupt)?,
            allocations_verified: false,
            free: None,
            label,
            table,
            owners: BTreeMap::new(),
            dirs: BTreeMap::new(),
            moved: BTreeMap::new(),
            alias: BTreeMap::new(),
            orphans: BTreeMap::new(),
            handles: Vec::new(),
            resume: None,
            writer: None,
            now_ns: None,
        })
    }
    fn kind(&self) -> FsKind {
        FsKind::ExFat
    }
    fn root_ino(&self) -> u64 {
        ROOT_INO
    }
    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        let meta = self.meta(ino)?;
        Ok(self.publish(&meta))
    }

    fn lookup(&mut self, dir: u64, name: &str) -> Result<FsStat, FsError> {
        if !is_valid_entry_name(name) {
            return Err(FsError::InvalidArg);
        }
        let (_, entry) = self.find(dir, name)?.ok_or(FsError::NotFound)?;
        Ok(self.publish(&entry.meta))
    }

    fn read_dir(
        &mut self,
        dir: u64,
        offset: u64,
        max_entries: usize,
        out: &mut Vec<FsDirEntry>,
    ) -> Result<u64, FsError> {
        let mut walker = match self.resume.take() {
            Some(w) if w.dir.stat.ino == dir && w.offset == offset => w,
            _ => Walker::new(self.meta(dir)?, offset)?,
        };
        if offset == u64::MAX {
            return Ok(offset);
        }
        for _ in 0..max_entries {
            let Some(e) = walker.entry(&mut self.cache, &self.boot)? else {
                return Ok(u64::MAX);
            };
            let at = e.meta.stat.ino;
            let dir = walker.dir;
            self.note(&dir, at);
            out.push(FsDirEntry {
                ino: self.ino_at(at),
                kind: e.meta.stat.kind,
                name: e.name,
            });
        }
        let next = walker.offset;
        self.resume = Some(walker);
        Ok(next)
    }
    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        let m = self.meta(ino)?;
        if m.stat.kind == FileKind::Dir {
            return Err(FsError::IsADir);
        }
        let slot = Some((ino, Cursor::new(m.stream)));
        if let Some(i) = self.handles.iter().position(Option::is_none) {
            self.handles[i] = slot;
            return Ok(i as u64);
        }
        if self.handles.len() == MAX_OPEN_HANDLES {
            return Err(FsError::TooManyOpen);
        }
        self.handles.push(slot);
        Ok((self.handles.len() - 1) as u64)
    }
    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError> {
        let (_, cursor) = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
            .and_then(Option::as_mut)
            .ok_or(FsError::InvalidArg)?;
        cursor.read(&mut self.cache, &self.boot, offset, dst, false)
    }
    fn close_file(&mut self, handle: u64) {
        let closed = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
            .and_then(Option::take);
        if let (Some((ino, _)), Some(reclaim)) = (closed, self.writer.as_ref().map(|w| w.reclaim)) {
            // A failure leaves the orphan for the next `sync` to retry and report.
            let _ = reclaim(self, ino);
        }
    }
    fn read_link(&mut self, _: u64, _: &mut Vec<u8>) -> Result<(), FsError> {
        Err(FsError::InvalidArg)
    }
    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        let free = match self.writer.as_ref().map(|w| w.map.free()).or(self.free) {
            Some(n) => n,
            None => {
                let mut cursor = Cursor::new(self.bitmap);
                let mut buf = [0; 4096];
                let mut allocated = 0u32;
                let mut pos = 0;
                while pos < self.bitmap.length {
                    let n = cursor.read(&mut self.cache, &self.boot, pos, &mut buf, true)?;
                    pos += n as u64;
                    if pos == self.bitmap.length && self.boot.clusters % 8 != 0 {
                        buf[n - 1] &= (1 << (self.boot.clusters % 8)) - 1;
                    }
                    allocated += buf[..n].iter().map(|b| b.count_ones()).sum::<u32>();
                }
                let free = self.boot.clusters - allocated;
                self.free = Some(free);
                free
            }
        };
        Ok(FsStatVfs {
            block_size: self.boot.cluster_bytes,
            total_blocks: u64::from(self.boot.clusters),
            free_blocks: u64::from(free),
            total_inodes: 0,
            free_inodes: 0,
            max_name_len: MAX_NAME_BYTES as u32,
            kind: self.kind(),
            read_only: self.writer.is_none(),
            label: self.label.clone(),
        })
    }
}
