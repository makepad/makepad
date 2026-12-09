//! `CowOverlayFs::diff()`, `snapshot_digest()` and `rollback()`.
//!
//! `diff()` walks the current tree with an explicit stack and marks each base
//! inode it finds at its own base path; whatever base inode is left unmarked
//! was deleted or moved away. A base subtree with no change at or below it is
//! marked whole by base index and never listed, so it costs no path string.
//! A base file is hashed only when it was written, chmod-ed, moved, deleted
//! or replaced: an untouched base file is never read or hashed. A deletion
//! and an addition of the same kind at one path fold into a modification
//! (the editor's write-temp-then-rename pattern). The root's own mode is
//! reported at path `""`. Every path and list is allocated fallibly
//! (`ENOMEM`); a walked path longer than [`MAX_DIFF_PATH_BYTES`] is not
//! built, and only an entry reported under it is `ENAMETOOLONG`, so a deep
//! renamed tree cannot grow the report without bound. Both `diff()` and the
//! digests first finish a reference sweep left by an ended FUSE session.
use super::cow_fs_job::ChunkedFile;
use super::cow_fs::{
    errno::*, try_string, BaseKind, CowOverlayFs, FileData, InodeData, NodeRef, OverlayDiffEntry, OverlayEntry,
    ROOT_INO,
};
use crate::SoftVmError;
use alloc::{string::String, vec::Vec};
use makepad_os_arm64_softvm_accel::VfsKind;
use makepad_os_core::ota::Sha256;

const PERM: u32 = 0o7777;
/// The longest path `diff()` reports (Linux `PATH_MAX`).
pub const MAX_DIFF_PATH_BYTES: usize = 4096;

fn path_of(entry: &OverlayDiffEntry) -> &str {
    use OverlayDiffEntry::*;
    match entry {
        AddedFile { path, .. }
        | ModifiedFile { path, .. }
        | DeletedFile { path, .. }
        | ModeChanged { path, .. }
        | AddedDir { path, .. }
        | DeletedDir { path }
        | AddedSymlink { path, .. }
        | ModifiedSymlink { path, .. }
        | DeletedSymlink { path, .. } => path,
    }
}

/// `parent/name` (or `name` at the root), allocated fallibly; `None` past
/// [`MAX_DIFF_PATH_BYTES`] (or under a parent already past it).
fn try_join_path(parent: Option<&str>, name: &str) -> Result<Option<String>, i32> {
    let Some(parent) = parent else { return Ok(None) };
    let len = if parent.is_empty() { name.len() } else { parent.len() + 1 + name.len() };
    if len > MAX_DIFF_PATH_BYTES {
        return Ok(None);
    }
    let mut out = String::new();
    out.try_reserve_exact(len).map_err(|_| ENOMEM)?;
    if !parent.is_empty() {
        out.push_str(parent);
        out.push('/');
    }
    out.push_str(name);
    Ok(Some(out))
}

/// The path of an entry that is reported: `ENAMETOOLONG` when it was too long to build.
fn reported(path: Option<&str>) -> Result<String, i32> {
    try_string(path.ok_or(ENAMETOOLONG)?)
}

fn try_push<T>(list: &mut Vec<T>, item: T) -> Result<(), i32> {
    list.try_reserve(1).map_err(|_| ENOMEM)?;
    list.push(item);
    Ok(())
}

/// The SHA-256 of an overlay body, chunk by chunk.
fn body_sha(f: &ChunkedFile) -> [u8; 32] {
    let mut h = Sha256::new();
    f.parts().for_each(|p| h.update(p));
    h.finalize()
}

impl CowOverlayFs {
    fn base_sha(&mut self, base_id: u32) -> Result<[u8; 32], i32> {
        self.provider.sha256(base_id).map_err(Self::norm_err)
    }

    /// The SHA-256 of a file's current content.
    fn content_hash(&mut self, ino: u64) -> Result<[u8; 32], i32> {
        let base_id = match self.node(ino)? {
            NodeRef::Slot(s) => match &s.data {
                InodeData::File(FileData::Owned(f)) => return Ok(body_sha(f)),
                InodeData::File(FileData::Base { base_id, .. }) => *base_id,
                _ => return Err(EISDIR),
            },
            NodeRef::Base(bi) => match self.base_nodes[bi].kind {
                BaseKind::File { base_id, .. } => base_id,
                _ => return Err(EISDIR),
            },
        };
        self.base_sha(base_id)
    }

