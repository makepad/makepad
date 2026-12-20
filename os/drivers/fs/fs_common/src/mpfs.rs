//! Bridge between logical sectors, MPFS blocks, and the inode-based VFS.
use crate::{cache::{is_valid_sector_size, BlockCache}, BlockWriter, FileKind, FsDirEntry, FsError,
    FsKind, FsStat, FsStatVfs, ReadOnlyFs, ReadWriteFs, Rename, MAX_NAME_BYTES, MAX_SYMLINK_LEN};
use alloc::{string::String, vec::Vec};
use fs_mpfs::{Block, Error, FileType, Inode, Mpfs, MpfsBlockDevice, BLOCK_SIZE, ROOT};

/// Expose only complete MPFS blocks, leaving any trailing sectors untouched.
pub struct SectorDevice<B> {
    inner: B,
    sectors_per_block: u64,
}

impl<B: BlockWriter> SectorDevice<B> {
    pub fn new(inner: B) -> Result<Self, FsError> {
        let size = inner.sector_size();
        if !is_valid_sector_size(size) { return Err(FsError::InvalidArg) }
        Ok(Self { inner, sectors_per_block: BLOCK_SIZE as u64 / u64::from(size) })
    }

    pub fn into_inner(self) -> B { self.inner }

    fn lba(&self, block: u64) -> fs_mpfs::Result<u64> {
        if block >= self.block_count() { return Err(Error::Invalid) }
        Ok(block * self.sectors_per_block)
    }
}

impl<B: BlockWriter> MpfsBlockDevice for SectorDevice<B> {
    fn block_count(&self) -> u64 { self.inner.sector_count() / self.sectors_per_block }

    fn read_block(&mut self, block: u64, out: &mut Block) -> fs_mpfs::Result<()> {
        self.inner.read_sectors(self.lba(block)?, out).map_err(|_| Error::Io)
    }

    fn write_block(&mut self, block: u64, data: &Block) -> fs_mpfs::Result<()> {
        self.inner.write_sectors(self.lba(block)?, data).map_err(|_| Error::Io)
    }

    fn flush(&mut self) -> fs_mpfs::Result<()> {
        self.inner.flush().map_err(|_| Error::Io)
    }
}

// MPFS keeps its own decoded tree blocks, in step with its commits, and the VFS
// keeps file pages. The read-only cache below them would hold both a second time.
trait Backing<B: BlockWriter>: MpfsBlockDevice + Sized {
    fn from_device(dev: B) -> Result<Self, FsError>;
}

impl<B: BlockWriter> Backing<B> for SectorDevice<B> {
    fn from_device(dev: B) -> Result<Self, FsError> { Self::new(dev) }
}

impl<B: BlockWriter + MpfsBlockDevice> Backing<B> for B {
    fn from_device(dev: B) -> Result<Self, FsError> { Ok(dev) }
}

impl From<Error> for FsError {
    fn from(e: Error) -> Self {
        match e {
            Error::Io | Error::NeedsRemount => Self::Io,
            Error::Corrupt => Self::Corrupt,
            Error::Invalid => Self::InvalidArg,
            Error::NotFound => Self::NotFound,
            Error::Exists => Self::Exists,
            Error::NoSpace => Self::NoSpace,
            Error::TooLarge => Self::TooLarge,
            Error::NotDirectory => Self::NotADir,
            Error::IsDirectory => Self::IsADir,
            Error::NotEmpty => Self::NotEmpty,
            Error::Busy => Self::Busy,
        }
    }
}

impl From<FileType> for FileKind {
    fn from(kind: FileType) -> Self {
        match kind {
            FileType::File => Self::Regular,
            FileType::Directory => Self::Dir,
            FileType::Symlink => Self::Symlink,
        }
    }
}

impl From<Inode> for FsStat {
    fn from(i: Inode) -> Self {
        let ty = match i.kind {
            FileType::File => 0o100000,
            FileType::Directory => 0o040000,
            FileType::Symlink => 0o120000,
        };
        Self {
            ino: i.ino, kind: i.kind.into(), mode: ty | (i.mode & 0o7777),
            nlink: i.nlink, uid: i.uid, gid: i.gid, size: i.size,
            blocks_512: i.blocks.saturating_mul(BLOCK_SIZE as u64 / 512),
            atime_sec: i.atime_ns.div_euclid(1_000_000_000),
            mtime_sec: i.mtime_ns.div_euclid(1_000_000_000),
            ctime_sec: i.ctime_ns.div_euclid(1_000_000_000),
        }
    }
}

