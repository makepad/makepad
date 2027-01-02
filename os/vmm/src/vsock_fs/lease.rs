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

/// Whether the guest may name `rel` at all.
pub(super) fn visible(rel: &Path) -> bool {
    rel.as_os_str().is_empty() || scratch(rel) || control(rel) || rel == Path::new("bin") || command(rel)
        || rel == Path::new(BUILD_ARCHIVES) || archive(rel)
}

pub(super) fn check_root(root: &Path, rel: &Path) -> Result<fs::Metadata, i32> {
    if !visible(rel) { return Err(EACCES); }
    host_meta(root)?.ok_or(ENOENT).and_then(|m| if m.is_dir() { Ok(m) } else { Err(EACCES) })
}

pub(super) fn check_entry(root: &Path, path: &Path) -> Result<Option<fs::Metadata>, i32> {
    // Neither links into hidden host files nor links out of the share are
    // valid. A missing leaf is fine for create and for a not-yet-sent tell.
    let Some(meta) = host_meta(path)? else { return Ok(None) };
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
    Ok(Some(meta))
}

#[derive(Default)]
struct Binding {
    inode_base: u64,
    fs: Option<WorkspaceFs>,
    limits: handles::LeaseLimits,
    /// Free and total bytes where the lease directories are, when the host can tell.
    host_space: Option<fn() -> Option<(u64, u64)>>,
}

/// One handle per boot or template clone. Linux can mount the empty root
/// before a job has a host-owned scratch directory.
#[derive(Clone, Default)]
pub struct LeaseMount(Arc<Mutex<Binding>>);

impl LeaseMount {
    #[cfg(test)]
    fn limited(limits: handles::LeaseLimits) -> Self {
        Self(Arc::new(Mutex::new(Binding { limits, ..Binding::default() })))
    }

    /// How the guest's `statfs` learns what the host has left: `query` gives free and total bytes.
    pub fn report_host_space(&self, query: fn() -> Option<(u64, u64)>) {
        self.0.lock().unwrap().host_space = Some(query);
    }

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
        fs.usage.limits = binding.limits;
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
        if self.jail.walk(&rel)?.1.is_some() || self.inos.contains_key(&rel) { return Err(EEXIST); }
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
    /// Only the guest changes names and attributes in the scratch folders. The host appends to
    /// the streams and fills the rest while the guest looks.
    fn cache_valid_s(&self, ino: u64) -> u64 {
        self.with(|fs| fs.path(ino).map(|p| u64::from(scratch(&p)))).unwrap_or(0)
    }

    fn stat_fs(&mut self) -> FsStat {
        let (limit, query, room, nodes) = {
            let binding = self.mount.0.lock().unwrap();
            let fs = binding.fs.as_ref().filter(|_| binding.inode_base == self.inode_base);
            let (room, nodes) = fs.map_or((0, MAX_INODES), |fs| (fs.usage.room(), fs.nodes.len()));
            (binding.limits.bytes, binding.host_space, room, nodes)
        };
        // The host's store has locks of its own: it is asked without the lease's.
        let (host_free, host_total) = query.and_then(|query| query()).unwrap_or((u64::MAX, u64::MAX));
        let bytes = limit.min(host_total);
        // What the lease may still add, or what the host has left if that is less. A guest that
        // removed files it did not write may add more than the limit, but no more is ever shown.
        FsStat { bytes, free: room.min(host_free).min(bytes), files: MAX_INODES as u64, files_free: MAX_INODES.saturating_sub(nodes) as u64 }
    }

    /// A lease has no hard links: the host cannot tell a second name the guest made from one that
    /// leads to a file outside of the lease, so it refuses every file with two (`check_entry`).
    /// `EPERM` is what `link(2)` says of such a file system, and callers copy instead.
    fn link(&mut self, ino: u64, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
        self.with(|fs| {
            let rel = fs.child(parent, name)?;
            fs.jail.writable(&rel)?;
            fs.jail.writable(&fs.path(ino)?)?;
            Err(EPERM)
        })
    }

    fn host_stream(&self, ino: u64) -> bool {
        self.with(|fs| fs.path(ino).map(|p| control(&p))).unwrap_or(false)
    }

    fn open(&mut self, ino: u64) -> Result<(), i32> {
        self.with(|fs| {
            let node = fs.nodes.get(&ino).ok_or(ENOENT)?;
            if node.guest_only() { return Err(EBADF); }
            let opens = node.opens.checked_add(1).ok_or(ENFILE)?;
            // Host streams follow the current name on every read. Only
            // scratch files can be kept open for guest changes.
            if matches!(node.backing, Backing::Host) && scratch(node.path.as_deref().ok_or(ENOENT)?) {
                let file = fs.open_scratch(ino)?;
                fs.hold(ino, file);
            }
            fs.nodes.get_mut(&ino).unwrap().opens = opens;
            Ok(())
        })
    }

