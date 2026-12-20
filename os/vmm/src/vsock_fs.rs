//! Port 5003 and virtio-fs `"workspace"`: the one host directory the guest may touch
//! (plan §3.5), the copy-on-write sandbox's share path (`cow_workspace::Workspace::share_path`).
//!
//! Every guest path goes through [`WorkspaceJail::resolve`]: workspace-relative, component by
//! component, no `..`, no absolute paths, and a symlink only when its target resolves inside
//! the root. The guest cannot create symlinks (neither plane has the operation), so the only
//! links are those the user's tree already holds.
//!
//! - Data plane: [`WorkspaceFs`] is the [`FsBackend`] of the virtio-fs device; it maps inodes
//!   to workspace-relative paths, at most [`MAX_INODES`] of them (the device never forgets
//!   one, so the table is bounded against a guest that walks without end).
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

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::virtio_fs::{
    FsAttr, FsBackend, FsDirEntry, EEXIST, EINVAL, EIO, EISDIR, ENAMETOOLONG, ENOENT, ENOSYS, ENOTDIR, ENOTEMPTY, EROFS, FS_MAX_IO, FS_ROOT_INO, RENAME_EXCHANGE, RENAME_NOREPLACE, S_IFDIR,
    S_IFREG,
};
use crate::vsock_bridge::Service;

pub const EACCES: i32 = 13;
pub const ENFILE: i32 = 23;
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
        _ => EIO,
    }
}

/// The workspace root and the rule every guest path follows.
pub struct WorkspaceJail {
    root: PathBuf,
    read_only: bool,
}

