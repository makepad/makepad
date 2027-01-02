//! Port 5003 and virtio-fs `"workspace"`: the one host directory the guest may touch
//! (plan §3.5), the copy-on-write sandbox's share path (`cow_workspace::Workspace::share_path`).
//!
//! Every guest path goes through [`WorkspaceJail::resolve`]: workspace-relative, component by
//! component, no `..`, no absolute paths, and a host symlink only when its target resolves
//! inside the workspace. Lease scratch instead rejects all host links. Guest-created
//! symlinks and sockets exist only in the lease's inode table.
//!
//! - Data plane: [`WorkspaceFs`] is the [`FsBackend`] of the virtio-fs device; it maps inodes
//!   to workspace-relative paths, at most [`MAX_INODES`] of them. A lease also pins open
//!   files across unlink and replacement.
//! - Control plane, for guests without `virtiofs`: `MKWS` v1 frames on port 5003 (little
//!   endian, 36-byte header):
//!
//! ```text
//! magic "MKWS" | version u16 = 1 | op u16 | req_id u32 | status i32 | offset u64 |
//! len u32 | path_len u16 | pad u16 | data_len u32 | path (UTF-8) | data
//! ```
//!
//!   `op`: 1 Stat, 2 List, 3 ReadChunk (`len` bytes at `offset`), 4 WriteChunk (at
//!   `offset`), 5 Delete (a file or an empty directory), 6 FlushDiff (asks the host to show
//!   the diff gate). List pages: the request's `offset` is the first entry, the reply's
//!   where the next page starts (0 at the end). A reply carries `op | 0x8000`, the request's `req_id` and `status` 0 or a
//!   negative errno. Stat answers `"<d|f> <size> <mtime>"`, List one `"d <name>"` or
//!   `"f <size> <name>"` line per entry. Changes reach the user's repository only when they
//!   approve the sandbox's diff on the host.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::virtio_fs::{
    FsAttr, FsBackend, FsDirEntry, EBADF, EEXIST, EINVAL, EIO, EISDIR, ENAMETOOLONG, ENOENT, ENOSYS, ENOTDIR, ENOTEMPTY, EPERM, EROFS, FS_MAX_IO, FS_ROOT_INO, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFDIR,
    FsSetAttr, FsStat, FsTime, FsTimes, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK,
};
use crate::vsock_bridge::Service;

mod handles;
pub(crate) mod lease;

pub const EACCES: i32 = 13;
pub const ENFILE: i32 = 23;
pub const ENOSPC: i32 = 28;
pub const MAX_INODES: usize = 65_536;
const PATH_MAX: usize = 4096;
const NAME_MAX: usize = 255;

pub const MKWS_MAGIC: [u8; 4] = *b"MKWS";
pub const MKWS_VERSION: u16 = 1;
pub const MKWS_HEADER: usize = 36;
pub mod ws_op {
    pub const STAT: u16 = 1;
    pub const LIST: u16 = 2;
    pub const READ_CHUNK: u16 = 3;
    pub const WRITE_CHUNK: u16 = 4;
    pub const DELETE: u16 = 5;
    pub const FLUSH_DIFF: u16 = 6;
    pub const REPLY: u16 = 0x8000;
}

/// A positive errno for the guest (Linux numbering, whatever the host is).
fn errno(err: &io::Error) -> i32 {
    match err.kind() {
        io::ErrorKind::NotFound => ENOENT,
        io::ErrorKind::PermissionDenied => EACCES,
        io::ErrorKind::AlreadyExists => EEXIST,
        io::ErrorKind::NotADirectory => ENOTDIR,
        io::ErrorKind::IsADirectory => EISDIR,
        io::ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
        io::ErrorKind::InvalidInput => EINVAL,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ENOSPC,
        _ => EIO,
    }
}

/// The workspace root and the rule every guest path follows.
pub struct WorkspaceJail {
    root: PathBuf,
    read_only: bool,
    lease: bool,
}

