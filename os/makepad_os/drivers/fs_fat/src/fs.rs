use crate::{
    bpb::Bpb,
    dir::{Meta, Walker, ROOT_INO},
    fat::ClusterCursor,
};
use alloc::{vec, vec::Vec};
use fs_common::{
    binary::is_valid_entry_name, cache::BlockCache, BlockReader, FileKind, FsDirEntry, FsError,
    FsKind, FsStat, FsStatVfs, ReadOnlyFs, MAX_NAME_BYTES, MAX_OPEN_HANDLES,
};

pub struct FatFs<B: BlockReader> {
    cache: BlockCache<B>,
    bpb: Bpb,
    inodes: Vec<Option<Meta>>,
    handles: Vec<Option<(Meta, ClusterCursor)>>,
    resume: Option<Walker>,
    checked_label: bool,
}

impl<B: BlockReader> FatFs<B> {
    fn remember(&mut self, meta: Meta) {
        let index = (meta.stat.ino / 32) as usize % self.inodes.len();
        self.inodes[index] = Some(meta);
    }

    fn meta(&mut self, ino: u64) -> Result<Meta, FsError> {
        if ino == ROOT_INO {
            return Ok(Meta::root(&self.bpb));
        }
        let index = (ino / 32) as usize % self.inodes.len();
        if let Some(meta) = self.inodes[index] {
            if meta.stat.ino == ino {
                return Ok(meta);
            }
        }
        let root = self.bpb.root_start..self.bpb.root_start + u64::from(self.bpb.root_entries) * 32;
        let data = self.bpb.data_start
            ..self.bpb.data_start + self.bpb.cluster_bytes * u64::from(self.bpb.clusters);
        if ino % 32 != 0 || !(root.contains(&ino) || data.contains(&ino)) {
            return Err(FsError::NotFound);
        }
        let mut slot = [0; 32];
        self.cache.read_meta_at(ino, &mut slot)?;
        let meta = Meta::parse(&self.bpb, ino, &slot)?;
        self.remember(meta);
        Ok(meta)
    }
}

impl<B: BlockReader> ReadOnlyFs<B> for FatFs<B> {
    fn mount(mut cache: BlockCache<B>) -> Result<Self, FsError> {
        let bpb = Bpb::parse(&mut cache)?;
        Ok(Self {
            cache,
            bpb,
            inodes: vec![None; 1024],
            handles: Vec::new(),
            resume: None,
            checked_label: false,
        })
    }
    fn kind(&self) -> FsKind {
        self.bpb.kind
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
        let mut walker = Walker::new(self.meta(dir)?, 0)?;
        let key = name.to_uppercase();
        while let Some((meta, long, short)) = walker.entry(&mut self.cache, &self.bpb)? {
            if long.to_uppercase() == key || short.to_uppercase() == key {
                self.remember(meta);
                return Ok(meta.stat);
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
            Some(w) if w.ino == dir && w.offset == offset => w,
            _ => Walker::new(self.meta(dir)?, offset)?,
        };
        if offset == u64::MAX {
            return Ok(offset);
        }
        for _ in 0..max_entries {
            let Some((meta, name, _)) = walker.entry(&mut self.cache, &self.bpb)? else {
                return Ok(u64::MAX);
            };
            self.remember(meta);
            out.push(FsDirEntry {
                ino: meta.stat.ino,
                kind: meta.stat.kind,
                name,
            });
        }
        let next = walker.offset;
        self.resume = Some(walker);
        Ok(next)
    }
    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        let meta = self.meta(ino)?;
        if meta.stat.kind == FileKind::Dir {
            return Err(FsError::IsADir);
        }
        let slot = Some((meta, ClusterCursor::new(meta.first)));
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
        let (meta, cursor) = usize::try_from(handle)
            .ok()
            .and_then(|i| self.handles.get_mut(i))
            .and_then(Option::as_mut)
            .ok_or(FsError::InvalidArg)?;
        let len = meta.stat.size.saturating_sub(offset).min(dst.len() as u64) as usize;
        let cluster = self.bpb.cluster_bytes;
        let mut done = 0;
        while done < len {
            let pos = offset + done as u64;
            let start = cursor
                .seek(&mut self.cache, &self.bpb, pos / cluster, 4_194_304)?
                .ok_or(FsError::Corrupt)?;
            let within = pos % cluster;
            let count = (len - done).min((cluster - within) as usize);
            self.cache
                .read_data_at(start + within, &mut dst[done..done + count])?;
            done += count;
        }
        Ok(len)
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
        if !self.checked_label {
            let mut w = Walker::new(Meta::root(&self.bpb), 0)?;
            while let Some((_, raw)) = w.slot(&mut self.cache, &self.bpb)? {
                if raw[0] != 0xe5 && raw[11] & 0x3f == 8 {
                    self.bpb.label = crate::lfn::label(&raw[..11]);
                    break;
                }
            }
            self.checked_label = true;
        }
        let free = match self.bpb.free_hint {
            Some(n) => n,
            None => {
                let mut n = 0;
                for cluster in 2..=self.bpb.clusters + 1 {
                    n += u32::from(self.bpb.entry(&mut self.cache, cluster)? == 0);
                }
                self.bpb.free_hint = Some(n);
                n
            }
        };
        Ok(FsStatVfs {
            block_size: self.bpb.cluster_bytes,
            total_blocks: u64::from(self.bpb.clusters),
            free_blocks: u64::from(free),
            total_inodes: 0,
            free_inodes: 0,
            max_name_len: MAX_NAME_BYTES as u32,
            kind: self.kind(),
            read_only: true,
            label: self.bpb.label.clone(),
        })
    }
}
