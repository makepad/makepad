//! Lazy copy-on-write workspace behind `virtio-fs` (Plan §3.4).
//!
//! The base is a metadata-only [`BaseMetaTree`] flattened at `new()` into an
//! immutable arena (`ino = base index + 1`, root = 1) without one provider
//! call. File bodies stay with the [`BaseContentProvider`]: a base file is read
//! only when the guest reads it or first writes or truncates it (then its body
//! moves into the overlay under `max_overlay_bytes`), and hashed only when
//! `diff()` needs to compare it.
//!
//! Inodes the guest references or the overlay changed live in a flat slot
//! arena keyed by inode number; clean base inodes with no FUSE references are
//! evicted again, so only overlay-created or mutated inodes count against
//! `max_overlay_inodes`. Directories hold their overlay as a sorted map of
//! `Present(ino)` / `Whiteout` entries merged with the sorted base children.
//! Both maps are [`FallibleMap`]s: whatever the guest grows is allocated
//! fallibly (`ENOMEM`). Every walk (rename cycle check, `diff()`) is iterative.
//!
//! Errors are negative POSIX errnos, as FUSE and `ReadOnlyVfs` want them.
use super::{cow_fs_base::EmptyBaseProvider, cow_fs_job::ChunkedFile, fallible_map::FallibleMap};
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::ops::Bound;
use makepad_os_arm64_softvm_accel::{VfsKind, VfsMeta};
use makepad_os_core::ota::Sha256;

/// Negative POSIX errnos.
pub mod errno {
    pub const EPERM: i32 = -1;
    pub const ENOENT: i32 = -2;
    pub const EIO: i32 = -5;
    pub const EBADF: i32 = -9;
    pub const ENOMEM: i32 = -12;
    pub const EACCES: i32 = -13;
    pub const EEXIST: i32 = -17;
    pub const ENOTDIR: i32 = -20;
    pub const EISDIR: i32 = -21;
    pub const EINVAL: i32 = -22;
    pub const ENFILE: i32 = -23;
    pub const EFBIG: i32 = -27;
    pub const ENOSPC: i32 = -28;
    pub const ENAMETOOLONG: i32 = -36;
    pub const ENOSYS: i32 = -38;
    pub const ENOTEMPTY: i32 = -39;
    pub const ELOOP: i32 = -40;
}
use errno::*;

pub const ROOT_INO: u64 = 1;
pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const NAME_MAX: usize = 255;
pub const SYMLINK_MAX: usize = 4095;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BaseMetaEntry {
    File { base_id: u32, len: u64, mode: u32, mtime_s: i64, mtime_ns: u32 },
    Dir { mode: u32, mtime_s: i64, mtime_ns: u32 },
    Symlink { target: String, mtime_s: i64, mtime_ns: u32 },
}

/// Metadata-only immutable workspace tree: normalized relative paths
/// (`"src/lib.rs"`, no leading `/`, no `.` or `..`). Missing parents are
/// synthesized as directories; entries with an invalid path are left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BaseMetaTree {
    pub entries: BTreeMap<String, BaseMetaEntry>,
}