impl WorkspaceJail {
    pub fn new(root: &Path, read_only: bool) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "the workspace is not a directory"));
        }
        Ok(Self { root, read_only, lease: false })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The host path of a workspace-relative guest path (`""` is the root). `EACCES` for an
    /// absolute path, a `..`, or a symlink whose target is outside the root (or missing).
    pub fn resolve(&self, rel: &Path) -> Result<PathBuf, i32> {
        self.walk(rel).map(|(path, _)| path)
    }

    /// [`resolve`](Self::resolve), and what is there now (`None`: nothing; a symlink as itself).
    /// Each component costs one host lookup, and none below the first that is missing, so an
    /// operation walks a path once and works from what it got.
    fn walk(&self, rel: &Path) -> Result<(PathBuf, Option<fs::Metadata>), i32> {
        if rel.as_os_str().len() > PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let mut path = self.root.clone();
        let mut meta = if self.lease { Some(lease::check_root(&path, rel)?) } else { host_meta(&path)? };
        for component in rel.components() {
            match component {
                Component::Normal(name) if name.len() > NAME_MAX => return Err(ENAMETOOLONG),
                Component::Normal(name) => {
                    path.push(name);
                    if meta.is_none() { continue; }
                    meta = if self.lease { lease::check_entry(&self.root, &path)? } else { host_meta(&path)? };
                    if meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
                        let target = fs::canonicalize(&path).map_err(|_| EACCES)?;
                        if !target.starts_with(&self.root) {
                            return Err(EACCES);
                        }
                    }
                }
                Component::CurDir => {}
                Component::RootDir | Component::ParentDir | Component::Prefix(_) => return Err(EACCES),
            }
        }
        Ok((path, meta))
    }

    /// The host path of a name the caller is about to make with a call that fails when the name
    /// is taken, by a link too. So only its folder is looked up.
    fn resolve_new(&self, rel: &Path) -> Result<PathBuf, i32> {
        let (Some(dir), Some(name)) = (rel.parent(), rel.file_name()) else { return Err(EACCES) };
        if name.len() > NAME_MAX || rel.as_os_str().len() > PATH_MAX { return Err(ENAMETOOLONG); }
        Ok(self.resolve(dir)?.join(name))
    }

    /// What `rel` names, through a symlink inside the workspace.
    fn stat(&self, rel: &Path) -> Result<fs::Metadata, i32> {
        match self.walk(rel)? {
            (path, Some(m)) if m.file_type().is_symlink() => fs::metadata(path).map_err(|e| errno(&e)),
            (_, meta) => meta.ok_or(ENOENT),
        }
    }

    fn writable(&self, rel: &Path) -> Result<(), i32> {
        if self.read_only || self.lease && (!lease::scratch(rel) || rel.components().count() < 2) { Err(EROFS) } else { Ok(()) }
    }

    fn read_at(&self, rel: &Path, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut file = fs::File::open(self.resolve(rel)?).map_err(|e| errno(&e))?;
        read_file(&mut file, offset, size)
    }

    fn write_at(&self, rel: &Path, offset: u64, data: &[u8], create: bool) -> Result<u32, i32> {
        self.writable(rel)?;
        let path = self.resolve(rel)?;
        let mut file = OpenOptions::new().write(true).create(create).truncate(false).open(path).map_err(|e| errno(&e))?;
        write_file(&mut file, offset, data)
    }

    /// Removes the name and answers with what it was.
    fn remove(&self, rel: &Path, dir: Option<bool>) -> Result<fs::Metadata, i32> {
        self.writable(rel)?;
        if rel.components().next().is_none() {
            return Err(EACCES);
        }
        let (path, meta) = self.walk(rel)?;
        let meta = meta.ok_or(ENOENT)?;
        match (dir, meta.is_dir()) {
            (Some(false), true) => return Err(EISDIR),
            (Some(true), false) => return Err(ENOTDIR),
            (_, true) => fs::remove_dir(&path),
            (_, false) => fs::remove_file(&path),
        }.map_err(|e| errno(&e))?;
        Ok(meta)
    }
}

#[cfg(test)]
thread_local! {
    /// Host lookups `host_meta` made on this thread.
    static HOST_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What the host has at `path` itself, `None` when there is nothing.
fn host_meta(path: &Path) -> Result<Option<fs::Metadata>, i32> {
    #[cfg(test)]
    HOST_LOOKUPS.set(HOST_LOOKUPS.get() + 1);
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(errno(&e)),
    }
}

