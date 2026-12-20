//! The lazy workspace base: a metadata-only scan of a host directory.
//!
//! [`HostBaseFs::scan`] walks the workspace with `symlink_metadata` only. It
//! never follows a symlink (a symlink becomes a [`BaseMetaEntry::Symlink`]
//! with its target text), never opens a workspace file, and leaves out what
//! the guest cannot name: entries whose names are not UTF-8 or not valid FUSE
//! names, and special files (sockets, FIFOs, devices). File bodies stay on the
//! host behind a [`HostBaseContentProvider`], which reads them on demand.
//!
//! No `.git` is ever walked as is, at any depth and in any letter case: a
//! nested checkout's config, hooks and logs and a submodule's `gitdir:`
//! pointer (a host path) stay out. For the workspace's own `.git`, `host_git`
//! projects a sanitized virtual `.git/` in its place (see there).
//!
//! Each directory is listed through a handle opened with `O_DIRECTORY |
//! O_NOFOLLOW`, which must be the directory the scan recorded (its `(dev,
//! ino)`). On Linux the listing, every entry's `lstat` and `readlink` and
//! the opening of each subdirectory go through that handle
//! (`/proc/self/fd/<fd>/<name>`), so they happen in exactly the directory
//! that was checked. Everywhere the path must still name that directory once
//! its entries are recorded: a directory swapped during the scan fails the
//! scan rather than record outside entries. The recorded directory
//! identities go to the provider, which checks them again on every host
//! read.
//!
//! Base ids are handed out in path order after the walk, so two scans of the
//! same unchanged tree give the same tree and the same `identity_hash()`: a
//! SHA-256 over every entry's path, kind, mode, mtime, length, host `(dev,
//! ino)` and ctime, plus the bytes of every synthesized file. No
//! process-local counter goes in, so the identity is durable across host
//! processes.
use crate::host_content::{
    anchored, dir_id, open_dir_nofollow, BodySource, DirId, DirIds, FileId, HostBaseContentProvider, HostFile,
};
use crate::host_git;
use makepad_os_arm64_softvm::dev::cow_fs::{valid_name, SYMLINK_MAX};
use makepad_os_arm64_softvm::{BaseMetaEntry, BaseMetaTree};
use makepad_os_core::ota::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The default byte cap of the provider's LRU chunk cache.
pub const DEFAULT_LRU_CAP_BYTES: usize = 32 * 1024 * 1024;

/// Which `.git` the scan projected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GitProjection {
    /// No `.git`, or one that is not projected (a symlink, a pointer to
    /// nowhere, an admin directory that does not point back, an invalid
    /// `HEAD`, a reftable repository): nothing under `.git/` is visible.
    #[default]
    None,
    /// `<workspace>/.git` is a directory.
    Directory,
    /// `<workspace>/.git` is a linked worktree's `gitdir:` file.
    Worktree,
}

/// What a scan found and left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    /// Entries left out: names that are not UTF-8 or no valid FUSE name,
    /// special files, symlinks whose target is not UTF-8 or longer than
    /// `SYMLINK_MAX`, directories that could not be listed.
    pub skipped: usize,
    pub git: GitProjection,
    /// Bytes of git metadata read to build the projection (the `.git` file,
    /// `gitdir`, `commondir`, `config`, `HEAD`, `packed-refs`, `shallow`,
    /// `index` and its shared index). No workspace file, loose ref or object
    /// body is read during a scan.
    pub git_meta_bytes_read: u64,
}

/// A scanned workspace: the tree for `CowOverlayFs::new` and the provider
/// that serves its bodies.
pub struct HostBaseFs {
    pub tree: BaseMetaTree,
    pub provider: HostBaseContentProvider,
    pub report: ScanReport,
}

impl HostBaseFs {
    /// Scans `root` with the default 32 MiB cache cap.
    pub fn scan(root: &Path) -> io::Result<HostBaseFs> {
        Self::scan_with_cache_cap(root, DEFAULT_LRU_CAP_BYTES)
    }

