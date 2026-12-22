//! Mount the actual raw extents using MakepadOS's filesystem driver.
use crate::{boot, ext2::BLOCK, invalid, regular, Arch, MOUNTS, ROOT, TARGET};
use fs_common::{cache::BlockCache, path::resolve_path, BlockReader, FileKind, FsError, FsKind, FsStat, ReadOnlyFs};
use fs_ext::ExtFs;
use std::{fs::File, io::{self, Read, Seek, SeekFrom}, path::Path};

pub(crate) struct Disk {
    file: File,
    sectors: u64,
}

impl BlockReader for Disk {
    fn sector_size(&self) -> u32 { 512 }
    fn sector_count(&self) -> u64 { self.sectors }
    fn read_sectors(&mut self, start: u64, out: &mut [u8]) -> Result<(), FsError> {
        if out.len() % 512 != 0 || (out.len() / 512) as u64 > self.sectors.saturating_sub(start) {
            return Err(FsError::InvalidArg);
        }
        self.file.seek(SeekFrom::Start(start.checked_mul(512).ok_or(FsError::InvalidArg)?)).map_err(|_| FsError::Io)?;
        self.file.read_exact(out).map_err(|_| FsError::Io)
    }
}

fn err(e: FsError) -> io::Error { invalid(format!("ext2: {e:?}")) }

pub(crate) fn mount(dir: &Path, label: &str) -> io::Result<ExtFs<Disk>> {
    let file = regular(&dir.join(label))?;
    let len = file.metadata()?.len();
    let disk = Disk { file, sectors: len / 512 };
    let cache = BlockCache::new(disk, 64 << 10).map_err(err)?;
    let mut fs = ExtFs::mount(cache).map_err(err)?;
    let stat = fs.statfs().map_err(err)?;
    if stat.kind != FsKind::Ext2 || stat.label != label || stat.block_size != BLOCK as u64
        || stat.total_blocks.checked_mul(stat.block_size) != Some(len) {
        return Err(invalid(format!("invalid ext2 extent {label}")));
    }
    if label == TARGET && (stat.free_blocks == 0 || stat.free_inodes == 0) {
        return Err(invalid("target has no writable space"));
    }
    Ok(fs)
}

fn directory(fs: &mut ExtFs<Disk>, name: &str, required: u32) -> io::Result<()> {
    let dir = fs.lookup(fs.root_ino(), name).map_err(err)?;
    if dir.kind != FileKind::Dir || dir.mode & required != required {
        return Err(invalid(format!("invalid mount directory /{name}")));
    }
    Ok(())
}

fn executable(fs: &mut ExtFs<Disk>, stat: FsStat, arch: Arch) -> io::Result<Option<String>> {
    if stat.kind != FileKind::Regular || stat.mode & 0o111 == 0 { return Err(invalid("invalid guest executable")); }
    let handle = fs.open_file(stat.ino).map_err(err)?;
    let result = boot::elf(arch, false, stat.size, |at, buf| {
        if fs.read_file(handle, at, buf).map_err(err)? != buf.len() { return Err(invalid("short guest ELF read")); }
        Ok(())
    });
    fs.close_file(handle);
    result.map(|(_, path)| path)
}

pub fn disks(dir: &Path, arch: Arch) -> io::Result<()> {
    let mut root = mount(dir, ROOT)?;
    // The existing /proc and /sys mount points can be read-only.
    for name in MOUNTS { directory(&mut root, name, 0o500)?; }
    let init = root.lookup(root.root_ino(), "init").map_err(err)?;
    if resolve_path(&mut root, "/sbin/init", true).map_err(err)?.ino != init.ino {
        return Err(invalid("/sbin/init differs from /init"));
    }
    if let Some(loader) = executable(&mut root, init, arch)? {
        let ld = resolve_path(&mut root, &loader, true).map_err(|_| invalid(format!("missing interpreter {loader}")))?;
        if executable(&mut root, ld, arch)?.is_some() { return Err(invalid("nested ELF interpreter")); }
    }
    let mut target = mount(dir, TARGET)?;
    directory(&mut target, "cargo-home", 0o700)
}