fn read_file(file: &mut fs::File, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
    file.seek(SeekFrom::Start(offset)).map_err(|e| errno(&e))?;
    let mut data = Vec::new();
    file.take(u64::from(size.min(FS_MAX_IO))).read_to_end(&mut data).map_err(|e| errno(&e))?;
    Ok(data)
}

fn write_file(file: &mut fs::File, offset: u64, data: &[u8]) -> Result<u32, i32> {
    file.seek(SeekFrom::Start(offset)).map_err(|e| errno(&e))?;
    file.write_all(data).map_err(|e| errno(&e))?;
    Ok(data.len() as u32)
}

fn mtime(meta: &fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

#[derive(Default)]
enum Backing {
    #[default]
    Host,
    Open(fs::File),
    /// Open in the guest, with the host's handle given up for now.
    Parked,
    Socket,
    Symlink(Box<[u8]>),
}

#[derive(Default)]
struct Inode {
    path: Option<PathBuf>,
    lookups: u64,
    opens: u64,
    backing: Backing,
    /// When an open handle was last used, as `handles::Usage` counts.
    used: u64,
    // Guest-only permission bits. The host must still be able to collect and
    // remove outputs even if a guest changes them to mode 000.
    mode: Option<u32>,
    // Transient host files need not support futimens. Keep only the guest's
    // overrides, so unstamped files still follow the backing filesystem.
    times: Option<Box<FsTimes<Option<FsTime>>>>,
    /// Made or written since the host last synced it. A host may keep what is written in memory
    /// until then, so the guest's close, which reports errors, has to sync; a reader's does not.
    unsynced: bool,
}

impl Inode {
    fn times(&self, base: FsTimes) -> FsTimes {
        let Some(t) = &self.times else { return base };
        FsTimes { atime: t.atime.unwrap_or(base.atime), mtime: t.mtime.unwrap_or(base.mtime), ctime: t.ctime.unwrap_or(base.ctime) }
    }

    fn written(&mut self) {
        self.unsynced = true;
        if let Some(t) = &mut self.times {
            t.mtime = None;
            t.ctime = None;
            if t.atime.is_none() { self.times = None; }
        }
    }

    fn guest_only(&self) -> bool {
        matches!(self.backing, Backing::Socket | Backing::Symlink(_))
    }

    fn guest_attr(&self, ino: u64) -> Option<FsAttr> {
        let (kind, size) = match &self.backing {
            Backing::Socket => (S_IFSOCK, 0),
            Backing::Symlink(target) => (S_IFLNK, target.len() as u64),
            _ => return None,
        };
        let mode = kind | self.mode.unwrap_or(0o644);
        Some(FsAttr { ino, size, mode, nlink: u32::from(self.path.is_some()), times: self.times(FsTimes::default()) })
    }

    fn set_mode(&mut self, mode: u32, dir: bool) {
        let bits = mode & 0o777;
        let default = if dir { 0o755 } else { 0o644 };
        self.mode = (bits != default).then_some(bits);
    }
}

/// Inode numbers are never recycled, including across bindings of a lease.
pub struct WorkspaceFs {
    jail: Arc<WorkspaceJail>,
    last_ino: u64,
    nodes: HashMap<u64, Inode>,
    inos: BTreeMap<PathBuf, u64>,
    usage: handles::Usage,
}

impl WorkspaceFs {
    pub fn new(jail: Arc<WorkspaceJail>) -> Self {
        let root = PathBuf::new();
        let node = Inode { path: Some(root.clone()), ..Inode::default() };
        Self { jail, last_ino: FS_ROOT_INO, nodes: HashMap::from([(FS_ROOT_INO, node)]), inos: BTreeMap::from([(root, FS_ROOT_INO)]), usage: handles::Usage::default() }
    }

    fn path(&self, ino: u64) -> Result<PathBuf, i32> {
        self.nodes.get(&ino).and_then(|n| n.path.clone()).ok_or(ENOENT)
    }

    fn child(&self, parent: u64, name: &[u8]) -> Result<PathBuf, i32> {
        let name = std::str::from_utf8(name).map_err(|_| EINVAL)?;
        if crate::virtio_fs::check_name(name.as_bytes()).is_err() {
            return Err(EACCES);
        }
        if self.nodes.get(&parent).ok_or(ENOENT)?.guest_only() { return Err(ENOTDIR); }
        Ok(self.path(parent)?.join(name))
    }

    fn guest_ino(&self, rel: &Path) -> Option<u64> {
        if !self.jail.lease { return None; }
        self.inos.get(rel).copied().filter(|ino| self.nodes[ino].guest_only())
    }

    fn guest_children<'a>(&'a self, rel: &'a Path) -> impl Iterator<Item = (&'a Path, FsAttr)> {
        self.inos.range(rel.to_path_buf()..).take_while(move |(path, _)| path.starts_with(rel))
            .filter(move |(path, _)| path.parent() == Some(rel))
            .filter_map(move |(path, &ino)| self.nodes[&ino].guest_attr(ino).map(|a| (path.as_path(), a)))
    }

    fn check_space(&self) -> Result<(), i32> {
        if self.nodes.len() >= MAX_INODES || self.last_ino == u64::MAX { Err(ENFILE) } else { Ok(()) }
    }

    fn ino(&mut self, rel: &Path) -> Result<u64, i32> {
        if let Some(&ino) = self.inos.get(rel) {
            return Ok(ino);
        }
        self.check_space()?;
        self.last_ino += 1;
        let ino = self.last_ino;
        self.nodes.insert(ino, Inode { path: Some(rel.to_path_buf()), ..Inode::default() });
        self.inos.insert(rel.to_path_buf(), ino);
        Ok(ino)
    }

    fn detach(&mut self, rel: &Path) {
        let Some(ino) = self.inos.remove(rel) else { return };
        self.nodes.get_mut(&ino).unwrap().path = None;
        self.pin(ino);
        self.reap(ino);
    }

    fn directory_changed(&mut self, parent: u64, guest_only: bool) {
        if !self.jail.lease { return; }
        let node = self.nodes.get_mut(&parent).unwrap();
        if guest_only {
            // A virtual name changes the directory without a backing write.
            let t = node.times.get_or_insert_with(Box::default);
            t.mtime = Some(FsTime::from(SystemTime::now()));
            t.ctime = t.mtime;
        } else {
            node.written();
        }
    }

    fn entry(&mut self, rel: &Path, meta: &fs::Metadata, mode: Option<u32>, file: Option<fs::File>) -> Result<FsAttr, i32> {
        let ino = self.ino(rel)?;
        let node = self.nodes.get_mut(&ino).unwrap();
        node.lookups = node.lookups.saturating_add(1);
        if self.jail.lease {
            if let Some(mode) = mode {
                node.set_mode(mode, meta.is_dir());
            }
            if let Some(file) = file {
                node.opens = 1;
                node.unsynced = true;
                self.hold(ino, file);
            }
        }
        Ok(self.attr(ino, meta))
    }

    fn attr(&self, ino: u64, meta: &fs::Metadata) -> FsAttr {
        let node = &self.nodes[&ino];
        let host = node.path.as_deref().filter(|path| self.jail.lease && !lease::scratch(path));
        let mode = if meta.is_dir() {
            S_IFDIR | if host.is_some() { 0o555 } else { node.mode.unwrap_or(0o755) }
        } else if let Some(path) = host {
            S_IFREG | if lease::command(path) { 0o555 } else { 0o444 }
        } else {
            S_IFREG | node.mode.unwrap_or(0o644)
        };
        let nlink = if node.path.is_none() { 0 } else if meta.is_dir() { 2 } else { 1 };
        let times = node.times(FsTimes::all(meta.modified().map(FsTime::from).unwrap_or_default()));
        FsAttr { ino, size: meta.len(), mode, nlink, times }
    }
}

