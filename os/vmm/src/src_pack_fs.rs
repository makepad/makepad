//! Read-only virtio-fs views of source snapshots and their lease edits.
//!
//! A devhub lease's source is one object for both of a node's lanes: a [`SourceOverlay`], the
//! Git trees of its repositories mounted at their prefixes (makepad at the root, a nested
//! repository at `apps/<name>/`) with the lease's edited files over them and its deleted files
//! hidden. The JIT's domains read it by path ([`SourceTree`]); a guest reads it as `/src`
//! through a [`SourceMount`], whose [`MountPack`] numbers its paths for [`SrcPackFs`]. Both hold
//! the same blobs: nothing is copied into a disk image.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::virtio_fs::{check_name, FsAttr, FsBackend, FsDirEntry, FsTime, FsTimes, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, FS_MAX_IO, FS_ROOT_INO, S_IFDIR, S_IFREG};

/// Snapshots with stable inode numbers, rooted at `FS_ROOT_INO`. All operations are scoped to
/// the snapshot [`PackSource::snapshot`] names, including calls with unknown inode numbers.
pub trait PackSource: Send {
    /// Resolve a child, or return the inode's own attributes for the reserved empty name.
    fn lookup(&mut self, parent: u64, name: &str) -> Result<FsAttr, i32>;
    fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32>;
    /// A page of children starting at the zero-based entry index, empty at EOF.
    fn readdir(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32>;
    /// The snapshot shown now. When it changes, the inode numbers of the earlier one name nothing.
    fn snapshot(&mut self) -> u64 {
        0
    }
}

/// Links are source inode numbers. Zero, invalid in FUSE, marks either end.
struct CachedAttr {
    attr: FsAttr,
    older: u64,
    newer: u64,
}

/// Only attributes are cached. A guest handle stays valid across eviction because its
/// number is the source inode, independent of this LRU.
pub struct SrcPackFs<P: PackSource> {
    source: P,
    capacity: usize,
    inodes: HashMap<u64, CachedAttr>,
    oldest: u64,
    newest: u64,
    snapshot: u64,
}

impl<P: PackSource> SrcPackFs<P> {
    pub fn new(source: P) -> Self {
        Self::with_capacity(source, 4096)
    }

    /// Limit resident metadata to `capacity` entries. Zero bypasses the cache.
    pub fn with_capacity(mut source: P, capacity: usize) -> Self {
        let snapshot = source.snapshot();
        Self { source, capacity, inodes: HashMap::new(), oldest: 0, newest: 0, snapshot }
    }

    /// Forgets the attributes of an earlier snapshot.
    fn sync(&mut self) {
        let snapshot = self.source.snapshot();
        if snapshot != self.snapshot {
            self.snapshot = snapshot;
            self.inodes.clear();
            (self.oldest, self.newest) = (0, 0);
        }
    }

    fn remove(&mut self, ino: u64) {
        let Some(entry) = self.inodes.remove(&ino) else { return };
        if let Some(older) = self.inodes.get_mut(&entry.older) {
            older.newer = entry.newer;
        } else {
            self.oldest = entry.newer;
        }
        if let Some(newer) = self.inodes.get_mut(&entry.newer) {
            newer.older = entry.older;
        } else {
            self.newest = entry.older;
        }
    }

    fn remember(&mut self, mut attr: FsAttr) -> Result<FsAttr, i32> {
        if attr.ino == 0 || !matches!(attr.mode & 0o170000, S_IFDIR | S_IFREG) {
            return Err(EIO);
        }
        attr.mode &= !0o222;
        if self.capacity != 0 {
            self.remove(attr.ino);
            if self.inodes.len() == self.capacity {
                self.remove(self.oldest);
            }
            if let Some(last) = self.inodes.get_mut(&self.newest) {
                last.newer = attr.ino;
            } else {
                self.oldest = attr.ino;
            }
            self.inodes.insert(attr.ino, CachedAttr { attr, older: self.newest, newer: 0 });
            self.newest = attr.ino;
        }
        Ok(attr)
    }
}

impl<P: PackSource> FsBackend for SrcPackFs<P> {
    fn read_only(&self) -> bool {
        true
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
        let name = std::str::from_utf8(check_name(name)?).map_err(|_| EINVAL)?;
        self.sync();
        let attr = self.source.lookup(parent, name)?;
        if attr.ino == FS_ROOT_INO {
            return Err(EIO);
        }
        self.remember(attr)
    }

    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
        if ino == 0 {
            return Err(ENOENT);
        }
        self.sync();
        let attr = match self.inodes.get(&ino) {
            Some(entry) if ino == self.newest => return Ok(entry.attr),
            Some(entry) => entry.attr,
            None => self.source.lookup(ino, "")?,
        };
        if attr.ino != ino {
            return Err(EIO);
        }
        self.remember(attr)
    }

    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut data = vec![0; size.min(FS_MAX_IO) as usize];
        let count = self.source.read(ino, offset, &mut data)?;
        if count > data.len() {
            return Err(EIO);
        }
        data.truncate(count);
        Ok(data)
    }

    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
        self.readdir_at(ino, 0)
    }

    fn readdir_at(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32> {
        self.sync();
        let entries = self.source.readdir(ino, offset)?;
        for entry in &entries {
            if entry.ino <= FS_ROOT_INO || std::str::from_utf8(check_name(&entry.name)?).is_err() {
                return Err(EIO);
            }
        }
        Ok(entries)
    }
}

