//! A VirtIO file system device (device ID 26, tag `"workspace"`) speaking a FUSE 7.31 subset
//! over an [`FsBackend`]. Slice 3 wires the backend to the copy-on-write workspace; with no
//! backend the machine has no virtio-fs device at all.
//!
//! Served: `INIT`, `DESTROY`, `LOOKUP`, `FORGET`, `BATCH_FORGET`, `GETATTR`, `SETATTR` (size
//! only), `OPEN`, `READ`, `WRITE`, `RELEASE`, `FLUSH`, `FSYNC`, `OPENDIR`, `READDIR`,
//! `RELEASEDIR`, `FSYNCDIR`, `STATFS`, `CREATE`, `MKDIR`, `UNLINK`, `RMDIR`, `RENAME`, `RENAME2`,
//! `COPY_FILE_RANGE`. Anything else is
//! answered with `ENOSYS`. Names are checked here before a backend sees them (no `/`, no NUL,
//! not `.` or `..`, at most 255 bytes); reads and writes are capped at [`FS_MAX_IO`].

use crate::guest_mem::GuestMemory;
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_FS};

pub const FS_TAG: &str = "workspace";
pub const FS_ROOT_INO: u64 = 1;
/// The largest READ or WRITE payload (`max_write`, `max_pages` agree).
pub const FS_MAX_IO: u32 = 128 * 1024;
const NAME_MAX: usize = 255;

pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EEXIST: i32 = 17;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const EROFS: i32 = 30;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const EOPNOTSUPP: i32 = 95;

pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

const FUSE_IN_HEADER: usize = 40;
const FUSE_OUT_HEADER: usize = 16;
const FUSE_ATTR: usize = 88;

mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const RENAME2: u32 = 45;
    pub const COPY_FILE_RANGE: u32 = 47;
}

/// What the guest sees of an inode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsAttr {
    pub ino: u64,
    pub size: u64,
    /// `S_IFDIR` or `S_IFREG` with permission bits.
    pub mode: u32,
    pub nlink: u32,
    pub mtime_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsDirEntry {
    pub ino: u64,
    pub name: Vec<u8>,
    pub is_dir: bool,
}