impl FsBackend for WorkspaceFs {
    fn read_only(&self) -> bool {
        self.jail.read_only()
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
        let rel = self.child(parent, name)?;
        if let Some(ino) = self.guest_ino(&rel) {
            let node = self.nodes.get_mut(&ino).unwrap();
            node.lookups = node.lookups.saturating_add(1);
            return self.getattr(ino);
        }
        let meta = self.jail.stat(&rel)?;
        self.entry(&rel, &meta, None, None)
    }

    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
        let node = self.nodes.get(&ino).ok_or(ENOENT)?;
        let meta = match &node.backing {
            Backing::Open(file) => file.metadata().map_err(|e| errno(&e))?,
            Backing::Host | Backing::Parked => self.jail.stat(&self.path(ino)?)?,
            _ => return node.guest_attr(ino).ok_or(EIO),
        };
        Ok(self.attr(ino, &meta))
    }

    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        if let Some(file) = self.handle(ino)? {
            return read_file(file, offset, size);
        }
        let path = self.path(ino)?;
        if self.jail.lease && lease::scratch(&path) { return Err(EBADF); }
        self.jail.read_at(&path, offset, size)
    }

    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
        if self.nodes.get(&ino).ok_or(ENOENT)?.guest_only() { return Err(ENOTDIR); }
        let rel = self.path(ino)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.jail.resolve(&rel)?).map_err(|e| errno(&e))? {
            let entry = entry.map_err(|e| errno(&e))?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            let child = rel.join(&name);
            if self.jail.lease && (!lease::visible(&child) || lease::check_entry(&self.jail.root, &entry.path()).is_err() || self.guest_ino(&child).is_some()) {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            // Plain READDIR grants no lookup reference and gets no FORGET.
            let ino = if self.jail.lease { self.inos.get(&child).copied().unwrap_or(u64::MAX) } else { self.ino(&child)? };
            entries.push(FsDirEntry { ino, name: name.into_bytes(), kind: if is_dir { S_IFDIR } else { S_IFREG } });
        }
        if self.jail.lease && lease::scratch(&rel) {
            for (path, attr) in self.guest_children(&rel) {
                let name = path.file_name().and_then(|s| s.to_str()).ok_or(EIO)?;
                entries.push(FsDirEntry { ino: attr.ino, name: name.as_bytes().to_vec(), kind: attr.mode & S_IFMT });
            }
        }
        Ok(entries)
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        let end = offset.checked_add(data.len() as u64).ok_or(EINVAL)?;
        if let Some(count) = self.on_handle(ino, end, |file| write_file(file, offset, data))? {
            if count != 0 { self.nodes.get_mut(&ino).unwrap().written(); }
            return Ok(count);
        }
        let path = self.path(ino)?;
        if self.jail.lease {
            self.jail.writable(&path)?;
            return Err(EBADF);
        }
        self.jail.write_at(&path, offset, data, false)
    }

    fn create(&mut self, parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
        let rel = self.child(parent, name)?;
        self.jail.writable(&rel)?;
        if self.guest_ino(&rel).is_some() { return Err(EEXIST); }
        let path = self.jail.resolve_new(&rel)?;
        self.check_space()?;
        if self.jail.lease { self.reserve_handle()?; }
        let file = OpenOptions::new().read(self.jail.lease).write(true).create_new(true).open(path).map_err(|e| errno(&e))?;
        self.directory_changed(parent, false);
        let meta = file.metadata().map_err(|e| errno(&e))?;
        self.entry(&rel, &meta, Some(mode), Some(file))
    }

    fn mkdir(&mut self, parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
        let rel = self.child(parent, name)?;
        self.jail.writable(&rel)?;
        if self.guest_ino(&rel).is_some() { return Err(EEXIST); }
        let path = self.jail.resolve_new(&rel)?;
        self.check_space()?;
        fs::create_dir(&path).map_err(|e| errno(&e))?;
        self.directory_changed(parent, false);
        let meta = fs::metadata(path).map_err(|e| errno(&e))?;
        self.entry(&rel, &meta, Some(mode), None)
    }

    fn unlink(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        let rel = self.child(parent, name)?;
        let guest = self.guest_ino(&rel).is_some();
        if !guest {
            self.keep_open(&rel)?;
            let meta = self.jail.remove(&rel, Some(false))?;
            self.usage.resized(self.freed_by_removing(&rel, Some(&meta)), 0);
        }
        self.directory_changed(parent, guest);
        self.detach(&rel);
        Ok(())
    }

    fn rmdir(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        let rel = self.child(parent, name)?;
        self.jail.writable(&rel)?;
        if self.guest_ino(&rel).is_some() { return Err(ENOTDIR); }
        if self.jail.lease && self.guest_children(&rel).next().is_some() { return Err(ENOTEMPTY); }
        self.jail.remove(&rel, Some(true))?;
        self.directory_changed(parent, false);
        self.detach(&rel);
        Ok(())
    }

    fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: u32) -> Result<(), i32> {
        if flags == RENAME_EXCHANGE {
            return Err(ENOSYS);
        }
        if flags != 0 && flags != RENAME_NOREPLACE {
            return Err(EINVAL);
        }
        let old_rel = self.child(parent, name)?;
        let new_rel = self.child(new_parent, new_name)?;
        self.jail.writable(&old_rel)?;
        self.jail.writable(&new_rel)?;
        let (old_path, old_meta) = self.jail.walk(&old_rel)?;
        let (new_path, new_meta) = self.jail.walk(&new_rel)?;
        let guest = self.guest_ino(&old_rel).is_some();
        let victim = self.guest_ino(&new_rel).is_some();
        let dir = !guest && old_meta.ok_or(ENOENT)?.is_dir();
        if flags == RENAME_NOREPLACE && (victim || new_meta.is_some()) {
            return Err(EEXIST);
        }
        if old_rel == new_rel {
            return Ok(());
        }
        // A file the new name replaces.
        self.keep_open(&new_rel)?;
        let freed = self.freed_by_removing(&new_rel, new_meta.as_ref());
        if guest {
            if self.getattr(new_parent)?.mode & S_IFMT != S_IFDIR { return Err(ENOTDIR); }
            if !victim {
                match new_meta {
                    Some(m) if m.is_dir() => return Err(EISDIR),
                    Some(_) => fs::remove_file(&new_path).map_err(|e| errno(&e))?,
                    None => {}
                }
            }
        } else {
            if dir && victim { return Err(ENOTDIR); }
            if dir && self.jail.lease && self.guest_children(&new_rel).next().is_some() { return Err(ENOTEMPTY); }
            fs::rename(&old_path, &new_path).map_err(|e| errno(&e))?;
        }
        self.usage.resized(freed, 0);
        self.directory_changed(parent, guest);
        if parent != new_parent { self.directory_changed(new_parent, guest); }
        let mut updates = Vec::new();
        // PathBuf orders components, so only this subtree needs visiting.
        for (p, &ino) in self.inos.range(old_rel.clone()..) {
            let Ok(suffix) = p.strip_prefix(&old_rel) else { break };
            let moved = if suffix.as_os_str().is_empty() { new_rel.clone() } else { new_rel.join(suffix) };
            updates.push((ino, p.clone(), moved));
        }
        self.detach(&new_rel);
        for (_, old_p, _) in &updates {
            self.inos.remove(old_p);
        }
        for (ino, _, moved) in updates {
            self.nodes.get_mut(&ino).unwrap().path = Some(moved.clone());
            self.inos.insert(moved, ino);
        }
        Ok(())
    }

    fn truncate(&mut self, ino: u64, size: u64) -> Result<FsAttr, i32> {
        if self.nodes.get(&ino).ok_or(ENOENT)?.guest_only() { return Err(EINVAL); }
        let set_len = |file: &mut fs::File| file.set_len(size).map_err(|e| errno(&e));
        if self.on_handle(ino, size, set_len)?.is_none() {
            let rel = self.path(ino)?;
            self.jail.writable(&rel)?;
            let mut file = OpenOptions::new().write(true).open(self.jail.resolve(&rel)?).map_err(|e| errno(&e))?;
            if self.jail.lease { self.usage.grow(&mut file, size, set_len)?; } else { set_len(&mut file)?; }
        }
        self.nodes.get_mut(&ino).unwrap().written();
        self.getattr(ino)
    }
}

