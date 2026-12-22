//! A late-bound scratch share. The host owns the top level and appends the
//! control streams. Only the three scratch subtrees accept guest mutations.

use super::*;
use makepad_agent_vm_proto::{is_input_hash, BUILD_ARCHIVES};
use std::sync::Mutex;

pub(super) fn control(rel: &Path) -> bool {
    matches!(rel.to_str(), Some("yield" | "told"))
}

pub(super) fn command(rel: &Path) -> bool {
    matches!(rel.to_str(), Some("bin/makepad" | "bin/cargo-makepad" | "bin/makepad-remote"))
}

pub(super) fn scratch(rel: &Path) -> bool {
    matches!(rel.iter().next().and_then(|s| s.to_str()), Some("tmp" | "keep" | "artifacts"))
}

fn archive(rel: &Path) -> bool {
    rel.parent() == Some(Path::new(BUILD_ARCHIVES)) && rel.file_name().and_then(|s| s.to_str()).is_some_and(is_input_hash)
}

pub(super) fn check_root(root: &Path, rel: &Path) -> Result<(), i32> {
    if !rel.as_os_str().is_empty() && !scratch(rel) && !control(rel) && rel != Path::new("bin") && !command(rel)
        && rel != Path::new(BUILD_ARCHIVES) && !archive(rel) {
        return Err(EACCES);
    }
    if !fs::symlink_metadata(root).map_err(|e| errno(&e))?.is_dir() {
        return Err(EACCES);
    }
    Ok(())
}

pub(super) fn check_entry(root: &Path, path: &Path) -> Result<(), i32> {
    // Neither links into hidden host files nor links out of the share are
    // valid. A missing leaf is fine for create and for a not-yet-sent tell.
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(errno(&e)),
    };
    if !meta.is_dir() && !meta.is_file() {
        return Err(EACCES);
    }
    #[cfg(unix)]
    if meta.is_file() && std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
        return Err(EACCES);
    }
    let rel = path.strip_prefix(root).map_err(|_| EACCES)?;
    if path.parent() == Some(root) && meta.is_file() != control(rel) || (command(rel) || archive(rel)) && !meta.is_file() {
        return Err(EACCES);
    }
    Ok(())
}

#[derive(Default)]
struct Binding {
    inode_base: u64,
    fs: Option<WorkspaceFs>,
}

/// One handle per boot or template clone. Linux can mount the empty root
/// before a job has a host-owned scratch directory.
#[derive(Clone, Default)]
pub struct LeaseMount(Arc<Mutex<Binding>>);

impl LeaseMount {
    pub fn bind(&self, root: &Path) -> io::Result<()> {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "invalid lease root"));
        }
        let mut jail = WorkspaceJail::new(root, false)?;
        jail.lease = true;
        let mut binding = self.0.lock().unwrap();
        if let Some(fs) = &binding.fs {
            if fs.jail.root() == jail.root() {
                return Ok(());
            }
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "lease already bound"));
        }
        let mut fs = WorkspaceFs::new(Arc::new(jail));
        if binding.inode_base.checked_add(MAX_INODES as u64).is_none() {
            return Err(io::Error::other("lease inode space exhausted"));
        }
        fs.last_ino = binding.inode_base.max(FS_ROOT_INO);
        binding.fs = Some(fs);
        Ok(())
    }

    /// Drain any in-flight operation and invalidate every handle to this lease.
    pub fn release(&self) {
        let mut binding = self.0.lock().unwrap();
        let last = binding.fs.take().map_or(binding.inode_base, |fs| fs.last_ino);
        binding.inode_base = last.saturating_add(1);
    }

    pub fn fs(&self) -> LeaseFs {
        LeaseFs { mount: self.clone(), inode_base: self.0.lock().unwrap().inode_base }
    }
}

impl WorkspaceFs {
    // Guest-only names have no host directory entry to recover after FORGET.
    // Once unlinked, a remaining lookup can still refer to the old inode.
    pub(super) fn reap(&mut self, ino: u64) {
        let node = &self.nodes[&ino];
        let keep = if node.guest_only() {
            node.path.is_some() || node.lookups != 0
        } else {
            node.path.is_some() && (node.lookups != 0 || node.mode.is_some() || node.times.is_some())
        };
        if node.opens != 0 || keep { return; }
        if let Some(path) = self.nodes.remove(&ino).unwrap().path {
            self.inos.remove(&path);
        }
    }

