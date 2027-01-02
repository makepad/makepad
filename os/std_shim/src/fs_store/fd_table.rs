//! Open files and the descriptor table.

use super::*;

pub(super) enum Node {
    Stdin,
    Console { capture: bool },
    Null,
    UsbSerial { port_id: u32, line: Arc<usb_tty::Line> },
    UsbBlk { dev_id: u32, block_size: u32, blocks: u64, writable: bool },
    /// A file of the bundle.
    Fixed(&'static [u8]),
    /// An inflated, OID-verified immutable blob from `GitTreeMount`.
    GitBlob(Arc<[u8]>),
    /// A read-only snapshot of a persisted `/cache/*` KV value or virtual `/proc/*` file;
    /// NOT pinned in `FS.ram` and freed immediately on `close` (avoids 2x RAM copy with `mmap`).
    StoredSnapshot(Arc<[u8]>),
    StoredLazy(Arc<LazyStored>),
    Ram(Arc<RamFile>),
    Dir { moved: Lock<Option<Vec<u8>>> },
    /// A file open on a mounted volume.
    MountedFile(MountedOpenFile),
    /// A directory open on a mounted volume.
    MountedDir { slot: Arc<mnt::MountSlot>, ino: u64, moved: Lock<Option<Vec<u8>>> },
    /// A socket of the network domain (`net_sock`).
    Socket(SocketHandle),
    /// One end of a `socketpair` (`local_pair`).
    LocalStream(LocalEnd),
    EventFd(Arc<eventfd::EventFd>),
    Epoll(Arc<epoll::Epoll>),
}

pub(super) struct MountedOpenFile {
    pub(super) slot: Arc<mnt::MountSlot>,
    pub(super) handle: Option<u64>,
    pub(super) ino: u64,
}

impl MountedOpenFile {
    pub(super) fn key(&self) -> (u32, u64) { (self.slot.id(), self.ino) }

    pub(super) fn finish(&mut self, deferred: bool) -> Result<(), i32> {
        let Some(handle) = self.handle.take() else { return Ok(()) };
        self.slot.close_file(self.ino, handle, deferred)
    }

    pub(super) fn truncate(&self, len: u64) -> Result<(), i32> {
        crate::heap::mapped_io(self.key(), 0..u64::MAX, true, || self.slot.truncate(self.ino, len))
    }
}

impl Drop for MountedOpenFile {
    fn drop(&mut self) {
        let _ = self.finish(true);
    }
}

/// Names a socket of the network domain for good. A provider gives an id out again, and so does
/// the one that takes its place.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketId {
    pub(crate) id: u32,
    /// Whose it is: `net_sock::provider` when it was opened.
    pub(crate) provider: u64,
}

/// A descriptor's socket. The socket is closed when the last descriptor that
/// names it goes: `dup` and `close` move descriptors, the last `Arc<OpenFile>` drops this.
pub(super) struct SocketHandle(pub(super) SocketId);

impl Drop for SocketHandle {
    fn drop(&mut self) {
        crate::net_sock::on_close(self.0);
    }
}

pub(crate) struct OpenFile {
    pub(super) node: Node,
    /// Names this open file to an epoll, never another one after it.
    pub(super) file_id: u64,
    /// Mappings and in-flight calls can retain the Arc beyond the last close.
    pub(super) descriptors: AtomicU32,
    /// The status flags (`O_ACCMODE`, `O_APPEND`, `O_NONBLOCK`): `fcntl(F_SETFL)` and
    /// `ioctl(FIONBIO)` change `O_NONBLOCK` on an open file.
    pub(super) flags: AtomicI32,
    pub(super) pos: Lock<u64>,
    pub(super) path: Vec<u8>,
}

impl OpenFile {
    pub(super) fn dir_path(&self) -> Vec<u8> {
        if let Node::Dir { moved } | Node::MountedDir { moved, .. } = &self.node {
            if let Some(path) = moved.lock().as_ref() { return path.clone(); }
        }
        self.path.clone()
    }

    pub(super) fn volume(&self) -> Option<(&mnt::MountSlot, u64)> {
        match &self.node {
            Node::MountedFile(mf) => Some((&mf.slot, mf.ino)),
            Node::MountedDir { slot, ino, .. } => Some((slot, *ino)),
            _ => None,
        }
    }

    pub(super) fn flags(&self) -> c_int {
        self.flags.load(Ordering::Relaxed)
    }

    pub(super) fn set_nonblock(&self, on: bool) {
        if on {
            self.flags.fetch_or(O_NONBLOCK, Ordering::Relaxed);
        } else {
            self.flags.fetch_and(!O_NONBLOCK, Ordering::Relaxed);
        }
    }

    /// The socket and whether its descriptor does not block; `EBADF` when its network went.
    pub(super) fn socket(&self) -> Option<Result<(SocketId, bool), i32>> {
        let Node::Socket(SocketHandle(socket)) = &self.node else { return None };
        if socket.provider != crate::net_sock::provider() { return Some(Err(EBADF)); }
        Some(Ok((*socket, self.flags() & O_NONBLOCK != 0)))
    }
}

pub(super) enum RamNode {
    File(Arc<RamFile>),
    Dir,
    /// Masks an underlying persistent overlay or `GitTreeMount` file after `unlink`.
    Tombstone,
}