fn name_len(name: &str) -> Result<(), FsError> {
    if name.len() > MAX_NAME_BYTES { Err(FsError::NameTooLong) } else { Ok(()) }
}

impl<B: BlockWriter, D: Backing<B>> ReadOnlyFs<B> for Mpfs<D> {
    fn mount(dev: BlockCache<B>) -> Result<Self, FsError> {
        Ok(Mpfs::mount(D::from_device(dev.into_inner())?)?)
    }

    fn kind(&self) -> FsKind { FsKind::Mpfs }

    fn root_ino(&self) -> u64 { ROOT }

    fn lookup(&mut self, dir: u64, name: &str) -> Result<FsStat, FsError> {
        name_len(name)?;
        Ok(self.lookup(dir, name)?.into())
    }

    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
        Ok(self.stat(ino)?.into())
    }

    fn read_dir(&mut self, dir: u64, offset: u64, max_entries: usize, out: &mut Vec<FsDirEntry>)
        -> Result<u64, FsError> {
        let (entries, next) = self.readdir_page(dir, offset, max_entries)?;
        out.extend(entries.into_iter().map(|e|
            FsDirEntry { ino: e.ino, kind: e.kind.into(), name: e.name }));
        Ok(next)
    }

    fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
        if self.stat(ino)?.kind == FileType::Symlink { return Err(FsError::InvalidArg) }
        self.open(ino)?;
        Ok(ino)
    }

    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError> {
        Ok(self.read(handle, offset, dst)?)
    }

    fn close_file(&mut self, handle: u64) {
        let _ = self.close(handle);
    }

    fn read_link(&mut self, ino: u64, out: &mut Vec<u8>) -> Result<(), FsError> {
        let st = self.stat(ino)?;
        if st.kind != FileType::Symlink { return Err(FsError::InvalidArg) }
        if st.size > MAX_SYMLINK_LEN as u64 { return Err(FsError::NameTooLong) }
        *out = self.readlink(ino)?.into_bytes();
        Ok(())
    }

    fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
        let st = Mpfs::statfs(self);
        Ok(FsStatVfs {
            block_size: BLOCK_SIZE as u64, total_blocks: st.total_blocks, free_blocks: st.free_blocks,
            total_inodes: 0, free_inodes: 0, max_name_len: MAX_NAME_BYTES as u32,
            read_only: false, kind: FsKind::Mpfs, label: st.label,
        })
    }
}

fn xattr_error(e: Error) -> FsError {
    if e == Error::NotFound { FsError::NoData } else { e.into() }
}

