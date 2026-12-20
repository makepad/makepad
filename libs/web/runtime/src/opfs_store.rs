#![forbid(unsafe_code)]
//! OPFS stores a directory index in one profile database. Keys are the legacy origin digest
//! and a validated slash-separated path. Only metadata and pending edits live in memory.
//! Files under o/<origin>/opfs/ are immutable versions. The writer syncs a new version before
//! publishing its ID. Reads pin the old version and perform I/O outside the tree lock.
use crate::locks_js::LockRegistry;
use crate::origin_storage::DebouncedWriter;
use makepad_web_net::origin::{ProfileTag, StorageNamespace};
use makepad_web_net::storage::{database, maintain, paged, profile};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Bound::{Included, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock, Weak};

/// The host can impose a per-origin policy with OpfsStore::with_quota. Otherwise
/// writes are subject to available storage and the platform's addressable size.
pub const OPFS_ORIGIN_QUOTA: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default)]
pub struct OpfsStartupStats {
    pub opfs_file_bytes_loaded_at_boot: u64,
    pub opfs_entries_indexed: u64,
}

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

type Entries = BTreeMap<String, Node>;
#[derive(Clone)]
enum Node { File(Arc<FileImage>), Dir(Entries) }

impl Node {
    fn size(&self) -> u64 {
        match self { Node::File(b) => b.len, Node::Dir(d) => d.values().map(Node::size).sum() }
    }
}

struct Version {
    path: PathBuf,
    bytes_read: Arc<AtomicU64>,
}

impl Version {
    fn open(&self) -> io::Result<fs::File> {
        if !self.path.parent().and_then(|p| p.symlink_metadata().ok()).is_some_and(|m| m.is_dir())
            || !self.path.symlink_metadata()?.is_file() {
            return Err(io::Error::other("invalid OPFS file"));
        }
        fs::File::open(&self.path)
    }
}

/// Non-overlapping writes over a prefix of a pinned immutable file. A truncate
/// shortens the prefix permanently, so growing the file again reads zeroes.
#[derive(Clone, Default)]
struct FileImage {
    snapshot_id: OnceLock<u64>,
    base: Option<Arc<Version>>,
    prefix: u64,
    len: u64,
    writes: BTreeMap<u64, Arc<Vec<u8>>>,
}

impl FileImage {
    fn split(&mut self, pos: u64) {
        let Some((&start, data)) = self.writes.range_mut(..pos).next_back() else { return };
        if pos - start >= data.len() as u64 { return; }
        let data = Arc::make_mut(data);
        let tail = data.split_off((pos - start) as usize);
        data.shrink_to_fit();
        self.writes.insert(pos, Arc::new(tail));
    }

    fn truncate(&mut self, size: u64) {
        self.snapshot_id.take();
        if size < self.len {
            self.split(size);
            drop(self.writes.split_off(&size));
            self.prefix = self.prefix.min(size);
            if self.prefix == 0 { self.base = None; }
        }
        self.len = size;
    }

    fn write(&mut self, at: u64, bytes: Vec<u8>) {
        self.snapshot_id.take();
        let end = at + bytes.len() as u64;
        self.len = self.len.max(end);
        if bytes.is_empty() { return; }
        self.split(at);
        self.split(end);
        while let Some((&key, _)) = self.writes.range(at..end).next() { self.writes.remove(&key); }
        self.writes.insert(at, Arc::new(bytes));
        if at == 0 && end >= self.prefix { self.base = None; self.prefix = 0; }
    }

    fn read(&self, at: u64, count: usize) -> Res<Vec<u8>> {
        let len = self.len.saturating_sub(at).min(count as u64) as usize;
        if len == 0 { return Ok(Vec::new()); }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| OpfsError::QuotaExceeded)?;
        bytes.resize(len, 0);
        let end = at + len as u64;
        if let Some(base) = self.base.as_ref().filter(|_| at < self.prefix) {
            let mut file = base.open().map_err(io)?;
            file.seek(SeekFrom::Start(at)).map_err(io)?;
            let n = (self.prefix.min(end) - at) as usize;
            file.read_exact(&mut bytes[..n]).map_err(io)?;
            base.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        }
        for (&pos, data) in self.writes.range(..end).rev() {
            let to = end.min(pos + data.len() as u64);
            if to <= at { break; }
            let from = pos.max(at);
            bytes[(from-at) as usize..(to-at) as usize]
                .copy_from_slice(&data[(from-pos) as usize..(to-pos) as usize]);
        }
        Ok(bytes)
    }

    fn save(&self, mut output: fs::File) -> io::Result<()> {
        if let Some(base) = &self.base {
            let n = io::copy(&mut base.open()?.take(self.prefix), &mut output)?;
            base.bytes_read.fetch_add(n, Ordering::Relaxed);
            if n != self.prefix { return Err(io::ErrorKind::UnexpectedEof.into()); }
        }
        output.set_len(self.len)?;
        for (&pos, data) in &self.writes {
            output.seek(SeekFrom::Start(pos))?;
            output.write_all(data)?;
        }
        output.sync_all()
    }
}

#[derive(Clone, Default)]
struct Tree(Entries);

fn io(e: io::Error) -> OpfsError {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded | io::ErrorKind::FileTooLarge => OpfsError::QuotaExceeded,
        _ => OpfsError::Io(e.to_string()),
    }
}

fn storage_error(e: paged::StoreError) -> OpfsError {
    match e {
        paged::StoreError::Io(e) => io(e),
        e => OpfsError::Io(e.to_string()),
    }
}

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

impl Tree {
    fn node(&self, path: &[String]) -> Option<&Node> {
        let (last, dirs) = path.split_last()?;
        self.dir(dirs)?.get(last)
    }

    fn dir(&self, path: &[String]) -> Option<&Entries> {
        let mut cur = &self.0;
        for d in path { match cur.get(d)? { Node::Dir(c) => cur = c, Node::File(_) => return None } }
        Some(cur)
    }

    fn dir_mut(&mut self, path: &[String]) -> Option<&mut Entries> {
        let mut cur = &mut self.0;
        for d in path { match cur.get_mut(d)? { Node::Dir(c) => cur = c, Node::File(_) => return None } }
        Some(cur)
    }

    fn file(&self, path: &[String]) -> Res<&Arc<FileImage>> {
        match self.node(path) {
            Some(Node::File(b)) => Ok(b),
            Some(Node::Dir(_)) => Err(OpfsError::TypeMismatch),
            None => Err(OpfsError::NotFound),
        }
    }

    fn file_mut(&mut self, path: &[String]) -> Res<&mut Arc<FileImage>> {
        let (last, dirs) = path.split_last().ok_or(OpfsError::TypeMismatch)?;
        match self.dir_mut(dirs).and_then(|d| d.get_mut(last)) {
            Some(Node::File(b)) => Ok(b),
            Some(Node::Dir(_)) => Err(OpfsError::TypeMismatch),
            None => Err(OpfsError::NotFound),
        }
    }

    fn kind(&self, path: &[String]) -> Option<OpfsKind> {
        if path.is_empty() { return Some(OpfsKind::Directory); }
        self.node(path).map(|n| match n { Node::File(_) => OpfsKind::File, Node::Dir(_) => OpfsKind::Directory })
    }