/// A file's bytes, read when asked: a blob in a Git pack, or a lease's edit.
pub trait SourceBlob: Send + Sync {
    fn len(&self) -> io::Result<u64>;
    fn bytes(&self) -> io::Result<Arc<[u8]>>;
    fn executable(&self) -> bool;
}

/// What a path names in a source tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceEntry {
    Dir,
    File { len: u64, executable: bool },
}

/// A read-only tree of files by `/`-separated path from its root (`""`). Once shared it never
/// changes, so concurrent readers of different leases each see one consistent snapshot.
pub trait SourceTree: Send + Sync {
    fn entry(&self, path: &str) -> io::Result<SourceEntry>;
    /// A file's bytes; `IsADirectory` for a directory.
    fn read(&self, path: &str) -> io::Result<Arc<[u8]>>;
    /// A directory's entries in byte order, each name with whether it is a directory;
    /// `NotADirectory` for a file.
    fn children(&self, dir: &str) -> io::Result<Vec<(String, bool)>>;
}

/// One repository's files by path inside it.
pub type RepoTree<B> = BTreeMap<String, B>;

/// A lease's source: repository trees mounted at their prefixes, and its edits over them.
///
/// A deeper mount owns everything under its prefix: the tree it mounts over shows nothing
/// there, not even a file at the mount point, and a mount point and the directories above it
/// always exist. An edit replaces or adds the file at its path, and `None` hides it (a
/// whiteout); other directories exist while they hold a file. A path with anything under it
/// is a directory, even where an edit also names it as a file.
pub struct SourceOverlay<B, E> {
    /// Sorted by prefix: the root tree's `""` first.
    mounts: Vec<(String, Arc<RepoTree<B>>)>,
    edits: BTreeMap<String, Option<E>>,
}

/// A relative path of non-empty components other than `.` and `..`, without NUL.
fn valid_path(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains('\0'))
}

/// The entries of `map` whose keys start with `base`, in order.
fn under<'a, V>(map: &'a BTreeMap<String, V>, base: &'a str) -> impl Iterator<Item = (&'a String, &'a V)> + 'a {
    map.range::<str, _>((Bound::Included(base), Bound::Unbounded)).take_while(move |(path, _)| path.starts_with(base))
}

/// Adds the first component under `base` of each key `keep` accepts to `names`, with whether
/// more follows it, and skips past each directory's subtree once one of its files counts.
fn names_under<V>(map: &BTreeMap<String, V>, base: &str, keep: impl Fn(&str, &V) -> bool, names: &mut BTreeMap<String, bool>) {
    let mut from = base.to_string();
    loop {
        let mut next = None;
        for (path, value) in map.range::<str, _>((Bound::Included(from.as_str()), Bound::Unbounded)).take_while(|(path, _)| path.starts_with(base)) {
            if !keep(path, value) {
                continue;
            }
            let rest = &path[base.len()..];
            match rest.split_once('/') {
                None => {
                    names.entry(rest.to_string()).or_insert(false);
                }
                Some((name, _)) => {
                    names.insert(name.to_string(), true);
                    // '0' follows '/': the first key past this directory's subtree.
                    next = Some(format!("{base}{name}0"));
                    break;
                }
            }
        }
        match next {
            Some(after) => from = after,
            None => return,
        }
    }
}

