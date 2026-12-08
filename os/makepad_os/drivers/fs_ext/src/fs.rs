use crate::blocks;
use crate::dir::Directory;
use crate::inode::{ExtInode, EXTENTS};
use crate::superblock::Superblock;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use fs_common::binary::is_valid_entry_name;
use fs_common::cache::BlockCache;
use fs_common::{
    BlockReader, FileKind, FsDirEntry, FsError, FsKind, FsStat, FsStatVfs, ReadOnlyFs, MAX_OPEN_HANDLES,
    MAX_SYMLINK_LEN,
};

pub struct ExtFs<B: BlockReader> {
    dev: BlockCache<B>,
    sb: Superblock,
    files: BTreeMap<u64, ExtInode>,
    next_handle: u64,
}

impl<B: BlockReader> ReadOnlyFs<B> for ExtFs<B> {
    fn mount(mut dev: BlockCache<B>) -> Result<Self, FsError> {
        let sb = Superblock::read(&mut dev)?;
        if ExtInode::read(&mut dev, &sb, 2)?.stat.kind != FileKind::Dir {
            return Err(FsError::Corrupt);
        }
        Ok(Self { dev, sb, files: BTreeMap::new(), next_handle: 1 })
    }
    fn kind(&self) -> FsKind {
        self.sb.stats.kind
    }
    fn root_ino(&self) -> u64 {
        2
    }
    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        Ok(self.sb.stats.clone())
    }
    fn lookup(&mut self, dir: u64, name: &str) -> Result<FsStat, FsError> {
        if !is_valid_entry_name(name) {
            return Err(FsError::InvalidArg);
        }
        let inode = ExtInode::read(&mut self.dev, &self.sb, dir)?;
        let ino = Directory::new(&mut self.dev, &self.sb, &inode)?.lookup(name)?;
        self.stat(ino)
    }
    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        Ok(ExtInode::read(&mut self.dev, &self.sb, ino)?.stat)
    }
    fn read_dir(
        &mut self,
        ino: u64,
        offset: u64,
        max: usize,
        out: &mut Vec<FsDirEntry>,
    ) -> Result<u64, FsError> {
        let inode = ExtInode::read(&mut self.dev, &self.sb, ino)?;
        Directory::new(&mut self.dev, &self.sb, &inode)?.list(offset, max, out)
    }
    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        let inode = ExtInode::read(&mut self.dev, &self.sb, ino)?;
        inode.readable()?;
        match inode.stat.kind {
            FileKind::Regular => (),
            FileKind::Dir => return Err(FsError::IsADir),
            _ => return Err(FsError::InvalidArg),
        }
        if self.files.len() >= MAX_OPEN_HANDLES {
            return Err(FsError::TooManyOpen);
        }
        let id = self.next_handle;
        self.next_handle = id.checked_add(1).ok_or(FsError::TooManyOpen)?;
        self.files.insert(id, inode);
        Ok(id)
    }
    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError> {
        let inode = self.files.get(&handle).ok_or(FsError::InvalidArg)?;
        blocks::read(&mut self.dev, &self.sb, inode, offset, dst)
    }
    fn close_file(&mut self, handle: u64) {
        self.files.remove(&handle);
    }
    fn read_link(&mut self, ino: u64, out: &mut Vec<u8>) -> Result<(), FsError> {
        let inode = ExtInode::read(&mut self.dev, &self.sb, ino)?;
        if inode.stat.kind != FileKind::Symlink {
            return Err(FsError::InvalidArg);
        }
        inode.readable()?;
        if inode.stat.size > MAX_SYMLINK_LEN as u64 {
            return Err(FsError::NameTooLong);
        }
        let len = inode.stat.size as usize;
        out.clear();
        if inode.stat.blocks_512 == 0 && len <= inode.map.len() && inode.flags & EXTENTS == 0 {
            out.extend_from_slice(&inode.map[..len]);
        } else {
            out.resize(len, 0);
            blocks::read(&mut self.dev, &self.sb, &inode, 0, out)?;
        }
        Ok(())
    }
}