    /// Scans `root`; the provider caches at most `lru_cap_bytes` of bodies.
    /// `root` itself is resolved once (it may sit behind a symlink such as
    /// macOS's `/var`); nothing below it is ever followed.
    pub fn scan_with_cache_cap(root: &Path, lru_cap_bytes: usize) -> io::Result<HostBaseFs> {
        let root = fs::canonicalize(root)?;
        let root_meta = fs::symlink_metadata(&root)?;
        if !root_meta.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the workspace root is not a directory"));
        }
        let mut scan = Scan::start(&root, &root_meta)?;
        let root_pin = scan.held_dir(0, "");
        scan.walk(0, &root, "", "", &|_| true, true, true, root_pin)?;
        host_git::project(&mut scan, &root)?;
        let Scan { roots, dirs, entries, report, .. } = scan;
        let (tree, files, identity) = finish(entries)?;
        let provider = HostBaseContentProvider::new(roots, dirs, files, identity, lru_cap_bytes);
        Ok(HostBaseFs { tree, provider, report })
    }

    pub fn into_parts(self) -> (BaseMetaTree, HostBaseContentProvider) {
        (self.tree, self.provider)
    }
}

/// An entry found by the walk, before base ids are handed out.
pub(crate) enum Pending {
    Dir { mode: u32, mtime: (i64, u32) },
    File { source: BodySource, len: u64, mode: u32, mtime: (i64, u32) },
    Symlink { target: String, mtime: (i64, u32) },
}

/// The state of one scan: the host roots bodies are read under (the
/// workspace first, then a worktree's git directories), the directories
/// recorded under each, and what was found.
pub(crate) struct Scan {
    pub roots: Vec<PathBuf>,
    pub dirs: DirIds,
    /// Directories held open for the whole scan, by root and path under it
    /// (the workspace root, its `.git`): reached through these handles,
    /// never reopened by name.
    pub held: HashMap<(usize, Box<str>), Arc<File>>,
    /// The workspace's `.git` as pinned before the walk (a directory, also
    /// in [`Scan::held`], or a pointer file) and its metadata then.
    pub dot_git: Option<(Arc<File>, Metadata)>,
    pub entries: BTreeMap<String, Pending>,
    pub report: ScanReport,
}

/// `parent/name`, or `name` at the top.
pub(crate) fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn tampered() -> io::Error {
    io::Error::other("a directory changed during the workspace scan")
}

impl Scan {
    /// A scan of the workspace `root` (canonical, the directory `root_meta`
    /// describes), before anything is walked: the root is opened and held
    /// for the whole scan (the walk lists it and `.git` is looked up in it,
    /// never reopened by name), and its `.git` is pinned
    /// ([`host_git::pin_dot_git`]), so one swapped in during the walk is
    /// never the one projected.
    pub(crate) fn start(root: &Path, root_meta: &Metadata) -> io::Result<Scan> {
        let root_pin = Arc::new(open_dir_nofollow(root)?);
        if dir_id(&root_pin.metadata()?) != dir_id(root_meta) {
            return Err(tampered());
        }
        let mut scan = Scan { roots: Vec::new(), dirs: Vec::new(), held: HashMap::new(), dot_git: None, entries: BTreeMap::new(), report: ScanReport::default() };
        scan.push_root(root.to_path_buf(), dir_id(root_meta));
        scan.held.insert((0, Box::from("")), root_pin);
        scan.entries.insert(String::new(), Pending::Dir { mode: mode_of(root_meta), mtime: mtime_of(root_meta) });
        host_git::pin_dot_git(&mut scan, root);
        Ok(scan)
    }

    /// Adds a root (a canonical directory of identity `id`) and records it;
    /// returns its index.
    pub(crate) fn push_root(&mut self, path: PathBuf, id: DirId) -> usize {
        self.roots.push(path);
        self.dirs.push(HashMap::from([(Box::from(""), id)]));
        self.roots.len() - 1
    }

    /// The handle the scan holds on `rel` under `root`, if it holds one.
    pub(crate) fn held_dir(&self, root: usize, rel: &str) -> Option<Arc<File>> {
        self.held.get(&(root, Box::from(rel))).cloned()
    }

    /// Opens `host_rel` under `root` and each directory on the way to it,
    /// each a real directory (never a symlink) opened inside the one before
    /// it ([`anchored`]) unless the scan holds it ([`Scan::held`]), and
    /// records them; a directory recorded before must be the same one.
    /// Returns the last directory's handle and path.
    pub(crate) fn pin_dirs(&mut self, root: usize, host_rel: &str) -> Option<(Arc<File>, PathBuf)> {
        let mut path = self.roots[root].clone();
        let open = |held: Option<Arc<File>>, at: &Path| held.map_or_else(|| open_dir_nofollow(at).map(Arc::new).ok(), Some);
        let mut dir = open(self.held_dir(root, ""), &path)?;
        let mut rel = String::new();
        let mut parts = host_rel.split('/').filter(|p| !p.is_empty());
        loop {
            let id = dir_id(&dir.metadata().ok()?);
            if *self.dirs[root].entry(rel.as_str().into()).or_insert(id) != id {
                return None;
            }
            let Some(part) = parts.next() else { return Some((dir, path)) };
            let at = anchored(&dir, &path).join(part);
            path.push(part);
            rel = join_rel(&rel, part);
            dir = open(self.held_dir(root, &rel), &at)?;
        }
    }