    fn size(&self, path: &[String]) -> u64 { self.node(path).map_or(0, Node::size) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use { Exclusive, Shared(u32) }

#[derive(Default)]
struct OriginFs {
    tree: Tree,
    usage: u64,
    uses: HashMap<Vec<String>, Use>,
    // A deletion before a recreation matters, especially for nonempty directories.
    dirty: Option<BTreeMap<Vec<String>, bool>>,
    queued: bool,
    write_error: Option<OpfsError>,
    #[cfg(test)]
    io_thread: Option<std::thread::ThreadId>,
}

impl OriginFs {
    fn changed(&mut self, path: &[String], removed: bool) {
        if let Some(paths) = &mut self.dirty {
            *paths.entry(path.to_vec()).or_default() |= removed;
        }
    }
}

type SharedFs = Arc<Mutex<OriginFs>>;


#[derive(Default)]
struct Origins {
    // On first use move the preloaded tree from its opaque disk key to its origin.
    // Subsequent operations only need an ordinary shared map lookup.
    unclaimed: HashMap<String, SharedFs>,
    stats: OpfsStartupStats,
    strict: bool,
    active: HashMap<String, SharedFs>,
}

fn origin_key(origin: &str) -> String {
    let digest = makepad_web_crypto::digest(makepad_web_crypto::HashAlg::Sha256, origin.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn entry_type(path: &Path) -> io::Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn valid_digest(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn payload_dir(key: &str) -> String {
    format!("{}/opfs", paged::Profile::origin_path(format!("opfs\0{key}").as_bytes()))
}

fn metadata_key(key: &str, path: &[String]) -> String { format!("{key}/{}", path.join("/")) }

fn parse_key(key: &[u8]) -> paged::Result<(&str, Vec<String>)> {
    let bad = paged::StoreError::Corrupt("invalid OPFS index key");
    let Some((origin, names)) = std::str::from_utf8(key).ok().and_then(|s| s.split_once('/')) else { return Err(bad) };
    let names: Vec<_> = names.split('/').map(String::from).collect();
    if !valid_digest(origin) || names.iter().any(|name| validate_name(name).is_err()) { return Err(bad); }
    Ok((origin, names))
}

/// Empty metadata denotes a directory. File IDs are independent of site-supplied names.
#[derive(Clone, Copy)]
struct FileMeta {
    tx: u64,
    ordinal: u64,
    size: u64,
}

impl FileMeta {
    fn name(self) -> String { format!("v1.{:x}.{:x}", self.tx, self.ordinal) }
    fn encode(self) -> Vec<u8> {
        [self.tx.to_le_bytes(), self.ordinal.to_le_bytes(), self.size.to_le_bytes()].concat()
    }
    fn decode(value: &[u8]) -> paged::Result<Option<Self>> {
        if value.is_empty() { return Ok(None); }
        if value.len() != 24 { return Err(paged::StoreError::Corrupt("invalid OPFS file metadata")); }
        let number = |i| u64::from_le_bytes(value[i..i+8].try_into().unwrap());
        Ok(Some(Self { tx: number(0), ordinal: number(8), size: number(16) }))
    }
}

/// The only owner of the index and file namespace is the profile's OPFS worker.
struct Index {
    profile: Arc<paged::Profile>,
    db: paged::PagedDb,
    root: PathBuf,
    bytes_read: Arc<AtomicU64>,
    pins: HashMap<PathBuf, Weak<Version>>,
    retired: Vec<PathBuf>,
}

impl Index {
    fn open(root: PathBuf) -> paged::Result<Self> {
        let profile = profile(&root)?;
        let db = database(&profile, b"opfs", b"directory-v1")?;
        Ok(Self { profile, db, root, bytes_read: Arc::default(), pins: HashMap::new(), retired: Vec::new() })
    }

    fn image(&mut self, path: PathBuf, len: u64) -> Arc<FileImage> {
        let version = Arc::new(Version { path: path.clone(), bytes_read: self.bytes_read.clone() });
        self.pins.insert(path, Arc::downgrade(&version));
        Arc::new(FileImage { snapshot_id: OnceLock::new(), base: Some(version), len, prefix: len, writes: BTreeMap::new() })
    }

    /// The migration intent and every new filename are committed together BEFORE
    /// any rename. A restart can finish the same moves without reading file contents.
    fn stage_legacy(&self, key: &str, old: &Path) -> paged::Result<()> {
        let mut tx = self.db.write()?;
        let mut ordinal = 0;
        let mut todo = vec![(old.to_owned(), Vec::<String>::new())];
        while let Some((path, names)) = todo.pop() {
            for item in fs::read_dir(path)? {
                let item = item?;
                let raw = item.file_name();
                let Some(disk) = raw.to_str() else { continue };
                let Some(name) = decode(disk) else { continue };
                if validate_name(&name).is_err() || encode(&name) != disk { continue; }
                let path = child(&names, &name);
                let kind = item.file_type()?;
                let meta = if kind.is_dir() {
                    todo.push((item.path(), path.clone()));
                    Vec::new()
                } else if kind.is_file() {
                    ordinal += 1;
                    FileMeta { tx: tx.tx_id(), ordinal, size: item.metadata()?.len() }.encode()
                } else { continue };
                tx.put(metadata_key(key, &path).as_bytes(), &meta)?;
            }
        }
        tx.put(key.as_bytes(), b"moving")?;
        tx.commit(paged::Durability::Strict)?;
        Ok(())
    }

    fn migrate(&self) -> paged::Result<()> {
        let legacy = self.root.join("opfs");
        let Some(kind) = entry_type(&legacy)? else { return Ok(()) };
        if !kind.is_dir() { return Err(paged::StoreError::Corrupt("invalid OPFS root")); }
        for item in fs::read_dir(&legacy)? {
            let item = item?;
            let raw = item.file_name();
            let Some(key) = raw.to_str().filter(|key| valid_digest(key)) else { continue };
            if !item.file_type()?.is_dir() { return Err(paged::StoreError::Corrupt("invalid OPFS origin")); }
            match self.db.snapshot()?.get(key.as_bytes())?.as_deref() {
                Some(b"done") => continue,
                Some(b"moving") => {}
                None => self.stage_legacy(key, &item.path())?,
                _ => return Err(paged::StoreError::Corrupt("invalid OPFS migration marker")),
            }
            let dir = payload_dir(key);
            self.profile.storage().ensure_durable_dir_chain(&dir)?;
            let prefix = format!("{key}/");
            let mut tx = self.db.write()?;
            let mut rows = tx.scan(Included(prefix.as_bytes()), Unbounded, paged::Direction::Next)?;
            while let Some((row, value)) = rows.next_row(&tx)? {
                if !row.starts_with(prefix.as_bytes()) { break; }
                let Some(meta) = FileMeta::decode(&value)? else { continue };
                let (_, names) = parse_key(&row)?;
                let mut from = item.path();
                for name in names {
                    if !from.symlink_metadata()?.is_dir() { return Err(paged::StoreError::Corrupt("invalid legacy OPFS directory")); }
                    from.push(encode(&name));
                }
                let to = self.root.join(&dir).join(meta.name());
                match (entry_type(&from)?, entry_type(&to)?) {
                    (Some(t), None) if t.is_file() => fs::rename(&from, &to)?,
                    (None, Some(t)) if t.is_file() => {}
                    _ => return Err(paged::StoreError::Corrupt("invalid OPFS migration path")),
                }
                if to.symlink_metadata()?.len() != meta.size { return Err(paged::StoreError::Corrupt("OPFS migration length")); }
                self.profile.storage().sync_dir(&dir)?;
                #[cfg(unix)]
                fs::File::open(from.parent().unwrap())?.sync_all()?;
            }
            tx.put(key.as_bytes(), b"done")?;
            tx.commit(paged::Durability::Strict)?;
        }
        Ok(())
    }

    fn load(&mut self) -> paged::Result<Origins> {
        self.migrate()?;
        let mut origins = Origins::default();
        let snapshot = self.db.snapshot()?;
        let mut rows = snapshot.scan(Unbounded, Unbounded, paged::Direction::Next)?;
        while let Some((row, value)) = rows.next_row(&snapshot)? {
            if row.len() == 64 && value == b"done" { continue; }
            let (key, mut path) = parse_key(&row)?;
            let name = path.pop().unwrap();
            let shared = origins.unclaimed.entry(key.to_string()).or_insert_with(|| Arc::new(Mutex::new(
                OriginFs { dirty: Some(BTreeMap::new()), ..Default::default() }
            )));
            let fs = Arc::get_mut(shared).unwrap().get_mut().unwrap();
            let node = if let Some(meta) = FileMeta::decode(&value)? {
                let file = self.root.join(payload_dir(key)).join(meta.name());
                if self.pins.contains_key(&file) { return Err(paged::StoreError::Corrupt("duplicate OPFS version")); }
                fs.usage = fs.usage.checked_add(meta.size).ok_or(paged::StoreError::Overflow)?;
                Node::File(self.image(file, meta.size))
            } else { Node::Dir(Entries::new()) };
            fs.tree.dir_mut(&path).ok_or(paged::StoreError::Corrupt("missing OPFS parent"))?.insert(name, node);
            origins.stats.opfs_entries_indexed += 1;
        }
        self.sweep()?;
        origins.stats.opfs_file_bytes_loaded_at_boot = self.bytes_read.load(Ordering::Relaxed);
        origins.strict = self.profile.storage().caps().strict_dir_ordering_verified;
        Ok(origins)
    }

    // Crash leftovers include both uncommitted versions and retired versions
    // whose last reader was still running when the writer shut down.
    fn sweep(&self) -> io::Result<()> {
        for org in fs::read_dir(self.root.join("o"))? {
            let org = org?;
            if !org.file_type()?.is_dir() || org.file_name().len() != 26 { continue; }
            let dir = org.path().join("opfs");
            if !entry_type(&dir)?.is_some_and(|kind| kind.is_dir()) { continue; }
            for item in fs::read_dir(dir)? {
                let item = item?;
                let name = item.file_name();
                let Some(id) = name.to_str().and_then(|s| s.strip_prefix("v1.")) else { continue };
                let Some((tx, ordinal)) = id.split_once('.') else { continue };
                if u64::from_str_radix(tx, 16).is_ok() && u64::from_str_radix(ordinal, 16).is_ok()
                    && !self.pins.contains_key(&item.path()) && item.file_type()?.is_file() {
                    fs::remove_file(item.path())?;
                }
            }
        }
        Ok(())
    }

    fn apply(&mut self, key: &str, changes: &mut [Change]) -> paged::Result<()> {
        let dir = payload_dir(key);
        self.profile.storage().ensure_durable_dir_chain(&dir)?;
        let folder = self.root.join(&dir);
        let mut tx = self.db.write()?;
        // An origin created in this layout must also reject a subsequently
        // restored legacy tree, including after its last file was removed.
        if !tx.contains_key(key.as_bytes())? { tx.put(key.as_bytes(), b"done")?; }
        let mut retired = Vec::new();
        let mut ordinal = 0u64;
        for change in changes {
            let path = metadata_key(key, &change.path);
            if change.removed {
                let prefix = format!("{path}/");
                while let Some((child, value)) = tx.seek_ge(prefix.as_bytes())? {
                    if !child.starts_with(prefix.as_bytes()) { break; }
                    if let Some(meta) = FileMeta::decode(&value)? { retired.push(folder.join(meta.name())); }
                    tx.delete(&child)?;
                }
            }
            if let Some(value) = tx.get(path.as_bytes())? {
                if let Some(meta) = FileMeta::decode(&value)? { retired.push(folder.join(meta.name())); }
            }
            match &change.update {
                Update::Delete => { tx.delete(path.as_bytes())?; }
                Update::Directory => tx.put(path.as_bytes(), &[])?,
                Update::File(image) => {
                    let mut options = fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                    let (meta, target, file) = loop {
                        ordinal = ordinal.checked_add(1).ok_or(paged::StoreError::Overflow)?;
                        let meta = FileMeta { tx: tx.tx_id(), ordinal, size: image.len };
                        let target = folder.join(meta.name());
                        match options.open(&target) {
                            Ok(file) => break (meta, target, file),
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                            Err(e) => return Err(e.into()),
                        }
                    };
                    if let Err(e) = image.save(file) {
                        let _ = fs::remove_file(&target);
                        return Err(e.into());
                    }
                    change.saved = Some(self.image(target, image.len));
                    tx.put(path.as_bytes(), &meta.encode())?;
                }
            }
        }
        self.profile.storage().sync_dir(&dir)?;
        let strict = self.profile.storage().caps().strict_dir_ordering_verified;
        tx.commit(if strict { paged::Durability::Strict } else { paged::Durability::Relaxed })?;
        // Never unlink the previous version ahead of a durable publication.
        if strict { self.retired.extend(retired); }
        else { for path in retired { self.pins.remove(&path); } }
        Ok(())
    }

    fn collect(&mut self) {
        self.retired.retain(|path| {
            if self.pins.get(path).is_some_and(|p| p.strong_count() > 0) { return true; }
            self.pins.remove(path);
            if let Err(e) = fs::remove_file(path) {
                if e.kind() != io::ErrorKind::NotFound { eprintln!("OPFS version cleanup deferred: {e}"); }
            }
            false
        });
        maintain(&self.db);
    }
}

enum Update { Delete, Directory, File(Arc<FileImage>) }

struct Change {
    path: Vec<String>,
    removed: bool,
    update: Update,
    saved: Option<Arc<FileImage>>,
}

fn persist_origin(index: &mut Index, key: &str, origin: &SharedFs) -> bool {
    let mut changes = {
        let mut fs = origin.lock().unwrap_or_else(|e| e.into_inner());
        fs.queued = false;
        #[cfg(test)]
        { fs.io_thread = Some(std::thread::current().id()); }
        let pending = std::mem::take(fs.dirty.as_mut().expect("persistent origin"));
        pending.into_iter().filter_map(|(path, removed)| {
            let update = match fs.tree.node(&path) {
                Some(Node::File(image)) => Update::File(image.clone()),
                Some(Node::Dir(_)) => Update::Directory,
                None if fs.tree.dir(&path[..path.len() - 1]).is_some() => Update::Delete,
                None => return None, // Its ancestor is already being removed.
            };
            Some(Change { path, removed, update, saved: None })
        }).collect::<Vec<_>>()
    };
    let error = index.apply(key, &mut changes).err();
    if let Some(e) = &error {
        eprintln!("makepad-web-runtime: OPFS write failed: {e}");
        for change in &changes {
            if let Some(version) = change.saved.as_ref().and_then(|image| image.base.as_ref()) {
                index.pins.remove(&version.path);
                // A failed barrier may already have published these IDs. Recovery
                // must decide which version survived before reclaiming anything.
                if !matches!(e, paged::StoreError::Fenced) { let _ = fs::remove_file(&version.path); }
            }
        }
    }
    let mut fs = origin.lock().unwrap_or_else(|e| e.into_inner());
    fs.write_error = error.map(storage_error);
    if fs.write_error.is_some() {
        // Merge with later edits. The next mutation or explicit flush retries the batch.
        for change in &changes { fs.changed(&change.path, change.removed); }
    } else {
        for change in &mut changes {
            let (Update::File(before), Some(saved)) = (&change.update, change.saved.take()) else { continue };
            if let Ok(current) = fs.tree.file_mut(&change.path) {
                if Arc::ptr_eq(current, before) { *current = saved; }
            }
        }
    }
    fs.write_error.is_none()
}

struct Request(String, SharedFs);

#[derive(Clone)]
struct Disk {
    root: ProfileTag,
    writer: Arc<DebouncedWriter>,
    pending: mpsc::Sender<Request>,
    failed: Arc<AtomicBool>,
    startup: Arc<OnceLock<Res<()>>>,
}

impl Disk {
    // Only the site or profile worker needs the loaded tree. Attaching the
    // profile on the UI thread never waits for the storage worker.
    fn ready(&self) -> Res<()> {
        self.startup.get_or_init(|| self.writer.flush().map_err(io)).clone()
    }

    fn enqueue(&self, request: Request) -> Res<()> {
        self.pending.send(request).map_err(|_| OpfsError::Io("OPFS writer stopped".into()))
    }
}

/// A fork pins exactly the immutable image visible at its commit boundary.
/// Future writes copy only the affected extents. No new disk paths are needed.
pub(crate) struct OpfsSnapshotEntry {
    image: Arc<FileImage>,
}

impl OpfsSnapshotEntry {
    pub(crate) fn extent(&self) -> (crate::PhysicalExtentKind, u64) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = *self.image.snapshot_id.get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed));
        let bytes = self.image.writes.values().fold(self.image.prefix, |n, b| n.saturating_add(b.len() as u64));
        (crate::PhysicalExtentKind::OpfsCoWVersion { file_id: id, version: 1 }, bytes)
    }
}

pub(crate) enum OpfsOp {
    Usage, Get(String, OpfsKind, bool), Remove(String, bool), List, Size,
    Read(u64, usize), Write(u64, Vec<u8>), Truncate(u64), Replace(Vec<u8>),
    Fits(u64, u64), Flush, Lock(bool), Unlock,
}

pub(crate) enum OpfsReply { Unit, Count(u64), Data(Vec<u8>), Entries(Vec<(String, OpfsKind)>) }

struct RemoteFs {
    origin: String,
    exchange: crate::storage_broker::Exchange,
}

impl RemoteFs {
    fn request(&self, origin: &str, path: &[String], op: OpfsOp) -> Res<OpfsReply> {
        if self.origin != origin { return Err(OpfsError::NoModificationAllowed); }
        let bytes = op.encode(path).map_err(|_| OpfsError::QuotaExceeded)?;
        let reply = (self.exchange)(&bytes).map_err(|_| OpfsError::NoModificationAllowed)?;
        OpfsReply::decode(&reply).map_err(|_| OpfsError::Io("invalid OPFS reply".into()))?
    }

    fn unit(&self, origin: &str, path: &[String], op: OpfsOp) -> Res<()> {
        match self.request(origin, path, op)? {
            OpfsReply::Unit => Ok(()),
            _ => Err(OpfsError::InvalidModification),
        }
    }
}

/// A placement owns its locks. Disconnect releases only locks it acquired.
pub(crate) struct OpfsSession {
    store: Arc<OpfsStore>,
    key: String,
    held: Mutex<HashMap<Vec<String>, Use>>,
}

impl OpfsSession {
    pub(crate) fn new(profile: &Arc<ProfileId>, key: String) -> Self {
        Self { store: profile_storage(profile).1, key, held: Default::default() }
    }

    pub(crate) fn exchange(&self, bytes: &[u8]) -> Result<Vec<u8>, crate::SiteError> {
        let (path, op) = OpfsOp::decode(bytes)?;
        let reply = self.run(path, op).map_err(|err| match err {
            OpfsError::Io(_) => OpfsError::Io("OPFS operation failed".into()),
            err => err,
        });
        OpfsReply::encode(&reply)
    }

    fn run(&self, path: Vec<String>, op: OpfsOp) -> Res<OpfsReply> {
        use OpfsOp::*;
        for name in &path { validate_name(name)?; }
        let (fs, key) = (&self.store, self.key.as_str());
        let access = || self.held.lock().unwrap().get(&path).copied();
        match op {
            Usage => return Ok(OpfsReply::Count(fs.usage(key))),
            Get(name, kind, create) => fs.get_handle(key, &path, &name, kind, create)?,
            Remove(name, recursive) => fs.remove_entry(key, &path, &name, recursive)?,
            List => return fs.list_entries(key, &path).map(OpfsReply::Entries),
            Size => return fs.file_size(key, &path).map(OpfsReply::Count),
            Read(at, n) => return fs.read_at(key, &path, at, n.min(crate::process_transport::BULK_THRESHOLD)).map(OpfsReply::Data),
            Write(at, bytes) if access() == Some(Use::Exclusive) => fs.write_file_at(key, &path, at, &bytes)?,
            Truncate(size) if access() == Some(Use::Exclusive) => fs.truncate_file(key, &path, size)?,
            Replace(bytes) if matches!(access(), Some(Use::Shared(_))) => fs.replace_file(key, &path, bytes)?,
            Fits(len, size) if fs.fits(key, len, size) => {}
            Fits(..) => return Err(OpfsError::QuotaExceeded),
            Flush if access() == Some(Use::Exclusive) => fs.flush(key, &path)?,
            Lock(exclusive) => {
                fs.sync_lock(key, &path, exclusive)?;
                let held = match access() {
                    Some(Use::Shared(n)) => Use::Shared(n + 1),
                    _ if exclusive => Use::Exclusive,
                    _ => Use::Shared(1),
                };
                self.held.lock().unwrap().insert(path, held);
            }
            Unlock => {
                let mut held = self.held.lock().unwrap();
                match held.get_mut(&path) {
                    Some(Use::Shared(n)) if *n > 1 => *n -= 1,
                    Some(_) => { held.remove(&path); }
                    None => return Err(OpfsError::NoModificationAllowed),
                }
                fs.sync_unlock(key, &path);
            }
            _ => return Err(OpfsError::NoModificationAllowed),
        }
        Ok(OpfsReply::Unit)
    }
}

impl Drop for OpfsSession {
    fn drop(&mut self) {
        for (path, held) in self.held.get_mut().unwrap().drain() {
            let count = match held { Use::Exclusive => 1, Use::Shared(n) => n };
            for _ in 0..count { self.store.sync_unlock(&self.key, &path); }
        }
    }
}

/// The origin private file systems of a profile.
pub struct OpfsStore {
    remote: Option<RemoteFs>,
    quota: u64,
    origins: Arc<RwLock<Origins>>,
    disk: Option<Disk>,
}

impl Default for OpfsStore {
    fn default() -> Self { Self::memory() }
}

impl OpfsStore {
    /// File systems that live as long as the store.
    pub fn memory() -> Self { Self { remote: None, quota: OPFS_ORIGIN_QUOTA, origins: Arc::default(), disk: None } }

    /// Load the metadata index on the storage worker at first use.
    pub fn profile(profile_dir: PathBuf) -> Self {
        let root = ProfileTag::from_root(&profile_dir);
        // A retiring worker can still own the previous profile handle. Reuse
        // its live tree and writer, including edits not yet visible on disk.
        let mut profiles = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        let expired: Vec<_> = profiles.extract_if(|_, entry| !entry.live()).collect();
        let open = profiles.values().find_map(|entry| {
            let Attached::Disk(tag, store) = entry.opfs.as_ref()? else { return None };
            if *tag == root { store.upgrade() } else { None }
        });
        drop(profiles);
        drop(expired);
        if let Some(store) = open {
            return Self { remote: None, quota: store.quota, origins: store.origins.clone(), disk: store.disk.clone() };
        }
        let mut store = Self::memory();
        let (pending, rx) = mpsc::channel::<Request>();
        let mut initial = Some((store.origins.clone(), profile_dir));
        let mut backend = None;
        let mut retry = HashMap::new();
        let failed = Arc::new(AtomicBool::new(false));
        let status = failed.clone();
        let writer = DebouncedWriter::new("web-opfs", move || {
            if let Some((origins, dir)) = initial.take() {
                let mut index = Index::open(dir).map_err(io::Error::other)?;
                let loaded = index.load().map_err(io::Error::other)?;
                *origins.write().unwrap_or_else(|e| e.into_inner()) = loaded;
                backend = Some(index);
            }
            let index = backend.as_mut().ok_or_else(|| io::Error::other("OPFS unavailable"))?;
            // One token per dirty origin. New changes during the write get the next pass.
            let mut batch: Vec<_> = rx.try_iter().collect();
            if batch.is_empty() {
                batch.extend(retry.drain().map(|(name, origin)| Request(name, origin)));
            }
            for Request(name, origin) in batch {
                if persist_origin(index, &origin_key(&name), &origin) { retry.remove(&name); }
                else { retry.insert(name, origin); }
            }
            status.store(!retry.is_empty(), Ordering::Release);
            index.collect();
            Ok(())
        });
        store.disk = Some(Disk { root, writer: Arc::new(writer), pending, failed, startup: Arc::default() });
        store
    }

    pub(crate) fn fork(&self) -> Res<(Self, Vec<OpfsSnapshotEntry>)> {
        fn pin(entries: &Entries, pins: &mut Vec<OpfsSnapshotEntry>) {
            for node in entries.values() {
                match node {
                    Node::File(image) => pins.push(OpfsSnapshotEntry { image: image.clone() }),
                    Node::Dir(entries) => pin(entries, pins),
                }
            }
        }
        if let Some(disk) = &self.disk { disk.ready()?; }
        let map = self.origins.read().unwrap_or_else(|e| e.into_inner());
        let mut copy = Origins::default();
        let mut pins = Vec::new();
        // Keep creation, first claims, and writes from crossing the boundary.
        // Cloning a file here copies a reference regardless of its length.
        let locked: Vec<_> = map.active.iter().chain(&map.unclaimed)
            .map(|(key, fs)| (key, fs.lock().unwrap_or_else(|e| e.into_inner()))).collect();
        for (i, (key, fs)) in locked.iter().enumerate() {
            pin(&fs.tree.0, &mut pins);
            let dest = if i < map.active.len() { &mut copy.active } else { &mut copy.unclaimed };
            dest.insert((*key).clone(), Arc::new(Mutex::new(OriginFs {
                tree: fs.tree.clone(), usage: fs.usage, ..Default::default()
            })));
        }
        copy.stats.opfs_entries_indexed = pins.len() as u64;
        Ok((Self { remote: None, quota: self.quota, origins: Arc::new(RwLock::new(copy)), disk: None }, pins))
    }

    /// A tighter policy limits growth without making existing files inaccessible.
    pub fn with_quota(mut self, bytes: u64) -> Self {
        self.quota = bytes;
        self
    }

    pub fn startup_stats(&self) -> OpfsStartupStats {
        if self.disk.as_ref().is_some_and(|disk| disk.ready().is_err()) { return OpfsStartupStats::default(); }
        self.origins.read().unwrap_or_else(|e| e.into_inner()).stats
    }

    /// Profile worker shutdown barrier, including the final debounce window.
    pub fn flush_pending(&self) -> io::Result<()> {
        let Some(disk) = &self.disk else { return Ok(()) };
        let Some(startup) = disk.startup.get() else { return Ok(()) };
        if let Err(e) = startup { return Err(io::Error::other(e.message())); }
        disk.writer.flush()?;
        if disk.failed.load(Ordering::Acquire) { return Err(io::Error::other("OPFS changes remain pending")); }
        Ok(())
    }

    pub fn quota(&self) -> u64 { self.quota }

    fn lookup(&self, origin: &str) -> Res<SharedFs> {
        if let Some(disk) = &self.disk { disk.ready()?; }
        let map = self.origins.read().unwrap_or_else(|e| e.into_inner());
        if let Some(fs) = map.active.get(origin) { return Ok(fs.clone()); }
        let has_unclaimed = !map.unclaimed.is_empty();
        drop(map);
        let key = has_unclaimed.then(|| origin_key(origin));
        let mut map = self.origins.write().unwrap_or_else(|e| e.into_inner());
        let Origins { active, unclaimed, .. } = &mut *map;
        if let Some(key) = key {
            if let Some(fs) = unclaimed.remove(&key) {
                active.insert(origin.to_owned(), fs.clone());
                return Ok(fs);
            }
        }
        Ok(active.entry(origin.to_owned()).or_insert_with(|| Arc::new(Mutex::new(OriginFs {
            dirty: self.disk.as_ref().map(|_| BTreeMap::new()), ..Default::default()
        }))).clone())
    }

    fn with<R>(&self, origin: &str, f: impl FnOnce(&mut OriginFs, u64) -> Res<R>) -> Res<R> {
        let shared = self.lookup(origin)?;
        let mut fs = shared.lock().unwrap_or_else(|e| e.into_inner());
        let result = f(&mut fs, self.quota);
        if let Some(disk) = &self.disk {
            if !fs.queued && fs.dirty.as_ref().is_some_and(|paths| !paths.is_empty()) {
                disk.enqueue(Request(origin.to_owned(), shared.clone()))?;
                fs.queued = true;
                drop(fs);
                disk.writer.schedule().map_err(io)?;
            }
        }
        result
    }

    /// The bytes `origin` stores.
    pub(crate) fn usage(&self, origin: &str) -> u64 {
        if let Some(remote) = &self.remote {
            return match remote.request(origin, &[], OpfsOp::Usage) { Ok(OpfsReply::Count(n)) => n, _ => 0 };
        }
        self.with(origin, |fs, _| Ok(fs.usage)).unwrap_or(0)
    }

    /// `getFileHandle` / `getDirectoryHandle`: the child `name` of directory `dir` of `kind`,
    /// created when missing and `create`.
    pub(crate) fn get_handle(&self, origin: &str, dir: &[String], name: &str, kind: OpfsKind, create: bool) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, dir, OpfsOp::Get(name.into(), kind, create)); }
        validate_name(name)?;
        self.with(origin, |fs, _| {
            require(fs, dir, OpfsKind::Directory)?;
            let path = child(dir, name);
            match fs.tree.kind(&path) {
                Some(k) if k == kind => Ok(()),
                Some(_) => Err(OpfsError::TypeMismatch),
                None if create => {
                    let child = if kind == OpfsKind::File { Node::File(Arc::default()) } else { Node::Dir(Entries::new()) };
                    fs.tree.dir_mut(dir).ok_or(OpfsError::NotFound)?.insert(name.to_string(), child);
                    fs.changed(&path, false);
                    Ok(())
                }
                None => Err(OpfsError::NotFound),
            }
        })
    }

    /// `removeEntry(name, { recursive })`.
    pub(crate) fn remove_entry(&self, origin: &str, dir: &[String], name: &str, recursive: bool) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, dir, OpfsOp::Remove(name.into(), recursive)); }
        validate_name(name)?;
        self.with(origin, |fs, _| {
            require(fs, dir, OpfsKind::Directory)?;
            let path = child(dir, name);
            let kind = fs.tree.kind(&path).ok_or(OpfsError::NotFound)?;
            if kind == OpfsKind::Directory && !recursive && fs.tree.dir(&path).is_some_and(|d| !d.is_empty()) {
                return Err(OpfsError::InvalidModification);
            }
            if fs.uses.keys().any(|p| p.starts_with(&path)) { return Err(OpfsError::NoModificationAllowed); }
            let removed = fs.tree.dir_mut(dir).and_then(|d| d.remove(name)).ok_or(OpfsError::NotFound)?;
            fs.usage = fs.usage.saturating_sub(removed.size());
            fs.changed(&path, true);
            Ok(())
        })
    }

    /// The children of directory `dir`, by name.
    pub(crate) fn list_entries(&self, origin: &str, dir: &[String]) -> Res<Vec<(String, OpfsKind)>> {
        if let Some(remote) = &self.remote {
            return match remote.request(origin, dir, OpfsOp::List)? {
                OpfsReply::Entries(entries) => Ok(entries), _ => Err(OpfsError::InvalidModification),
            };
        }
        self.with(origin, |fs, _| {
            require(fs, dir, OpfsKind::Directory)?;
            Ok(fs.tree.dir(dir).ok_or(OpfsError::NotFound)?.iter().map(|(name, n)| {
                (name.clone(), if matches!(n, Node::Dir(_)) { OpfsKind::Directory } else { OpfsKind::File })
            }).collect())
        })
    }

    pub(crate) fn read_file(&self, origin: &str, path: &[String]) -> Res<Vec<u8>> {
        self.read_at(origin, path, 0, usize::MAX)
    }

    pub(crate) fn file_size(&self, origin: &str, path: &[String]) -> Res<u64> {
        if let Some(remote) = &self.remote {
            return match remote.request(origin, path, OpfsOp::Size)? {
                OpfsReply::Count(n) => Ok(n), _ => Err(OpfsError::InvalidModification),
            };
        }
        self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; Ok(fs.tree.size(path)) })
    }

    /// Up to `len` bytes from `at` (fewer at the end of the file).
    pub(crate) fn read_at(&self, origin: &str, path: &[String], at: u64, len: usize) -> Res<Vec<u8>> {
        if let Some(remote) = &self.remote {
            let mut out = Vec::new();
            while out.len() < len {
                let Some(pos) = at.checked_add(out.len() as u64) else { break };
                let n = (len - out.len()).min(crate::process_transport::BULK_THRESHOLD);
                let OpfsReply::Data(chunk) = remote.request(origin, path, OpfsOp::Read(pos, n))?
                    else { return Err(OpfsError::InvalidModification) };
                out.try_reserve(chunk.len()).map_err(|_| OpfsError::QuotaExceeded)?;
                out.extend_from_slice(&chunk);
                if chunk.len() < n { break; }
            }
            return Ok(out);
        }
        let image = self.with(origin, |fs, _| { require(fs, path, OpfsKind::File)?; fs.tree.file(path).cloned() })?;
        image.read(at, len)
    }

    /// Writes `bytes` at `at`, zero-filling a gap past the end; within the quota.
    pub(crate) fn write_file_at(&self, origin: &str, path: &[String], at: u64, bytes: &[u8]) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, path, OpfsOp::Write(at, bytes.to_vec())); }
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let len = fs.tree.size(path);
            let end = at.checked_add(bytes.len() as u64).ok_or(OpfsError::QuotaExceeded)?;
            grow(fs, quota, len, end.max(len))?;
            Arc::make_mut(fs.tree.file_mut(path)?).write(at, bytes.to_owned());
            fs.changed(path, false);
            fs.usage += end.max(len) - len;
            Ok(())
        })
    }

    /// Sets the file's length, zero-filling growth; within the quota.
    pub(crate) fn truncate_file(&self, origin: &str, path: &[String], size: u64) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, path, OpfsOp::Truncate(size)); }
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let len = fs.tree.size(path);
            grow(fs, quota, len, size)?;
            Arc::make_mut(fs.tree.file_mut(path)?).truncate(size);
            fs.changed(path, false);
            fs.usage = fs.usage.saturating_sub(len) + size;
            Ok(())
        })
    }

    /// Replaces the file's content (a writable stream's `close()`); within the quota.
    pub(crate) fn replace_file(&self, origin: &str, path: &[String], bytes: Vec<u8>) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, path, OpfsOp::Replace(bytes)); }
        self.with(origin, |fs, quota| {
            require(fs, path, OpfsKind::File)?;
            let (len, size) = (fs.tree.size(path), bytes.len() as u64);
            grow(fs, quota, len, size)?;
            let mut image = FileImage::default();
            image.write(0, bytes);
            *fs.tree.file_mut(path)? = Arc::new(image);
            fs.changed(path, false);
            fs.usage = fs.usage.saturating_sub(len) + size;
            Ok(())
        })
    }

    /// Whether a file that is `len` bytes now may become `new_len` bytes.
    pub(crate) fn fits(&self, origin: &str, len: u64, new_len: u64) -> bool {
        if let Some(remote) = &self.remote { return remote.unit(origin, &[], OpfsOp::Fits(len, new_len)).is_ok(); }
        self.with(origin, |fs, quota| grow(fs, quota, len, new_len)).is_ok()
    }

    pub(crate) fn flush(&self, origin: &str, path: &[String]) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, path, OpfsOp::Flush); }
        self.with(origin, |fs, _| require(fs, path, OpfsKind::File))?;
        // FileSystemSyncAccessHandle is dedicated-worker only. Never hold a tree lock here.
        if let Some(disk) = &self.disk {
            disk.writer.flush().map_err(io)?;
            self.with(origin, |fs, _| fs.write_error.clone().map_or(Ok(()), Err))?;
            if !self.origins.read().unwrap_or_else(|e| e.into_inner()).strict {
                return Err(storage_error(paged::StoreError::StrictUnavailable));
            }
        }
        Ok(())
    }

    /// Takes the file for a sync access handle (`exclusive`) or a writable stream (shared);
    /// `NoModificationAllowed` when the other kind, or another sync handle, has it.
    pub(crate) fn sync_lock(&self, origin: &str, path: &[String], exclusive: bool) -> Res<()> {
        if let Some(remote) = &self.remote { return remote.unit(origin, path, OpfsOp::Lock(exclusive)); }
        self.with(origin, |fs, _| {
            require(fs, path, OpfsKind::File)?;
            let slot = fs.uses.get(path).copied();
            let next = match (slot, exclusive) {
                (None, true) => Use::Exclusive,
                (None, false) => Use::Shared(1),
                (Some(Use::Shared(n)), false) => Use::Shared(n.checked_add(1).ok_or(OpfsError::QuotaExceeded)?),
                _ => return Err(OpfsError::NoModificationAllowed),
            };
            fs.uses.insert(path.to_vec(), next);
            Ok(())
        })
    }

    /// Gives back what `sync_lock` took.
    pub(crate) fn sync_unlock(&self, origin: &str, path: &[String]) {
        if let Some(remote) = &self.remote { let _ = remote.unit(origin, path, OpfsOp::Unlock); return; }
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
    match fs.tree.kind(path) {
        Some(k) if k == kind => Ok(()),
        Some(_) => Err(OpfsError::TypeMismatch),
        None => Err(OpfsError::NotFound),
    }
}