/// The file system behind the device. Errors are positive errno values. Inode 1 is the root.
/// A backend that does not change anything leaves the write operations at their default.
pub trait FsBackend: Send {
    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32>;
    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32>;
    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32>;
    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32>;
    /// One page starting at the given entry index. Indexed sources can seek directly.
    fn readdir_at(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32> {
        let entries = self.readdir(ino)?;
        Ok(entries.into_iter().skip(usize::try_from(offset).unwrap_or(usize::MAX)).collect())
    }
    /// Whether to reject write opens and metadata changes on a read-only mount.
    fn read_only(&self) -> bool {
        false
    }
    fn write(&mut self, _ino: u64, _offset: u64, _data: &[u8]) -> Result<u32, i32> {
        Err(EROFS)
    }
    fn create(&mut self, _parent: u64, _name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn mkdir(&mut self, _parent: u64, _name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn unlink(&mut self, _parent: u64, _name: &[u8]) -> Result<(), i32> {
        Err(EROFS)
    }
    fn rmdir(&mut self, _parent: u64, _name: &[u8]) -> Result<(), i32> {
        Err(EROFS)
    }
    /// Move atomically, respecting zero (replace), RENAME_NOREPLACE or RENAME_EXCHANGE.
    fn rename(&mut self, _parent: u64, _name: &[u8], _new_parent: u64, _new_name: &[u8], _flags: u32) -> Result<(), i32> {
        Err(EROFS)
    }
    fn truncate(&mut self, _ino: u64, _size: u64) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn flush(&mut self, _ino: u64) -> Result<(), i32> {
        Ok(())
    }
    /// Copy up to `len` bytes between two files without sending them through the guest, sharing
    /// blocks where the backend can; returns the count copied. `ENOSYS` makes Linux stop asking
    /// for the whole mount, `EOPNOTSUPP` copies only this request with reads and writes.
    fn copy_file_range(&mut self, _ino_in: u64, _off_in: u64, _ino_out: u64, _off_out: u64, _len: u64) -> Result<u32, i32> {
        Err(ENOSYS)
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | (u64::from(u32_at(b, at + 4)) << 32)
}

/// One path component of 1..=255 bytes.
pub(crate) fn check_name(name: &[u8]) -> Result<&[u8], i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0) {
        return Err(EINVAL);
    }
    if cfg!(windows) && (name.contains(&b'\\') || name.contains(&b':')) {
        return Err(EINVAL);
    }
    Ok(name)
}

/// Exactly one NUL-terminated name ending the request.
fn name_at(b: &[u8], at: usize) -> Result<&[u8], i32> {
    check_name(b.get(at..).and_then(|s| s.strip_suffix(&[0])).ok_or(EINVAL)?)
}

fn rename(backend: &mut dyn FsBackend, parent: u64, body: &[u8], opcode: u32) -> Result<Vec<u8>, i32> {
    let new_parent = u64_at(body, 0);
    let (at, flags) = if opcode == op::RENAME2 { (16, u32_at(body, 8)) } else { (8, 0) };
    if parent == 0 || new_parent == 0 || !matches!(flags, 0 | RENAME_NOREPLACE | RENAME_EXCHANGE) {
        return Err(EINVAL);
    }
    let mut names = body.get(at..).ok_or(EINVAL)?.splitn(2, |&c| c == 0);
    let old = check_name(names.next().ok_or(EINVAL)?)?;
    let new = name_at(names.next().ok_or(EINVAL)?, 0)?;
    backend.rename(parent, old, new_parent, new, flags)?;
    Ok(Vec::new())
}

fn attr_bytes(a: &FsAttr) -> [u8; FUSE_ATTR] {
    let mut b = [0u8; FUSE_ATTR];
    b[0..8].copy_from_slice(&a.ino.to_le_bytes());
    b[8..16].copy_from_slice(&a.size.to_le_bytes());
    b[16..24].copy_from_slice(&a.size.div_ceil(512).to_le_bytes());
    for t in [24, 32, 40] {
        b[t..t + 8].copy_from_slice(&a.mtime_s.to_le_bytes());
    }
    b[60..64].copy_from_slice(&a.mode.to_le_bytes());
    b[64..68].copy_from_slice(&a.nlink.max(1).to_le_bytes());
    b[80..84].copy_from_slice(&4096u32.to_le_bytes()); // blksize
    b
}

/// `fuse_entry_out`: nodeid, generation, validity (1 s), attr.
fn entry_out(a: &FsAttr) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + FUSE_ATTR);
    out.extend_from_slice(&a.ino.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&attr_bytes(a));
    out
}

/// `fuse_attr_out`.
fn attr_out(a: &FsAttr) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + FUSE_ATTR);
    out.extend_from_slice(&1u64.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&attr_bytes(a));
    out
}

/// `fuse_open_out` with the inode as file handle.
fn open_out(fh: u64) -> Vec<u8> {
    let mut out = fh.to_le_bytes().to_vec();
    out.extend_from_slice(&[0; 8]);
    out
}

pub struct VirtioFsDevice {
    tag: [u8; 36],
    backend: Box<dyn FsBackend>,
    /// Requests answered with an error.
    pub errors: u64,
}

// The clone supplies its own workspace, including any backend inode cache.
crate::snapshot::state_fields!(VirtioFsDevice { tag, errors });

impl VirtioFsDevice {
    pub fn new(tag: &str, backend: Box<dyn FsBackend>) -> Self {
        let mut bytes = [0u8; 36];
        let len = tag.len().min(36);
        bytes[..len].copy_from_slice(&tag.as_bytes()[..len]);
        Self { tag: bytes, backend, errors: 0 }
    }