pub(super) struct Fs {
    pub(super) fds: Vec<Option<Arc<OpenFile>>>,
    pub(super) ram: BTreeMap<Vec<u8>, RamNode>,
    pub(super) dir_mtimes: BTreeMap<Vec<u8>, i64>,
    pub(super) cwd: Vec<u8>,
}

pub(super) static FS: Lock<Fs> = Lock::new(Fs { fds: Vec::new(), ram: BTreeMap::new(), dir_mtimes: BTreeMap::new(), cwd: Vec::new() });

pub(super) fn open_file(node: Node, flags: c_int, path: &[u8]) -> Arc<OpenFile> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    Arc::new(OpenFile {
        file_id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        node, descriptors: AtomicU32::new(1), flags: AtomicI32::new(flags), pos: Lock::new(0), path: path.to_vec(),
    })
}

/// Gives the network domain's socket `sock_id` a descriptor. On failure (`-1`, `errno` set)
/// the socket is closed again.
pub(crate) fn install_socket(id: u32, nonblock: bool) -> c_int {
    let handle = SocketHandle(SocketId { id, provider: crate::net_sock::provider() });
    let file = open_file(Node::Socket(handle), O_RDWR | if nonblock { O_NONBLOCK } else { 0 }, b"socket:");
    let fd = FS.lock().install(file.clone(), 0);
    drop(file); // on failure the last reference: the socket goes with it
    fd
}

/// The socket behind `fd` and whether the descriptor does not block. `Err`: the errno for a
/// descriptor that is not open or whose network went (`EBADF`), or that is not a socket (`ENOTSOCK`).
pub(crate) fn socket_id(fd: c_int) -> Result<(SocketId, bool), i32> {
    file(fd).ok_or(EBADF)?.socket().ok_or(crate::ENOTSOCK)?
}

impl Fs {
    pub(super) fn namespace_changed(&mut self, path: &[u8]) {
        if is_home(path) { return; } // `touch_parent` stamps the folder outside this lock.
        self.dir_mtimes.insert(parent(path).to_vec(), next_ram_mtime());
        content_changed(path);
    }

    pub(super) fn ram_file(&mut self, path: &[u8], file: Arc<RamFile>) -> Result<Arc<RamFile>, i32> {
        match self.ram.get(path) {
            Some(RamNode::File(f)) => return Ok(f.clone()),
            Some(RamNode::Dir) => return Err(EISDIR),
            _ => {}
        }
        file.source.store(source_path(path), Ordering::Release);
        if !file.persist.load(Ordering::Acquire) {
            file.mtime.store(next_ram_mtime(), Ordering::Relaxed);
        }
        self.ram.insert(path.to_vec(), RamNode::File(file.clone()));
        self.namespace_changed(path);
        Ok(file)
    }

    pub(super) fn moved_node(&mut self, old: &[u8], new: &[u8], node: &RamNode) {
        match node {
            RamNode::File(f) => {
                let _bytes = f.bytes.lock();
                f.source.store(source_path(new), Ordering::Release);
                f.mtime.store(next_ram_mtime(), Ordering::Relaxed);
            }
            RamNode::Dir => {
                self.dir_mtimes.remove(old);
                self.dir_mtimes.insert(new.to_vec(), next_ram_mtime());
            }
            RamNode::Tombstone => {}
        }
        self.namespace_changed(old);
        self.namespace_changed(new);
    }
    pub(super) fn table(&mut self) -> &mut Vec<Option<Arc<OpenFile>>> {
        if self.fds.is_empty() {
            self.fds.push(Some(open_file(Node::Stdin, 0, b"/dev/stdin")));
            self.fds.push(Some(open_file(Node::Console { capture: true }, 1, b"/dev/stdout")));
            self.fds.push(Some(open_file(Node::Console { capture: false }, 1, b"/dev/stderr")));
        }
        &mut self.fds
    }

    pub(super) fn get(&mut self, fd: c_int) -> Option<Arc<OpenFile>> {
        self.table().get(usize::try_from(fd).ok()?)?.clone()
    }

    /// Puts `file` at the lowest free descriptor from `from` up.
    pub(super) fn install(&mut self, file: Arc<OpenFile>, from: usize) -> c_int {
        let table = self.table();
        let at = (from..table.len()).find(|&i| table[i].is_none()).unwrap_or(table.len().max(from));
        if at >= 4096 {
            return fail(EMFILE);
        }
        if table.len() <= at {
            table.resize_with(at + 1, || None);
        }
        table[at] = Some(file);
        at as c_int
    }

    pub(super) fn cwd(&self) -> &[u8] {
        if self.cwd.is_empty() {
            b"/"
        } else {
            &self.cwd
        }
    }

    /// Whether some live file or folder in RAM lies below `path`.
    pub(super) fn ram_has_below(&self, path: &[u8]) -> bool {
        let prefix = dir_prefix(path);
        self.ram
            .range::<[u8], _>((core::ops::Bound::Included(&prefix[..]), core::ops::Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .any(|(_, node)| !matches!(node, RamNode::Tombstone))
    }
}

pub(super) fn file(fd: c_int) -> Option<Arc<OpenFile>> {
    FS.lock().get(fd)
}

/// Writable ordinary files only. Even a dup of stdout or stderr would recurse.
pub(crate) fn console_file(fd: c_int) -> Option<Arc<OpenFile>> {
    file(fd).filter(|f| matches!(f.node, Node::Ram(_)) && f.flags() & O_ACCMODE != 0)
}
