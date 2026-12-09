#![forbid(unsafe_code)]
//! The origin private file system's storage (`OpfsStore`): one sandboxed tree per origin, in
//! memory by default or on disk under `<profile_dir>/opfs/<sha256(origin)>/`, with a per-origin
//! quota and the file locks that keep a `FileSystemSyncAccessHandle` exclusive.
//!
//! Entries are named by a path of validated names from the origin's root, so no name can leave
//! it: empty names, `.`, `..`, `/`, `\` and NUL are refused. On disk every name is
//! percent-encoded (only `[a-z0-9._-]` stays as is), which keeps names apart on case-insensitive
//! file systems and keeps the store's own temporary files (`~` prefix) out of listings.
//!
//! The store is shared by the tabs and workers of a profile (`profile_storage`). Every operation
//! is one lock of the origin map; on disk it holds that lock across its file I/O.
use crate::locks_js::LockRegistry;
use makepad_web_idb::IdbEngine;
use std::collections::{BTreeMap, HashMap};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// The default storage an origin's private file system may use.
pub const OPFS_ORIGIN_QUOTA: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OpfsKind { File, Directory }

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpfsError {
    /// A refused name: a `TypeError`.
    InvalidName(String),
    NotFound,
    TypeMismatch,
    InvalidModification,
    NoModificationAllowed,
    QuotaExceeded,
    Io(String),
}

impl OpfsError {
    /// The `DOMException` name (`TypeError` for `InvalidName`).
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::InvalidName(_) => "TypeError",
            Self::NotFound => "NotFoundError",
            Self::TypeMismatch => "TypeMismatchError",
            Self::InvalidModification => "InvalidModificationError",
            Self::NoModificationAllowed => "NoModificationAllowedError",
            Self::QuotaExceeded => "QuotaExceededError",
            Self::Io(_) => "UnknownError",
        }
    }
    pub(crate) fn message(&self) -> String {
        match self {
            Self::InvalidName(n) => format!("Name '{n}' is not allowed"),
            Self::NotFound => "A requested file or directory could not be found".into(),
            Self::TypeMismatch => "The path supplied exists, but was not an entry of requested type".into(),
            Self::InvalidModification => "The directory is not empty".into(),
            Self::NoModificationAllowed => "The file is locked by another access handle or stream".into(),
            Self::QuotaExceeded => "The origin's file system quota is exceeded".into(),
            Self::Io(e) => format!("File system error: {e}"),
        }
    }
}

type Res<T> = Result<T, OpfsError>;

/// Refuses names that are empty, `.`, `..`, or contain `/`, `\` or NUL.
pub(crate) fn validate_name(name: &str) -> Res<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return Err(OpfsError::InvalidName(name.to_string()));
    }
    Ok(())
}

enum Node { File(Vec<u8>), Dir(BTreeMap<String, Node>) }

impl Node {
    fn size(&self) -> u64 {
        match self { Node::File(b) => b.len() as u64, Node::Dir(d) => d.values().map(Node::size).sum() }
    }
}

/// Where an origin's tree lives.
enum Backend { Memory(BTreeMap<String, Node>), Disk(PathBuf) }

fn io(e: std::io::Error) -> OpfsError { OpfsError::Io(e.to_string()) }

fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-') { out.push(b as char); }
        else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

fn decode(disk: &str) -> Option<String> {
    let b = disk.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            c if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-') => { out.push(c); i += 1; }
            _ => return None,
        }
    }
    String::from_utf8(out).ok()
}

fn disk_size(p: &std::path::Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| disk_size(&e.path())).sum()).unwrap_or(0),
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    }
}