    fn create_guest(&mut self, parent: u64, name: &[u8], backing: Backing, mode: u32) -> Result<FsAttr, i32> {
        let rel = self.child(parent, name)?;
        self.jail.writable(&rel)?;
        if self.getattr(parent)?.mode & S_IFMT != S_IFDIR { return Err(ENOTDIR); }
        let path = self.jail.resolve(&rel)?;
        if self.inos.contains_key(&rel) { return Err(EEXIST); }
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(EEXIST),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(errno(&e)),
        }
        let ino = self.ino(&rel)?;
        let node = self.nodes.get_mut(&ino).unwrap();
        node.backing = backing;
        node.lookups = 1;
        node.set_mode(mode, false);
        node.times = Some(Box::new(FsTimes::all(Some(FsTime::from(SystemTime::now())))));
        self.directory_changed(parent, true);
        self.getattr(ino)
    }
}

pub struct LeaseFs {
    mount: LeaseMount,
    inode_base: u64,
}

impl LeaseFs {
    fn with<R>(&self, f: impl FnOnce(&mut WorkspaceFs) -> Result<R, i32>) -> Result<R, i32> {
        let mut binding = self.mount.0.lock().unwrap();
        if binding.inode_base != self.inode_base {
            return Err(ENOENT);
        }
        f(binding.fs.as_mut().ok_or(ENOENT)?)
    }
}

impl FsBackend for LeaseFs {
    fn cache_valid_s(&self) -> u64 {
        0
    }

    fn host_stream(&self, ino: u64) -> bool {
        self.with(|fs| fs.path(ino).map(|p| control(&p))).unwrap_or(false)
    }

    fn open(&mut self, ino: u64) -> Result<(), i32> {
        self.with(|fs| {
            let node = fs.nodes.get_mut(&ino).ok_or(ENOENT)?;
            if node.guest_only() { return Err(EBADF); }
            if matches!(node.backing, Backing::Host) {
                let path = node.path.as_deref().ok_or(ENOENT)?;
                // Host streams follow the current name on every read. Only
                // scratch files can be kept open for guest changes.
                if scratch(path) {
                    fs.jail.writable(path)?;
                    node.backing = Backing::Open(OpenOptions::new().read(true).write(true).open(fs.jail.resolve(path)?).map_err(|e| errno(&e))?);
                }
            }
            node.opens = node.opens.checked_add(1).ok_or(ENFILE)?;
            Ok(())
        })
    }

    fn release(&mut self, ino: u64) -> Result<(), i32> {
        self.with(|fs| {
            let node = fs.nodes.get_mut(&ino).ok_or(ENOENT)?;
            node.opens = node.opens.checked_sub(1).ok_or(EBADF)?;
            if node.opens == 0 {
                node.backing = Backing::Host;
                fs.reap(ino);
            }
            Ok(())
        })
    }