/// One `MKWS` frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WsFrame {
    pub op: u16,
    pub req_id: u32,
    pub status: i32,
    pub offset: u64,
    pub len: u32,
    pub path: String,
    pub data: Vec<u8>,
}

impl WsFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MKWS_HEADER + self.path.len() + self.data.len());
        out.extend_from_slice(&MKWS_MAGIC);
        out.extend_from_slice(&MKWS_VERSION.to_le_bytes());
        out.extend_from_slice(&self.op.to_le_bytes());
        out.extend_from_slice(&self.req_id.to_le_bytes());
        out.extend_from_slice(&self.status.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&(self.path.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&(self.data.len() as u32).to_le_bytes());
        out.extend_from_slice(self.path.as_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    /// One frame from the front of `buf` and the bytes it took; `Ok(None)` for more bytes.
    /// The header is checked as soon as it is there.
    pub fn parse(buf: &[u8]) -> Result<Option<(WsFrame, usize)>, &'static str> {
        if buf.len() < MKWS_HEADER {
            return Ok(None);
        }
        let u16_at = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
        if buf[0..4] != MKWS_MAGIC || u16_at(4) != MKWS_VERSION {
            return Err("not an MKWS v1 frame");
        }
        let (path_len, data_len) = (usize::from(u16_at(28)), u32_at(32) as usize);
        if path_len > PATH_MAX || data_len > FS_MAX_IO as usize {
            return Err("MKWS frame over its bounds");
        }
        let total = MKWS_HEADER + path_len + data_len;
        if buf.len() < total {
            return Ok(None);
        }
        let path = std::str::from_utf8(&buf[MKWS_HEADER..MKWS_HEADER + path_len]).map_err(|_| "MKWS path is not UTF-8")?;
        let offset = u64::from(u32_at(16)) | (u64::from(u32_at(20)) << 32);
        let frame = WsFrame { op: u16_at(6), req_id: u32_at(8), status: u32_at(12) as i32, offset, len: u32_at(24), path: path.to_string(), data: buf[MKWS_HEADER + path_len..total].to_vec() };
        Ok(Some((frame, total)))
    }
}