impl Backend {
    fn mem_node(&self, path: &[String]) -> Option<&Node> {
        let Backend::Memory(root) = self else { return None };
        let (last, dirs) = path.split_last()?;
        let mut cur = root;
        for d in dirs { match cur.get(d)? { Node::Dir(c) => cur = c, Node::File(_) => return None } }
        cur.get(last)
    }
    fn mem_dir_mut<'a>(root: &'a mut BTreeMap<String, Node>, path: &[String]) -> Option<&'a mut BTreeMap<String, Node>> {
        let mut cur = root;
        for d in path { match cur.get_mut(d)? { Node::Dir(c) => cur = c, Node::File(_) => return None } }
        Some(cur)
    }
    fn mem_file_mut(&mut self, path: &[String]) -> Res<&mut Vec<u8>> {
        let Backend::Memory(root) = self else { return Err(OpfsError::NotFound) };
        let (last, dirs) = path.split_last().ok_or(OpfsError::TypeMismatch)?;
        match Self::mem_dir_mut(root, dirs).and_then(|d| d.get_mut(last)) {
            Some(Node::File(b)) => Ok(b),
            Some(Node::Dir(_)) => Err(OpfsError::TypeMismatch),
            None => Err(OpfsError::NotFound),
        }
    }
    fn disk_path(root: &std::path::Path, path: &[String]) -> PathBuf {
        let mut p = root.to_path_buf();
        for n in path { p.push(encode(n)); }
        p
    }

    /// The kind of the entry at `path` (the root is a directory).
    fn kind(&self, path: &[String]) -> Option<OpfsKind> {
        if path.is_empty() { return Some(OpfsKind::Directory); }
        match self {
            Backend::Memory(_) => self.mem_node(path).map(|n| match n { Node::File(_) => OpfsKind::File, Node::Dir(_) => OpfsKind::Directory }),
            Backend::Disk(root) => match std::fs::symlink_metadata(Self::disk_path(root, path)) {
                Ok(m) if m.is_dir() => Some(OpfsKind::Directory),
                Ok(m) if m.is_file() => Some(OpfsKind::File),
                _ => None,
            },
        }
    }

    fn list(&self, dir: &[String]) -> Vec<(String, OpfsKind)> {
        match self {
            Backend::Memory(root) => {
                let node = if dir.is_empty() { Some(root) } else { match self.mem_node(dir) { Some(Node::Dir(d)) => Some(d), _ => None } };
                node.map(|d| d.iter().map(|(k, n)| (k.clone(), if matches!(n, Node::Dir(_)) { OpfsKind::Directory } else { OpfsKind::File })).collect())
                    .unwrap_or_default()
            }
            Backend::Disk(root) => {
                let mut out: Vec<_> = std::fs::read_dir(Self::disk_path(root, dir)).map(|rd| rd.flatten().filter_map(|e| {
                    let name = decode(e.file_name().to_str()?)?;
                    let ft = e.file_type().ok()?;
                    Some((name, if ft.is_dir() { OpfsKind::Directory } else if ft.is_file() { OpfsKind::File } else { return None }))
                }).collect()).unwrap_or_default();
                out.sort();
                out
            }
        }
    }

    fn create(&mut self, path: &[String], kind: OpfsKind) -> Res<()> {
        match self {
            Backend::Memory(root) => {
                let (last, dirs) = path.split_last().ok_or(OpfsError::TypeMismatch)?;
                let dir = Self::mem_dir_mut(root, dirs).ok_or(OpfsError::NotFound)?;
                dir.insert(last.clone(), if kind == OpfsKind::File { Node::File(Vec::new()) } else { Node::Dir(BTreeMap::new()) });
                Ok(())
            }
            Backend::Disk(root) => {
                let p = Self::disk_path(root, path);
                if kind == OpfsKind::File { std::fs::File::create(p).map(|_| ()).map_err(io) } else { std::fs::create_dir(p).map_err(io) }
            }
        }
    }

    fn remove(&mut self, path: &[String]) -> Res<()> {
        match self {
            Backend::Memory(root) => {
                let (last, dirs) = path.split_last().ok_or(OpfsError::InvalidModification)?;
                Self::mem_dir_mut(root, dirs).and_then(|d| d.remove(last)).map(|_| ()).ok_or(OpfsError::NotFound)
            }
            Backend::Disk(root) => {
                let p = Self::disk_path(root, path);
                if p.is_dir() { std::fs::remove_dir_all(p).map_err(io) } else { std::fs::remove_file(p).map_err(io) }
            }
        }
    }

    fn size(&self, path: &[String]) -> u64 {
        match self {
            Backend::Memory(root) if path.is_empty() => root.values().map(Node::size).sum(),
            Backend::Memory(_) => self.mem_node(path).map_or(0, Node::size),
            Backend::Disk(root) => disk_size(&Self::disk_path(root, path)),
        }
    }

    fn read(&self, path: &[String]) -> Res<Vec<u8>> {
        match self {
            Backend::Memory(_) => match self.mem_node(path) { Some(Node::File(b)) => Ok(b.clone()), _ => Err(OpfsError::NotFound) },
            Backend::Disk(root) => std::fs::read(Self::disk_path(root, path)).map_err(io),
        }
    }

    fn read_at(&self, path: &[String], at: u64, len: usize) -> Res<Vec<u8>> {
        match self {
            Backend::Memory(_) => match self.mem_node(path) {
                Some(Node::File(b)) => {
                    let start = (at.min(b.len() as u64)) as usize;
                    Ok(b[start..(start + len).min(b.len())].to_vec())
                }
                _ => Err(OpfsError::NotFound),
            },
            Backend::Disk(root) => {
                use std::io::Read;
                let mut f = std::fs::File::open(Self::disk_path(root, path)).map_err(io)?;
                f.seek(SeekFrom::Start(at)).map_err(io)?;
                let mut out = Vec::with_capacity(len);
                f.take(len as u64).read_to_end(&mut out).map_err(io)?;
                Ok(out)
            }
        }
    }

    fn write_at(&mut self, path: &[String], at: u64, bytes: &[u8]) -> Res<()> {
        match self {
            Backend::Memory(_) => {
                let b = self.mem_file_mut(path)?;
                let end = at as usize + bytes.len();
                if b.len() < end { b.resize(end, 0); }
                b[at as usize..end].copy_from_slice(bytes);
                Ok(())
            }
            Backend::Disk(root) => {
                let mut f = std::fs::OpenOptions::new().write(true).open(Self::disk_path(root, path)).map_err(io)?;
                f.seek(SeekFrom::Start(at)).map_err(io)?;
                f.write_all(bytes).map_err(io)
            }
        }
    }

    fn set_len(&mut self, path: &[String], len: u64) -> Res<()> {
        match self {
            Backend::Memory(_) => { self.mem_file_mut(path)?.resize(len as usize, 0); Ok(()) }
            Backend::Disk(root) => std::fs::OpenOptions::new().write(true).open(Self::disk_path(root, path)).and_then(|f| f.set_len(len)).map_err(io),
        }
    }

    /// Replaces the file's content at once (a written-then-renamed temporary file on disk).
    fn replace(&mut self, path: &[String], bytes: Vec<u8>) -> Res<()> {
        match self {
            Backend::Memory(_) => { *self.mem_file_mut(path)? = bytes; Ok(()) }
            Backend::Disk(root) => {
                let target = Self::disk_path(root, path);
                let tmp = target.with_file_name(format!("~swap-{}", target.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
                std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &target)).map_err(|e| { let _ = std::fs::remove_file(&tmp); io(e) })
            }
        }
    }

    fn flush(&self, path: &[String]) -> Res<()> {
        match self {
            Backend::Memory(_) => Ok(()),
            Backend::Disk(root) => std::fs::OpenOptions::new().write(true).open(Self::disk_path(root, path)).and_then(|f| f.sync_data()).map_err(io),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use { Exclusive, Shared(u32) }

struct OriginFs { backend: Backend, usage: u64, uses: HashMap<Vec<String>, Use> }

/// The origin private file systems of a profile.
pub struct OpfsStore {
    dir: Option<PathBuf>,
    quota: u64,
    origins: Mutex<HashMap<String, OriginFs>>,
}

impl Default for OpfsStore {
    fn default() -> Self { Self::memory() }
}

impl OpfsStore {
    /// File systems that live as long as the store.
    pub fn memory() -> Self { Self { dir: None, quota: OPFS_ORIGIN_QUOTA, origins: Mutex::default() } }

    /// File systems persisted under `<profile_dir>/opfs/<sha256(origin)>/`.
    pub fn profile(profile_dir: PathBuf) -> Self { Self { dir: Some(profile_dir.join("opfs")), ..Self::memory() } }

    /// The same store with another per-origin quota.
    pub fn with_quota(self, bytes: u64) -> Self { Self { quota: bytes, ..self } }

    pub fn quota(&self) -> u64 { self.quota }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, OriginFs>> { self.origins.lock().unwrap_or_else(|e| e.into_inner()) }

    fn with<R>(&self, origin: &str, f: impl FnOnce(&mut OriginFs, u64) -> Res<R>) -> Res<R> {
        let mut map = self.lock();
        if !map.contains_key(origin) {
            let backend = match &self.dir {
                Some(dir) => {
                    let digest = makepad_web_crypto::digest(makepad_web_crypto::HashAlg::Sha256, origin.as_bytes());
                    let root = dir.join(digest.iter().map(|b| format!("{b:02x}")).collect::<String>());
                    std::fs::create_dir_all(&root).map_err(io)?;
                    Backend::Disk(root)
                }
                None => Backend::Memory(BTreeMap::new()),
            };
            let usage = backend.size(&[]);
            map.insert(origin.to_string(), OriginFs { backend, usage, uses: HashMap::new() });
        }
        f(map.get_mut(origin).expect("inserted"), self.quota)
    }

    /// The bytes `origin` stores.
    pub(crate) fn usage(&self, origin: &str) -> u64 { self.with(origin, |fs, _| Ok(fs.usage)).unwrap_or(0) }

    /// `getFileHandle` / `getDirectoryHandle`: the child `name` of directory `dir` of `kind`,
    /// created when missing and `create`.
    pub(crate) fn get_handle(&self, origin: &str, dir: &[String], name: &str, kind: OpfsKind, create: bool) -> Res<()> {
        validate_name(name)?;
        self.with(origin, |fs, _| {
            require(fs, dir, OpfsKind::Directory)?;
            let path = child(dir, name);
            match fs.backend.kind(&path) {
                Some(k) if k == kind => Ok(()),
                Some(_) => Err(OpfsError::TypeMismatch),
                None if create => fs.backend.create(&path, kind),
                None => Err(OpfsError::NotFound),
            }
        })
    }

    /// `removeEntry(name, { recursive })`.
    pub(crate) fn remove_entry(&self, origin: &str, dir: &[String], name: &str, recursive: bool) -> Res<()> {
        validate_name(name)?;
        self.with(origin, |fs, _| {
            require(fs, dir, OpfsKind::Directory)?;
            let path = child(dir, name);
            let kind = fs.backend.kind(&path).ok_or(OpfsError::NotFound)?;
            if kind == OpfsKind::Directory && !recursive && !fs.backend.list(&path).is_empty() {
                return Err(OpfsError::InvalidModification);
            }
            if fs.uses.keys().any(|p| p.starts_with(&path)) { return Err(OpfsError::NoModificationAllowed); }
            let size = fs.backend.size(&path);
            fs.backend.remove(&path)?;
            fs.usage = fs.usage.saturating_sub(size);
            Ok(())
        })
    }

    /// The children of directory `dir`, by name.
    pub(crate) fn list_entries(&self, origin: &str, dir: &[String]) -> Res<Vec<(String, OpfsKind)>> {
        self.with(origin, |fs, _| { require(fs, dir, OpfsKind::Directory)?; Ok(fs.backend.list(dir)) })
    }

    pub(crate) fn read_file(&self, origin: &str, path: &[String]) -> Res<Vec<u8>> {
        self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; fs.backend.read(path) })
    }

    pub(crate) fn file_size(&self, origin: &str, path: &[String]) -> Res<u64> {
        self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; Ok(fs.backend.size(path)) })
    }

    /// Up to `len` bytes from `at` (fewer at the end of the file).
    pub(crate) fn read_at(&self, origin: &str, path: &[String], at: u64, len: usize) -> Res<Vec<u8>> {
        self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; fs.backend.read_at(path, at, len) })
    }

    /// Writes `bytes` at `at`, zero-filling a gap past the end; within the quota.
    pub(crate) fn write_file_at(&self, origin: &str, path: &[String], at: u64, bytes: &[u8]) -> Res<()> {
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let len = fs.backend.size(path);
            let end = at.checked_add(bytes.len() as u64).ok_or(OpfsError::QuotaExceeded)?;
            grow(fs, quota, len, end.max(len))?;
            fs.backend.write_at(path, at, bytes)?;
            fs.usage += end.max(len) - len;
            Ok(())
        })
    }

    /// Sets the file's length, zero-filling growth; within the quota.
    pub(crate) fn truncate_file(&self, origin: &str, path: &[String], size: u64) -> Res<()> {
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let len = fs.backend.size(path);
            grow(fs, quota, len, size)?;
            fs.backend.set_len(path, size)?;
            fs.usage = fs.usage.saturating_sub(len) + size;
            Ok(())
        })
    }

    /// Replaces the file's content (a writable stream's `close()`); within the quota.
    pub(crate) fn replace_file(&self, origin: &str, path: &[String], bytes: Vec<u8>) -> Res<()> {
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let (len, size) = (fs.backend.size(path), bytes.len() as u64);
            grow(fs, quota, len, size)?;
            fs.backend.replace(path, bytes)?;
            fs.usage = fs.usage.saturating_sub(len) + size;
            Ok(())
        })
    }

    /// Whether a file that is `len` bytes now may become `new_len` bytes.
    pub(crate) fn fits(&self, origin: &str, len: u64, new_len: u64) -> bool {
        self.with(origin, |fs, quota| grow(fs, quota, len, new_len)).is_ok()
    }

    pub(crate) fn flush(&self, origin: &str, path: &[String]) -> Res<()> {
        self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; fs.backend.flush(path) })
    }

    /// Takes the file for a sync access handle (`exclusive`) or a writable stream (shared);
    /// `NoModificationAllowed` when the other kind, or another sync handle, has it.
    pub(crate) fn sync_lock(&self, origin: &str, path: &[String], exclusive: bool) -> Res<()> {
        self.with(origin, |fs, _| {
            require(fs, path, OpfsKind::File)?;
            let slot = fs.uses.get(path).copied();
            let next = match (slot, exclusive) {
                (None, true) => Use::Exclusive,
                (None, false) => Use::Shared(1),
                (Some(Use::Shared(n)), false) => Use::Shared(n + 1),
                _ => return Err(OpfsError::NoModificationAllowed),
            };
            fs.uses.insert(path.to_vec(), next);
            Ok(())
        })
    }

    /// Gives back what `sync_lock` took.
    pub(crate) fn sync_unlock(&self, origin: &str, path: &[String]) {
        let _ = self.with(origin, |fs, _| {
            match fs.uses.get(path).copied() {
                Some(Use::Shared(n)) if n > 1 => { fs.uses.insert(path.to_vec(), Use::Shared(n - 1)); }
                Some(_) => { fs.uses.remove(path); }
                None => {}
            }
            Ok(())
        });
    }
}