    /// The base path of base inode `bi`, built back to front (parents always
    /// precede children in the arena).
    fn base_path(&self, bi: usize) -> Result<String, i32> {
        let (mut len, mut b) = (0usize, bi);
        while b != 0 && b < self.base_nodes.len() {
            len += self.base_nodes[b].name.len() + 1;
            b = self.base_nodes[b].parent;
        }
        let len = len.saturating_sub(1);
        if len > MAX_DIFF_PATH_BYTES {
            return Err(ENAMETOOLONG);
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| ENOMEM)?;
        buf.resize(len, b'/');
        let (mut end, mut b) = (len, bi);
        while b != 0 && b < self.base_nodes.len() {
            let name = self.base_nodes[b].name.as_bytes();
            buf[end - name.len()..end].copy_from_slice(name);
            end = (end - name.len()).saturating_sub(1);
            b = self.base_nodes[b].parent;
        }
        String::from_utf8(buf).map_err(|_| EIO)
    }

    /// A base inode still at its base path: content or permission changes
    /// (a directory's too, with no content hash).
    fn diff_in_place(&mut self, ino: u64, bi: usize, path: Option<&str>, out: &mut Vec<OverlayDiffEntry>) -> Result<(), i32> {
        let base_mode = self.base_nodes[bi].mode & PERM;
        let NodeRef::Slot(s) = self.node(ino)? else { return Ok(()) };
        let mode = s.mode & PERM;
        let owned = match &s.data {
            InodeData::File(FileData::Owned(f)) => Some((body_sha(f), f.len as u64)),
            _ => None,
        };
        let entry = match self.base_nodes[bi].kind {
            BaseKind::Dir { .. } if mode != base_mode => {
                OverlayDiffEntry::ModeChanged { path: reported(path)?, base_mode, mode, sha256: [0; 32] }
            }
            BaseKind::File { base_id, .. } => match owned {
                Some((sha256, size)) => {
                    let base_sha256 = self.base_sha(base_id)?;
                    if base_sha256 != sha256 {
                        OverlayDiffEntry::ModifiedFile { path: reported(path)?, mode, base_mode, size, base_sha256, sha256 }
                    } else if mode != base_mode {
                        OverlayDiffEntry::ModeChanged { path: reported(path)?, base_mode, mode, sha256 }
                    } else {
                        return Ok(());
                    }
                }
                None if mode != base_mode => {
                    let sha256 = self.base_sha(base_id)?;
                    OverlayDiffEntry::ModeChanged { path: reported(path)?, base_mode, mode, sha256 }
                }
                None => return Ok(()),
            },
            _ => return Ok(()),
        };
        try_push(out, entry)
    }

    /// An inode that is not where the base had it: created or moved here.
    fn diff_added(&mut self, ino: u64, kind: VfsKind, path: Option<&str>, out: &mut Vec<OverlayDiffEntry>) -> Result<(), i32> {
        let path = reported(path)?;
        let attr = self.attr(ino)?;
        let mode = attr.mode & PERM;
        let entry = match kind {
            VfsKind::File => OverlayDiffEntry::AddedFile { path, mode, size: attr.size, sha256: self.content_hash(ino)? },
            VfsKind::Dir => OverlayDiffEntry::AddedDir { path, mode },
            VfsKind::Symlink => OverlayDiffEntry::AddedSymlink { path, target: self.read_link(ino)? },
        };
        try_push(out, entry)
    }