fn grow(fs: &OriginFs, quota: u64, len: u64, new_len: u64) -> Res<()> {
    if new_len > isize::MAX as u64 || (new_len > len && new_len - len > quota.saturating_sub(fs.usage)) {
        return Err(OpfsError::QuotaExceeded);
    }
    Ok(())
}

// ----- the profile's shared storage -----

/// Live owner of a namespace. Independently opened handles to the same
/// persistent namespace share locks and file trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProfileId(pub StorageNamespace);

impl ProfileId {
    /// Compatibility constructor for a transient, in-memory profile.
    pub fn allocate() -> Arc<Self> {
        Arc::new(Self(StorageNamespace::transient()))
    }
}

#[derive(Default)]
struct ProfileEntry {
    owners: Vec<Weak<ProfileId>>,
    remotes: Vec<(Weak<ProfileId>, Arc<OpfsStore>)>,
    locks: Arc<LockRegistry>,
    opfs: Option<Attached>,
}

enum Attached {
    Memory(Arc<OpfsStore>),
    Disk(ProfileTag, Weak<OpfsStore>),
}

impl ProfileEntry {
    fn live(&mut self) -> bool {
        self.owners.retain(|owner| owner.strong_count() != 0);
        self.remotes.retain(|(owner, _)| owner.strong_count() != 0);
        !self.owners.is_empty() || matches!(&self.opfs, Some(Attached::Disk(_, store)) if store.strong_count() != 0)
    }