fn child(dir: &[String], name: &str) -> Vec<String> {
    let mut p = dir.to_vec();
    p.push(name.to_string());
    p
}

fn require(fs: &OriginFs, path: &[String], kind: OpfsKind) -> Res<()> {
    match fs.backend.kind(path) {
        Some(k) if k == kind => Ok(()),
        Some(_) => Err(OpfsError::TypeMismatch),
        None => Err(OpfsError::NotFound),
    }
}

fn grow(fs: &OriginFs, quota: u64, len: u64, new_len: u64) -> Res<()> {
    if new_len > len && fs.usage - len.min(fs.usage) + new_len > quota { Err(OpfsError::QuotaExceeded) } else { Ok(()) }
}

// ----- the profile's shared storage -----

struct ProfileEntry { idb: Weak<IdbEngine>, locks: Arc<LockRegistry>, opfs: Arc<OpfsStore> }

/// The profiles alive in this process, each identified by its shared `IdbEngine`
/// (`RuntimeConfig::shared_idb`, shared by its tabs and cloned into their workers' configs).
static PROFILES: Mutex<Vec<ProfileEntry>> = Mutex::new(Vec::new());

fn profiles() -> MutexGuard<'static, Vec<ProfileEntry>> {
    let mut p = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
    p.retain(|e| e.idb.strong_count() > 0);
    p
}