impl<B: SourceBlob, E: SourceBlob> SourceOverlay<B, E> {
    /// `mounts` pairs each tree with the prefix of its paths: one `""`, the others `dir/`
    /// (`apps/<name>/` for a nested repository). `edits` maps each edited path to its file, or
    /// to `None` where the lease deleted one. The trees' own paths are trusted.
    pub fn new(mut mounts: Vec<(String, Arc<RepoTree<B>>)>, edits: BTreeMap<String, Option<E>>) -> Result<Self, String> {
        mounts.sort_by(|a, b| a.0.cmp(&b.0));
        if mounts.first().map(|(prefix, _)| prefix.as_str()) != Some("") {
            return Err("a source needs a root tree".into());
        }
        for (i, (prefix, _)) in mounts.iter().enumerate().skip(1) {
            if prefix == &mounts[i - 1].0 || !prefix.strip_suffix('/').is_some_and(valid_path) {
                return Err(format!("invalid mount point {prefix:?}"));
            }
        }
        if let Some(path) = edits.keys().find(|path| !valid_path(path)) {
            return Err(format!("invalid edited path {path:?}"));
        }
        Ok(Self { mounts, edits })
    }

    pub fn mounts(&self) -> &[(String, Arc<RepoTree<B>>)] {
        &self.mounts
    }

    pub fn edits(&self) -> &BTreeMap<String, Option<E>> {
        &self.edits
    }