    /// Everything the overlay changed against the base: deletions first
    /// (children before parents), then additions and modifications in path
    /// order. Iterative; never reads or hashes an untouched base file.
    pub fn diff(&mut self) -> Result<Vec<OverlayDiffEntry>, i32> {
        self.finish_sweep();
        let n = self.base_nodes.len();
        let mut home = Vec::new();
        home.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        home.resize(n, false);
        if let Some(root) = home.first_mut() {
            *root = true;
        }
        let dirty = self.dirty_base()?;
        let mut changed = Vec::new();
        self.diff_in_place(ROOT_INO, 0, Some(""), &mut changed)?;
        let (mut stack, mut scratch) = (Vec::new(), Vec::new());
        try_push(&mut stack, (ROOT_INO, Some(String::new()), true))?;
        while let Some((dir, path, dir_home)) = stack.pop() {
            let dir_bi = if dir_home { self.base_idx_of(dir) } else { None };
            for (name, ino, kind) in self.list_dir(dir, None, usize::MAX)? {
                let bi = self.base_idx_of(ino).filter(|&b| {
                    let n = &self.base_nodes[b];
                    b != 0 && Some(n.parent) == dir_bi && n.name == name
                });
                if let Some(b) = bi.filter(|&b| !dirty[b]) {
                    self.mark_home(b, &mut home, &mut scratch)?;
                    continue;
                }
                let child = try_join_path(path.as_deref(), &name)?;
                let is_dir = kind == VfsKind::Dir;
                match bi {
                    Some(b) => {
                        home[b] = true;
                        self.diff_in_place(ino, b, child.as_deref(), &mut changed)?;
                        if is_dir {
                            try_push(&mut stack, (ino, child, true))?;
                        }
                    }
                    None => {
                        self.diff_added(ino, kind, child.as_deref(), &mut changed)?;
                        if is_dir {
                            try_push(&mut stack, (ino, child, false))?;
                        }
                    }
                }
            }
        }
        let mut deleted: Vec<(OverlayDiffEntry, u32)> = Vec::new();
        for bi in 1..self.base_nodes.len() {
            if home[bi] {
                continue;
            }
            let path = self.base_path(bi)?;
            let base_mode = self.base_nodes[bi].mode & PERM;
            let entry = match &self.base_nodes[bi].kind {
                BaseKind::Dir { .. } => OverlayDiffEntry::DeletedDir { path },
                BaseKind::Symlink(t) => OverlayDiffEntry::DeletedSymlink { path, base_target: try_string(t)? },
                &BaseKind::File { base_id, .. } => OverlayDiffEntry::DeletedFile { path, base_sha256: self.base_sha(base_id)? },
            };
            try_push(&mut deleted, (entry, base_mode))?;
        }
        // Base paths are unique: fold by binary search, marking what folded.
        deleted.sort_unstable_by(|a, b| path_of(&a.0).cmp(path_of(&b.0)));
        let mut live = Vec::new();
        live.try_reserve_exact(deleted.len()).map_err(|_| ENOMEM)?;
        live.resize(deleted.len(), true);
        let mut rest = Vec::new();
        rest.try_reserve_exact(changed.len()).map_err(|_| ENOMEM)?;
        for entry in changed {
            let hit = deleted.binary_search_by(|d| path_of(&d.0).cmp(path_of(&entry))).ok().filter(|&k| live[k]);
            let Some(k) = hit else {
                rest.push(entry);
                continue;
            };
            let (gone, base_mode) = &mut deleted[k];
            let base_mode = *base_mode;
            let folded = match (entry, gone) {
                (OverlayDiffEntry::AddedFile { path, mode, size, sha256 }, OverlayDiffEntry::DeletedFile { base_sha256, .. }) => {
                    let base_sha256 = *base_sha256;
                    if base_sha256 != sha256 {
                        Some(OverlayDiffEntry::ModifiedFile { path, mode, base_mode, size, base_sha256, sha256 })
                    } else {
                        (mode != base_mode).then_some(OverlayDiffEntry::ModeChanged { path, base_mode, mode, sha256 })
                    }
                }
                (OverlayDiffEntry::AddedSymlink { path, target }, OverlayDiffEntry::DeletedSymlink { base_target, .. }) => {
                    (*base_target != target).then(|| OverlayDiffEntry::ModifiedSymlink { path, base_target: core::mem::take(base_target), target })
                }
                (OverlayDiffEntry::AddedDir { path, mode }, OverlayDiffEntry::DeletedDir { .. }) => {
                    (mode != base_mode).then_some(OverlayDiffEntry::ModeChanged { path, base_mode, mode, sha256: [0; 32] })
                }
                (entry, _) => {
                    rest.push(entry);
                    continue;
                }
            };
            live[k] = false;
            rest.extend(folded);
        }
        rest.sort_unstable_by(|a, b| path_of(a).cmp(path_of(b)));
        let mut out = Vec::new();
        out.try_reserve_exact(live.iter().filter(|&&l| l).count() + rest.len()).map_err(|_| ENOMEM)?;
        for ((entry, _), keep) in deleted.into_iter().zip(live).rev() {
            if keep {
                out.push(entry);
            }
        }
        out.extend(rest);
        Ok(out)
    }

    /// Base nodes at or above a change: a slot that is persistent, dirty,
    /// moved, unlinked or owns its body, a directory with overlay entries, or
    /// a base entry gone for good. Below a clean node nothing changed.
    fn dirty_base(&self) -> Result<Vec<bool>, i32> {
        let n = self.base_nodes.len();
        let mut dirty = Vec::new();
        dirty.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        dirty.resize(n, false);
        let mut mark = |mut b: usize| {
            while b < n && !dirty[b] {
                dirty[b] = true;
                if b == 0 {
                    break;
                }
                b = self.base_nodes[b].parent;
            }
        };
        for (_, &i) in self.ino_to_slot.iter() {
            let Some(Some(s)) = self.inodes.get(i) else { continue };
            let data_changed = match &s.data {
                InodeData::File(FileData::Owned(_)) => true,
                InodeData::Dir(d) => !d.overlay.is_empty(),
                _ => false,
            };
            if s.overlay_owned || s.meta_dirty || s.moved || s.unlinked || data_changed {
                s.base_idx.into_iter().for_each(&mut mark);
            }
        }
        self.base_deleted.iter().enumerate().filter(|(_, &d)| d).for_each(|(b, _)| mark(b));
        Ok(dirty)
    }

