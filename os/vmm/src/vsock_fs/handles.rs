//! What one lease may take from its host: open files and bytes.
//!
//! The host process has one descriptor table for everything it runs, so a guest that holds
//! thousands of files open keeps only the most recently used of them open here. The others are
//! parked and open again by path when the guest next uses them. A file unlinked while open has
//! no path to come back by: its handle stays, and counts toward the same limit.

use super::{errno, fs, Backing, WorkspaceFs, ENFILE, ENOENT, ENOSPC};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};

#[derive(Clone, Copy)]
pub(crate) struct LeaseLimits {
    /// Host files open at the same time.
    pub files: usize,
    /// How far the guest may grow what the lease holds. A hole counts as if it were written.
    pub bytes: u64,
}

impl Default for LeaseLimits {
    fn default() -> Self {
        Self { files: 512, bytes: 64 << 30 }
    }
}

#[derive(Default)]
pub(super) struct Usage {
    pub limits: LeaseLimits,
    /// Open handles that can be parked: when each was last used, and its inode.
    lru: BTreeMap<u64, u64>,
    clock: u64,
    /// Open handles of files that have no name any more.
    pinned: usize,
    /// Bytes the guest has added, less those it removed.
    grown: i64,
    refused: bool,
}

impl Usage {
    #[cfg(test)]
    pub fn open_files(&self) -> usize {
        self.lru.len() + self.pinned
    }

    /// Bytes the guest may still add.
    pub fn room(&self) -> u64 {
        (i128::from(self.limits.bytes) - i128::from(self.grown)).clamp(0, u64::MAX.into()) as u64
    }

    pub fn resized(&mut self, old: u64, new: u64) {
        self.grown = self.grown.saturating_add_unsigned(new).saturating_sub_unsigned(old);
    }
}

fn len(file: &File) -> Result<u64, i32> {
    file.metadata().map(|m| m.len()).map_err(|e| errno(&e))
}

impl WorkspaceFs {
    /// Closes handles until one more fits.
    pub(super) fn reserve_handle(&mut self) -> Result<(), i32> {
        while self.usage.lru.len() + self.usage.pinned >= self.usage.limits.files {
            let (_, ino) = self.usage.lru.pop_first().ok_or(ENFILE)?;
            self.nodes.get_mut(&ino).unwrap().backing = Backing::Parked;
        }
        Ok(())
    }

    /// Gives `ino`, which has a name, its handle. The caller has reserved room for it.
    pub(super) fn hold(&mut self, ino: u64, file: File) {
        self.usage.clock += 1;
        let node = self.nodes.get_mut(&ino).unwrap();
        (node.backing, node.used) = (Backing::Open(file), self.usage.clock);
        self.usage.lru.insert(node.used, ino);
    }

    /// The handle of a file the guest has open, opened again if it was parked.
    pub(super) fn handle(&mut self, ino: u64) -> Result<Option<&mut File>, i32> {
        let node = self.nodes.get_mut(&ino).ok_or(ENOENT)?;
        if matches!(node.backing, Backing::Parked) {
            let file = self.open_scratch(ino)?;
            self.hold(ino, file);
        } else if matches!(node.backing, Backing::Open(_)) && self.usage.lru.remove(&node.used).is_some() {
            self.usage.clock += 1;
            node.used = self.usage.clock;
            self.usage.lru.insert(node.used, ino);
        }
        Ok(match &mut self.nodes.get_mut(&ino).unwrap().backing {
            Backing::Open(file) => Some(file),
            _ => None,
        })
    }

    pub(super) fn open_scratch(&mut self, ino: u64) -> Result<File, i32> {
        let path = self.path(ino)?;
        self.jail.writable(&path)?;
        self.reserve_handle()?;
        OpenOptions::new().read(true).write(true).open(self.jail.resolve(&path)?).map_err(|e| errno(&e))
    }

    /// Before the name `rel` goes: whoever has the file open keeps it by its handle.
    pub(super) fn keep_open(&mut self, rel: &super::Path) -> Result<(), i32> {
        if let Some(&ino) = self.inos.get(rel) {
            self.handle(ino)?;
        }
        Ok(())
    }

    /// The name of `ino` is gone.
    pub(super) fn pin(&mut self, ino: u64) {
        if self.usage.lru.remove(&self.nodes[&ino].used).is_some() {
            self.usage.pinned += 1;
        }
    }

    /// The guest closed `ino` for the last time.
    pub(super) fn drop_handle(&mut self, ino: u64) {
        let node = self.nodes.get_mut(&ino).unwrap();
        let Backing::Open(file) = std::mem::take(&mut node.backing) else { return };
        if self.usage.lru.remove(&node.used).is_none() {
            self.usage.pinned -= 1;
            self.usage.resized(len(&file).unwrap_or(0), 0);
        }
    }

    /// The bytes that removing the name `rel`, which is `meta`, frees now: none while the guest has it open.
    pub(super) fn freed_by_removing(&self, rel: &super::Path, meta: Option<&fs::Metadata>) -> u64 {
        if !self.jail.lease || self.inos.get(rel).is_some_and(|ino| self.nodes[ino].opens != 0) { return 0; }
        meta.filter(|m| m.is_file()).map_or(0, |m| m.len())
    }

    /// `grow` on the handle the guest holds, `None` when it has none.
    pub(super) fn on_handle<R>(&mut self, ino: u64, end: u64, change: impl FnOnce(&mut File) -> Result<R, i32>) -> Result<Option<R>, i32> {
        if self.handle(ino)?.is_none() { return Ok(None); }
        let WorkspaceFs { nodes, usage, .. } = self;
        let Backing::Open(file) = &mut nodes.get_mut(&ino).unwrap().backing else { return Ok(None) };
        usage.grow(file, end, change).map(Some)
    }
}

impl Usage {
    /// Runs `change`, which leaves `file` at most `end` bytes long, if the lease has the room.
    pub fn grow<R>(&mut self, file: &mut File, end: u64, change: impl FnOnce(&mut File) -> Result<R, i32>) -> Result<R, i32> {
        let old = len(file)?;
        if end.saturating_sub(old) > self.room() {
            if !std::mem::replace(&mut self.refused, true) {
                eprintln!("[vmm] a lease has used its {} MiB of scratch space: the guest gets ENOSPC", self.limits.bytes >> 20);
            }
            return Err(ENOSPC);
        }
        let result = change(file);
        // A failed write may have grown the file all the same.
        self.resized(old, len(file)?);
        result
    }
}
