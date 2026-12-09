use crate::{
    boot::{Boot, Cursor, Stream},
    dir::{self, Meta, Walker, MAX_SECONDARIES, ROOT_INO},
    upcase::Upcase,
};
use alloc::{string::String, vec, vec::Vec};
use fs_common::{
    binary::{decode_utf16le, is_valid_entry_name, read_u32_le},
    cache::BlockCache,
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs,
    MAX_NAME_BYTES, MAX_OPEN_HANDLES, MAX_PATH_DEPTH,
};

pub struct ExFatFs<B: BlockReader> {
    cache: BlockCache<B>,
    boot: Boot,
    upcase: Upcase,
    label: String,
    bitmap: Stream,
    free: Option<u32>,
    inodes: Vec<Option<Meta>>,
    handles: Vec<Option<Cursor>>,
    resume: Option<Walker>,
}

impl<B: BlockReader> ExFatFs<B> {
    fn remember(&mut self, meta: Meta) {
        let index = (meta.stat.ino / 32) as usize % self.inodes.len();
        self.inodes[index] = Some(meta);
    }

    fn meta(&mut self, ino: u64) -> Result<Meta, FsError> {
        if ino == ROOT_INO {
            return Ok(Meta::root(&self.boot));
        }
        let index = (ino / 32) as usize % self.inodes.len();
        if let Some(meta) = self.inodes[index] {
            if meta.stat.ino == ino {
                return Ok(meta);
            }
        }
        let rel = ino.checked_sub(self.boot.heap).ok_or(FsError::NotFound)?;
        if rel % 32 != 0 || rel / self.boot.cluster_bytes >= u64::from(self.boot.clusters) {
            return Err(FsError::NotFound);
        }
        let mut p = [0; 32];
        self.cache.read_meta_at(ino, &mut p)?;
        let count = usize::from(p[1]);
        if p[0] != 0x85 || !(2..=MAX_SECONDARIES).contains(&count) {
            return Err(FsError::NotFound);
        }
        let meta =
            if rel % self.boot.cluster_bytes + (1 + count as u64) * 32 <= self.boot.cluster_bytes {
                let mut rest = [[0; 32]; MAX_SECONDARIES];
                for (i, s) in rest[..count].iter_mut().enumerate() {
                    self.cache.read_meta_at(ino + (1 + i as u64) * 32, s)?;
                }
                dir::parse(&self.boot, ino, &p, &rest[..count])?
                    .ok_or(FsError::NotFound)?
                    .meta
            } else {
                // Evicted boundary-spanning set. Only its owning directory knows whether
                // the next logical slot follows the FAT chain or the contiguous extent.
                self.find_in_tree(ino)?
            };
        self.remember(meta);
        Ok(meta)
    }

    fn find_in_tree(&mut self, ino: u64) -> Result<Meta, FsError> {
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
            let m = entry.meta;
            if m.stat.ino == ino {
                return Ok(m);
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
            free: None,
            label,
            inodes: vec![None; 4096],
            handles: Vec::new(),
            resume: None,
        })
    }
    fn kind(&self) -> FsKind {
        FsKind::ExFat
    }
    fn root_ino(&self) -> u64 {
        ROOT_INO
    }
    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        Ok(self.meta(ino)?.stat)
    }

    fn lookup(&mut self, dir: u64, name: &str) -> Result<FsStat, FsError> {
        if !is_valid_entry_name(name) {
            return Err(FsError::InvalidArg);
        }
        let hash = self.upcase.hash(name);
        let mut w = Walker::new(self.meta(dir)?, 0)?;
        while let Some(e) = w.entry(&mut self.cache, &self.boot)? {
            if e.hash == hash && self.upcase.matches(name, &e.name) {
                self.remember(e.meta);
                return Ok(e.meta.stat);
            }
        }
        Err(FsError::NotFound)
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
            self.remember(e.meta);
            out.push(FsDirEntry {
                ino: e.meta.stat.ino,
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
        let slot = Some(Cursor::new(m.stream));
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
        let cursor = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
            .and_then(Option::as_mut)
            .ok_or(FsError::InvalidArg)?;
        cursor.read(&mut self.cache, &self.boot, offset, dst, false)
    }
    fn close_file(&mut self, handle: u64) {
        if let Some(slot) = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
        {
            *slot = None;
        }
    }
    fn read_link(&mut self, _: u64, _: &mut Vec<u8>) -> Result<(), FsError> {
        Err(FsError::InvalidArg)
    }
    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        let free = match self.free {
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
            read_only: true,
            label: self.label.clone(),
        })
    }
}