    /// Marks base node `b` and its whole base subtree as at home.
    fn mark_home(&self, b: usize, home: &mut [bool], stack: &mut Vec<usize>) -> Result<(), i32> {
        stack.clear();
        try_push(stack, b)?;
        while let Some(x) = stack.pop() {
            home[x] = true;
            for &c in &self.base_nodes[x].children {
                try_push(stack, c)?;
            }
        }
        Ok(())
    }

    /// Deterministic SHA-256 of the workspace: the immutable base (its
    /// metadata digest and the provider's identity), the limits, the counters,
    /// the deleted base entries and every arena slot (in inode order) with its
    /// references, flags, charge, times and owned data. Untouched base files
    /// are not read. Refused when the provider's identity is not durable
    /// (`InMemoryBaseProvider::new`): two such digests could match while
    /// the bodies behind them differ.
    pub fn snapshot_digest(&mut self) -> Result<[u8; 32], SoftVmError> {
        if !self.provider.has_durable_identity() {
            return Err(SoftVmError::InvalidSnapshot("base provider lacks durable identity"));
        }
        Ok(self.process_local_digest())
    }

    /// The same digest for any provider, meaningful only within this
    /// process (a provider without a durable identity is told apart from
    /// others only by a process-local counter).
    pub fn process_local_digest(&mut self) -> [u8; 32] {
        self.finish_sweep();
        let gen = self.session_gen;
        let mut h = Sha256::new();
        h.update(b"MKPCOW02");
        h.update(&self.base_digest);
        h.update(&self.provider.identity_hash());
        let counters = [
            self.limits.max_overlay_bytes as u64,
            self.limits.max_overlay_inodes as u64,
            self.base_nodes.len() as u64,
            self.next_ino,
            self.used_overlay_bytes as u64,
            self.overlay_inode_count as u64,
        ];
        for v in counters {
            h.update(&v.to_le_bytes());
        }
        for (bi, _) in self.base_deleted.iter().enumerate().filter(|(_, &d)| d) {
            h.update(&(bi as u64).to_le_bytes());
        }
        h.update(&u64::MAX.to_le_bytes());
        for (&ino, &i) in self.ino_to_slot.iter() {
            let Some(Some(s)) = self.inodes.get(i) else { continue };
            let flags = u8::from(s.unlinked) | u8::from(s.overlay_owned) << 1 | u8::from(s.moved) << 2 | u8::from(s.meta_dirty) << 3;
            let base = s.base_idx.map_or(u64::MAX, |b| b as u64);
            let (lookups, opens) = s.refs(gen);
            let fields = [ino, s.parent, base, lookups, u64::from(opens), u64::from(s.mode), s.charged_bytes as u64];
            for v in fields {
                h.update(&v.to_le_bytes());
            }
            h.update(&[flags]);
            for t in [s.atime, s.mtime, s.ctime] {
                h.update(&t.s.to_le_bytes());
                h.update(&t.ns.to_le_bytes());
            }
            match &s.data {
                InodeData::File(FileData::Base { base_id, len }) => {
                    h.update(&[1]);
                    h.update(&base_id.to_le_bytes());
                    h.update(&len.to_le_bytes());
                }
                InodeData::File(FileData::Owned(f)) => {
                    h.update(&[2]);
                    h.update(&(f.len as u64).to_le_bytes());
                    f.parts().for_each(|p| h.update(p));
                }
                InodeData::Dir(d) => {
                    h.update(&[3]);
                    h.update(&d.version.to_le_bytes());
                    h.update(&(d.overlay.len() as u64).to_le_bytes());
                    for (name, e) in d.overlay.iter() {
                        h.update(&(name.len() as u64).to_le_bytes());
                        h.update(name.as_bytes());
                        match e {
                            OverlayEntry::Present(x) => h.update(&x.to_le_bytes()),
                            OverlayEntry::Whiteout => h.update(&[0xff]),
                        }
                    }
                }
                InodeData::Symlink(t) => {
                    h.update(&[4]);
                    h.update(&(t.len() as u64).to_le_bytes());
                    h.update(t.as_bytes());
                }
            }
        }
        h.finalize()
    }

    /// Drops every overlay change: back to the bare base, 0 overlay bytes and inodes.
    pub fn rollback(&mut self) {
        self.inodes.clear();
        self.free_slots.clear();
        self.ino_to_slot.clear();
        self.base_deleted.iter_mut().for_each(|d| *d = false);
        self.next_ino = self.base_nodes.len() as u64 + 1;
        self.used_overlay_bytes = 0;
        self.overlay_inode_count = 0;
        self.quota_hit = None;
        self.work_bytes = 0;
        self.sweep = None;
    }
}