    /// Walks the recorded directory `dir` (`host_rel` under `root`, shown at
    /// `tree_path`): every entry below, in name order, iteratively, through
    /// pinned directory handles (module docs). `keep` sees each entry's path
    /// relative to the root and may leave it (and its subtree) out; any
    /// `.git` is always left out; symlinks are kept only with `links`. A
    /// directory that cannot be listed is skipped, except the first when
    /// `required`; a directory swapped during the walk is an error.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walk(
        &mut self,
        root: usize,
        dir: &Path,
        host_rel: &str,
        tree_path: &str,
        keep: &dyn Fn(&str) -> bool,
        required: bool,
        links: bool,
        mut start: Option<Arc<File>>,
    ) -> io::Result<()> {
        // Each entry: where to open the directory (inside its parent's
        // handle, which it holds), its path, and where it goes.
        type Visit = (PathBuf, PathBuf, Option<Arc<File>>, String, String);
        let mut stack: Vec<Visit> = vec![(dir.to_path_buf(), dir.to_path_buf(), None, host_rel.to_string(), tree_path.to_string())];
        let mut first = true;
        while let Some((open_at, dir, _parent, host_rel, tree_path)) = stack.pop() {
            let expected = self.dirs[root].get(host_rel.as_str()).copied();
            // The first directory may come open already (`start`, a handle the caller holds).
            let pinned = start.take().map_or_else(|| open_dir_nofollow(&open_at).map(Arc::new), Ok);
            let pinned = pinned.and_then(|pin| Ok((dir_id(&pin.metadata()?), pin)));
            let listing = pinned.and_then(|(id, pin)| {
                let at = anchored(&pin, &dir);
                Ok((id, fs::read_dir(&at)?, at, pin))
            });
            let (id, listing, at, pin) = match listing {
                Ok(found) => found,
                Err(err) if first && required => return Err(err),
                Err(_) => {
                    self.report.skipped += 1;
                    first = false;
                    continue;
                }
            };
            first = false;
            if Some(id) != expected {
                return Err(tampered());
            }
            let mut names = Vec::new();
            for entry in listing {
                let Ok(entry) = entry else {
                    self.report.skipped += 1;
                    continue;
                };
                match entry.file_name().into_string() {
                    Ok(name) if valid_name(&name) => names.push(name),
                    _ => self.report.skipped += 1,
                }
            }
            names.sort_unstable();
            // Pushed in reverse so the walk visits directories in name order.
            let mut subdirs = Vec::new();
            for name in names {
                let child_rel = join_rel(&host_rel, &name);
                if name.eq_ignore_ascii_case(".git") || !keep(&child_rel) {
                    continue;
                }
                let child_tree = join_rel(&tree_path, &name);
                let child = at.join(&name);
                if let Some(is_dir) = self.add(root, &child, &child_rel, &child_tree, links) {
                    if is_dir {
                        subdirs.push((child, dir.join(&name), Some(pin.clone()), child_rel, child_tree));
                    }
                }
            }
            // The path still names the directory that was listed, so every
            // entry recorded above came from it.
            if fs::symlink_metadata(&dir).map(|meta| dir_id(&meta)).ok() != Some(id) {
                return Err(tampered());
            }
            drop(pin);
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(())
    }

    /// Records the entry at `path` (never followed) under `tree_path`; a
    /// symlink only with `links`. `Some(true)` for a directory (whose
    /// identity is recorded too), `Some(false)` for anything else kept,
    /// `None` when it was left out.
    pub(crate) fn add(&mut self, root: usize, path: &Path, host_rel: &str, tree_path: &str, links: bool) -> Option<bool> {
        let Ok(meta) = fs::symlink_metadata(path) else {
            self.report.skipped += 1;
            return None;
        };
        let file_type = meta.file_type();
        let mtime = mtime_of(&meta);
        let pending = if file_type.is_symlink() && !links {
            self.report.skipped += 1;
            return None;
        } else if file_type.is_symlink() {
            // `read_link` reads the link itself, never what it names.
            match fs::read_link(path).ok().and_then(|t| t.into_os_string().into_string().ok()) {
                Some(target) if !target.is_empty() && target.len() <= SYMLINK_MAX && !target.contains('\0') => {
                    self.report.symlinks += 1;
                    Pending::Symlink { target, mtime }
                }
                _ => {
                    self.report.skipped += 1;
                    return None;
                }
            }
        } else if file_type.is_dir() {
            self.report.dirs += 1;
            self.dirs[root].insert(host_rel.into(), dir_id(&meta));
            Pending::Dir { mode: mode_of(&meta), mtime }
        } else if file_type.is_file() {
            self.report.files += 1;
            let source = BodySource::Host(HostFile { root, rel: host_rel.into(), id: FileId::of(&meta) });
            Pending::File { source, len: meta.len(), mode: mode_of(&meta), mtime }
        } else {
            self.report.skipped += 1;
            return None;
        };
        let is_dir = matches!(pending, Pending::Dir { .. });
        self.entries.insert(tree_path.to_string(), pending);
        Some(is_dir)
    }
}