impl WorkspaceJail {
    pub fn new(root: &Path, read_only: bool) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "the workspace is not a directory"));
        }
        Ok(Self { root, read_only })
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
        if rel.as_os_str().len() > PATH_MAX {
            return Err(ENAMETOOLONG);
        }
        let mut path = self.root.clone();
        for component in rel.components() {
            match component {
                Component::Normal(name) if name.len() > NAME_MAX => return Err(ENAMETOOLONG),
                Component::Normal(name) => {
                    path.push(name);
                    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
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
        Ok(path)
    }

    fn writable(&self) -> Result<(), i32> {
        if self.read_only { Err(EROFS) } else { Ok(()) }
    }

    fn read_at(&self, rel: &Path, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut file = fs::File::open(self.resolve(rel)?).map_err(|e| errno(&e))?;
        file.seek(SeekFrom::Start(offset)).map_err(|e| errno(&e))?;
        let mut data = Vec::new();
        file.take(u64::from(size.min(FS_MAX_IO))).read_to_end(&mut data).map_err(|e| errno(&e))?;
        Ok(data)
    }

    fn write_at(&self, rel: &Path, offset: u64, data: &[u8], create: bool) -> Result<u32, i32> {
        self.writable()?;
        let path = self.resolve(rel)?;
        let mut file = OpenOptions::new().write(true).create(create).truncate(false).open(path).map_err(|e| errno(&e))?;
        file.seek(SeekFrom::Start(offset)).map_err(|e| errno(&e))?;
        file.write_all(data).map_err(|e| errno(&e))?;
        Ok(data.len() as u32)
    }

    fn remove(&self, rel: &Path, dir: Option<bool>) -> Result<(), i32> {
        self.writable()?;
        if rel.components().next().is_none() {
            return Err(EACCES);
        }
        let path = self.resolve(rel)?;
        let is_dir = fs::symlink_metadata(&path).map_err(|e| errno(&e))?.is_dir();
        match (dir, is_dir) {
            (Some(false), true) => Err(EISDIR),
            (Some(true), false) => Err(ENOTDIR),
            (_, true) => fs::remove_dir(&path).map_err(|e| errno(&e)),
            (_, false) => fs::remove_file(&path).map_err(|e| errno(&e)),
        }
    }
}

fn mtime(meta: &fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

/// The virtio-fs backend: inodes are workspace-relative paths.
pub struct WorkspaceFs {
    jail: Arc<WorkspaceJail>,
    paths: Vec<PathBuf>,
    inos: HashMap<PathBuf, u64>,
}

impl WorkspaceFs {
    pub fn new(jail: Arc<WorkspaceJail>) -> Self {
        let root = PathBuf::new();
        Self { jail, paths: vec![root.clone()], inos: HashMap::from([(root, FS_ROOT_INO)]) }
    }

    fn path(&self, ino: u64) -> Result<PathBuf, i32> {
        let index = usize::try_from(ino.wrapping_sub(FS_ROOT_INO)).map_err(|_| ENOENT)?;
        self.paths.get(index).cloned().ok_or(ENOENT)
    }

    fn child(&self, parent: u64, name: &[u8]) -> Result<PathBuf, i32> {
        let name = std::str::from_utf8(name).map_err(|_| EINVAL)?;
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
            return Err(EACCES);
        }
        Ok(self.path(parent)?.join(name))
    }

    fn ino(&mut self, rel: &Path) -> Result<u64, i32> {
        if let Some(&ino) = self.inos.get(rel) {
            return Ok(ino);
        }
        if self.paths.len() >= MAX_INODES {
            return Err(ENFILE);
        }
        self.paths.push(rel.to_path_buf());
        let ino = self.paths.len() as u64;
        self.inos.insert(rel.to_path_buf(), ino);
        Ok(ino)
    }

    fn attr(&mut self, rel: &Path) -> Result<FsAttr, i32> {
        let meta = fs::metadata(self.jail.resolve(rel)?).map_err(|e| errno(&e))?;
        let mode = if meta.is_dir() { S_IFDIR | 0o755 } else { S_IFREG | 0o644 };
        let nlink = if meta.is_dir() { 2 } else { 1 };
        Ok(FsAttr { ino: self.ino(rel)?, size: meta.len(), mode, nlink, mtime_s: mtime(&meta) })
    }
}

impl FsBackend for WorkspaceFs {
    fn read_only(&self) -> bool {
        self.jail.read_only()
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
        let rel = self.child(parent, name)?;
        self.attr(&rel)
    }

    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
        let rel = self.path(ino)?;
        self.attr(&rel)
    }

    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        self.jail.read_at(&self.path(ino)?, offset, size)
    }

    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
        let rel = self.path(ino)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.jail.resolve(&rel)?).map_err(|e| errno(&e))? {
            let entry = entry.map_err(|e| errno(&e))?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            entries.push(FsDirEntry { ino: self.ino(&rel.join(&name))?, name: name.into_bytes(), is_dir });
        }
        Ok(entries)
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        self.jail.write_at(&self.path(ino)?, offset, data, false)
    }

    fn create(&mut self, parent: u64, name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        self.jail.writable()?;
        let rel = self.child(parent, name)?;
        OpenOptions::new().write(true).create_new(true).open(self.jail.resolve(&rel)?).map_err(|e| errno(&e))?;
        self.attr(&rel)
    }

    fn mkdir(&mut self, parent: u64, name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        self.jail.writable()?;
        let rel = self.child(parent, name)?;
        fs::create_dir(self.jail.resolve(&rel)?).map_err(|e| errno(&e))?;
        self.attr(&rel)
    }

    fn unlink(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        let rel = self.child(parent, name)?;
        self.jail.remove(&rel, Some(false))
    }

    fn rmdir(&mut self, parent: u64, name: &[u8]) -> Result<(), i32> {
        let rel = self.child(parent, name)?;
        self.jail.remove(&rel, Some(true))
    }

    fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: u32) -> Result<(), i32> {
        self.jail.writable()?;
        if flags == RENAME_EXCHANGE {
            return Err(ENOSYS);
        }
        if flags != 0 && flags != RENAME_NOREPLACE {
            return Err(EINVAL);
        }
        let old_rel = self.child(parent, name)?;
        let new_rel = self.child(new_parent, new_name)?;
        let old_path = self.jail.resolve(&old_rel)?;
        let new_path = self.jail.resolve(&new_rel)?;
        fs::symlink_metadata(&old_path).map_err(|e| errno(&e))?;
        if flags == RENAME_NOREPLACE && fs::symlink_metadata(&new_path).is_ok() {
            return Err(EEXIST);
        }
        if old_rel == new_rel {
            return Ok(());
        }
        fs::rename(&old_path, &new_path).map_err(|e| errno(&e))?;
        let mut updates = Vec::new();
        for (idx, p) in self.paths.iter().enumerate() {
            if let Ok(suffix) = p.strip_prefix(&old_rel) {
                let moved = if suffix.as_os_str().is_empty() { new_rel.clone() } else { new_rel.join(suffix) };
                updates.push((idx, p.clone(), moved));
            }
        }
        self.inos.remove(&new_rel);
        for (_, old_p, _) in &updates {
            self.inos.remove(old_p);
        }
        for (idx, _, moved) in updates {
            let ino = (idx + 1) as u64;
            self.paths[idx] = moved.clone();
            self.inos.insert(moved, ino);
        }
        Ok(())
    }

    fn truncate(&mut self, ino: u64, size: u64) -> Result<FsAttr, i32> {
        self.jail.writable()?;
        let rel = self.path(ino)?;
        let file = OpenOptions::new().write(true).open(self.jail.resolve(&rel)?).map_err(|e| errno(&e))?;
        file.set_len(size).map_err(|e| errno(&e))?;
        self.attr(&rel)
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
            ws_op::STAT => self.jail.resolve(path).and_then(|p| fs::metadata(p).map_err(|e| errno(&e))).map(|m| {
                let kind = if m.is_dir() { 'd' } else { 'f' };
                format!("{kind} {} {}", m.len(), mtime(&m)).into_bytes()
            }),
            ws_op::LIST => self.list(path, req.offset).map(|(data, next)| {
                next_offset = next;
                data
            }),
            ws_op::READ_CHUNK => self.jail.read_at(path, req.offset, req.len),
            ws_op::WRITE_CHUNK => self.jail.write_at(path, req.offset, &req.data, true).map(|n| n.to_string().into_bytes()),
            ws_op::DELETE => self.jail.remove(path, None).map(|()| Vec::new()),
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

        ws.rename(FS_ROOT_INO, b"dir", FS_ROOT_INO, b"moved", 0).unwrap();
        assert_eq!(ws.lookup(FS_ROOT_INO, b"moved").unwrap().ino, dir.ino);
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