/// Lazy, range-based content and hash provider for immutable base files.
pub trait BaseContentProvider: Send {
    /// Fills `buf` from `offset`; the bytes read. Short reads are retried; a
    /// zero before the file's metadata length, or more than asked, is `EIO`.
    fn read_range(&mut self, base_id: u32, offset: u64, buf: &mut [u8]) -> Result<usize, i32>;
    /// Called only for files `CowOverlayFs::diff()` has to compare.
    fn sha256(&mut self, base_id: u32) -> Result<[u8; 32], i32>;
    /// The immutable version of the content behind the base ids (a content
    /// store's snapshot id, say), bound into `snapshot_digest()`: two
    /// providers whose bodies may differ must answer differently. Known up
    /// front: it reads no file body.
    fn identity_hash(&self) -> [u8; 32];
    /// Whether `identity_hash` names the content beyond this process (a
    /// content store's snapshot id), so `snapshot_digest()` may bind it.
    fn has_durable_identity(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayLimits {
    pub max_overlay_bytes: usize,
    /// Counts overlay-created or mutated inodes only.
    pub max_overlay_inodes: usize,
}

impl Default for OverlayLimits {
    fn default() -> Self {
        Self { max_overlay_bytes: 512 * 1024 * 1024, max_overlay_inodes: 65_536 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayDiffEntry {
    AddedFile { path: String, mode: u32, size: u64, sha256: [u8; 32] },
    ModifiedFile { path: String, mode: u32, base_mode: u32, size: u64, base_sha256: [u8; 32], sha256: [u8; 32] },
    DeletedFile { path: String, base_sha256: [u8; 32] },
    ModeChanged { path: String, base_mode: u32, mode: u32, sha256: [u8; 32] },
    AddedDir { path: String, mode: u32 },
    DeletedDir { path: String },
    AddedSymlink { path: String, target: String },
    ModifiedSymlink { path: String, base_target: String, target: String },
    DeletedSymlink { path: String, base_target: String },
}

/// A timestamp: seconds since the epoch and nanoseconds `< 1e9`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ts {
    pub s: i64,
    pub ns: u32,
}

impl Ts {
    pub fn new(s: i64, ns: u32) -> Self {
        Self { s, ns: ns.min(999_999_999) }
    }
    pub fn from_wall_ns(wall_ns: u64) -> Self {
        Self { s: (wall_ns / 1_000_000_000) as i64, ns: (wall_ns % 1_000_000_000) as u32 }
    }
    pub fn total_ns(self) -> i64 {
        self.s.saturating_mul(1_000_000_000).saturating_add(i64::from(self.ns))
    }
}

/// What the guest sees of an inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsAttr {
    pub ino: u64,
    pub kind: VfsKind,
    pub size: u64,
    pub blocks: u64,
    /// Full `st_mode`: type bits and permissions.
    pub mode: u32,
    pub nlink: u32,
    pub atime: Ts,
    pub mtime: Ts,
    pub ctime: Ts,
}

#[derive(Clone, Debug)]
pub(super) enum BaseKind {
    File { base_id: u32, len: u64 },
    Dir { subdirs: u32 },
    Symlink(String),
}

#[derive(Clone, Debug)]
pub(super) struct BaseNode {
    pub name: String,
    pub parent: usize,
    pub kind: BaseKind,
    pub mode: u32,
    pub mtime: Ts,
    /// Base children sorted by name (directories only).
    pub children: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(super) enum FileData {
    Base { base_id: u32, len: u64 },
    /// An overlay body, in 4 KiB chunks (see `cow_fs_job`).
    Owned(ChunkedFile),
}

impl FileData {
    /// A new empty overlay body.
    pub(super) const EMPTY: FileData = FileData::Owned(ChunkedFile::EMPTY);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OverlayEntry {
    Present(u64),
    Whiteout,
}

#[derive(Debug, Default)]
pub(super) struct DirState {
    pub overlay: FallibleMap<String, OverlayEntry>,
    /// Bumped on every change to `overlay`, so a directory cursor knows
    /// whether counting entries from a checkpoint still lands where it did.
    pub version: u64,
}

#[derive(Debug)]
pub(super) enum InodeData {
    File(FileData),
    Dir(DirState),
    Symlink(String),
}

#[derive(Debug)]
pub(super) struct InodeSlot {
    pub ino: u64,
    pub parent: u64,
    pub base_idx: Option<usize>,
    /// FUSE lookup and open references, valid only in session `ref_gen`
    /// (see `cow_fs_refs`): read them through `refs`/`refs_mut`.
    pub(super) lookups: u64,
    pub(super) opens: u32,
    pub(super) ref_gen: u64,
    pub unlinked: bool,
    /// Persistent and counted against `max_overlay_inodes`: created, written,
    /// chmod-ed, moved, or a directory whose entries changed. Never the root.
    pub overlay_owned: bool,
    /// Exactly what this slot holds against `max_overlay_bytes` (an owned
    /// body's capacity, a created symlink's target).
    pub charged_bytes: usize,
    /// Not at its base parent under its base name.
    pub moved: bool,
    pub meta_dirty: bool,
    pub mode: u32,
    pub atime: Ts,
    pub mtime: Ts,
    pub ctime: Ts,
    pub data: InodeData,
}

/// An inode either materialized in the arena or still only in the base.
pub(super) enum NodeRef<'a> {
    Slot(&'a InodeSlot),
    Base(usize),
}

/// A workspace's immutable metadata and content identity. Each new overlay
/// gets its own reader, so independent workers never lock a shared provider.
#[derive(Clone)]
pub struct PreparedBase {
    nodes: Arc<Vec<BaseNode>>,
    digest: [u8; 32],
    identity: [u8; 32],
    durable: bool,
}

impl PreparedBase {
    /// Open a clean overlay on the same base. Only the deletion flags grow
    /// with the base here. No paths are rebuilt or file bodies read.
    pub fn overlay(&self, provider: Box<dyn BaseContentProvider>, limits: OverlayLimits) -> Result<CowOverlayFs, i32> {
        if provider.identity_hash() != self.identity || provider.has_durable_identity() != self.durable {
            return Err(EINVAL);
        }
        let mut deleted = Vec::new();
        deleted.try_reserve_exact(self.nodes.len()).map_err(|_| ENOMEM)?;
        deleted.resize(self.nodes.len(), false);
        Ok(CowOverlayFs::from_base(self.nodes.clone(), self.digest, provider, limits, deleted))
    }
}

pub struct CowOverlayFs {
    pub(super) base_nodes: Arc<Vec<BaseNode>>,
    pub(super) provider: Box<dyn BaseContentProvider>,
    pub(super) limits: OverlayLimits,
    pub(super) inodes: Vec<Option<InodeSlot>>,
    pub(super) free_slots: Vec<usize>,
    pub(super) ino_to_slot: FallibleMap<u64, usize>,
    pub(super) base_deleted: Vec<bool>,
    pub(super) next_ino: u64,
    pub(super) used_overlay_bytes: usize,
    pub(super) overlay_inode_count: usize,
    pub(super) quota_hit: Option<u8>,
    /// SHA-256 of the flattened base metadata, computed once by `new()`.
    pub(super) base_digest: [u8; 32],
    /// Host bytes copied or zeroed since `take_work_bytes` (base reads,
    /// writes, resize steps); host reads through `ReadOnlyVfs` add none.
    pub(super) work_bytes: u64,
    /// The FUSE session references count in (see `cow_fs_refs`).
    pub(super) session_gen: u64,
    /// After a session ended: the next inode the reference sweep visits.
    pub(super) sweep: Option<u64>,
}

/// A copy of `s` whose allocation failure is `ENOMEM` instead of an abort.
pub(super) fn try_string(s: &str) -> Result<String, i32> {
    let mut out = String::new();
    out.try_reserve_exact(s.len()).map_err(|_| ENOMEM)?;
    out.push_str(s);
    Ok(out)
}

/// A name the mutation API accepts: `ENAMETOOLONG` past `NAME_MAX`, `EINVAL` otherwise invalid.
pub(super) fn check_name(name: &str) -> Result<(), i32> {
    if name.len() > NAME_MAX {
        Err(ENAMETOOLONG)
    } else if !valid_name(name) {
        Err(EINVAL)
    } else {
        Ok(())
    }
}

/// SHA-256 over every base node's parent, name, mode, mtime and kind.
fn base_digest(nodes: &[BaseNode]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"MKPBASE1");
    for n in nodes {
        h.update(&(n.parent as u64).to_le_bytes());
        h.update(&(n.name.len() as u64).to_le_bytes());
        h.update(n.name.as_bytes());
        h.update(&n.mode.to_le_bytes());
        h.update(&n.mtime.s.to_le_bytes());
        h.update(&n.mtime.ns.to_le_bytes());
        match &n.kind {
            BaseKind::File { base_id, len } => {
                h.update(&[1]);
                h.update(&base_id.to_le_bytes());
                h.update(&len.to_le_bytes());
            }
            BaseKind::Dir { .. } => h.update(&[2]),
            BaseKind::Symlink(t) => {
                h.update(&[3]);
                h.update(&(t.len() as u64).to_le_bytes());
                h.update(t.as_bytes());
            }
        }
    }
    h.finalize()
}

/// A path component as FUSE `name_at` accepts it.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == b'/' || b < 0x20 || b == 0x7f)
}

fn base_node(name: &str, parent: usize, entry: &BaseMetaEntry) -> BaseNode {
    let (kind, mode, mtime) = match entry {
        BaseMetaEntry::File { base_id, len, mode, mtime_s, mtime_ns } => {
            (BaseKind::File { base_id: *base_id, len: *len }, S_IFREG | (mode & 0o7777), Ts::new(*mtime_s, *mtime_ns))
        }
        BaseMetaEntry::Dir { mode, mtime_s, mtime_ns } => (BaseKind::Dir { subdirs: 0 }, S_IFDIR | (mode & 0o7777), Ts::new(*mtime_s, *mtime_ns)),
        BaseMetaEntry::Symlink { target, mtime_s, mtime_ns } => (BaseKind::Symlink(target.clone()), S_IFLNK | 0o777, Ts::new(*mtime_s, *mtime_ns)),
    };
    BaseNode { name: name.to_string(), parent, kind, mode, mtime, children: Vec::new() }
}

impl CowOverlayFs {
    /// Flattens `tree` into the base arena. Reads no file and calls no provider method.
    pub fn new(tree: BaseMetaTree, provider: Box<dyn BaseContentProvider>, limits: OverlayLimits) -> Self {
        let root_dir = BaseMetaEntry::Dir { mode: 0o755, mtime_s: 0, mtime_ns: 0 };
        let root_meta = match tree.entries.get("") {
            Some(e @ BaseMetaEntry::Dir { .. }) => e,
            _ => &root_dir,
        };
        let mut nodes = alloc::vec![base_node("", 0, root_meta)];
        // Every node's path, for this pass only. Entries arrive sorted, so a
        // path comes before every path below it.
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        let synth = BaseMetaEntry::Dir { mode: 0o755, mtime_s: 0, mtime_ns: 0 };
        for (path, entry) in &tree.entries {
            if path.is_empty() || !path.split('/').all(valid_name) {
                continue;
            }
            let (mut parent, mut end) = (0usize, 0usize);
            for (i, comp) in path.split('/').enumerate() {
                end += comp.len() + usize::from(i > 0);
                let last = end == path.len();
                if let Some(&idx) = index.get(&path[..end]) {
                    // A duplicate, or a file where a directory is needed: leave the entry out.
                    if last || !matches!(nodes[idx].kind, BaseKind::Dir { .. }) {
                        break;
                    }
                    parent = idx;
                    continue;
                }
                let idx = nodes.len();
                nodes.push(base_node(comp, parent, if last { entry } else { &synth }));
                nodes[parent].children.push(idx);
                if matches!(nodes[idx].kind, BaseKind::Dir { .. }) {
                    if let BaseKind::Dir { subdirs } = &mut nodes[parent].kind {
                        *subdirs += 1;
                    }
                }
                index.insert(path[..end].to_string(), idx);
                parent = idx;
            }
        }
        drop(index);
        for i in 0..nodes.len() {
            let mut children = core::mem::take(&mut nodes[i].children);
            children.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
            nodes[i].children = children;
        }
        let deleted = alloc::vec![false; nodes.len()];
        let digest = base_digest(&nodes);
        Self::from_base(Arc::new(nodes), digest, provider, limits, deleted)
    }

    fn from_base(base_nodes: Arc<Vec<BaseNode>>, base_digest: [u8; 32], provider: Box<dyn BaseContentProvider>,
        limits: OverlayLimits, base_deleted: Vec<bool>) -> Self {
        Self {
            base_digest,
            work_bytes: 0,
            next_ino: base_nodes.len() as u64 + 1,
            base_nodes,
            provider,
            limits,
            inodes: Vec::new(),
            free_slots: Vec::new(),
            ino_to_slot: FallibleMap::new(),
            base_deleted,
            used_overlay_bytes: 0,
            overlay_inode_count: 0,
            quota_hit: None,
            session_gen: 1,
            sweep: None,
        }
    }

    /// Share the original base, excluding even this overlay's pending edits
    /// and open handles. The handle can outlive its originating workspace.
    pub fn prepared_base(&self) -> PreparedBase {
        PreparedBase {
            nodes: self.base_nodes.clone(),
            digest: self.base_digest,
            identity: self.provider.identity_hash(),
            durable: self.provider.has_durable_identity(),
        }
    }

    /// An empty workspace: just the root directory.
    pub fn empty() -> Self {
        Self::new(BaseMetaTree::default(), Box::new(EmptyBaseProvider), OverlayLimits::default())
    }

    pub fn limits(&self) -> OverlayLimits {
        self.limits
    }
    pub fn used_overlay_bytes(&self) -> usize {
        self.used_overlay_bytes
    }
    pub fn overlay_inode_count(&self) -> usize {
        self.overlay_inode_count
    }
    pub fn base_inode_count(&self) -> usize {
        self.base_nodes.len()
    }
    /// Slots in the arena (referenced, changed or open inodes).
    pub fn live_slots(&self) -> usize {
        self.ino_to_slot.len()
    }
    /// The cap a write last ran into, once (for `AuditEvent::FsQuotaHit`).
    pub fn take_quota_hit(&mut self) -> Option<u8> {
        self.quota_hit.take()
    }
    /// Host bytes copied since the last call, for the device to charge.
    pub fn take_work_bytes(&mut self) -> u64 {
        core::mem::take(&mut self.work_bytes)
    }
    /// The immutable base's identity: its flattened metadata.
    pub fn base_digest(&self) -> [u8; 32] {
        self.base_digest
    }
    pub(super) fn slot_of(&self, ino: u64) -> Option<&InodeSlot> {
        self.ino_to_slot.get(&ino).and_then(|&i| self.inodes.get(i)).and_then(Option::as_ref)
    }

    pub(super) fn slot_at(&mut self, i: usize) -> Result<&mut InodeSlot, i32> {
        self.inodes.get_mut(i).and_then(Option::as_mut).ok_or(EIO)
    }

    /// The base index of a live base inode that is not in the arena.
    fn base_index(&self, ino: u64) -> Option<usize> {
        let bi = usize::try_from(ino.checked_sub(1)?).ok()?;
        (bi < self.base_nodes.len() && !self.base_deleted.get(bi).copied().unwrap_or(true)).then_some(bi)
    }

    pub(super) fn node(&self, ino: u64) -> Result<NodeRef<'_>, i32> {
        if let Some(slot) = self.slot_of(ino) {
            return Ok(NodeRef::Slot(slot));
        }
        self.base_index(ino).map(NodeRef::Base).ok_or(ENOENT)
    }

    /// The base index behind `ino`, if it is base-backed.
    pub(super) fn base_idx_of(&self, ino: u64) -> Option<usize> {
        match self.node(ino) {
            Ok(NodeRef::Slot(s)) => s.base_idx,
            Ok(NodeRef::Base(bi)) => Some(bi),
            Err(_) => None,
        }
    }

    pub(super) fn kind_of(&self, ino: u64) -> Result<VfsKind, i32> {
        Ok(match self.node(ino)? {
            NodeRef::Slot(s) => match s.data {
                InodeData::File(_) => VfsKind::File,
                InodeData::Dir(_) => VfsKind::Dir,
                InodeData::Symlink(_) => VfsKind::Symlink,
            },
            NodeRef::Base(bi) => match self.base_nodes[bi].kind {
                BaseKind::File { .. } => VfsKind::File,
                BaseKind::Dir { .. } => VfsKind::Dir,
                BaseKind::Symlink(_) => VfsKind::Symlink,
            },
        })
    }

    pub(super) fn parent_of(&self, ino: u64) -> Result<u64, i32> {
        Ok(match self.node(ino)? {
            NodeRef::Slot(s) => s.parent,
            NodeRef::Base(bi) => self.base_nodes[bi].parent as u64 + 1,
        })
    }

    /// A live directory's base index and overlay (`ENOENT` unknown or unlinked, `ENOTDIR`).
    pub(super) fn dir_parts(&self, ino: u64) -> Result<(Option<usize>, Option<&FallibleMap<String, OverlayEntry>>), i32> {
        match self.node(ino)? {
            NodeRef::Slot(s) if s.unlinked => Err(ENOENT),
            NodeRef::Slot(InodeSlot { data: InodeData::Dir(d), base_idx, .. }) => Ok((*base_idx, Some(&d.overlay))),
            NodeRef::Base(bi) if matches!(self.base_nodes[bi].kind, BaseKind::Dir { .. }) => Ok((Some(bi), None)),
            _ => Err(ENOTDIR),
        }
    }

    /// How often directory `ino`'s overlay changed (0 while it has no slot,
    /// and an open directory always has one).
    pub(super) fn dir_version(&self, ino: u64) -> u64 {
        match self.slot_of(ino) {
            Some(InodeSlot { data: InodeData::Dir(d), .. }) => d.version,
            _ => 0,
        }
    }

    pub(super) fn base_child(&self, dir_bi: usize, name: &str) -> Option<usize> {
        let children = &self.base_nodes.get(dir_bi)?.children;
        children.binary_search_by(|&c| self.base_nodes[c].name.as_str().cmp(name)).ok().map(|i| children[i])
    }

    /// The inode named `name` in directory `dir`, `None` when there is none.
    pub(super) fn child_of(&self, dir: u64, name: &str) -> Result<Option<u64>, i32> {
        let (bi, overlay) = self.dir_parts(dir)?;
        if let Some(entry) = overlay.and_then(|o| o.get(name)) {
            return Ok(match *entry {
                OverlayEntry::Present(ino) => Some(ino),
                OverlayEntry::Whiteout => None,
            });
        }
        Ok(bi.and_then(|b| self.base_child(b, name)).map(|c| c as u64 + 1))
    }

    /// Up to `max` entries of `dir` named strictly after `after`, in ascending
    /// byte order: the sorted base children merged with the overlay. O(log N + K).
    pub(super) fn list_dir(&self, dir: u64, after: Option<&str>, max: usize) -> Result<Vec<(String, u64, VfsKind)>, i32> {
        let (bi, overlay) = self.dir_parts(dir)?;
        let base: &[usize] = bi.map_or(&[], |b| &self.base_nodes[b].children);
        let mut i = after.map_or(0, |a| base.partition_point(|&c| self.base_nodes[c].name.as_str() <= a));
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut ov = overlay.into_iter().flat_map(|o| o.range_from::<str>(lower)).peekable();
        let mut out = Vec::new();
        while out.len() < max {
            let b = base.get(i).map(|&c| (self.base_nodes[c].name.as_str(), c as u64 + 1));
            let o = ov.peek().map(|(k, v)| (k.as_str(), **v));
            let (name, entry) = match (b, o) {
                (None, None) => break,
                (Some((bn, ino)), None) => (bn, OverlayEntry::Present(ino)),
                (None, Some(o)) => o,
                (Some((bn, ino)), Some((on, e))) => match bn.cmp(on) {
                    core::cmp::Ordering::Less => (bn, OverlayEntry::Present(ino)),
                    core::cmp::Ordering::Greater => (on, e),
                    core::cmp::Ordering::Equal => {
                        i += 1;
                        (on, e)
                    }
                },
            };
            if o.is_some_and(|(on, _)| on == name) {
                ov.next();
            } else {
                i += 1;
            }
            if let OverlayEntry::Present(ino) = entry {
                if let Ok(kind) = self.kind_of(ino) {
                    out.try_reserve(1).map_err(|_| ENOMEM)?;
                    out.push((try_string(name)?, ino, kind));
                }
            }
        }
        Ok(out)
    }

    pub(super) fn is_empty_dir(&self, dir: u64) -> Result<bool, i32> {
        Ok(self.list_dir(dir, None, 1)?.is_empty())
    }

    /// Subdirectories of a directory: the base count, minus base directories
    /// the overlay masks, plus overlay directories. O(|overlay| log N).
    fn subdirs(&self, bi: Option<usize>, overlay: Option<&FallibleMap<String, OverlayEntry>>) -> u32 {
        let base = bi.map_or(0, |b| match self.base_nodes[b].kind {
            BaseKind::Dir { subdirs } => i64::from(subdirs),
            _ => 0,
        });
        let delta: i64 = overlay.into_iter().flat_map(FallibleMap::iter).map(|(name, e)| {
            let masked = bi.and_then(|b| self.base_child(b, name)).is_some_and(|c| matches!(self.base_nodes[c].kind, BaseKind::Dir { .. }));
            let added = matches!(e, OverlayEntry::Present(ino) if self.kind_of(*ino) == Ok(VfsKind::Dir));
            i64::from(added) - i64::from(masked)
        }).sum();
        (base + delta).clamp(0, i64::from(u32::MAX - 2)) as u32
    }

    pub fn attr(&self, ino: u64) -> Result<FsAttr, i32> {
        let (kind, size, mode, times, unlinked) = match self.node(ino)? {
            NodeRef::Slot(s) => {
                let size = match &s.data {
                    InodeData::File(FileData::Base { len, .. }) => *len,
                    InodeData::File(FileData::Owned(f)) => f.len as u64,
                    InodeData::Dir(_) => 4096,
                    InodeData::Symlink(t) => t.len() as u64,
                };
                (self.kind_of(ino)?, size, s.mode, [s.atime, s.mtime, s.ctime], s.unlinked)
            }
            NodeRef::Base(bi) => {
                let n = &self.base_nodes[bi];
                let size = match &n.kind {
                    BaseKind::File { len, .. } => *len,
                    BaseKind::Dir { .. } => 4096,
                    BaseKind::Symlink(t) => t.len() as u64,
                };
                (self.kind_of(ino)?, size, n.mode, [n.mtime; 3], false)
            }
        };
        let nlink = match (unlinked, kind) {
            (true, _) => 0,
            (false, VfsKind::Dir) => {
                let (bi, overlay) = self.dir_parts(ino)?;
                2 + self.subdirs(bi, overlay)
            }
            (false, _) => 1,
        };
        let [atime, mtime, ctime] = times;
        Ok(FsAttr { ino, kind, size, blocks: size.div_ceil(512), mode, nlink, atime, mtime, ctime })
    }

    /// Materializes a slot for `ino` (a clean copy of a base inode if needed).
    pub(super) fn ensure_slot(&mut self, ino: u64) -> Result<usize, i32> {
        if let Some(&i) = self.ino_to_slot.get(&ino) {
            return Ok(i);
        }
        let bi = self.base_index(ino).ok_or(ENOENT)?;
        let node = &self.base_nodes[bi];
        let data = match &node.kind {
            BaseKind::File { base_id, len } => InodeData::File(FileData::Base { base_id: *base_id, len: *len }),
            BaseKind::Dir { .. } => InodeData::Dir(DirState::default()),
            BaseKind::Symlink(t) => InodeData::Symlink(try_string(t)?),
        };
        let parent = if bi == 0 { ROOT_INO } else { node.parent as u64 + 1 };
        let (mode, t) = (node.mode, node.mtime);
        self.insert_slot(InodeSlot {
            ino,
            parent,
            base_idx: Some(bi),
            lookups: 0,
            opens: 0,
            ref_gen: self.session_gen,
            unlinked: false,
            overlay_owned: false,
            charged_bytes: 0,
            moved: false,
            meta_dirty: false,
            mode,
            atime: t,
            mtime: t,
            ctime: t,
            data,
        })
    }

    /// A free arena index to reuse (stale ones past the end are dropped).
    fn free_slot(&mut self) -> Option<usize> {
        while self.free_slots.last().is_some_and(|&i| i >= self.inodes.len()) {
            self.free_slots.pop();
        }
        self.free_slots.last().copied()
    }

    /// Puts `slot` in the arena and the inode map; on `ENOMEM` neither changed.
    pub(super) fn insert_slot(&mut self, slot: InodeSlot) -> Result<usize, i32> {
        let reuse = self.free_slot();
        if reuse.is_none() {
            self.inodes.try_reserve(1).map_err(|_| ENOMEM)?;
        }
        let i = reuse.unwrap_or(self.inodes.len());
        self.ino_to_slot.insert(slot.ino, i).map_err(|_| ENOMEM)?;
        match reuse {
            Some(i) => {
                self.free_slots.pop();
                self.inodes[i] = Some(slot);
            }
            None => self.inodes.push(Some(slot)),
        }
        Ok(i)
    }

    /// Room for a slot of inode `ino`, so `insert_slot` cannot fail midway
    /// through a mutation.
    pub(super) fn reserve_slot(&mut self, ino: u64) -> Result<(), i32> {
        if self.free_slot().is_none() {
            self.inodes.try_reserve(1).map_err(|_| ENOMEM)?;
        }
        self.ino_to_slot.try_reserve_keys(&[&ino]).map_err(|_| ENOMEM)
    }

    pub(super) fn norm_err(err: i32) -> i32 {
        match err {
            0 => EIO,
            e if e > 0 => e.saturating_neg(),
            e => e,
        }
    }

    /// Fills `buf` from a base file starting at `offset`, looping over the
    /// provider's chunks up to the metadata length: a provider that ends
    /// early or returns more than asked is `EIO`. What was read is charged
    /// as work even when a later chunk fails.
    pub(super) fn read_base(&mut self, base_id: u32, len: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let want = buf.len().min(usize::try_from(len.saturating_sub(offset)).unwrap_or(usize::MAX));
        let mut got = 0;
        let result = loop {
            if got >= want {
                break Ok(got);
            }
            match self.provider.read_range(base_id, offset + got as u64, &mut buf[got..want]) {
                Ok(n) if n == 0 || n > want - got => break Err(EIO),
                Ok(n) => got += n,
                Err(e) => break Err(Self::norm_err(e)),
            }
        };
        self.work_bytes = self.work_bytes.saturating_add(got as u64);
        result
    }

    /// Reads into `buf` at `offset`; the bytes read (fewer only at EOF).
    pub fn read_into(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        let base = match self.node(ino)? {
            NodeRef::Slot(InodeSlot { data: InodeData::File(FileData::Owned(f)), .. }) => {
                return Ok(f.read_at(usize::try_from(offset).unwrap_or(usize::MAX), buf));
            }
            NodeRef::Slot(InodeSlot { data: InodeData::File(FileData::Base { base_id, len }), .. }) => (*base_id, *len),
            NodeRef::Base(bi) => match self.base_nodes[bi].kind {
                BaseKind::File { base_id, len } => (base_id, len),
                BaseKind::Dir { .. } => return Err(EISDIR),
                BaseKind::Symlink(_) => return Err(EINVAL),
            },
            NodeRef::Slot(InodeSlot { data: InodeData::Dir(_), .. }) => return Err(EISDIR),
            NodeRef::Slot(_) => return Err(EINVAL),
        };
        self.read_base(base.0, base.1, offset, buf)
    }

    /// FUSE `READ`: up to `size` bytes at `offset`.
    pub fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let len = self.attr(ino)?.size;
        let n = (size as usize).min(usize::try_from(len.saturating_sub(offset)).unwrap_or(usize::MAX));
        let mut buf = Vec::new();
        buf.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        buf.resize(n, 0);
        let got = self.read_into(ino, offset, &mut buf)?;
        buf.truncate(got);
        Ok(buf)
    }

    pub fn read_link(&self, ino: u64) -> Result<String, i32> {
        match self.node(ino)? {
            NodeRef::Slot(InodeSlot { data: InodeData::Symlink(t), .. }) => try_string(t),
            NodeRef::Base(bi) => match &self.base_nodes[bi].kind {
                BaseKind::Symlink(t) => try_string(t),
                _ => Err(EINVAL),
            },
            NodeRef::Slot(_) => Err(EINVAL),
        }
    }

    /// Directory entries strictly after `after` (FUSE `READDIR`).
    pub fn readdir_from(&self, dir: u64, after: Option<&str>, max: usize) -> Result<Vec<(String, u64, VfsKind)>, i32> {
        self.list_dir(dir, after, max)
    }

    pub(super) fn meta(attr: FsAttr) -> VfsMeta {
        VfsMeta { ino: attr.ino, kind: attr.kind, size: attr.size, mode: attr.mode, mtime_ns: attr.mtime.total_ns() }
    }
}

#[cfg(test)]
#[test]
fn template_forks_share_only_the_pinned_workspace_base() {
    use crate::{InMemoryBaseProvider, SeededEntropy, SoftVm, SoftVmConfig, RAM_MIN};
    let mut tree = BaseMetaTree::default();
    tree.entries.insert("src".into(), BaseMetaEntry::File { base_id: 0, len: 4, mode: 0o644, mtime_s: 0, mtime_ns: 0 });
    let reader = |id| Box::new(InMemoryBaseProvider::with_identity(alloc::vec![b"base".to_vec()], [id; 32]));
    let mut original = CowOverlayFs::new(tree, reader(1), OverlayLimits::default());
    original.unlink(ROOT_INO, "src", 0).unwrap();
    let base = original.prepared_base();
    drop(original);
    assert!(matches!(base.overlay(reader(2), OverlayLimits::default()), Err(EINVAL)));

    let template = SoftVm::new(SoftVmConfig::for_tests(RAM_MIN)).unwrap().snapshot_template().unwrap();
    let fork = |seed, limits| {
        let provider = reader(1);
        let stats = provider.stats();
        let fs = base.overlay(provider, limits).unwrap();
        let vm = SoftVm::from_template(&template, fs, Box::new(SeededEntropy::new([seed; 32]))).unwrap();
        assert_eq!((stats.total_reads(), stats.total_hashes()), (0, 0));
        vm
    };
    let mut a = fork(1, OverlayLimits::default());
    let mut b = fork(2, OverlayLimits { max_overlay_bytes: 0, ..OverlayLimits::default() });
    let a = a.workspace_mut_unmounted().unwrap();
    let b = b.workspace_mut_unmounted().unwrap();
    assert!(Arc::ptr_eq(&a.base_nodes, &b.base_nodes));
    let ino = a.lookup_ref(ROOT_INO, "src").unwrap().unwrap().ino;
    assert_eq!(b.lookup_count(ino), 0);
    assert_eq!(a.write(ino, 0, b"edit", 1), Ok(4));
    assert_eq!(b.write(ino, 0, b"deny", 1), Err(ENOSPC));
    assert_eq!(b.used_overlay_bytes(), 0);
    assert_eq!(b.read(ino, 0, 4).unwrap(), b"base");
    b.unlink(ROOT_INO, "src", 2).unwrap();
    assert_eq!(a.read(ino, 0, 4).unwrap(), b"edit");
    assert!(matches!(a.diff().unwrap().as_slice(), [OverlayDiffEntry::ModifiedFile { .. }]));
    assert!(matches!(b.diff().unwrap().as_slice(), [OverlayDiffEntry::DeletedFile { .. }]));
}