/// The workspace as the VM sees it, on both planes.
pub struct WorkspaceBridge {
    jail: Arc<WorkspaceJail>,
    flush_requested: AtomicBool,
}

impl WorkspaceBridge {
    /// `share_path`: the sandbox the guest works in (never the user's repository itself
    /// unless the user chose direct mode).
    pub fn new(share_path: &Path, read_only: bool) -> io::Result<Self> {
        Ok(Self { jail: Arc::new(WorkspaceJail::new(share_path, read_only)?), flush_requested: AtomicBool::new(false) })
    }

    pub fn jail(&self) -> &WorkspaceJail {
        &self.jail
    }

    /// The virtio-fs backend over the same root.
    pub fn fs_backend(&self) -> WorkspaceFs {
        WorkspaceFs::new(self.jail.clone())
    }

    /// Whether the guest asked for the diff gate since the last call.
    pub fn take_flush_request(&self) -> bool {
        self.flush_requested.swap(false, Ordering::AcqRel)
    }

    /// Answers one request.
    pub fn handle(&self, req: &WsFrame) -> WsFrame {
        let path = Path::new(&req.path);
        let mut next_offset = 0;
        let result: Result<Vec<u8>, i32> = match req.op {
            ws_op::STAT => self.jail.stat(path).map(|m| {
                let kind = if m.is_dir() { 'd' } else { 'f' };
                format!("{kind} {} {}", m.len(), mtime(&m)).into_bytes()
            }),
            ws_op::LIST => self.list(path, req.offset).map(|(data, next)| {
                next_offset = next;
                data
            }),
            ws_op::READ_CHUNK => self.jail.read_at(path, req.offset, req.len),
            ws_op::WRITE_CHUNK => self.jail.write_at(path, req.offset, &req.data, true).map(|n| n.to_string().into_bytes()),
            ws_op::DELETE => self.jail.remove(path, None).map(|_| Vec::new()),
            ws_op::FLUSH_DIFF => {
                self.flush_requested.store(true, Ordering::Release);
                Ok(Vec::new())
            }
            _ => Err(EINVAL),
        };
        let (status, data) = match result {
            Ok(data) => (0, data),
            Err(errno) => (-errno, Vec::new()),
        };
        WsFrame { op: req.op | ws_op::REPLY, req_id: req.req_id, status, offset: next_offset, data, ..WsFrame::default() }
    }