    /// The mount that owns `path` (a file, or a directory with its trailing `/`): its prefix,
    /// its tree and the path inside it. Matching prefixes are prefixes of each other, so the
    /// longest sorts last.
    fn owner<'p>(&self, path: &'p str) -> (&str, &RepoTree<B>, &'p str) {
        let (prefix, tree) = self.mounts.iter().rev().find(|(prefix, _)| path.starts_with(prefix.as_str())).unwrap_or(&self.mounts[0]);
        (prefix, tree, &path[prefix.len()..])
    }

    /// Whether an edit names `prefix` + `path`.
    fn edited(&self, prefix: &str, path: &str) -> bool {
        if prefix.is_empty() {
            self.edits.contains_key(path)
        } else {
            self.edits.contains_key(&format!("{prefix}{path}"))
        }
    }

    fn is_dir(&self, path: &str) -> bool {
        if path.is_empty() {
            return true;
        }
        let dir = format!("{path}/");
        if self.mounts[1..].iter().any(|(prefix, _)| prefix.starts_with(&dir)) {
            return true;
        }
        if under(&self.edits, &dir).any(|(_, edit)| edit.is_some()) {
            return true;
        }
        let (prefix, tree, rest) = self.owner(&dir);
        let holds_file = under(tree, rest).any(|(path, _)| !self.edited(prefix, path));
        holds_file
    }

    /// The file at `path`, which is no directory.
    fn file(&self, path: &str) -> io::Result<&dyn SourceBlob> {
        match self.edits.get(path) {
            Some(Some(edit)) => return Ok(edit),
            Some(None) => return Err(io::ErrorKind::NotFound.into()),
            None => {}
        }
        let (_, tree, rest) = self.owner(path);
        tree.get(rest).map(|blob| blob as &dyn SourceBlob).ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

impl<B: SourceBlob, E: SourceBlob> SourceTree for SourceOverlay<B, E> {
    fn entry(&self, path: &str) -> io::Result<SourceEntry> {
        if self.is_dir(path) {
            return Ok(SourceEntry::Dir);
        }
        let file = self.file(path)?;
        Ok(SourceEntry::File { len: file.len()?, executable: file.executable() })
    }

    fn read(&self, path: &str) -> io::Result<Arc<[u8]>> {
        if self.is_dir(path) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        self.file(path)?.bytes()
    }

    fn children(&self, dir: &str) -> io::Result<Vec<(String, bool)>> {
        if !self.is_dir(dir) {
            return Err(match self.file(dir) {
                Ok(_) => io::ErrorKind::NotADirectory.into(),
                Err(err) => err,
            });
        }
        let base = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let mut names = BTreeMap::new();
        for (prefix, _) in &self.mounts[1..] {
            if let Some((name, _)) = prefix.strip_prefix(base.as_str()).and_then(|rest| rest.split_once('/')) {
                names.insert(name.to_string(), true);
            }
        }
        let (prefix, tree, rest) = self.owner(&base);
        names_under(tree, rest, |path, _| !self.edited(prefix, path), &mut names);
        names_under(&self.edits, &base, |_, edit| edit.is_some(), &mut names);
        Ok(names.into_iter().collect())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The source a [`SourceMount`] shows: its id, its tree, and its files' modification time.
#[derive(Clone)]
struct Shown {
    id: String,
    tree: Arc<dyn SourceTree>,
    mtime_s: u64,
}

#[derive(Default)]
struct Binding {
    /// Changes with each bind and release, under `shown`'s lock.
    epoch: AtomicU64,
    shown: Mutex<Option<Shown>>,
}

/// A guest's `/src`: the source of the lease it serves now, or an empty root between leases.
/// Clones share one binding. A binding never changes under the guest; the next one numbers
/// the paths anew, so a handle the guest kept from an earlier lease names nothing in a later one.
#[derive(Clone, Default)]
pub struct SourceMount(Arc<Binding>);

impl SourceMount {
    /// Shows `tree`, the source `id`, with every file modified at `mtime_s`. A mount that shows
    /// `id` already keeps it; one that shows another source refuses.
    pub fn bind(&self, id: &str, tree: Arc<dyn SourceTree>, mtime_s: u64) -> Result<(), String> {
        let mut shown = lock(&self.0.shown);
        match &*shown {
            Some(current) if current.id == id => Ok(()),
            Some(current) => Err(format!("/src shows source {} until its lease ends", current.id)),
            None => {
                *shown = Some(Shown { id: id.into(), tree, mtime_s });
                self.0.epoch.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
        }
    }

    /// Empties the root until the next [`bind`](Self::bind).
    pub fn release(&self) {
        let mut shown = lock(&self.0.shown);
        if shown.take().is_some() {
            self.0.epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The id of the source shown now.
    pub fn source_id(&self) -> Option<String> {
        lock(&self.0.shown).as_ref().map(|shown| shown.id.clone())
    }

    /// The read-only virtio-fs backend that serves this mount.
    pub fn fs(&self) -> SrcPackFs<MountPack> {
        SrcPackFs::new(MountPack { mount: self.clone(), epoch: 0, shown: None, paths: HashMap::new(), inodes: HashMap::new(), next: FS_ROOT_INO + 1, blobs: VecDeque::new(), listing: None })
    }
}

/// Files a guest read last: it reads a large one in many requests.
const RECENT_FILES: usize = 16;

/// A [`SourceMount`]'s paths as inode numbers. A number is never reused, across bindings too.
pub struct MountPack {
    mount: SourceMount,
    epoch: u64,
    shown: Option<Shown>,
    paths: HashMap<u64, Arc<str>>,
    inodes: HashMap<Arc<str>, u64>,
    next: u64,
    blobs: VecDeque<(u64, Arc<[u8]>)>,
    // Linux reads one directory in pages. Index it once for sequential offsets.
    listing: Option<(u64, Vec<FsDirEntry>)>,
}

fn errno(err: io::Error) -> i32 {
    match err.kind() {
        io::ErrorKind::NotFound => ENOENT,
        io::ErrorKind::NotADirectory => ENOTDIR,
        io::ErrorKind::IsADirectory => EISDIR,
        _ => EIO,
    }
}

fn join(dir: &str, name: &str) -> String {
    match (dir.is_empty(), name.is_empty()) {
        (_, true) => dir.to_string(),
        (true, false) => name.to_string(),
        (false, false) => format!("{dir}/{name}"),
    }
}

fn attr(ino: u64, entry: SourceEntry, mtime_s: u64) -> FsAttr {
    let times = FsTimes::all(FsTime { secs: mtime_s as i64, nanos: 0 });
    match entry {
        SourceEntry::Dir => FsAttr { ino, size: 0, mode: S_IFDIR | 0o555, nlink: 2, times },
        SourceEntry::File { len, executable } => {
            FsAttr { ino, size: len, mode: S_IFREG | if executable { 0o555 } else { 0o444 }, nlink: 1, times }
        }
    }
}

impl MountPack {
    /// Follows the mount to the binding it shows now, forgetting the paths of an earlier one.
    fn sync(&mut self) {
        if self.mount.0.epoch.load(Ordering::Acquire) == self.epoch {
            return;
        }
        let shown = lock(&self.mount.0.shown);
        self.epoch = self.mount.0.epoch.load(Ordering::Acquire);
        self.shown = shown.clone();
        drop(shown);
        self.paths.clear();
        self.inodes.clear();
        self.blobs.clear();
        self.listing = None;
    }

    fn path(&self, ino: u64) -> Result<String, i32> {
        if ino == FS_ROOT_INO {
            return Ok(String::new());
        }
        self.paths.get(&ino).map(|path| path.to_string()).ok_or(ENOENT)
    }

    fn intern(&mut self, path: &str) -> Result<u64, i32> {
        if path.is_empty() {
            return Ok(FS_ROOT_INO);
        }
        if let Some(&ino) = self.inodes.get(path) {
            return Ok(ino);
        }
        let ino = self.next;
        self.next = ino.checked_add(1).ok_or(EIO)?;
        let path: Arc<str> = path.into();
        self.paths.insert(ino, path.clone());
        self.inodes.insert(path, ino);
        Ok(ino)
    }

    fn bytes(&mut self, ino: u64) -> Result<Arc<[u8]>, i32> {
        if let Some(at) = self.blobs.iter().position(|(cached, _)| *cached == ino) {
            if let Some(hit) = self.blobs.remove(at) {
                let bytes = hit.1.clone();
                self.blobs.push_back(hit);
                return Ok(bytes);
            }
        }
        let path = self.path(ino)?;
        let Some(shown) = &self.shown else { return Err(if path.is_empty() { EISDIR } else { ENOENT }) };
        let bytes = shown.tree.read(&path).map_err(errno)?;
        if self.blobs.len() == RECENT_FILES {
            self.blobs.pop_front();
        }
        self.blobs.push_back((ino, bytes.clone()));
        Ok(bytes)
    }
}

impl PackSource for MountPack {
    fn snapshot(&mut self) -> u64 {
        self.sync();
        self.epoch
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<FsAttr, i32> {
        self.sync();
        let dir = self.path(parent)?;
        let path = join(&dir, name);
        let Some(shown) = &self.shown else {
            return if path.is_empty() { Ok(attr(FS_ROOT_INO, SourceEntry::Dir, 0)) } else { Err(ENOENT) };
        };
        if !name.is_empty() && parent != FS_ROOT_INO && shown.tree.entry(&dir).map_err(errno)? != SourceEntry::Dir {
            return Err(ENOTDIR);
        }
        let (entry, mtime_s) = (shown.tree.entry(&path).map_err(errno)?, shown.mtime_s);
        Ok(attr(self.intern(&path)?, entry, mtime_s))
    }

    fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
        self.sync();
        let bytes = self.bytes(ino)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(bytes.len());
        let count = (bytes.len() - start).min(buf.len());
        buf[..count].copy_from_slice(&bytes[start..start + count]);
        Ok(count)
    }

    fn readdir(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32> {
        self.sync();
        if self.listing.as_ref().map(|(dir, _)| *dir) != Some(ino) {
            let dir = self.path(ino)?;
            let Some(shown) = &self.shown else { return Ok(Vec::new()) };
            let children = shown.tree.children(&dir).map_err(errno)?;
            let mut entries = Vec::with_capacity(children.len());
            for (name, is_dir) in children {
                entries.push(FsDirEntry { ino: self.intern(&join(&dir, &name))?, name: name.into_bytes(), kind: if is_dir { S_IFDIR } else { S_IFREG } });
            }
            self.listing = Some((ino, entries));
        }
        let (_, entries) = self.listing.as_ref().ok_or(EIO)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(entries.len());
        // A FUSE dirent occupies at least 32 bytes including its name and padding.
        let end = (start + FS_MAX_IO as usize / 32).min(entries.len());
        Ok(entries[start..end].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_fs::{EROFS, RENAME_NOREPLACE};

    /// Two directories and numbered source files sharing the same in-memory contents.
    struct Pack(&'static [u8]);

    impl PackSource for Pack {
        fn lookup(&mut self, parent: u64, name: &str) -> Result<FsAttr, i32> {
            let ino = match (parent, name) {
                (ino, "") => ino,
                (1, "src") => 2,
                (2, name) => name.parse::<u64>().ok().filter(|&n| n >= 3).ok_or(ENOENT)?,
                _ => return Err(ENOENT),
            };
            let (mode, size) = if ino <= 2 { (S_IFDIR | 0o755, 0) } else { (S_IFREG | 0o644, self.0.len() as u64) };
            Ok(FsAttr { ino, size, mode, nlink: 1, times: FsTimes::all(FsTime { secs: 7, nanos: 0 }) })
        }

        fn read(&mut self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, i32> {
            if ino <= 2 {
                return Err(EISDIR);
            }
            let bytes = self.0.get(offset as usize..).unwrap_or_default();
            let n = bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        }

        fn readdir(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32> {
            match ino {
                1 if offset == 0 => Ok(vec![FsDirEntry { ino: 2, name: b"src".to_vec(), kind: S_IFDIR }]),
                1 => Ok(Vec::new()),
                2 => Ok((3..=u64::MAX).skip(offset as usize).take(2)
                    .map(|ino| FsDirEntry { ino, name: ino.to_string().into_bytes(), kind: S_IFREG }).collect()),
                _ => Err(ENOTDIR),
            }
        }
    }

    #[test]
    fn pack_lookup_read_and_directory_pages() {
        let mut fs = SrcPackFs::new(Pack(b"source"));
        assert_eq!(fs.getattr(1).unwrap().mode, S_IFDIR | 0o555);
        assert_eq!(fs.lookup(1, b"src").unwrap().ino, 2);
        assert_eq!(fs.readdir(1).unwrap(), [FsDirEntry { ino: 2, name: b"src".to_vec(), kind: S_IFDIR }]);
        assert_eq!(fs.readdir_at(2, 1).unwrap()[0].name, b"4");
        let file = fs.lookup(2, b"4").unwrap();
        assert_eq!((file.ino, file.size, file.mode), (4, 6, S_IFREG | 0o444));
        assert_eq!(fs.getattr(4), Ok(file));
        assert_eq!(fs.read(4, 2, 3).unwrap(), b"urc");
        assert!(fs.read(4, 6, 8).unwrap().is_empty());
        assert_eq!(fs.read(2, 0, 1), Err(EISDIR));
        assert_eq!(fs.readdir(4), Err(ENOTDIR));
        assert_eq!(fs.lookup(1, b"missing"), Err(ENOENT));
        for name in [b"".as_slice(), b".", b"..", b"a/b", b"a\0b", &[0xff]] {
            assert_eq!(fs.lookup(1, name), Err(EINVAL));
        }
    }

    #[test]
    fn source_pack_rejects_all_mutations() {
        let mut fs = SrcPackFs::new(Pack(b"content"));
        assert!(fs.read_only());
        assert_eq!(fs.write(3, 0, b"x"), Err(EROFS));
        assert_eq!(fs.create(2, b"x", 0), Err(EROFS));
        assert_eq!(fs.mkdir(2, b"x", 0), Err(EROFS));
        assert_eq!(fs.unlink(2, b"3"), Err(EROFS));
        assert_eq!(fs.rmdir(1, b"src"), Err(EROFS));
        assert_eq!(fs.truncate(3, 0), Err(EROFS));
        assert_eq!(fs.rename(2, b"3", 1, b"x", 0), Err(EROFS));
        assert_eq!(fs.rename(2, b"3", 1, b"x", RENAME_NOREPLACE), Err(EROFS));
        assert_eq!(fs.flush(3), Ok(()), "closing a read handle needs no write");
    }

    #[test]
    fn eviction_preserves_open_inodes_and_keeps_recent_attributes() {
        for capacity in [0, 1, 4] {
            let mut fs = SrcPackFs::with_capacity(Pack(b"stable"), capacity);
            let first = fs.lookup(2, b"3").unwrap();
            for ino in 4..2048 {
                assert_eq!(fs.lookup(2, ino.to_string().as_bytes()).unwrap().ino, ino);
                if capacity == 4 && ino > 4 {
                    assert!(fs.inodes.contains_key(&2), "the hot directory survives each insertion");
                }
                assert_eq!(fs.getattr(2).unwrap().mode, S_IFDIR | 0o555);
                assert!(fs.inodes.len() <= capacity);
            }
            assert!(!fs.inodes.contains_key(&3));
            assert_eq!(fs.read(3, 1, 2).unwrap(), b"ta");
            assert_eq!(fs.getattr(3), Ok(first));
            assert_eq!(fs.lookup(2, b"3"), Ok(first));
            assert_eq!(fs.inodes.len(), capacity);
        }
    }

    struct Blob(&'static [u8]);

    impl SourceBlob for Blob {
        fn len(&self) -> io::Result<u64> {
            Ok(self.0.len() as u64)
        }
        fn bytes(&self) -> io::Result<Arc<[u8]>> {
            Ok(self.0.into())
        }
        fn executable(&self) -> bool {
            false
        }
    }

    fn tree(files: &[&'static str]) -> Arc<RepoTree<Blob>> {
        Arc::new(files.iter().map(|path| (path.to_string(), Blob(path.as_bytes()))).collect())
    }

    #[test]
    fn mounts_and_edits_are_checked_and_directory_listings_skip_subtrees() {
        let edits = |paths: &[&str]| paths.iter().map(|p| (p.to_string(), None)).collect::<BTreeMap<_, Option<Blob>>>();
        let root = || tree(&[]);
        assert!(SourceOverlay::new(vec![("apps/a/".into(), root())], edits(&[])).is_err(), "no root tree");
        for bad in ["apps/a", "/apps/", "apps//a/", "apps/../", "./"] {
            assert!(SourceOverlay::new(vec![(String::new(), root()), (bad.into(), root())], edits(&[])).is_err(), "{bad}");
        }
        assert!(SourceOverlay::new(vec![(String::new(), root()), ("a/".into(), root()), ("a/".into(), root())], edits(&[])).is_err());
        for bad in ["", "/a", "a/", "a/../b", "a\0"] {
            assert!(SourceOverlay::new(vec![(String::new(), root())], edits(&[bad])).is_err(), "{bad:?}");
        }
        let wide: Vec<String> = (0..500).map(|i| format!("d/sub/{i:03}.rs")).chain(["d/a.rs".into(), "d/z.rs".into(), "d/sub.rs".into()]).collect();
        let files: Arc<RepoTree<Blob>> = Arc::new(wide.iter().map(|p| (p.clone(), Blob(b"x"))).collect());
        let overlay = SourceOverlay::new(vec![(String::new(), files)], edits(&["d/sub/000.rs"])).unwrap();
        let names: Vec<_> = overlay.children("d").unwrap();
        assert_eq!(names, [("a.rs".into(), false), ("sub".into(), true), ("sub.rs".into(), false), ("z.rs".into(), false)]);
        assert_eq!(overlay.children("d/sub").unwrap().len(), 499);
        assert_eq!(overlay.children("d/a.rs").unwrap_err().kind(), io::ErrorKind::NotADirectory);
        assert_eq!(overlay.children("e").unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn rebinding_numbers_paths_anew_and_never_reuses_an_inode() {
        let first = Arc::new(SourceOverlay::new(vec![(String::new(), tree(&["a/x.rs"]))], BTreeMap::<String, Option<Blob>>::new()).unwrap());
        let second = Arc::new(SourceOverlay::new(vec![(String::new(), tree(&["a/y.rs"]))], BTreeMap::<String, Option<Blob>>::new()).unwrap());
        let mount = SourceMount::default();
        let mut fs = mount.fs();
        assert!(fs.readdir(FS_ROOT_INO).unwrap().is_empty(), "an empty root between leases");
        assert_eq!(fs.lookup(FS_ROOT_INO, b"a"), Err(ENOENT));
        mount.bind("one", first.clone(), 11).unwrap();
        mount.bind("one", first, 99).unwrap();
        assert!(mount.bind("two", second.clone(), 12).is_err(), "a guest's files never change under it");
        let dir = fs.lookup(FS_ROOT_INO, b"a").unwrap();
        let x = fs.lookup(dir.ino, b"x.rs").unwrap();
        assert_eq!((x.times.mtime, fs.read(x.ino, 0, 64).unwrap()), (FsTime { secs: 11, nanos: 0 }, b"a/x.rs".to_vec()));
        mount.release();
        assert_eq!(mount.source_id(), None);
        mount.bind("two", second, 12).unwrap();
        assert_eq!(fs.getattr(x.ino), Err(ENOENT), "the earlier lease's handles name nothing");
        assert_eq!(fs.read(x.ino, 0, 64), Err(ENOENT));
        let dir2 = fs.lookup(FS_ROOT_INO, b"a").unwrap();
        let y = fs.lookup(dir2.ino, b"y.rs").unwrap();
        assert!(dir2.ino > x.ino && y.ino > dir2.ino);
        assert_eq!(fs.read(y.ino, 2, 64).unwrap(), b"y.rs");
        assert_eq!(fs.lookup(dir2.ino, b"x.rs"), Err(ENOENT));
    }
}
