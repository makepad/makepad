//! Read-only views of the workspace: `ReadOnlyVfs` (the host's search
//! accelerator reads through it) and [`MountedWorkspace`], the only access the
//! host gets while the guest may have the workspace mounted.
use super::cow_fs::{errno::*, valid_name, CowOverlayFs, FsAttr, OverlayDiffEntry};
use crate::SoftVmError;
use alloc::{string::String, vec::Vec};
use core::ops::Deref;
use makepad_os_arm64_softvm_accel::{ReadOnlyVfs, VfsDirEntry, VfsMeta};

impl ReadOnlyVfs for CowOverlayFs {
    fn getattr(&mut self, ino: u64) -> Result<VfsMeta, i32> {
        self.attr(ino).map(Self::meta)
    }

    /// Takes no FUSE lookup reference. `".."` answers with the parent (the root
    /// with itself), following renames.
    fn lookup(&mut self, parent: u64, name: &str) -> Result<VfsMeta, i32> {
        self.dir_parts(parent)?;
        let ino = match name {
            ".." => self.parent_of(parent)?,
            "." => parent,
            _ if !valid_name(name) => return Err(EINVAL),
            _ => self.child_of(parent, name)?.ok_or(ENOENT)?,
        };
        self.getattr(ino)
    }

    fn readdir_after(&mut self, dir_ino: u64, after_name: Option<&str>, max_entries: usize) -> Result<Vec<VfsDirEntry>, i32> {
        let entries = self.list_dir(dir_ino, after_name, max_entries)?;
        let mut out = Vec::new();
        out.try_reserve_exact(entries.len()).map_err(|_| ENOMEM)?;
        out.extend(entries.into_iter().map(|(name, ino, kind)| VfsDirEntry { ino, kind, name }));
        Ok(out)
    }

    /// A host read: its bytes are not work any guest request is charged for.
    fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let work = self.work_bytes;
        let read = self.read_into(ino, offset, buf);
        self.work_bytes = work;
        read
    }

    fn readlink(&mut self, ino: u64) -> Result<String, i32> {
        self.read_link(ino)
    }
}

/// The workspace while the guest may have it mounted: reads, `diff()` and
/// the digest (and every `&CowOverlayFs` query through `Deref`), never a
/// change and never a rollback, so no inode number the guest cached can
/// reach a different tree. Host reads are not charged to the guest.
pub struct MountedWorkspace<'a>(&'a mut CowOverlayFs);

impl<'a> MountedWorkspace<'a> {
    pub(super) fn new(fs: &'a mut CowOverlayFs) -> Self {
        Self(fs)
    }

    /// See [`CowOverlayFs::diff`].
    pub fn diff(&mut self) -> Result<Vec<OverlayDiffEntry>, i32> {
        self.0.diff()
    }

    /// See [`CowOverlayFs::snapshot_digest`].
    pub fn snapshot_digest(&mut self) -> Result<[u8; 32], SoftVmError> {
        self.0.snapshot_digest()
    }

    /// See [`CowOverlayFs::process_local_digest`].
    pub fn process_local_digest(&mut self) -> [u8; 32] {
        self.0.process_local_digest()
    }

    pub fn attr(&self, ino: u64) -> Result<FsAttr, i32> {
        self.0.attr(ino)
    }
}

impl Deref for MountedWorkspace<'_> {
    type Target = CowOverlayFs;
    fn deref(&self) -> &CowOverlayFs {
        self.0
    }
}

impl ReadOnlyVfs for MountedWorkspace<'_> {
    fn getattr(&mut self, ino: u64) -> Result<VfsMeta, i32> {
        self.0.getattr(ino)
    }
    fn lookup(&mut self, parent: u64, name: &str) -> Result<VfsMeta, i32> {
        self.0.lookup(parent, name)
    }
    fn readdir_after(&mut self, dir_ino: u64, after_name: Option<&str>, max_entries: usize) -> Result<Vec<VfsDirEntry>, i32> {
        self.0.readdir_after(dir_ino, after_name, max_entries)
    }
    fn read_at(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        self.0.read_at(ino, offset, buf)
    }
    fn readlink(&mut self, ino: u64) -> Result<String, i32> {
        self.0.read_link(ino)
    }
}