    /// Entries from index `start` (names sorted) until one reply frame is full; the reply's
    /// `offset` is where the next page starts, 0 when the listing is complete.
    fn list(&self, path: &Path, start: u64) -> Result<(Vec<u8>, u64), i32> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.jail.resolve(path)?).map_err(|e| errno(&e))? {
            let entry = entry.map_err(|e| errno(&e))?;
            if let (Some(name), Ok(meta)) = (entry.file_name().to_str().map(str::to_string), entry.metadata()) {
                names.push((name, meta));
            }
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = String::new();
        for (index, (name, meta)) in names.iter().enumerate().skip(start as usize) {
            let line = if meta.is_dir() { format!("d {name}\n") } else { format!("f {} {name}\n", meta.len()) };
            if out.len() + line.len() > FS_MAX_IO as usize {
                return Ok((out.into_bytes(), index as u64));
            }
            out.push_str(&line);
        }
        Ok((out.into_bytes(), 0))
    }

    pub(crate) fn service(self: &Arc<Self>) -> Box<dyn Service> {
        Box::new(WorkspaceService { bridge: self.clone(), buf: Vec::new() })
    }
}

struct WorkspaceService {
    bridge: Arc<WorkspaceBridge>,
    buf: Vec<u8>,
}

impl Service for WorkspaceService {
    fn on_data(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        self.buf.extend_from_slice(data);
        while let Some((frame, used)) = WsFrame::parse(&self.buf)? {
            self.buf.drain(..used);
            out.extend_from_slice(&self.bridge.handle(&frame).encode());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_fs_rename_updates_inodes_and_checks_flags() {
        let root = std::env::temp_dir().join(format!("makepad-vmm-ws-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let jail = Arc::new(WorkspaceJail::new(&root, false).unwrap());
        let mut ws = WorkspaceFs::new(jail);
        assert!(!ws.read_only());

        let dir = ws.mkdir(FS_ROOT_INO, b"dir", 0o755).unwrap();
        let file = ws.create(dir.ino, b"a.txt", 0o644).unwrap();
        ws.write(file.ino, 0, b"hello").unwrap();

        ws.rename(dir.ino, b"a.txt", dir.ino, b"b.txt", RENAME_NOREPLACE).unwrap();
        assert_eq!(ws.lookup(dir.ino, b"a.txt"), Err(ENOENT));
        assert_eq!(ws.lookup(dir.ino, b"b.txt").unwrap().ino, file.ino);
        assert_eq!(ws.read(file.ino, 0, 16).unwrap(), b"hello");

        let other = ws.create(FS_ROOT_INO, b"keep.txt", 0o644).unwrap();
        assert_eq!(ws.rename(dir.ino, b"b.txt", FS_ROOT_INO, b"keep.txt", RENAME_NOREPLACE), Err(EEXIST));
        assert_eq!(ws.rename(dir.ino, b"b.txt", FS_ROOT_INO, b"keep.txt", RENAME_EXCHANGE), Err(ENOSYS));

        let sibling = ws.create(FS_ROOT_INO, b"dir.txt", 0o644).unwrap();
        let nested = ws.mkdir(dir.ino, b"sub", 0o755).unwrap();
        let inner = ws.create(nested.ino, b"more", 0o644).unwrap();
        ws.rename(FS_ROOT_INO, b"dir", FS_ROOT_INO, b"moved", 0).unwrap();
        assert_eq!(ws.lookup(FS_ROOT_INO, b"moved").unwrap().ino, dir.ino);
        assert_eq!(ws.lookup(FS_ROOT_INO, b"dir.txt").unwrap().ino, sibling.ino);
        assert_eq!(ws.lookup(nested.ino, b"more").unwrap().ino, inner.ino);
        assert_eq!(ws.read(file.ino, 0, 16).unwrap(), b"hello");

        ws.rename(dir.ino, b"b.txt", FS_ROOT_INO, b"keep.txt", 0).unwrap();
        assert_eq!(ws.lookup(FS_ROOT_INO, b"keep.txt").unwrap().ino, file.ino);
        assert_ne!(file.ino, other.ino);

        let ro = Arc::new(WorkspaceJail::new(&root, true).unwrap());
        let mut ro_ws = WorkspaceFs::new(ro);
        assert!(ro_ws.read_only());
        assert_eq!(ro_ws.rename(FS_ROOT_INO, b"keep.txt", FS_ROOT_INO, b"x.txt", 0), Err(EROFS));

        let _ = fs::remove_dir_all(&root);
    }
}