    /// Serves one request; `None` for requests that get no reply (FORGET).
    fn handle(&mut self, opcode: u32, node: u64, body: &[u8]) -> Option<Result<Vec<u8>, i32>> {
        let b = &mut self.backend;
        let dir_of = |b: &mut Box<dyn FsBackend>, ino: u64| b.getattr(ino).and_then(|a| if a.mode & S_IFDIR != 0 { Ok(a) } else { Err(ENOTDIR) });
        Some(match opcode {
            op::FORGET | op::BATCH_FORGET => return None,
            op::INIT => {
                if u32_at(body, 0) != 7 {
                    Err(EINVAL)
                } else {
                    let mut out = vec![0u8; 64];
                    out[0..4].copy_from_slice(&7u32.to_le_bytes());
                    out[4..8].copy_from_slice(&31u32.to_le_bytes());
                    out[8..12].copy_from_slice(&FS_MAX_IO.to_le_bytes()); // max_readahead
                    out[16..18].copy_from_slice(&16u16.to_le_bytes()); // max_background
                    out[18..20].copy_from_slice(&12u16.to_le_bytes()); // congestion_threshold
                    out[20..24].copy_from_slice(&FS_MAX_IO.to_le_bytes()); // max_write
                    out[24..28].copy_from_slice(&1u32.to_le_bytes()); // time_gran
                    out[28..30].copy_from_slice(&((FS_MAX_IO / 4096) as u16).to_le_bytes()); // max_pages
                    Ok(out)
                }
            }
            op::DESTROY | op::RELEASE | op::RELEASEDIR | op::FSYNCDIR => Ok(Vec::new()),
            op::FLUSH | op::FSYNC => b.flush(node).map(|_| Vec::new()),
            op::LOOKUP => name_at(body, 0).and_then(|name| b.lookup(node, name)).map(|a| entry_out(&a)),
            op::GETATTR => b.getattr(node).map(|a| attr_out(&a)),
            op::SETATTR if b.read_only() => Err(EROFS),
            op::SETATTR => {
                const FATTR_SIZE: u32 = 1 << 3;
                let result = if u32_at(body, 0) & FATTR_SIZE != 0 { b.truncate(node, u64_at(body, 16)) } else { b.getattr(node) };
                result.map(|a| attr_out(&a))
            }
            // Linux O_ACCMODE and O_TRUNC. Even a read-only open can ask to truncate.
            op::OPEN if b.read_only() && u32_at(body, 0) & (3 | 0o1000) != 0 => Err(EROFS),
            op::OPEN => b.getattr(node).and_then(|a| if a.mode & S_IFDIR != 0 { Err(EISDIR) } else { Ok(open_out(node)) }),
            op::OPENDIR => dir_of(b, node).map(|_| open_out(node)),
            op::READ => b.read(node, u64_at(body, 8), u32_at(body, 16).min(FS_MAX_IO)).map(|mut data| {
                data.truncate(u32_at(body, 16).min(FS_MAX_IO) as usize);
                data
            }),
            op::WRITE => {
                let (offset, size) = (u64_at(body, 8), u32_at(body, 16) as usize);
                match body.get(40..40 + size) {
                    Some(data) if size <= FS_MAX_IO as usize => b.write(node, offset, data).map(|n| {
                        let mut out = n.to_le_bytes().to_vec();
                        out.extend_from_slice(&[0; 4]);
                        out
                    }),
                    _ => Err(EINVAL),
                }
            }
            op::READDIR => dir_of(b, node).and_then(|_| b.readdir_at(node, u64_at(body, 8))).map(|entries| {
                let mut offset = u64_at(body, 8);
                let size = u32_at(body, 16).min(FS_MAX_IO) as usize;
                let mut out = Vec::new();
                for e in &entries {
                    let rec = (24 + e.name.len()).div_ceil(8) * 8;
                    if out.len() + rec > size || offset == u64::MAX {
                        break;
                    }
                    offset += 1;
                    out.extend_from_slice(&e.ino.to_le_bytes());
                    out.extend_from_slice(&offset.to_le_bytes());
                    out.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
                    out.extend_from_slice(&if e.is_dir { 4u32 } else { 8 }.to_le_bytes()); // DT_DIR, DT_REG
                    out.extend_from_slice(&e.name);
                    out.resize(out.len().div_ceil(8) * 8, 0);
                }
                out
            }),
            op::STATFS => {
                let mut out = vec![0u8; 80];
                out[40..44].copy_from_slice(&4096u32.to_le_bytes()); // bsize
                out[44..48].copy_from_slice(&(NAME_MAX as u32).to_le_bytes());
                out[48..52].copy_from_slice(&4096u32.to_le_bytes()); // frsize
                Ok(out)
            }
            op::CREATE => name_at(body, 16).and_then(|name| b.create(node, name, u32_at(body, 4))).map(|a| {
                let mut out = entry_out(&a);
                out.extend_from_slice(&open_out(a.ino));
                out
            }),
            op::MKDIR => name_at(body, 8).and_then(|name| b.mkdir(node, name, u32_at(body, 0))).map(|a| entry_out(&a)),
            op::UNLINK => name_at(body, 0).and_then(|name| b.unlink(node, name)).map(|_| Vec::new()),
            op::RMDIR => name_at(body, 0).and_then(|name| b.rmdir(node, name)).map(|_| Vec::new()),
            op::RENAME | op::RENAME2 => rename(b.as_mut(), node, body, opcode),
            op::COPY_FILE_RANGE if b.read_only() => Err(EROFS),
            // `fuse_copy_file_range_in`: fh_in, off_in, nodeid_out, fh_out, off_out, len, flags.
            // A file handle is its inode (see `open_out`), so the node ids name both files.
            op::COPY_FILE_RANGE if body.len() != 56 || u64_at(body, 48) != 0 => Err(EINVAL),
            op::COPY_FILE_RANGE => {
                let len = u64_at(body, 40);
                b.copy_file_range(node, u64_at(body, 8), u64_at(body, 16), u64_at(body, 32), len).map(|n| {
                    // `fuse_write_out`
                    let n = u64::from(n).min(len) as u32;
                    let mut out = n.to_le_bytes().to_vec();
                    out.extend_from_slice(&[0; 4]);
                    out
                })
            }
            _ => Err(ENOSYS),
        })
    }
}