/// Permission bits (`& 0o7777`).
pub(crate) fn mode_of(meta: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        match (meta.is_dir(), meta.permissions().readonly()) {
            (true, _) => 0o755,
            (false, true) => 0o444,
            (false, false) => 0o644,
        }
    }
}

/// Modification time: seconds since the epoch and nanoseconds `< 1e9`.
pub(crate) fn mtime_of(meta: &Metadata) -> (i64, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mtime(), meta.mtime_nsec().clamp(0, 999_999_999) as u32)
    }
    #[cfg(not(unix))]
    {
        match meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) {
            Some(d) => (i64::try_from(d.as_secs()).unwrap_or(i64::MAX), d.subsec_nanos()),
            None => (0, 0),
        }
    }
}

fn hash_str(h: &mut Sha256, s: &str) {
    h.update(&(s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn hash_mtime(h: &mut Sha256, (s, ns): (i64, u32)) {
    h.update(&s.to_le_bytes());
    h.update(&ns.to_le_bytes());
}

/// Hands out base ids in path order and hashes the identity: the tree, the
/// body sources by base id, and the identity hash.
fn finish(entries: BTreeMap<String, Pending>) -> io::Result<(BaseMetaTree, Vec<BodySource>, [u8; 32])> {
    let mut tree = BaseMetaTree::default();
    let mut files = Vec::new();
    let mut h = Sha256::new();
    h.update(b"makepad.host-base.v2");
    for (path, pending) in entries {
        hash_str(&mut h, &path);
        let entry = match pending {
            Pending::Dir { mode, mtime } => {
                h.update(&[2]);
                h.update(&mode.to_le_bytes());
                hash_mtime(&mut h, mtime);
                BaseMetaEntry::Dir { mode, mtime_s: mtime.0, mtime_ns: mtime.1 }
            }
            Pending::Symlink { target, mtime } => {
                h.update(&[3]);
                hash_str(&mut h, &target);
                hash_mtime(&mut h, mtime);
                BaseMetaEntry::Symlink { target, mtime_s: mtime.0, mtime_ns: mtime.1 }
            }
            Pending::File { source, len, mode, mtime } => {
                let base_id = u32::try_from(files.len())
                    .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, "more files than base ids"))?;
                h.update(&[1]);
                h.update(&base_id.to_le_bytes());
                h.update(&len.to_le_bytes());
                h.update(&mode.to_le_bytes());
                hash_mtime(&mut h, mtime);
                match &source {
                    BodySource::Host(file) => {
                        h.update(&[1]);
                        h.update(&(file.root as u64).to_le_bytes());
                        h.update(&file.id.dev.to_le_bytes());
                        h.update(&file.id.ino.to_le_bytes());
                        hash_mtime(&mut h, file.id.ctime);
                    }
                    BodySource::Virtual(bytes) => {
                        h.update(&[2]);
                        h.update(&Sha256::digest(bytes));
                    }
                }
                files.push(source);
                BaseMetaEntry::File { base_id, len, mode, mtime_s: mtime.0, mtime_ns: mtime.1 }
            }
        };
        tree.entries.insert(path, entry);
    }
    Ok((tree, files, h.finalize()))
}
