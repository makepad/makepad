use crate::dir::{next, Entry};
use crate::pvd::Volume;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::vec::Vec;
use fs_common::binary::is_valid_entry_name;
use fs_common::cache::BlockCache;
use fs_common::{
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs, MAX_NAME_BYTES,
    MAX_OPEN_HANDLES,
};

pub struct Iso9660Fs<B: BlockReader> {
    dev: BlockCache<B>,
    volume: Volume,
    metadata: BTreeMap<u64, Rc<Entry>>,
    order: VecDeque<u64>,
    files: BTreeMap<u64, Rc<Entry>>,
    next_handle: u64,
}

impl<B: BlockReader> Iso9660Fs<B> {
    fn remember(&mut self, entry: Entry) -> Rc<Entry> {
        let ino = entry.stat.ino;
        if let Some(existing) = self.metadata.get(&ino) {
            return Rc::clone(existing);
        }
        if self.order.len() == 1024 {
            if let Some(old) = self.order.pop_front() {
                self.metadata.remove(&old);
            }
        }
        let entry = Rc::new(entry);
        self.metadata.insert(ino, Rc::clone(&entry));
        self.order.push_back(ino);
        entry
    }

    fn entry(&mut self, ino: u64) -> Result<Rc<Entry>, FsError> {
        if let Some(entry) = self.metadata.get(&ino) {
            return Ok(Rc::clone(entry));
        }
        if ino >= self.volume.bytes {
            return Err(FsError::NotFound);
        }
        let mut len = [0];
        self.dev.read_meta_at(ino, &mut len)?;
        if len[0] == 0 {
            return Err(FsError::NotFound);
        }
        let (entry, _) =
            next(&mut self.dev, &self.volume, ino, self.volume.bytes)?.ok_or(FsError::NotFound)?;
        Ok(self.remember(entry))
    }

    fn directory(&mut self, ino: u64) -> Result<(u64, u64), FsError> {
        let entry = self.entry(ino)?;
        if entry.stat.kind != FileKind::Dir {
            return Err(FsError::NotADir);
        }
        let start = entry.sections[0].disk;
        Ok((start, start + entry.sections[0].end))
    }
}

impl<B: BlockReader> ReadOnlyFs<B> for Iso9660Fs<B> {
    fn mount(mut dev: BlockCache<B>) -> Result<Self, FsError> {
        let volume = Volume::read(&mut dev)?;
        let mut fs = Self {
            dev,
            volume,
            metadata: BTreeMap::new(),
            order: VecDeque::new(),
            files: BTreeMap::new(),
            next_handle: 1,
        };
        let root = fs.entry(fs.volume.root)?;
        if root.name != "."
            || root.stat.kind != FileKind::Dir
            || root.stat.size != fs.volume.root_len
            || root.sections[0].disk != fs.volume.root
        {
            return Err(FsError::Corrupt);
        }
        Ok(fs)
    }
    fn kind(&self) -> FsKind {
        FsKind::Iso9660
    }
    fn root_ino(&self) -> u64 {
        self.volume.root
    }
    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        Ok(FsStatVfs {
            block_size: self.volume.block,
            total_blocks: self.volume.bytes / self.volume.block,
            free_blocks: 0,
            total_inodes: 0,
            free_inodes: 0,
            read_only: true,
            kind: self.kind(),
            max_name_len: MAX_NAME_BYTES as u32,
            label: self.volume.label.clone(),
        })
    }
    fn lookup(&mut self, dir: u64, name: &str) -> Result<FsStat, FsError> {
        if !is_valid_entry_name(name) {
            return Err(FsError::InvalidArg);
        }
        let (mut pos, end) = self.directory(dir)?;
        while let Some((entry, after)) = next(&mut self.dev, &self.volume, pos, end)? {
            if name == entry.name {
                return Ok(self.remember(entry).stat);
            }
            pos = after;
        }
        Err(FsError::NotFound)
    }
    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        Ok(self.entry(ino)?.stat)
    }
    fn read_dir(
        &mut self,
        dir: u64,
        offset: u64,
        max: usize,
        out: &mut Vec<FsDirEntry>,
    ) -> Result<u64, FsError> {
        let (start, end) = self.directory(dir)?;
        if offset >= end - start {
            return Ok(u64::MAX);
        }
        let mut pos = start + offset;
        let mut count = 0;
        while count < max {
            let Some((entry, after)) = next(&mut self.dev, &self.volume, pos, end)? else {
                return Ok(u64::MAX);
            };
            pos = after;
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let entry = self.remember(entry);
            out.push(FsDirEntry { ino: entry.stat.ino, kind: entry.stat.kind, name: entry.name.clone() });
            count += 1;
        }
        Ok(if pos == end { u64::MAX } else { pos - start })
    }
    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        let entry = self.entry(ino)?;
        match entry.stat.kind {
            FileKind::Regular => (),
            FileKind::Dir => return Err(FsError::IsADir),
            _ => return Err(FsError::InvalidArg),
        }
        if self.files.len() >= MAX_OPEN_HANDLES {
            return Err(FsError::TooManyOpen);
        }
        let id = self.next_handle;
        self.next_handle = id.checked_add(1).ok_or(FsError::TooManyOpen)?;
        self.files.insert(id, entry);
        Ok(id)
    }
    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError> {
        let entry = self.files.get(&handle).ok_or(FsError::InvalidArg)?;
        let sections = &entry.sections;
        let mut i = sections.partition_point(|s| s.end <= offset);
        let mut pos = offset;
        let mut done = 0;
        while i < sections.len() && done < dst.len() {
            let section = &sections[i];
            let base = if i == 0 { 0 } else { sections[i - 1].end };
            let n = (section.end - pos).min((dst.len() - done) as u64) as usize;
            self.dev.read_data_at(section.disk + (pos - base), &mut dst[done..done + n])?;
            pos += n as u64;
            done += n;
            i += 1;
        }
        Ok(done)
    }
    fn close_file(&mut self, handle: u64) {
        self.files.remove(&handle);
    }
    fn read_link(&mut self, ino: u64, out: &mut Vec<u8>) -> Result<(), FsError> {
        let entry = self.entry(ino)?;
        if entry.stat.kind != FileKind::Symlink {
            return Err(FsError::InvalidArg);
        }
        out.clone_from(&entry.link);
        Ok(())
    }
}