impl<B: BlockWriter, D: Backing<B>> ReadWriteFs<B> for Mpfs<D> {
    fn create(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError> {
        name_len(name)?;
        Ok(self.create_file(dir, name, mode & 0o7777)?)
    }

    fn mkdir(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError> {
        name_len(name)?;
        Ok(self.mkdir(dir, name, mode & 0o7777)?)
    }

    fn write_at(&mut self, ino: u64, offset: u64, src: &[u8]) -> Result<usize, FsError> {
        Ok(self.write(ino, offset, src)?)
    }

    fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError> {
        Ok(self.truncate(ino, size)?)
    }

    fn unlink(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        name_len(name)?;
        Ok(self.unlink(dir, name)?)
    }

    fn rmdir(&mut self, dir: u64, name: &str) -> Result<(), FsError> {
        name_len(name)?;
        Ok(self.rmdir(dir, name)?)
    }

    fn rename(&mut self, from: u64, name: &str, to: u64, new: &str, mode: Rename) -> Result<(), FsError> {
        name_len(name)?;
        name_len(new)?;
        let mode = match mode {
            Rename::Replace => fs_mpfs::Rename::Replace,
            Rename::NoReplace => fs_mpfs::Rename::NoReplace,
            Rename::Exchange => fs_mpfs::Rename::Exchange,
        };
        Ok(self.rename(from, name, to, new, mode)?)
    }

    fn link(&mut self, ino: u64, dir: u64, name: &str) -> Result<(), FsError> {
        name_len(name)?;
        Ok(self.hard_link(ino, dir, name)?)
    }

    fn symlink(&mut self, dir: u64, name: &str, target: &str) -> Result<u64, FsError> {
        name_len(name)?;
        if target.len() > MAX_SYMLINK_LEN { return Err(FsError::NameTooLong) }
        Ok(self.symlink(dir, name, target)?)
    }

    fn chmod(&mut self, ino: u64, mode: u32) -> Result<(), FsError> {
        Ok(self.chmod(ino, mode & 0o7777)?)
    }

    fn utimens(&mut self, ino: u64, atime_ns: i64, mtime_ns: i64) -> Result<(), FsError> {
        Ok(self.utimens(ino, atime_ns, mtime_ns)?)
    }

    fn getxattr(&mut self, ino: u64, name: &str) -> Result<Vec<u8>, FsError> {
        name_len(name)?;
        self.stat(ino)?;
        self.getxattr(ino, name).map_err(xattr_error)
    }

    fn setxattr(&mut self, ino: u64, name: &str, data: &[u8]) -> Result<(), FsError> {
        name_len(name)?;
        Ok(self.setxattr(ino, name, data)?)
    }

    fn removexattr(&mut self, ino: u64, name: &str) -> Result<(), FsError> {
        name_len(name)?;
        self.stat(ino)?;
        self.removexattr(ino, name).map_err(xattr_error)
    }

    fn listxattr(&mut self, ino: u64) -> Result<Vec<String>, FsError> {
        Ok(self.listxattr(ino)?)
    }

    fn try_close_file(&mut self, handle: u64) -> Result<(), FsError> {
        Ok(self.close(handle)?)
    }

    fn sync(&mut self) -> Result<(), FsError> {
        self.commit_txg()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cache::MemBlockReader, path::resolve_path};

    fn exercise<B: BlockWriter>(fs: &mut impl ReadWriteFs<B>) {
        let root = fs.root_ino();
        let dir = fs.mkdir(root, "docs", 0o750).unwrap();
        let file = fs.create(dir, "a", 0o600).unwrap();
        assert_eq!(fs.create(dir, "a", 0), Err(FsError::Exists));
        assert_eq!(fs.rmdir(root, "docs"), Err(FsError::NotEmpty));
        let handle = fs.open_file(file).unwrap();
        fs.write_at(file, 8192, b"tail").unwrap();
        fs.truncate(file, 8195).unwrap();
        fs.chmod(file, 0o640).unwrap();
        fs.utimens(file, -1, 23_000_000_000).unwrap();
        fs.setxattr(file, "user.tag", b"v").unwrap();
        assert_eq!(fs.listxattr(file).unwrap(), ["user.tag"]);
        fs.removexattr(file, "user.tag").unwrap();
        assert_eq!(fs.getxattr(file, "user.tag"), Err(FsError::NoData));
        fs.link(file, dir, "b").unwrap();
        let sym = fs.symlink(dir, "c", "a").unwrap();
        assert_eq!(fs.readlink(sym).unwrap(), b"a");
        let mut out = Vec::new();
        let next = fs.read_dir(dir, 0, 1, &mut out).unwrap();
        fs.read_dir(root, 0, 1, &mut Vec::new()).unwrap();
        assert_eq!(fs.read_dir(dir, next, 2, &mut out), Ok(u64::MAX));
        assert_eq!(out.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(fs.rename(dir, "a", dir, "b", Rename::NoReplace), Err(FsError::Exists));
        fs.rename(dir, "b", dir, "c", Rename::Exchange).unwrap();
        fs.unlink(dir, "c").unwrap();
        assert_eq!(resolve_path(fs, "docs/b", true).unwrap().ino, file);
        fs.try_close_file(handle).unwrap();
        fs.sync().unwrap();
    }

    #[test]
    fn sector_volume_survives_remount() {
        for size in [512, 4096] {
            let disk = MemBlockReader::new(vec![0; 128 * BLOCK_SIZE], size).unwrap();
            let mut fs = Mpfs::format(SectorDevice::new(disk).unwrap(), [0; 16], "home").unwrap();
            exercise(&mut fs);
            let cache = BlockCache::new(fs.into_device().into_inner(), 65536).unwrap();
            let mut fs: Mpfs<SectorDevice<MemBlockReader>> = ReadOnlyFs::mount(cache).unwrap();
            let st = resolve_path(&mut fs, "docs/b", true).unwrap();
            assert_eq!((st.mode, st.size, st.blocks_512), (0o100640, 8195, 8));
            assert_eq!((st.atime_sec, st.mtime_sec, st.nlink), (-1, 23, 1));
            let handle = fs.open_file(st.ino).unwrap();
            let mut bytes = [1; 8];
            assert_eq!(fs.read_file(handle, 8191, &mut bytes), Ok(4));
            assert_eq!(&bytes[..4], b"\0tai");
            fs.try_close_file(handle).unwrap();
            let info = ReadOnlyFs::statfs(&mut fs).unwrap();
            assert_eq!(info.label, "home");
            assert_eq!(info.kind, FsKind::Mpfs);
            assert!(!info.read_only && info.free_blocks < info.total_blocks);
        }
    }
}