    fn attach(&mut self, make: impl FnOnce() -> Arc<OpfsStore>) -> Arc<OpfsStore> {
        match &self.opfs {
            Some(Attached::Memory(store)) => return store.clone(),
            Some(Attached::Disk(_, store)) => {
                if let Some(store) = store.upgrade() { return store; }
            }
            None => {}
        }
        let store = make();
        self.opfs = Some(match &store.disk {
            Some(disk) => Attached::Disk(disk.root, Arc::downgrade(&store)),
            None => Attached::Memory(store.clone()),
        });
        store
    }
}

static PROFILES: std::sync::LazyLock<Mutex<HashMap<StorageNamespace, ProfileEntry>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn with_profile<T>(id: &Arc<ProfileId>, f: impl FnOnce(&mut ProfileEntry) -> T) -> T {
    let mut profiles = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
    let expired: Vec<_> = profiles.extract_if(|_, e| !e.live()).collect();
    let entry = profiles.entry(id.0).or_default();
    if !entry.owners.iter().any(|owner| owner.as_ptr() == Arc::as_ptr(id)) {
        entry.owners.push(Arc::downgrade(id));
    }
    let result = f(entry);
    drop(profiles);
    drop(expired);
    result
}

pub(crate) fn release_profile(namespace: StorageNamespace) {
    let removed = PROFILES.lock().unwrap_or_else(|e| e.into_inner()).remove(&namespace);
    drop(removed);
}