/// The Web Locks registry and OPFS store of the profile whose storage engine is `idb`.
pub(crate) fn profile_storage(idb: &Arc<IdbEngine>) -> (Arc<LockRegistry>, Arc<OpfsStore>) {
    let mut p = profiles();
    if let Some(e) = p.iter().find(|e| std::ptr::eq(e.idb.as_ptr(), Arc::as_ptr(idb))) { return (e.locks.clone(), e.opfs.clone()); }
    let e = ProfileEntry { idb: Arc::downgrade(idb), locks: Arc::default(), opfs: Arc::default() };
    let out = (e.locks.clone(), e.opfs.clone());
    p.push(e);
    out
}

/// Gives the profile whose storage engine is `idb` (`RuntimeConfig::shared_idb`) this OPFS
/// store, e.g. `OpfsStore::profile(dir)`; documents created afterwards use it.
pub fn attach_profile_opfs(idb: &Arc<IdbEngine>, store: OpfsStore) {
    let mut p = profiles();
    let store = Arc::new(store);
    match p.iter_mut().find(|e| std::ptr::eq(e.idb.as_ptr(), Arc::as_ptr(idb))) {
        Some(e) => e.opfs = store,
        None => p.push(ProfileEntry { idb: Arc::downgrade(idb), locks: Arc::default(), opfs: store }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opfs_store_names_quota_locks_and_disk_roundtrip() {
        for bad in ["", ".", "..", "a/b", "a\\b", "nul\0"] { assert!(validate_name(bad).is_err(), "{bad:?} must be refused"); }
        assert_eq!(decode(&encode("Report Ä.TXT")).as_deref(), Some("Report Ä.TXT"), "names survive the disk encoding");
        assert_eq!(decode("~swap-x"), None, "temporary files never list");
        let dir = std::env::temp_dir().join(format!("opfs-store-test-{}", std::process::id()));
        for store in [OpfsStore::memory().with_quota(16), OpfsStore::profile(dir.clone()).with_quota(16)] {
            let (o, f) = ("https://a.example", vec!["d".to_string(), "f".to_string()]);
            store.get_handle(o, &[], "d", OpfsKind::Directory, true).unwrap();
            store.get_handle(o, &["d".into()], "f", OpfsKind::File, true).unwrap();
            assert_eq!(store.get_handle(o, &[], "d", OpfsKind::File, false), Err(OpfsError::TypeMismatch));
            store.write_file_at(o, &f, 2, b"hey").unwrap();
            assert_eq!(store.read_file(o, &f).unwrap(), b"\0\0hey", "a gap is zero-filled");
            assert_eq!(store.write_file_at(o, &f, 0, &[1; 17]), Err(OpfsError::QuotaExceeded), "the quota holds");
            store.sync_lock(o, &f, true).unwrap();
            assert_eq!(store.sync_lock(o, &f, false), Err(OpfsError::NoModificationAllowed), "a sync handle is exclusive");
            assert_eq!(store.remove_entry(o, &[], "d", true), Err(OpfsError::NoModificationAllowed), "a locked file stays");
            store.sync_unlock(o, &f);
            assert_eq!(store.remove_entry(o, &[], "d", false), Err(OpfsError::InvalidModification));
            store.remove_entry(o, &[], "d", true).unwrap();
            assert_eq!((store.usage(o), store.list_entries(o, &[]).unwrap().len()), (0, 0), "removal frees the usage");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