    fn release(&mut self, ino: u64) -> Result<(), i32> {
        self.with(|fs| {
            let node = fs.nodes.get_mut(&ino).ok_or(ENOENT)?;
            node.opens = node.opens.checked_sub(1).ok_or(EBADF)?;
            if node.opens == 0 {
                fs.drop_handle(ino);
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
            if node.path.is_none() || !node.unsynced { return Ok(()); }
            if let Some(file) = fs.handle(ino)? { file.sync_all().map_err(|e| errno(&e))?; }
            fs.nodes.get_mut(&ino).unwrap().unsynced = false;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_mount(name: &str, limits: handles::LeaseLimits) -> (PathBuf, LeaseMount, LeaseFs, u64) {
        let root = std::env::temp_dir().join(format!("vmm-lease-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("tmp")).unwrap();
        let mount = LeaseMount::limited(limits);
        mount.bind(&root).unwrap();
        let mut dev = mount.fs();
        let tmp = dev.lookup(1, b"tmp").unwrap().ino;
        (root, mount, dev, tmp)
    }

    #[test]
    fn a_guest_holding_many_files_keeps_few_host_handles() {
        const CAP: usize = 48;
        let (root, mount, mut dev, tmp) = scratch_mount("handles", handles::LeaseLimits { files: CAP, ..Default::default() });
        let held = || mount.0.lock().unwrap().fs.as_ref().unwrap().usage.open_files();
        let name = |i: usize| format!("f{i}").into_bytes();
        let files: Vec<u64> = (0..1200).map(|i| {
            let ino = dev.create(tmp, &name(i), 0o644).unwrap().ino;
            dev.write(ino, 0, &name(i)).unwrap();
            assert!(held() <= CAP);
            ino
        }).collect();
        // Parked files read, grow and sync as if they had stayed open, also under a new name.
        dev.rename(tmp, b"f1", tmp, b"moved", 0).unwrap();
        for (i, &ino) in files.iter().enumerate() {
            dev.write(ino, 8, b"!").unwrap();
            assert!(dev.read(ino, 0, 64).unwrap().starts_with(&name(i)));
            assert!(held() <= CAP);
        }
        dev.flush(files[1]).unwrap();
        assert_eq!(dev.getattr(files[1]).unwrap().size, 9);
        // Unlinked or replaced while parked: still readable, and never closed behind the guest.
        dev.unlink(tmp, b"f2").unwrap();
        dev.rename(tmp, b"f3", tmp, b"f4", 0).unwrap();
        for i in 5..CAP + 3 { dev.unlink(tmp, &name(i)).unwrap(); }
        assert_eq!(dev.unlink(tmp, b"f1000"), Err(ENFILE));
        assert_eq!(dev.create(tmp, b"more", 0o644), Err(ENFILE));
        assert_eq!(held(), CAP);
        for i in [2, 4, CAP + 2] { assert!(dev.read(files[i], 0, 64).unwrap().starts_with(&name(i))); }
        for &ino in &files { dev.release(ino).unwrap(); }
        assert_eq!(held(), 0);
        dev.create(tmp, b"more", 0o644).unwrap();
        mount.release();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lease_past_its_bytes_gets_enospc_and_removal_gives_them_back() {
        let (root, mount, mut dev, tmp) = scratch_mount("bytes", handles::LeaseLimits { bytes: 1000, ..Default::default() });
        fs::write(root.join("tmp/host"), [0; 500]).unwrap();
        let a = dev.create(tmp, b"a", 0o644).unwrap().ino;
        dev.write(a, 0, &[1; 600]).unwrap();
        dev.write(a, 0, &[2; 600]).unwrap();
        assert_eq!(dev.write(a, 600, &[1; 401]), Err(ENOSPC));
        assert_eq!(dev.write(a, u64::MAX, b"x"), Err(EINVAL));
        assert_eq!(dev.truncate(a, 1001), Err(ENOSPC));
        assert_eq!(dev.truncate(a, 1000).unwrap().size, 1000);
        let b = dev.create(tmp, b"b", 0o644).unwrap().ino;
        assert_eq!(dev.write(b, 0, b"x"), Err(ENOSPC));
        // What the guest holds open is still there after the unlink, until it closes it.
        dev.unlink(tmp, b"a").unwrap();
        assert_eq!(dev.write(b, 0, b"x"), Err(ENOSPC));
        dev.release(a).unwrap();
        dev.write(b, 0, &[1; 1000]).unwrap();
        dev.release(b).unwrap();
        dev.unlink(tmp, b"host").unwrap();
        let c = dev.create(tmp, b"c", 0o644).unwrap().ino;
        dev.write(c, 0, &[1; 500]).unwrap();
        dev.release(c).unwrap();
        dev.rename(tmp, b"c", tmp, b"b", 0).unwrap();
        let d = dev.create(tmp, b"d", 0o644).unwrap().ino;
        dev.write(d, 0, &[1; 1000]).unwrap();
        assert_eq!(dev.truncate(d, 1001), Err(ENOSPC));
        mount.release();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lease_never_shows_more_free_than_it_holds_and_asks_the_host_unlocked() {
        thread_local!(static ASKED: std::cell::RefCell<Option<LeaseMount>> = const { std::cell::RefCell::new(None) });
        let (root, mount, mut dev, tmp) = scratch_mount("statfs", handles::LeaseLimits { bytes: 1000, ..Default::default() });
        let space = |dev: &mut LeaseFs| { let s = dev.stat_fs(); (s.free, s.bytes) };
        fs::write(root.join("tmp/host"), [0; 500]).unwrap();
        let a = dev.create(tmp, b"a", 0o644).unwrap().ino;
        dev.write(a, 0, &[1; 300]).unwrap();
        assert_eq!(space(&mut dev), (700, 1000));
        // The guest removes more than it wrote.
        dev.unlink(tmp, b"host").unwrap();
        assert_eq!(space(&mut dev), (1000, 1000));
        ASKED.set(Some(mount.clone()));
        mount.report_host_space(|| ASKED.with_borrow(|mount| {
            assert!(mount.as_ref().unwrap().0.try_lock().is_ok(), "the host is asked under the lease's lock");
            Some((900, 800))
        }));
        assert_eq!(space(&mut dev), (800, 800));
        mount.report_host_space(|| Some((200, 5000)));
        assert_eq!(space(&mut dev), (200, 1000));
        mount.release();
        assert_eq!(space(&mut dev), (0, 1000));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_scratch_name_costs_one_walk_and_keeps_its_inode() {
        let (root, mount, mut dev, tmp) = scratch_mount("walks", handles::LeaseLimits::default());
        let dir = dev.mkdir(tmp, b"d", 0o755).unwrap().ino;
        fn lookups<R>(change: impl FnOnce() -> R) -> (usize, R) {
            let before = HOST_LOOKUPS.get();
            let out = change();
            (HOST_LOOKUPS.get() - before, out)
        }
        // The lease root, `tmp`, `d`, and the name itself where the operation has to know what it is.
        assert_eq!(lookups(|| dev.lookup(dir, b"a")), (4, Err(ENOENT)));
        let (n, file) = lookups(|| dev.create(dir, b"a", 0o644).unwrap().ino);
        assert_eq!(n, 3);
        let unsynced = |ino| mount.0.lock().unwrap().fs.as_ref().unwrap().nodes[&ino].unsynced;
        assert_eq!(lookups(|| dev.write(file, 0, b"held")), (0, Ok(4)));
        assert!(unsynced(file));
        assert_eq!(lookups(|| dev.flush(file)), (0, Ok(())));
        assert!(!unsynced(file), "the next close has nothing to sync");
        assert_eq!(lookups(|| dev.rename(dir, b"a", dir, b"b", RENAME_NOREPLACE)), (8, Ok(())));
        assert_eq!(dev.lookup(dir, b"b").unwrap().ino, file);
        assert_eq!(dev.lookup(dir, b"a"), Err(ENOENT));
        assert_eq!(dev.read(file, 0, 8).unwrap(), b"held");
        assert_eq!(lookups(|| dev.unlink(dir, b"b")), (4, Ok(())));
        assert_eq!(lookups(|| dev.mkdir(dir, b"e", 0o755).is_ok()), (3, true));
        for i in 0..8 { fs::write(root.join(format!("tmp/d/{i}")), b"").unwrap(); }
        let (n, entries) = lookups(|| dev.readdir(dir).unwrap().len());
        assert_eq!((n, entries), (3 + 9, 9), "the folder once, then each entry");
        mount.release();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_that_is_a_host_link_is_never_followed_by_create() {
        let (root, mount, mut dev, tmp) = scratch_mount("planted", handles::LeaseLimits::default());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../log", root.join("tmp/dangling")).unwrap();
            assert_eq!(dev.create(tmp, b"dangling", 0o644), Err(EEXIST));
            assert_eq!(dev.mkdir(tmp, b"dangling", 0o755), Err(EEXIST));
            assert_eq!(dev.rename(tmp, b"dangling", tmp, b"mine", 0), Err(EACCES));
        }
        assert_eq!(dev.create(tmp, &[b'n'; 256], 0o644), Err(EACCES));
        assert!(!root.join("log").exists());
        mount.release();
        fs::remove_dir_all(&root).unwrap();
    }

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