pub(crate) fn profile_storage(id: &Arc<ProfileId>) -> (Arc<LockRegistry>, Arc<OpfsStore>) {
    with_profile(id, |p| {
        let store = p.remotes.iter().find(|(owner, _)| owner.as_ptr() == Arc::as_ptr(id)).map(|(_, store)| store.clone());
        (p.locks.clone(), store.unwrap_or_else(|| p.attach(Arc::default)))
    })
}

/// Workers clone the exact profile handle. Each placement in a shared
/// namespace still has its own broker connection and revocation boundary.
pub(crate) fn remote_profile(id: &ProfileId, origin: String, exchange: crate::storage_broker::Exchange) -> Arc<ProfileId> {
    let owner = Arc::new(*id);
    let fs = OpfsStore { remote: Some(RemoteFs { origin, exchange }), ..OpfsStore::memory() };
    with_profile(&owner, |p| p.remotes.push((Arc::downgrade(&owner), Arc::new(fs))));
    owner
}

/// The profile host retains this handle until shutdown. The global namespace
/// registry must never keep the profile lock or a persistence worker alive.
#[must_use]
pub fn attach_profile_opfs(id: &Arc<ProfileId>, store: OpfsStore) -> Arc<OpfsStore> {
    let store = Arc::new(store);
    with_profile(id, |p| p.attach(|| store.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved_file(store: &OpfsStore, origin: &str, path: &[String]) -> Arc<FileImage> {
        let image = store.with(origin, |fs, _| fs.tree.file(path).cloned()).unwrap();
        assert!(image.base.is_some() && image.writes.is_empty(), "committed bytes were not released");
        image
    }

    #[test]
    fn workers_share_profile_storage_independently_of_the_idb_engine() {
        let config = crate::RuntimeConfig::default();
        let other_profile = crate::RuntimeConfig { shared_idb: config.shared_idb.clone(), ..Default::default() };
        let worker = crate::RuntimeConfig { shared_idb: Default::default(), ..config.clone() };
        let (locks, fs) = profile_storage(&config.profile_id);
        let (worker_locks, worker_fs) = profile_storage(&worker.profile_id);
        let (other_locks, other_fs) = profile_storage(&other_profile.profile_id);
        let wire_id = Arc::new(ProfileId(config.profile_id.0));
        let (wire_locks, wire_fs) = profile_storage(&wire_id);
        assert!(Arc::ptr_eq(&locks, &wire_locks) && Arc::ptr_eq(&fs, &wire_fs));
        assert!(Arc::ptr_eq(&locks, &worker_locks) && Arc::ptr_eq(&fs, &worker_fs));
        assert!(!Arc::ptr_eq(&locks, &other_locks) && !Arc::ptr_eq(&fs, &other_fs));
    }

    #[test]
    fn profile_namespace_outlives_the_first_owner() {
        let open = |tag| Arc::new(ProfileId(StorageNamespace::Persistent(ProfileTag(tag))));
        let first = open(101);
        let second = open(101);
        let _first_host = attach_profile_opfs(&first, OpfsStore::memory().with_quota(1234));
        let (locks, store) = profile_storage(&first);
        let _second_host = attach_profile_opfs(&second, OpfsStore::memory());
        drop(first);
        let (other_locks, other_store) = profile_storage(&open(102));
        let (same_locks, same_store) = profile_storage(&second);
        assert_eq!(same_store.quota(), 1234);
        assert!(Arc::ptr_eq(&locks, &same_locks) && Arc::ptr_eq(&store, &same_store));
        assert!(!Arc::ptr_eq(&locks, &other_locks) && !Arc::ptr_eq(&store, &other_store));
    }


    #[test]
    fn reopening_a_profile_while_a_worker_retires_shares_the_pending_tree() {
        let dir = std::env::temp_dir().join(format!("opfs-reopen-test-{}", std::process::id()));
        let origin = "https://a.example";
        let path = ["note".to_owned()];
        {
            let retiring = ProfileId::allocate();
            let _retiring_host = attach_profile_opfs(&retiring, OpfsStore::profile(dir.clone()));
            let (_, first) = profile_storage(&retiring);
            first.get_handle(origin, &[], "note", OpfsKind::File, true).unwrap();
            first.replace_file(origin, &path, b"saved".to_vec()).unwrap();
            let next = ProfileId::allocate();
            let next_host = attach_profile_opfs(&next, OpfsStore::profile(dir.clone()));
            let (_, reopened) = profile_storage(&next);
            assert!(Arc::ptr_eq(&first.origins, &reopened.origins));
            assert_eq!(reopened.read_file(origin, &path).unwrap(), b"saved");
            reopened.replace_file(origin, &path, b"updated".to_vec()).unwrap();
            assert_eq!(first.read_file(origin, &path).unwrap(), b"updated");
            next_host.flush_pending().unwrap();
            assert!(saved_file(&next_host, origin, &path).base.is_some());
        }
        // A fresh opener must acquire the physical lock even before the
        // next registry operation prunes the weak namespace entries.
        drop(paged::Profile::open(Arc::new(paged::StdFs::new(&dir).unwrap())).unwrap());
        let restored = OpfsStore::profile(dir.clone());
        assert_eq!(restored.read_file(origin, &path).unwrap(), b"updated");
        drop(restored);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opfs_origins_do_not_hold_the_registry_or_one_anothers_tree() {
        let store = OpfsStore::memory();
        let first = store.lookup("https://a.example").unwrap();
        let second = store.lookup("https://b.example").unwrap();
        store.with("https://a.example", |_, _| {
            assert!(first.try_lock().is_err());
            assert!(second.try_lock().is_ok());
            assert!(store.origins.try_write().is_ok());
            Ok(())
        }).unwrap();
    }

    #[test]
    fn opfs_worker_flush_drop_and_reopen_use_the_latest_tree() {
        let dir = std::env::temp_dir().join(format!("opfs-worker-test-{}", std::process::id()));
        let (a, b) = ("https://a.example", "https://b.example");
        let sub = ["docs".to_string()];
        let old = child(&sub, "old");
        let new = child(&sub, "New.txt");
        {
            let store = OpfsStore::profile(dir.clone());
            store.get_handle(a, &[], "docs", OpfsKind::Directory, true).unwrap();
            store.get_handle(a, &sub, "old", OpfsKind::File, true).unwrap();
            store.replace_file(a, &old, b"old".to_vec()).unwrap();
            store.flush(a, &old).unwrap();
            let io_thread = store.lookup(a).unwrap().lock().unwrap().io_thread.unwrap();
            assert_ne!(io_thread, std::thread::current().id());
            let image = saved_file(&store, a, &old);
            let path = &image.base.as_ref().unwrap().path;
            assert_eq!(path.parent(), Some(dir.join(payload_dir(&origin_key(a))).as_path()));
            assert_eq!(fs::read(path).unwrap(), b"old");
            store.remove_entry(a, &[], "docs", true).unwrap();
            store.get_handle(a, &[], "docs", OpfsKind::Directory, true).unwrap();
            store.get_handle(a, &sub, "New.txt", OpfsKind::File, true).unwrap();
            store.replace_file(a, &new, b"draft".to_vec()).unwrap();
            store.truncate_file(a, &new, 1).unwrap();
            store.write_file_at(a, &new, 2, b"one").unwrap();
            store.get_handle(b, &[], "docs", OpfsKind::File, true).unwrap();
            store.write_file_at(b, &sub, 0, b"two").unwrap();
        }
        {
            let store = OpfsStore::profile(dir.clone());
            let OpfsStartupStats { opfs_file_bytes_loaded_at_boot, opfs_entries_indexed } = store.startup_stats();
            assert!(opfs_file_bytes_loaded_at_boot == 0 && opfs_entries_indexed > 0);
            assert_eq!(opfs_entries_indexed, 3);
            assert_eq!(store.read_file(a, &new).unwrap(), b"d\0one");
            assert_eq!(store.read_file(a, &old), Err(OpfsError::NotFound));
            assert_eq!(store.read_file(b, &sub).unwrap(), b"two");
            assert_eq!((store.usage(a), store.usage(b)), (5, 3));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opfs_failed_write_is_reported_and_retried_without_blocking_other_origins() {
        let dir = std::env::temp_dir().join(format!("opfs-retry-test-{}", std::process::id()));
        let (a, b) = ("https://a.example", "https://b.example");
        let root = dir.join(payload_dir(&origin_key(a)));
        let path = ["file".to_string()];
        let store = OpfsStore::profile(dir.clone());
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, b"obstruction").unwrap();
        for origin in [a, b] {
            store.get_handle(origin, &[], "file", OpfsKind::File, true).unwrap();
            store.replace_file(origin, &path, b"ok".to_vec()).unwrap();
        }
        assert!(matches!(store.flush(a, &path), Err(OpfsError::Io(_))));
        store.flush(b, &path).unwrap();
        assert_eq!(fs::read(&root).unwrap(), b"obstruction");
        fs::remove_file(&root).unwrap();
        store.flush(a, &path).unwrap();
        let image = saved_file(&store, a, &path);
        assert_eq!(fs::read(&image.base.as_ref().unwrap().path).unwrap(), b"ok");
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opfs_legacy_migration_resumes_renames_and_only_accepts_canonical_entry_names() {
        let dir = std::env::temp_dir().join(format!("opfs-load-test-{}", std::process::id()));
        let origin = "https://a.example";
        let key = origin_key(origin);
        let old = dir.join("opfs").join(&key);
        fs::create_dir_all(old.join("sub")).unwrap();
        for name in ["%2E%2E", "%61", "~write-stale"] { fs::write(old.join(name), b"hidden").unwrap(); }
        fs::write(old.join("a"), b"file").unwrap();
        fs::write(old.join("sub").join(encode("File Ä")), b"two").unwrap();
        {
            // Interrupt after moving the first file but before promoting the index.
            let index = Index::open(dir.clone()).unwrap();
            index.stage_legacy(&key, &old).unwrap();
            let meta = index.db.snapshot().unwrap().get(format!("{key}/a").as_bytes()).unwrap().unwrap();
            let target = dir.join(payload_dir(&key));
            fs::create_dir_all(&target).unwrap();
            fs::rename(old.join("a"), target.join(FileMeta::decode(&meta).unwrap().unwrap().name())).unwrap();
        }
        let store = OpfsStore::profile(dir.clone()).with_quota(3);
        let stats = store.startup_stats();
        assert_eq!(stats.opfs_file_bytes_loaded_at_boot, 0);
        assert_eq!(stats.opfs_entries_indexed, 3);
        assert_eq!(store.usage(origin), 7);
        assert_eq!(store.list_entries(origin, &[]).unwrap().len(), 2);
        let path = ["a".to_string()];
        assert_eq!(store.read_file(origin, &path).unwrap(), b"file");
        assert_eq!(store.read_file(origin, &["sub".into(), "File Ä".into()]).unwrap(), b"two");
        assert_eq!(store.truncate_file(origin, &path, 5), Err(OpfsError::QuotaExceeded));
        store.remove_entry(origin, &[], "a", false).unwrap();
        drop(store);
        fs::write(old.join("a"), b"stale").unwrap();
        let store = OpfsStore::profile(dir.clone());
        assert_eq!(store.read_file(origin, &path), Err(OpfsError::NotFound));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opfs_range_reads_pin_immutable_versions_and_writes_preserve_gaps() {
        let dir = std::env::temp_dir().join(format!("opfs-range-test-{}", std::process::id()));
        let origin = "https://a.example";
        let path = ["data".to_string()];
        {
            let store = OpfsStore::profile(dir.clone());
            store.get_handle(origin, &[], "data", OpfsKind::File, true).unwrap();
            store.replace_file(origin, &path, b"0123456789".to_vec()).unwrap();
        }
        {
            let store = OpfsStore::profile(dir.clone());
            let first = saved_file(&store, origin, &path);
            let old = first.base.as_ref().unwrap();
            assert_eq!(store.file_size(origin, &path), Ok(10));
            assert_eq!(old.bytes_read.load(Ordering::Relaxed), 0);
            assert_eq!(store.read_at(origin, &path, 3, 2).unwrap(), b"34");
            assert_eq!(old.bytes_read.load(Ordering::Relaxed), 2);
            store.write_file_at(origin, &path, 2, b"abcd").unwrap();
            store.write_file_at(origin, &path, 3, b"XY").unwrap();
            store.truncate_file(origin, &path, 7).unwrap();
            store.write_file_at(origin, &path, 9, b"!").unwrap();
            store.flush(origin, &path).unwrap();
            let current = saved_file(&store, origin, &path);
            assert_ne!(old.path, current.base.as_ref().unwrap().path);
            assert_eq!(first.read(0, 10).unwrap(), b"0123456789");
            assert_eq!(store.read_file(origin, &path).unwrap(), b"01aXYd6\0\0!");
        }
        let store = OpfsStore::profile(dir.clone());
        assert_eq!(store.read_file(origin, &path).unwrap(), b"01aXYd6\0\0!");
        assert_eq!(fs::read_dir(dir.join(payload_dir(&origin_key(origin)))).unwrap().count(), 1);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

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

    #[test]
    fn w2a_opfs_fork_pins_immutable_images_without_copying_file_data_or_locks() {
        let root = OpfsStore::memory();
        let origin = "https://a.test";
        let path = ["file".into()];
        root.get_handle(origin, &[], "file", OpfsKind::File, true).unwrap();
        root.replace_file(origin, &path, b"parent".to_vec()).unwrap();
        root.sync_lock(origin, &path, true).unwrap();
        let (fork, pins) = root.fork().unwrap();
        assert_eq!(pins.len(), 1);
        assert!(Arc::ptr_eq(&pins[0].image, &fork.with(origin, |fs, _| fs.tree.file(&path).cloned()).unwrap()));
        assert_eq!(pins[0].extent().1, 6);
        fork.sync_lock(origin, &path, true).unwrap();
        fork.write_file_at(origin, &path, 1, b"i").unwrap();
        assert_eq!(fork.read_file(origin, &path).unwrap(), b"pirent");
        assert_eq!(root.read_file(origin, &path).unwrap(), b"parent");
        root.sync_unlock(origin, &path);
        root.remove_entry(origin, &[], "file", false).unwrap();
        assert_eq!(pins[0].image.read(0, 6).unwrap(), b"parent");
        assert_eq!(fork.read_file(origin, &path).unwrap(), b"pirent");
    }

    #[test]
    fn opfs_sparse_offsets_obey_host_quota_without_allocating_the_gap() {
        let origin = "https://a.example";
        let path = ["sparse".to_string()];
        let at = 150 * 1024 * 1024;
        let store = OpfsStore::memory().with_quota(at + 1);
        store.get_handle(origin, &[], "sparse", OpfsKind::File, true).unwrap();
        store.write_file_at(origin, &path, at, b"x").unwrap();
        assert_eq!(store.usage(origin), at + 1);
        assert_eq!(store.read_at(origin, &path, at - 2, 4).unwrap(), b"\0\0x");
        assert_eq!(store.write_file_at(origin, &path, at, b"xx"), Err(OpfsError::QuotaExceeded));
    }
}