    fn forget(&mut self, ino: u64, count: u64) {
        if ino == FS_ROOT_INO { return; }
        let _ = self.with(|fs| {
            let node = fs.nodes.get_mut(&ino).ok_or(ENOENT)?;
            node.lookups = node.lookups.saturating_sub(count);
            fs.reap(ino);
            Ok(())
        });
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
        self.with(|fs| fs.lookup(parent, name))
    }

    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
        if ino == FS_ROOT_INO {
            return Ok(FsAttr { ino, mode: S_IFDIR | 0o555, nlink: 2, ..FsAttr::default() });
        }
        self.with(|fs| fs.getattr(ino))
    }

    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        self.with(|fs| fs.read(ino, offset, size))
    }

    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
        match self.with(|fs| fs.readdir(ino)) {
            Err(ENOENT) if ino == FS_ROOT_INO => Ok(Vec::new()),
            other => other,
        }
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        self.with(|fs| fs.write(ino, offset, data))
    }

    fn create(&mut self, parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
        self.with(|fs| fs.create(parent, name, mode))
    }

    fn mkdir(&mut self, parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
        self.with(|fs| fs.mkdir(parent, name, mode))
    }

    fn socket(&mut self, parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
        self.with(|fs| fs.create_guest(parent, name, Backing::Socket, mode))
    }

    fn symlink(&mut self, parent: u64, name: &[u8], target: &[u8]) -> Result<FsAttr, i32> {
        // The Linux VFS resolves this string. Never join it onto a host path.
        if target.is_empty() || target.contains(&0) { return Err(EINVAL); }
        if target.len() >= PATH_MAX { return Err(ENAMETOOLONG); }
        self.with(|fs| fs.create_guest(parent, name, Backing::Symlink(target.into()), 0o777))
    }

    fn readlink(&mut self, ino: u64) -> Result<Vec<u8>, i32> {
        self.with(|fs| match &fs.nodes.get(&ino).ok_or(ENOENT)?.backing {
            Backing::Symlink(target) => Ok(target.to_vec()),
            _ => Err(EINVAL),
        })
    }

    fn unlink(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        self.with(|fs| fs.unlink(parent, name))
    }

    fn rmdir(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        self.with(|fs| fs.rmdir(parent, name))
    }

    fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: u32) -> Result<(), i32> {
        self.with(|fs| fs.rename(parent, name, new_parent, new_name, flags))
    }

    fn truncate(&mut self, ino: u64, size: u64) -> Result<FsAttr, i32> {
        self.with(|fs| fs.truncate(ino, size))
    }

    fn setattr(&mut self, ino: u64, change: FsSetAttr) -> Result<FsAttr, i32> {
        self.with(|fs| {
            if let Some(path) = &fs.nodes.get(&ino).ok_or(ENOENT)?.path {
                fs.jail.writable(path)?;
            }
            let mut attr = match change.size {
                Some(size) => fs.truncate(ino, size)?,
                None => fs.getattr(ino)?,
            };
            let node = fs.nodes.get_mut(&ino).unwrap();
            if let Some(mode) = change.mode {
                if attr.mode & S_IFMT == S_IFLNK { return Err(EINVAL); }
                node.set_mode(mode, attr.mode & S_IFMT == S_IFDIR);
                attr.mode = (attr.mode & !0o777) | (mode & 0o777);
            }
            if change.times != FsTimes::default() || change.mode.is_some() && node.times.is_some() {
                let t = node.times.get_or_insert_with(Box::default);
                if let Some(atime) = change.times.atime { t.atime = Some(atime); }
                if let Some(mtime) = change.times.mtime { t.mtime = Some(mtime); }
                t.ctime = change.times.ctime.or_else(|| Some(FsTime::from(SystemTime::now())));
                attr.times = node.times(attr.times);
            }
            Ok(attr)
        })
    }

    fn flush(&mut self, ino: u64) -> Result<(), i32> {
        self.with(|fs| {
            let node = fs.nodes.get(&ino).ok_or(ENOENT)?;
            if node.opens == 0 { return Err(EBADF); }
            if let Backing::Open(file) = &node.backing {
                if node.path.is_some() {
                    file.sync_all().map_err(|e| errno(&e))?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_only_exposes_scratch_children_and_retires_device_handles() {
        let root = std::env::temp_dir().join(format!("vmm-lease-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for dir in ["tmp", "keep", "artifacts", "other"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::write(root.join("log"), b"private").unwrap();
        fs::write(root.join("yield"), b"stop").unwrap();
        let mount = LeaseMount::default();
        let mut dev = mount.fs();
        assert_eq!(dev.getattr(1).unwrap().mode, S_IFDIR | 0o555);
        assert!(dev.readdir(1).unwrap().is_empty());
        assert_eq!(dev.lookup(1, b"tmp"), Err(ENOENT));
        mount.bind(&root).unwrap();
        assert_eq!(mount.bind(&root.join("other")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let mut visible: Vec<_> = dev.readdir(1).unwrap().into_iter().map(|e| String::from_utf8(e.name).unwrap()).collect();
        visible.sort();
        assert_eq!(visible, ["artifacts", "keep", "tmp", "yield"]);
        fs::create_dir(root.join("bin")).unwrap();
        fs::write(root.join("bin/makepad"), b"pinned").unwrap();
        fs::write(root.join("bin/private"), b"private").unwrap();
        let bin = dev.lookup(1, b"bin").unwrap();
        assert_eq!(bin.mode, S_IFDIR | 0o555);
        assert_eq!(dev.readdir(bin.ino).unwrap().len(), 1);
        assert_eq!(dev.lookup(bin.ino, b"private"), Err(EACCES));
        let tool = dev.lookup(bin.ino, b"makepad").unwrap();
        assert_eq!(tool.mode, S_IFREG | 0o555);
        dev.open(tool.ino).unwrap();
        assert_eq!(dev.read(tool.ino, 1, 4).unwrap(), b"inne");
        assert_eq!(dev.write(tool.ino, 0, b"edit"), Err(EROFS));
        assert_eq!(dev.setattr(tool.ino, FsSetAttr { size: Some(0), mode: Some(0o777), ..FsSetAttr::default() }), Err(EROFS));
        assert_eq!(dev.unlink(bin.ino, b"makepad"), Err(EROFS));
        assert_eq!(dev.create(bin.ino, b"cargo-makepad", 0o777), Err(EROFS));
        dev.release(tool.ino).unwrap();
        let hash = "ab".repeat(32);
        let archives = root.join(BUILD_ARCHIVES);
        fs::create_dir(&archives).unwrap();
        fs::write(archives.join(&hash), b"payload").unwrap();
        fs::write(archives.join("partial"), b"unfinished").unwrap();
        let dir = dev.lookup(1, b"archives").unwrap();
        assert_eq!(dir.mode, S_IFDIR | 0o555);
        assert_eq!(dev.readdir(dir.ino).unwrap().len(), 1);
        assert_eq!(dev.lookup(dir.ino, b"partial"), Err(EACCES));
        let input = dev.lookup(dir.ino, hash.as_bytes()).unwrap();
        assert_eq!(input.mode, S_IFREG | 0o444);
        assert_eq!(dev.read(input.ino, 1, 4).unwrap(), b"aylo");
        assert_eq!(dev.write(input.ino, 0, b"changed"), Err(EROFS));
        assert_eq!(dev.setattr(input.ino, FsSetAttr { mode: Some(0o644), ..FsSetAttr::default() }), Err(EROFS));
        let stamp = FsSetAttr { times: FsTimes::all(Some(FsTime::default())), ..FsSetAttr::default() };
        assert_eq!(dev.setattr(input.ino, stamp), Err(EROFS));
        assert_eq!(dev.unlink(dir.ino, hash.as_bytes()), Err(EROFS));
        assert_eq!(dev.create(dir.ino, "cd".repeat(32).as_bytes(), 0o644), Err(EROFS));
        assert_eq!(dev.lookup(1, b"log"), Err(EACCES));
        assert_eq!(dev.lookup(1, b"other"), Err(EACCES));
        assert_eq!(dev.create(1, b"told", 0), Err(EROFS));
        assert_eq!(dev.rmdir(1, b"tmp"), Err(EROFS));
        let signal = dev.lookup(1, b"yield").unwrap().ino;
        assert_eq!(dev.read(signal, 0, 8).unwrap(), b"stop");
        assert_eq!(dev.write(signal, 0, b"go"), Err(EROFS));
        assert_eq!(dev.truncate(signal, 0), Err(EROFS));
        assert_eq!(dev.unlink(1, b"yield"), Err(EROFS));
        let tmp = dev.lookup(1, b"tmp").unwrap().ino;
        let keep = dev.lookup(1, b"keep").unwrap().ino;
        assert!(dev.lookup(tmp, b"..").is_err());
        assert!(dev.create(tmp, b"../log", 0).is_err());
        assert!(dev.create(tmp, b"/log", 0).is_err());
        let file = dev.create(tmp, b"in", 0).unwrap().ino;
        dev.write(file, 0, b"okay").unwrap();
        assert_eq!(dev.rename(tmp, b"in", bin.ino, b"makepad", 0), Err(EROFS));
        assert_eq!(dev.rename(bin.ino, b"makepad", tmp, b"in", 0), Err(EROFS));
        assert_eq!(dev.rename(tmp, b"in", 1, b"yield", 0), Err(EROFS));
        assert_eq!(dev.rename(1, b"yield", tmp, b"in", 0), Err(EROFS));
        dev.rename(tmp, b"in", keep, b"out", 0).unwrap();
        mount.clone().bind(&root).unwrap();
        assert_eq!(dev.read(file, 0, 8).unwrap(), b"okay");
        assert_eq!(fs::read(root.join("keep/out")).unwrap(), b"okay");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("../log", root.join("tmp/control")).unwrap();
            symlink("../..", root.join("tmp/outside")).unwrap();
            fs::hard_link(root.join("log"), root.join("tmp/linked")).unwrap();
            for name in [b"control".as_slice(), b"outside", b"linked"] {
                assert_eq!(dev.lookup(tmp, name), Err(EACCES));
                assert_eq!(dev.unlink(tmp, name), Err(EACCES));
            }
            assert!(dev.readdir(tmp).unwrap().is_empty());
        }
        assert_eq!(fs::read(root.join("log")).unwrap(), b"private");
        mount.release();
        assert_eq!(dev.read(file, 0, 8), Err(ENOENT));
        fs::create_dir(root.join("other/tmp")).unwrap();
        mount.bind(&root.join("other")).unwrap();
        let mut next = mount.fs();
        assert_eq!(dev.lookup(1, b"tmp"), Err(ENOENT));
        let new_tmp = next.lookup(1, b"tmp").unwrap().ino;
        assert_ne!(new_tmp, tmp);
        next.create(new_tmp, b"in", 0).unwrap();
        assert_eq!(next.read(file, 0, 8), Err(ENOENT));
        assert_eq!(next.getattr(tmp), Err(ENOENT));
        mount.release();
        fs::remove_dir_all(&root).unwrap();
    }
}