impl VirtioDevice for VirtioFsDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_FS
    }

    fn features(&self) -> u64 {
        0
    }

    /// The high-priority queue and one request queue.
    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; 40];
        config[..36].copy_from_slice(&self.tag);
        config[36..40].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        for queue in queues.iter_mut() {
            while let Some(chain) = queue.pop(mem)? {
                let mut reader = ChainReader::new(&chain.readable);
                let mut writer = ChainWriter::new(&chain.writable);
                let mut header = [0u8; FUSE_IN_HEADER];
                if reader.read(mem, &mut header)? == FUSE_IN_HEADER {
                    let (len, opcode, unique, node) = (u32_at(&header, 0) as u64, u32_at(&header, 4), u64_at(&header, 8), u64_at(&header, 16));
                    // The body as the header sizes it, bounded by the chain and the largest write.
                    let body_len = len.saturating_sub(FUSE_IN_HEADER as u64).min(reader.remaining()).min(u64::from(FS_MAX_IO) + 4096);
                    let mut body = vec![0u8; body_len as usize];
                    reader.read(mem, &mut body)?;
                    // A truncated request must never turn into a different valid mutation.
                    let reply = if len != FUSE_IN_HEADER as u64 + body_len && !matches!(opcode, op::FORGET | op::BATCH_FORGET) {
                        Some(Err(EINVAL))
                    } else {
                        self.handle(opcode, node, &body)
                    };
                    if let Some(result) = reply {
                        let (error, payload) = match result {
                            Ok(payload) => (0, payload),
                            Err(errno) => {
                                self.errors = self.errors.saturating_add(1);
                                (-errno, Vec::new())
                            }
                        };
                        // A reply that does not fit the driver's buffers is cut to an EIO.
                        let (error, payload) = if (FUSE_OUT_HEADER + payload.len()) as u64 > writer.remaining() { (-EIO, Vec::new()) } else { (error, payload) };
                        if writer.remaining() >= FUSE_OUT_HEADER as u64 {
                            let mut out = [0u8; FUSE_OUT_HEADER];
                            out[0..4].copy_from_slice(&((FUSE_OUT_HEADER + payload.len()) as u32).to_le_bytes());
                            out[4..8].copy_from_slice(&error.to_le_bytes());
                            out[8..16].copy_from_slice(&unique.to_le_bytes());
                            writer.write(mem, &out)?;
                            writer.write(mem, &payload)?;
                        }
                    }
                }
                queue.push_used(mem, chain.head, writer.written())?;
                used = true;
            }
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify};
    use crate::virtio_mmio::{MmioDevice, VirtioMmio};
    use fs_mpfs::{Mpfs, MpfsBlockDevice, ROOT};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// A root holding one file, `hello.txt` (inode 2).
    struct OneFile;

    impl FsBackend for OneFile {
        fn read_only(&self) -> bool {
            true
        }
        fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            if parent == FS_ROOT_INO && name == b"hello.txt" { self.getattr(2) } else { Err(ENOENT) }
        }
        fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
            match ino {
                1 => Ok(FsAttr { ino, size: 0, mode: S_IFDIR | 0o755, nlink: 2, mtime_s: 0 }),
                2 => Ok(FsAttr { ino, size: 11, mode: S_IFREG | 0o644, nlink: 1, mtime_s: 0 }),
                _ => Err(ENOENT),
            }
        }
        fn read(&mut self, _ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
            Ok(b"hello world".iter().skip(offset as usize).take(size as usize).copied().collect())
        }
        fn readdir(&mut self, _ino: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(vec![FsDirEntry { ino: 2, name: b"hello.txt".to_vec(), is_dir: false }])
        }
    }

    struct MovableFile {
        dir: u64,
        name: Vec<u8>,
        flags: u32,
    }

    #[test]
    fn snapshot_keeps_fs_tag_and_errors_but_uses_fresh_backend() {
        let mut dev = VirtioFsDevice::new("source", Box::new(OneFile));
        dev.errors = 3;
        let file = MovableFile { dir: 1, name: b"fresh".to_vec(), flags: 0 };
        let mut restored = VirtioFsDevice::new(FS_TAG, Box::new(file));
        crate::snapshot::round_trip(&dev, &mut restored);
        assert_eq!(restored.tag, dev.tag);
        assert_eq!(restored.errors, 3);
        assert_eq!(restored.backend.lookup(1, b"fresh").unwrap().ino, 3);
    }

    impl FsBackend for MovableFile {
        fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            if parent == self.dir && name == self.name.as_slice() { self.getattr(3) } else { Err(ENOENT) }
        }
        fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
            match ino {
                1 | 2 => Ok(FsAttr { ino, mode: S_IFDIR | 0o755, ..FsAttr::default() }),
                3 => Ok(FsAttr { ino, mode: S_IFREG | 0o644, ..FsAttr::default() }),
                _ => Err(ENOENT),
            }
        }
        fn read(&mut self, _ino: u64, _offset: u64, _size: u32) -> Result<Vec<u8>, i32> {
            Ok(Vec::new())
        }
        fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(if ino == self.dir { vec![FsDirEntry { ino: 3, name: self.name.clone(), is_dir: false }] } else { Vec::new() })
        }
        fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: u32) -> Result<(), i32> {
            assert_eq!(flags, self.flags);
            self.lookup(parent, name)?;
            if flags == RENAME_NOREPLACE && self.lookup(new_parent, new_name).is_ok() {
                return Err(EEXIST);
            }
            if flags == RENAME_EXCHANGE {
                self.lookup(new_parent, new_name)?;
            }
            self.dir = new_parent;
            self.name = new_name.to_vec();
            Ok(())
        }
    }

    fn rename_body(opcode: u32, new_parent: u64, flags: u32, names: &[u8]) -> Vec<u8> {
        let mut body = new_parent.to_le_bytes().to_vec();
        if opcode == op::RENAME2 {
            body.extend_from_slice(&flags.to_le_bytes());
            body.extend_from_slice(&[0; 4]);
        }
        body.extend_from_slice(names);
        body
    }

    #[test]
    fn fuse_rename_within_and_across_directories() {
        for (opcode, flags) in [(op::RENAME, 0), (op::RENAME2, 0), (op::RENAME2, RENAME_NOREPLACE)] {
            let file = MovableFile { dir: 1, name: b"old".to_vec(), flags };
            let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
            let same = rename_body(opcode, 1, flags, b"old\0middle\0");
            assert_eq!(dev.handle(opcode, 1, &same), Some(Ok(Vec::new())));
            assert_eq!(dev.backend.lookup(1, b"old"), Err(ENOENT));
            assert_eq!(dev.backend.lookup(1, b"middle").unwrap().ino, 3);
            let across = rename_body(opcode, 2, flags, b"middle\0new\0");
            assert_eq!(dev.handle(opcode, 1, &across), Some(Ok(Vec::new())));
            assert_eq!(dev.backend.lookup(1, b"middle"), Err(ENOENT));
            assert_eq!(dev.backend.lookup(2, b"new").unwrap().ino, 3);
            assert_eq!(dev.handle(opcode, 1, &across), Some(Err(ENOENT)));
            if flags == RENAME_NOREPLACE {
                let conflict = rename_body(opcode, 2, flags, b"new\0new\0");
                assert_eq!(dev.handle(opcode, 2, &conflict), Some(Err(EEXIST)));
            }
        }
        let file = MovableFile { dir: 1, name: b"old".to_vec(), flags: RENAME_EXCHANGE };
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
        let exchange = rename_body(op::RENAME2, 2, RENAME_EXCHANGE, b"old\0missing\0");
        assert_eq!(dev.handle(op::RENAME2, 1, &exchange), Some(Err(ENOENT)));
        assert_eq!(dev.backend.lookup(1, b"old").unwrap().ino, 3);
    }

    #[test]
    fn fuse_rename_checks_both_names_before_dispatch() {
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        for opcode in [op::RENAME, op::RENAME2] {
            let body = |names: &[u8]| rename_body(opcode, 2, 0, names);
            assert_eq!(dev.handle(opcode, 1, &body(b"a\0b\0")), Some(Err(EROFS)));
            for name in [b"".as_slice(), b".", b"..", b"/root", b"a/b", b"a\0b", &[b'x'; 256]] {
                let err = if name.len() > NAME_MAX { ENAMETOOLONG } else { EINVAL };
                for names in [[name, b"\0b\0"].concat(), [b"a\0".as_slice(), name, b"\0"].concat()] {
                    assert_eq!(dev.handle(opcode, 1, &body(&names)), Some(Err(err)));
                }
            }
            for malformed in [b"".as_slice(), b"old", b"old\0", b"old\0new", b"old\0new\0extra"] {
                assert_eq!(dev.handle(opcode, 1, &body(malformed)), Some(Err(EINVAL)));
            }
            assert_eq!(dev.handle(opcode, 1, &[1; 7]), Some(Err(EINVAL)));
            assert_eq!(dev.handle(opcode, 1, &rename_body(opcode, 0, 0, b"a\0b\0")), Some(Err(EINVAL)));
        }
        for flags in [RENAME_NOREPLACE | RENAME_EXCHANGE, u32::MAX] {
            assert_eq!(dev.handle(op::RENAME2, 1, &rename_body(op::RENAME2, 2, flags, b"a\0b\0")), Some(Err(EINVAL)));
        }
        assert_eq!(dev.handle(op::OPEN, 2, &1u32.to_le_bytes()), Some(Err(EROFS)));
        assert_eq!(dev.handle(op::OPEN, 2, &0o1000u32.to_le_bytes()), Some(Err(EROFS)));
        assert_eq!(dev.handle(op::SETATTR, 2, &1u32.to_le_bytes()), Some(Err(EROFS)));
    }

    fn copy_body(off_in: u64, ino_out: u64, off_out: u64, len: u64, flags: u64) -> Vec<u8> {
        [2, off_in, ino_out, ino_out, off_out, len, flags].iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn fuse_copy_file_range_checks_the_request_before_the_backend() {
        let body = copy_body(0, 3, 0, 11, 0);
        let file = MovableFile { dir: 1, name: b"old".to_vec(), flags: 0 };
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &body), Some(Err(ENOSYS)), "no backend support");
        for short in [&body[..0], &body[..55]] {
            assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, short), Some(Err(EINVAL)));
        }
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &copy_body(0, 3, 0, 11, 1)), Some(Err(EINVAL)));
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &body), Some(Err(EROFS)));
    }

    /// An in-memory volume that counts block writes.
    struct Disk {
        blocks: Vec<fs_mpfs::Block>,
        writes: Arc<AtomicUsize>,
    }

    impl MpfsBlockDevice for Disk {
        fn block_count(&self) -> u64 {
            self.blocks.len() as u64
        }
        fn read_block(&mut self, b: u64, out: &mut fs_mpfs::Block) -> fs_mpfs::Result<()> {
            *out = *self.blocks.get(b as usize).ok_or(fs_mpfs::Error::Invalid)?;
            Ok(())
        }
        fn write_block(&mut self, b: u64, data: &fs_mpfs::Block) -> fs_mpfs::Result<()> {
            *self.blocks.get_mut(b as usize).ok_or(fs_mpfs::Error::Invalid)? = *data;
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn flush(&mut self) -> fs_mpfs::Result<()> {
            Ok(())
        }
    }

    /// The root directory of an mpfs volume, with whole-file copies made as reflinks. A node id
    /// is an index into `files` (plus 2), so the inode behind it can be swapped for a clone.
    struct MpfsVirtioBackend {
        fs: Mpfs<Disk>,
        files: Vec<(u64, String)>,
    }

    impl MpfsVirtioBackend {
        fn file(&self, node: u64) -> Result<&(u64, String), i32> {
            node.checked_sub(2).and_then(|i| self.files.get(i as usize)).ok_or(ENOENT)
        }

        fn inode(&mut self, node: u64) -> Result<fs_mpfs::Inode, i32> {
            let ino = if node == FS_ROOT_INO { ROOT } else { self.file(node)?.0 };
            self.fs.stat(ino).map_err(|_| EIO)
        }
    }

    impl FsBackend for MpfsVirtioBackend {
        fn lookup(&mut self, _parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            let index = self.files.iter().position(|f| f.1.as_bytes() == name).ok_or(ENOENT)?;
            self.getattr(index as u64 + 2)
        }
        fn getattr(&mut self, node: u64) -> Result<FsAttr, i32> {
            let inode = self.inode(node)?;
            let kind = if node == FS_ROOT_INO { S_IFDIR } else { S_IFREG };
            Ok(FsAttr { ino: node, size: inode.size, mode: kind | inode.mode, nlink: inode.nlink, mtime_s: 0 })
        }
        fn read(&mut self, node: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
            let ino = self.inode(node)?.ino;
            let mut data = vec![0; size as usize];
            let n = self.fs.read(ino, offset, &mut data).map_err(|_| EIO)?;
            data.truncate(n);
            Ok(data)
        }
        fn readdir(&mut self, _node: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(Vec::new())
        }
        fn write(&mut self, node: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
            let ino = self.inode(node)?.ino;
            self.fs.write(ino, offset, data).map(|n| n as u32).map_err(|_| EIO)
        }
        fn create(&mut self, _parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
            let name = std::str::from_utf8(name).map_err(|_| EINVAL)?;
            let ino = self.fs.create_file(ROOT, name, mode & 0o7777).map_err(|_| EEXIST)?;
            self.files.push((ino, name.into()));
            self.getattr(self.files.len() as u64 + 1)
        }
        /// mpfs clones whole files only; any other range is left to the guest.
        fn copy_file_range(&mut self, ino_in: u64, off_in: u64, ino_out: u64, off_out: u64, len: u64) -> Result<u32, i32> {
            let (source, target) = (self.inode(ino_in)?, self.inode(ino_out)?);
            let whole = off_in == 0 && off_out == 0 && len >= source.size && target.size <= source.size;
            let size = u32::try_from(source.size).map_err(|_| EOPNOTSUPP)?;
            if !whole || source.ino == target.ino || target.nlink != 1 {
                return Err(EOPNOTSUPP);
            }
            let name = self.file(ino_out)?.1.clone();
            let clone = self.fs.reflink(source.ino, ROOT, ".clone").map_err(|_| EIO)?;
            self.fs.chmod(clone, target.mode).map_err(|_| EIO)?;
            self.fs.rename(ROOT, ".clone", ROOT, &name, fs_mpfs::Rename::Replace).map_err(|_| EIO)?;
            self.files[ino_out as usize - 2].0 = clone;
            Ok(size)
        }
    }

    #[test]
    fn fuse_copy_file_range_clones_on_an_mpfs_volume_and_isolates_writes() {
        let writes = Arc::new(AtomicUsize::new(0));
        let disk = Disk { blocks: vec![[0; fs_mpfs::BLOCK_SIZE]; 512], writes: writes.clone() };
        let fs = Mpfs::format(disk, [7; 16], "test").unwrap();
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(MpfsVirtioBackend { fs, files: Vec::new() }));
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let size = data.len() as u64;
        assert_eq!(dev.backend.create(1, b"a", 0o644).unwrap().ino, 2);
        assert_eq!(dev.backend.create(1, b"b", 0o600).unwrap().ino, 3);
        dev.backend.write(2, 0, &data).unwrap();

        let partial = copy_body(4096, 3, 0, 4096, 0);
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &partial), Some(Err(EOPNOTSUPP)));
        let before = writes.load(Ordering::Relaxed);
        let mut copied = (size as u32).to_le_bytes().to_vec();
        copied.extend_from_slice(&[0; 4]);
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &copy_body(0, 3, 0, u64::MAX, 0)), Some(Ok(copied)));
        assert_eq!(writes.load(Ordering::Relaxed), before, "a clone writes no file data");
        let cloned = dev.backend.getattr(3).unwrap();
        assert_eq!((cloned.size, cloned.mode), (size, S_IFREG | 0o600), "the target keeps its mode");
        assert_eq!(dev.backend.read(3, 0, size as u32).unwrap(), data);

        for (changed, kept) in [(3, 2), (2, 3)] {
            let old = dev.backend.read(kept, 8192, 3).unwrap();
            dev.backend.write(changed, 8192, b"new").unwrap();
            assert_eq!(dev.backend.read(changed, 8192, 3).unwrap(), b"new");
            assert_eq!(dev.backend.read(kept, 8192, 3).unwrap(), old);
            dev.backend.write(changed, 8192, &data[8192..8195]).unwrap();
        }
    }

    #[test]
    fn virtio_fs_fuse_init_lookup_read_readdir_and_bad_names() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let mut dev = VirtioMmio::new(VirtioFsDevice::new(FS_TAG, Box::new(OneFile)));
        assert_eq!(dev.mmio_read(0x100, 8).to_le_bytes()[..], b"workspac"[..], "tag in config");
        let mut queues = bring_up(&mut dev, &mut mem, 2, 0x10000);
        let mut unique = 0;
        let mut call = |dev: &mut VirtioMmio<VirtioFsDevice>, mem: &mut GuestMemory, opcode: u32, node: u64, body: &[u8]| -> (i32, Vec<u8>) {
            unique += 1;
            let mut req = vec![0u8; FUSE_IN_HEADER];
            req[0..4].copy_from_slice(&((FUSE_IN_HEADER + body.len()) as u32).to_le_bytes());
            req[4..8].copy_from_slice(&opcode.to_le_bytes());
            req[8..16].copy_from_slice(&(unique as u64).to_le_bytes());
            req[16..24].copy_from_slice(&node.to_le_bytes());
            req.extend_from_slice(body);
            mem.write_bytes(0x40000, &req).unwrap();
            queues[1].push(mem, &[(0x40000, req.len() as u32, false), (0x50000, 4096, true)]);
            notify(dev, mem, 1);
            let (_, written) = queues[1].pop_used(mem).expect("reply");
            let out = mem.slice(0x50000, u64::from(written)).unwrap().to_vec();
            assert_eq!((u32_at(&out, 0), u64_at(&out, 8)), (written, unique as u64), "out header len and unique");
            (u32_at(&out, 4) as i32, out[FUSE_OUT_HEADER..].to_vec())
        };

        let (err, init) = call(&mut dev, &mut mem, op::INIT, 0, &[7, 0, 0, 0, 31, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0]);
        assert_eq!((err, u32_at(&init, 0), u32_at(&init, 4), u32_at(&init, 20)), (0, 7, 31, FS_MAX_IO), "INIT 7.31, max_write");
        let (err, entry) = call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"hello.txt\0");
        assert_eq!((err, u64_at(&entry, 0), u64_at(&entry, 40 + 8)), (0, 2, 11), "LOOKUP gives inode and size");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"nope\0").0, -ENOENT);
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"..\0").0, -EINVAL, "'..' never reaches the backend");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"a/b\0").0, -EINVAL, "'/' in a name refused");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, &[b'x'; 300]).0, -EINVAL, "unterminated name refused");
        let (err, open) = call(&mut dev, &mut mem, op::OPEN, 2, &[0; 8]);
        assert_eq!((err, u64_at(&open, 0)), (0, 2));
        assert_eq!(call(&mut dev, &mut mem, op::OPEN, 1, &[0; 8]).0, -EISDIR);
        let mut read = vec![0u8; 40];
        read[8..16].copy_from_slice(&6u64.to_le_bytes());
        read[16..20].copy_from_slice(&100u32.to_le_bytes());
        assert_eq!(call(&mut dev, &mut mem, op::READ, 2, &read), (0, b"world".to_vec()), "READ at an offset");
        read[8..16].copy_from_slice(&0u64.to_le_bytes());
        let (err, dir) = call(&mut dev, &mut mem, op::READDIR, 1, &read);
        assert_eq!((err, u64_at(&dir, 0), u32_at(&dir, 16), &dir[24..33]), (0, 2, 9, &b"hello.txt"[..]), "READDIR dirent");
        assert_eq!(dir.len(), 40, "dirent padded to 8 bytes");
        let mut write = vec![0u8; 40];
        write[16..20].copy_from_slice(&3u32.to_le_bytes());
        write.extend_from_slice(b"abc");
        assert_eq!(call(&mut dev, &mut mem, op::WRITE, 2, &write).0, -EROFS, "a read-only backend refuses writes");
        assert_eq!(call(&mut dev, &mut mem, 4242, 1, &[]).0, -ENOSYS, "unknown opcode");
        assert_eq!(dev.device().errors, 7);
    }
}
