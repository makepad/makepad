#![forbid(unsafe_code)]

use crate::storage_broker::{StorageError, StorageOp, StorageValue};
use makepad_web_net::storage::{self, paged::{self, Direction, Durability, PagedDb}};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound::Unbounded;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock, LockResult, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MAX_ORIGIN_PERSIST_BYTES: usize = 5 * 1024 * 1024;

enum WriteRequest {
    Dirty,
    Flush(SyncSender<io::Result<()>>),
}

/// One pending wake covers all revisions of the state owned by the callback.
/// The first wake starts a fixed window so continuous edits cannot starve the writer.
#[derive(Debug)]
pub(crate) struct DebouncedWriter {
    tx: Option<SyncSender<WriteRequest>>,
    worker: Option<JoinHandle<()>>,
}

impl DebouncedWriter {
    pub(crate) fn new(name: &'static str, mut persist: impl FnMut() -> io::Result<()> + Send + 'static) -> Self {
        let (tx, rx) = sync_channel(1);
        let worker = thread::Builder::new().name(name.into()).spawn(move || {
            while let Ok(mut request) = rx.recv() {
                let deadline = Instant::now() + Duration::from_millis(40);
                while matches!(request, WriteRequest::Dirty) {
                    let Some(wait) = deadline.checked_duration_since(Instant::now()) else { break };
                    let Ok(next) = rx.recv_timeout(wait) else { break };
                    request = next;
                }
                let result = persist();
                if let Err(e) = &result { eprintln!("{name}: could not persist profile data: {e}"); }
                if let WriteRequest::Flush(reply) = request { let _ = reply.send(result); }
            }
        }).map_err(|e| eprintln!("{name}: could not start persistence worker: {e}")).ok();
        Self { tx: Some(tx), worker }
    }

    fn stopped() -> io::Error { io::Error::new(io::ErrorKind::BrokenPipe, "profile writer stopped") }

    pub(crate) fn schedule(&self) -> io::Result<()> {
        match self.tx.as_ref().ok_or_else(Self::stopped)?.try_send(WriteRequest::Dirty) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err(Self::stopped()),
        }
    }

    /// Dedicated worker barrier, never used by a SiteHost turn.
    pub(crate) fn flush(&self) -> io::Result<()> {
        let (tx, rx) = sync_channel(1);
        self.tx.as_ref().ok_or_else(Self::stopped)?.send(WriteRequest::Flush(tx)).map_err(|_| Self::stopped())?;
        rx.recv().map_err(|_| Self::stopped())?
    }
}

impl Drop for DebouncedWriter {
    fn drop(&mut self) {
        // Disconnect interrupts the debounce wait and drains the final pending revision.
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() { eprintln!("profile writer failed during shutdown"); }
        }
    }
}

pub(crate) fn read_bounded(path: &Path, limit: usize) -> io::Result<String> {
    let file = File::open(path)?;
    if file.metadata()?.len() > limit as u64 { return Err(io::Error::new(io::ErrorKind::InvalidData, "profile file too large")); }
    let mut text = String::new();
    file.take(limit as u64 + 1).read_to_string(&mut text)?;
    if text.len() > limit { return Err(io::Error::new(io::ErrorKind::InvalidData, "profile file too large")); }
    Ok(text)
}

/// Create a private sibling with exclusive creation, even across concurrent profile writers.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) { fs::create_dir_all(dir)?; }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (tmp, mut file) = loop {
        let tmp = path.with_file_name(format!("~write-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = result.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(e);
    }
    Ok(())
}

type Entries = BTreeMap<String, String>;
type Origins = HashMap<String, Entries>;

#[derive(Debug, Default)]
struct Changes {
    bytes: HashMap<String, usize>,
    // None means clear then replace (clear() or an embedder's raw edit).
    areas: HashMap<String, Option<HashSet<String>>>,
    rescan: bool,
}

#[derive(Default, Debug)]
struct StorageData {
    observers: Mutex<HashMap<String, Vec<Weak<crate::storage_broker::StorageObserver>>>>,
    origins: Mutex<Origins>,
    changes: Mutex<Changes>,
    revision: AtomicU64,
    flushed: AtomicU64,
}

struct LocalDisk {
    owner: Arc<paged::Profile>,
    catalog: PagedDb,
    known: HashSet<String>,
}

fn text(bytes: Vec<u8>) -> paged::Result<String> {
    String::from_utf8(bytes).map_err(|_| paged::StoreError::Corrupt("localStorage text"))
}

impl LocalDisk {
    fn area(&self, origin: &str) -> paged::Result<PagedDb> {
        storage::database(&self.owner, format!("local\0{origin}").as_bytes(), b"values")
    }

    fn open(path: &Path) -> paged::Result<(Self, Origins)> {
        let owner = storage::profile(path.parent().unwrap_or(Path::new(".")))?;
        let catalog = storage::database(&owner, b"local", b"origins")?;
        let mut disk = Self { owner, catalog, known: HashSet::new() };
        // Finish each origin before publishing the directory. Until the marker
        // commits, replaying the immutable source is safe, even after a crash.
        if disk.catalog.snapshot()?.app_header().app_version == 0 {
            let origins = match fs::read_to_string(path) {
                Ok(json) => parse(&json).ok_or(paged::StoreError::Corrupt("localStorage import"))?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => Origins::new(),
                Err(e) => return Err(e.into()),
            };
            let mut index = disk.catalog.write()?;
            for (origin, entries) in &origins {
                disk.save(origin, None, entries)?;
                index.put(origin.as_bytes(), b"")?;
            }
            index.set_app_header(paged::AppMetaHeader { app_version: 1, ..Default::default() })?;
            index.commit(if origins.is_empty() && !path.try_exists()? { Durability::Relaxed } else { Durability::Strict })?;
        }
        if path.try_exists()? { fs::remove_file(path)?; }
        let mut origins = Origins::new();
        let index = disk.catalog.snapshot()?;
        let mut cursor = index.scan(Unbounded, Unbounded, Direction::Next)?.keys_only();
        while let Some((origin, _)) = cursor.next_row(&index)? {
            let origin = text(origin)?;
            let view = disk.area(&origin)?.snapshot()?;
            let mut rows = view.scan(Unbounded, Unbounded, Direction::Next)?;
            let mut entries = Entries::new();
            while let Some((k, v)) = rows.next_row(&view)? { entries.insert(text(k)?, text(v)?); }
            disk.known.insert(origin.clone());
            if !entries.is_empty() { origins.insert(origin, entries); }
        }
        Ok((disk, origins))
    }

    fn save(&self, origin: &str, keys: Option<&HashSet<String>>, entries: &Entries) -> paged::Result<()> {
        let db = self.area(origin)?;
        let mut tx = db.write()?;
        if let Some(keys) = keys {
            for k in keys {
                if !entries.contains_key(k) { tx.delete(k.as_bytes())?; }
            }
        } else {
            let mut rows = tx.scan(Unbounded, Unbounded, Direction::Next)?.keys_only();
            while let Some((k, _)) = rows.next_row(&tx)? { tx.delete(&k)?; }
        }
        for (k, v) in entries { tx.put(k.as_bytes(), v.as_bytes())?; }
        tx.commit(Durability::Strict)?;
        storage::maintain(&db);
        Ok(())
    }

    fn flush(&mut self, data: &StorageData) -> io::Result<()> {
        let (revision, areas) = {
            let origins = data.origins.lock().unwrap_or_else(|e| e.into_inner());
            let mut changes = data.changes.lock().unwrap_or_else(|e| e.into_inner());
            let revision = data.revision.load(Ordering::Acquire);
            if std::mem::take(&mut changes.rescan) {
                for origin in origins.keys().chain(self.known.iter()) {
                    changes.areas.insert(origin.clone(), None);
                }
            }
            (revision, std::mem::take(&mut changes.areas))
        };
        let mut error = None;
        for (origin, keys) in areas {
            // A crash before publishing a new catalog row may leave an older
            // unpublished database. Replace it in full on first publication.
            let keys = keys.filter(|_| self.known.contains(&origin));
            // Copy just the affected values. Readers never share a lock with I/O.
            let (entries, empty) = {
                let origins = data.origins.lock().unwrap_or_else(|e| e.into_inner());
                let current = origins.get(&origin);
                let entries = match (&keys, current) {
                    (Some(keys), Some(map)) => keys.iter().filter_map(|k| map.get(k).map(|v| (k.clone(), v.clone()))).collect(),
                    _ => current.cloned().unwrap_or_default(),
                };
                (entries, current.is_none_or(Entries::is_empty))
            };
            let result = (|| -> io::Result<()> {
                if keys.is_none() && entries.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > MAX_ORIGIN_PERSIST_BYTES {
                    return Err(too_large());
                }
                self.save(&origin, keys.as_ref(), &entries).map_err(io::Error::other)?;
                if self.known.contains(&origin) == empty {
                    let mut tx = self.catalog.write().map_err(io::Error::other)?;
                    if empty { tx.delete(origin.as_bytes()).map_err(io::Error::other)?; }
                    else { tx.put(origin.as_bytes(), b"").map_err(io::Error::other)?; }
                    tx.commit(Durability::Strict).map_err(io::Error::other)?;
                    if empty { self.known.remove(&origin); } else { self.known.insert(origin.clone()); }
                    storage::maintain(&self.catalog);
                }
                Ok(())
            })();
            if let Err(e) = result {
                data.changes.lock().unwrap_or_else(|e| e.into_inner()).areas.insert(origin, None);
                error = Some(e);
            }
        }
        if let Some(e) = error { return Err(e); }
        data.flushed.store(revision, Ordering::Release);
        Ok(())
    }
}

#[derive(Debug)]
struct PersistSink {
    path: PathBuf,
    writer: DebouncedWriter,
}

#[derive(Debug, Default)]
struct Profile {
    data: Arc<StorageData>,
    persist: Option<PersistSink>,
}

impl Drop for Profile {
    fn drop(&mut self) {
        let Some(sink) = &self.persist else { return };
        // Shutdown retries any dirty revision left behind by a failed write.
        if self.data.revision.load(Ordering::Acquire) != self.data.flushed.load(Ordering::Acquire) {
            if let Err(e) = sink.writer.schedule() { eprintln!("localStorage: could not drain changes: {e}"); }
        }
    }
}

/// Origin-scoped key/value storage shared across tabs in a profile.
#[derive(Debug, Default)]
pub struct OriginStorage {
    profile: Arc<Profile>,
}

impl OriginStorage {
    pub fn new() -> Self { Self::in_memory() }

    pub fn in_memory() -> Self { Self::default() }

    pub fn profile(root: &Path) -> Self { Self::load_or_create(root.join("local_storage.json")) }

    /// The legacy filename identifies the profile and is only read during import.
    pub fn load_or_create(path: PathBuf) -> Self {
        static OPEN: LazyLock<Mutex<HashMap<PathBuf, Weak<Profile>>>> = LazyLock::new(Mutex::default);
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(profile) = open.get(&path).and_then(Weak::upgrade) { return Self { profile }; }
        open.retain(|_, entry| entry.strong_count() > 0);
        let (mut disk, origins) = match LocalDisk::open(&path) {
            Ok((disk, origins)) => (Ok(disk), origins),
            Err(e) => {
                eprintln!("localStorage open failed: {e}");
                (Err(e.to_string()), Origins::new())
            }
        };
        let data = Arc::new(StorageData { origins: Mutex::new(origins), ..Default::default() });
        let snapshot = data.clone();
        let writer = DebouncedWriter::new("web-local-storage", move || {
            disk.as_mut().map_err(|e| io::Error::other(e.clone()))?.flush(&snapshot)
        });
        let profile = Arc::new(Profile { data, persist: Some(PersistSink { path: path.clone(), writer }) });
        open.insert(path, Arc::downgrade(&profile));
        Self { profile }
    }

    pub(crate) fn fork(&self, parent: crate::StorageNamespace, child: crate::StorageNamespace) -> Self {
        let prefix = |namespace| match namespace {
            crate::StorageNamespace::Persistent(makepad_web_net::origin::ProfileTag(tag)) => format!("profile {tag:032x}\n"),
            crate::StorageNamespace::Transient(id) => format!("transient {id:032x}\n"),
        };
        let (old, new) = (prefix(parent), prefix(child));
        let copy = Self::in_memory();
        *copy.lock().unwrap() = self.lock().unwrap().iter().filter_map(|(key, values)| {
            let key = if let Some(area) = key.strip_prefix(&old) { format!("{new}{area}") }
                else if key.starts_with("profile ") || key.starts_with("transient ") { return None }
                else { key.clone() };
            Some((key, values.clone()))
        }).collect();
        copy
    }

    pub fn path(&self) -> Option<&Path> { self.profile.persist.as_ref().map(|s| s.path.as_path()) }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, Origins>> { self.profile.data.origins.lock() }

    pub(crate) fn access(&self, key: &str, op: StorageOp, quota: usize) -> Result<StorageValue, StorageError> {
        self.access_from(key, op, quota, None)
    }

    pub(crate) fn observe(&self, key: &str, observer: &Arc<crate::storage_broker::StorageObserver>) {
        let mut observers = self.profile.data.observers.lock().unwrap();
        observers.retain(|_, list| {
            list.retain(|weak| weak.strong_count() != 0);
            !list.is_empty()
        });
        observers.entry(key.to_string()).or_default().push(Arc::downgrade(observer));
    }

    pub(crate) fn access_from(&self, key: &str, op: StorageOp, quota: usize,
        source: Option<&Arc<crate::storage_broker::StorageObserver>>) -> Result<StorageValue, StorageError> {
        let mut origins = self.lock().unwrap_or_else(|e| e.into_inner());
        // Sample the previous value under the same lock as the mutation.
        let change = source.and_then(|source| {
            let (item, new) = match &op {
                StorageOp::Set(k, v) => (Some(k.clone()), Some(v.clone())),
                StorageOp::Remove(k) => (Some(k.clone()), None),
                StorageOp::Clear => (None, None),
                _ => return None,
            };
            let old = item.as_ref().and_then(|k| origins.get(key)?.get(k)).cloned();
            Some((source, item, old, new))
        });
        let mut changes = self.profile.data.changes.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = changes.bytes.get(key).copied();
        let persistent = self.profile.persist.is_some();
        let quota = if persistent { quota.min(MAX_ORIGIN_PERSIST_BYTES) } else { quota };
        let changed_key = match &op {
            StorageOp::Set(k, _) | StorageOp::Remove(k) if persistent => Some(k.clone()),
            _ => None,
        };
        let value = match origins.get_mut(key) {
            Some(map) => op.apply(map, quota, &mut bytes)?,
            None => {
                let mut map = BTreeMap::new();
                let result = op.apply(&mut map, quota, &mut bytes)?;
                if !map.is_empty() { origins.insert(key.to_owned(), map); }
                result
            }
        };
        if matches!(value, StorageValue::Changed(true)) {
            if origins.get(key).is_none_or(Entries::is_empty) {
                origins.remove(key);
                changes.bytes.remove(key);
            } else if let Some(bytes) = bytes { changes.bytes.insert(key.to_owned(), bytes); }
            if persistent {
                if let Some(k) = changed_key {
                    if let Some(keys) = changes.areas.entry(key.into()).or_insert_with(|| Some(HashSet::new())) {
                        keys.insert(k);
                    }
                } else { changes.areas.insert(key.into(), None); }
                if let Err(e) = self.changed() { eprintln!("localStorage: could not queue changes: {e}"); }
            }
        }
        if let (StorageValue::Changed(true), Some((source, item, old, new))) = (&value, change) {
            let mut wakes = Vec::new();
            if let Some(list) = self.profile.data.observers.lock().unwrap().get(key) {
                for peer in list.iter().filter_map(Weak::upgrade).filter(|p| !Arc::ptr_eq(p, source)) {
                    let event = crate::SiteCommand::DeliverStorageEvent {
                        tab_id: peer.wire, origin: source.origin.clone(), url: source.url.clone(),
                        key: item.clone(), old_value: old.clone(), new_value: new.clone(),
                    };
                    if peer.tx.send(event).is_ok() { wakes.push(peer.wake.clone()); }
                }
            }
            drop(changes);
            drop(origins);
            for wake in wakes { wake(); }
        }
        Ok(value)
    }

    fn changed(&self) -> io::Result<()> {
        self.profile.data.revision.fetch_add(1, Ordering::Release);
        self.flush_if_dirty()
    }

    /// Call while holding the data lock after a mutation.
    pub fn mark_dirty(&self) {
        if self.profile.persist.is_some() {
            let mut changes = self.profile.data.changes.lock().unwrap_or_else(|e| e.into_inner());
            changes.bytes.clear();
            changes.rescan = true;
            if let Err(e) = self.changed() { eprintln!("localStorage: could not queue changes: {e}"); }
        }
    }

    pub fn is_dirty(&self) -> bool {
        let data = &self.profile.data;
        data.flushed.load(Ordering::Acquire) != data.revision.load(Ordering::Acquire)
    }

    /// Queue the current revision without waiting for disk. The last owner drains the writer.
    pub fn flush_if_dirty(&self) -> io::Result<()> {
        if let Some(sink) = &self.profile.persist {
            if self.is_dirty() { return sink.writer.schedule(); }
        }
        Ok(())
    }

    pub fn clear_origin(&self, origin: &str) -> io::Result<bool> {
        let mut origins = self.lock().unwrap_or_else(|e| e.into_inner());
        let changed = origins.remove(origin).is_some_and(|entries| !entries.is_empty());
        let mut changes = self.profile.data.changes.lock().unwrap_or_else(|e| e.into_inner());
        changes.bytes.remove(origin);
        if changed && self.profile.persist.is_some() {
            changes.areas.insert(origin.into(), None);
            self.changed()?;
        }
        Ok(changed)
    }

    /// Version-1 export for embedders. The persistence worker never calls it.
    pub fn to_persistent_json(&self) -> String {
        let mut out = String::from(r#"{"version":1,"origins":{"#);
        for (i, (origin, entries)) in self.lock().unwrap_or_else(|e| e.into_inner()).iter().enumerate() {
            if i > 0 { out.push(','); }
            quote(&mut out, origin, usize::MAX).unwrap();
            out.push_str(":{");
            for (j, (key, value)) in entries.iter().enumerate() {
                if j > 0 { out.push(','); }
                quote(&mut out, key, usize::MAX).unwrap();
                out.push(':');
                quote(&mut out, value, usize::MAX).unwrap();
            }
            out.push('}');
        }
        out.push_str("}}");
        out
    }

    pub fn from_persistent_json(json: &str) -> Origins { parse(json).unwrap_or_default() }
}

fn too_large() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "storage quota exceeded") }

pub(crate) fn quote(out: &mut String, s: &str, limit: usize) -> io::Result<()> {
    out.push('"');
    let hex = b"0123456789abcdef";
    for ch in s.chars() {
        match ch {
            '"' => out.push_str(r#"\""#), '\\' => out.push_str(r"\\"),
            '\x08' => out.push_str(r"\b"), '\x0c' => out.push_str(r"\f"),
            '\n' => out.push_str(r"\n"), '\r' => out.push_str(r"\r"), '\t' => out.push_str(r"\t"),
            '\0'..='\x1f' | '\x7f' => {
                let b = ch as usize;
                out.push_str(r"\u00");
                out.push(char::from(hex[b >> 4]));
                out.push(char::from(hex[b & 15]));
            }
            c => out.push(c),
        }
        if out.len() > limit { return Err(too_large()); }
    }
    out.push('"');
    Ok(())
}

// Both profile grammars reject unexpected containers at their opening token,
// so untrusted input never controls recursion depth.
pub(crate) struct Reader<'a>(pub(crate) &'a str);
impl Reader<'_> {
    pub(crate) fn token(&mut self, token: char) -> bool {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
        if let Some(rest) = self.0.strip_prefix(token) { self.0 = rest; true } else { false }
    }

    fn hex(&mut self) -> Option<u16> {
        let digits = self.0.as_bytes().get(..4)?;
        if !digits.iter().all(u8::is_ascii_hexdigit) { return None; }
        let n = u16::from_str_radix(&self.0[..4], 16).ok()?;
        self.0 = &self.0[4..];
        Some(n)
    }

    pub(crate) fn string(&mut self) -> Option<String> {
        if !self.token('"') { return None; }
        let mut out = String::new();
        loop {
            let i = self.0.bytes().position(|b| b == b'"' || b == b'\\' || b < 0x20)?;
            out.push_str(&self.0[..i]);
            let token = self.0.as_bytes()[i];
            self.0 = &self.0[i + 1..];
            match token {
                b'"' => return Some(out),
                b'\\' => {}
                _ => return None,
            }
            let ch = self.0.chars().next()?;
            self.0 = &self.0[ch.len_utf8()..];
            out.push(match ch {
                '"' | '\\' | '/' => ch, 'b' => '\x08', 'f' => '\x0c', 'n' => '\n', 'r' => '\r', 't' => '\t',
                'u' => {
                    let first = self.hex()?;
                    let scalar = if (0xd800..=0xdbff).contains(&first) {
                        self.0 = self.0.strip_prefix(r"\u")?;
                        let second = self.hex()?;
                        if !(0xdc00..=0xdfff).contains(&second) { return None; }
                        0x10000 + ((u32::from(first) - 0xd800) << 10) + u32::from(second) - 0xdc00
                    } else { u32::from(first) };
                    char::from_u32(scalar)?
                }
                _ => return None,
            });
        }
    }

    pub(crate) fn object(&mut self, mut member: impl FnMut(&mut Self, String) -> Option<()>) -> Option<()> {
        if !self.token('{') { return None; }
        if self.token('}') { return Some(()); }
        loop {
            let key = self.string()?;
            if !self.token(':') { return None; }
            member(self, key)?;
            if self.token('}') { return Some(()); }
            if !self.token(',') { return None; }
        }
    }

    fn origins(&mut self) -> Option<Origins> {
        let mut origins = Origins::new();
        self.object(|r, origin| {
            let mut entries = Entries::new();
            r.object(|r, key| entries.insert(key, r.string()?).is_none().then_some(()))?;
            origins.insert(origin, entries).is_none().then_some(())
        })?;
        origins.retain(|_, entries| !entries.is_empty());
        Some(origins)
    }
}

fn parse(json: &str) -> Option<Origins> {
    let mut reader = Reader(json);
    let mut version = false;
    let mut origins = None;
    reader.object(|r, key| {
        match key.as_str() {
            "version" if !version && r.token('1') => version = true,
            "origins" if origins.is_none() => origins = Some(r.origins()?),
            _ => return None,
        }
        Some(())
    })?;
    if version && reader.0.trim_matches([' ', '\n', '\r', '\t']).is_empty() { origins } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_path(test: &str) -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-storage-{test}-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir.join("local_storage.json")
    }

    #[test]
    fn origin_storage_persists_across_reload_with_unicode_and_escapes() {
        let path = test_path("escapes");
        let store = OriginStorage::load_or_create(path.clone());
        let key = "\"\\\n\0✨ AI-modus";
        let value = "\x08\x0c\r\t\x7f🚀";
        store.lock().unwrap().entry("https://a.test".into()).or_default().insert(key.into(), value.into());
        store.mark_dirty();
        store.flush_if_dirty().unwrap();
        store.profile.persist.as_ref().unwrap().writer.flush().unwrap();
        assert!(!store.is_dirty());
        let json = store.to_persistent_json();
        drop(store);
        assert!(json.contains(r"\u0000") && json.contains(r"\u007f"));
        assert_eq!(OriginStorage::load_or_create(path.clone()).lock().unwrap()["https://a.test"][key], value);
        assert_eq!(OriginStorage::from_persistent_json(&json.replace('🚀', r"\uD83D\uDE80"))["https://a.test"][key], value);
        assert!(!path.exists());
        let root = path.parent().unwrap();
        assert!(fs::read_dir(root).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("~write")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(root.join("lock")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn origin_storage_invalid_import_is_preserved_and_quota_rejection_is_local() {
        let path = test_path("corrupt");
        for bad in [r#"{"version":1,"origins":{"a":{"k":"v"}"#, r#"{"version":2,"origins":{"a":{"k":"v"}}}"#,
            r#"{"version":1,"origins":{"a":{"k":"\uD800"}}}"#, r#"{"version":1,"origins":{"a":{"k":2}}}"#] {
            fs::write(&path, bad).unwrap();
            assert!(OriginStorage::load_or_create(path.clone()).lock().unwrap().is_empty(), "{bad}");
        }
        let json = r#"{"version":1,"origins":{"old":{"k":"legacy"}}}"#;
        fs::write(&path, json).unwrap();
        let store = OriginStorage::load_or_create(path.clone());
        assert_eq!(store.lock().unwrap()["old"]["k"], "legacy");
        assert!(!path.exists());
        store.clear_origin("old").unwrap();
        store.lock().unwrap().entry("a".into()).or_default().insert("k".into(), "x".repeat(MAX_ORIGIN_PERSIST_BYTES));
        store.mark_dirty();
        store.flush_if_dirty().unwrap();
        assert!(store.profile.persist.as_ref().unwrap().writer.flush().is_err());
        assert!(!path.exists());
        store.lock().unwrap().entry("b".into()).or_default().insert("k".into(), "still writable".into());
        store.mark_dirty();
        drop(store);
        fs::write(&path, json).unwrap(); // crash between publication and legacy cleanup
        let reopened = OriginStorage::load_or_create(path.clone());
        let kept = reopened.lock().unwrap();
        assert!(!kept.contains_key("old"));
        assert_eq!(kept["b"]["k"], "still writable");
        assert!(!kept.contains_key("a"));
        drop(kept);
        drop(reopened);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn pending_writes_coalesce_while_disk_is_busy_and_drain_on_drop() {
        let (start, started) = sync_channel(1);
        let (release, resume) = sync_channel(1);
        let writes = Arc::new(AtomicU64::new(0));
        let count = writes.clone();
        let writer = DebouncedWriter::new("web-storage-test", move || {
            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                start.send(thread::current().id()).unwrap();
                resume.recv_timeout(Duration::from_millis(500)).unwrap();
            }
            Ok(())
        });
        writer.schedule().unwrap();
        assert_ne!(started.recv_timeout(Duration::from_millis(500)).unwrap(), thread::current().id());
        for _ in 0..1000 { writer.schedule().unwrap(); }
        release.send(()).unwrap();
        drop(writer);
        assert_eq!(writes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn origin_storage_shares_unflushed_revisions_and_restarts_above_40_mib() {
        let path = test_path("multi-origin");
        let store = OriginStorage::load_or_create(path.clone());
        let other = OriginStorage::load_or_create(path.clone());
        assert_eq!(other.access("new", StorageOp::Set("k".into(), "v".into()), 1), Err(StorageError::Quota));
        let mut written_entries = 0;
        let mut total_bytes = 0;
        let value = |n, k| format!("{n}-{k}-{}", "x".repeat(35 * 1024));
        for n in 0..600 {
            let origin = format!("https://site{n}.test");
            for k in ["first", "second"] {
                let v = value(n, k);
                total_bytes += v.len();
                assert_eq!(store.access(&origin, StorageOp::Set(k.into(), v.clone()), MAX_ORIGIN_PERSIST_BYTES),
                    Ok(StorageValue::Changed(true)), "quota error while writing {origin} {k}");
                assert_eq!(other.access(&origin, StorageOp::Get(k.into()), MAX_ORIGIN_PERSIST_BYTES), Ok(StorageValue::Text(Some(v))));
                written_entries += 1;
            }
        }
        store.profile.persist.as_ref().unwrap().writer.flush().unwrap();
        drop((store, other));
        let reopened = OriginStorage::load_or_create(path.clone());
        let mut verified_entries = 0;
        {
            let map = reopened.lock().unwrap();
            assert_eq!(map.len(), 600);
            for n in 0..600 {
                let entries = &map[&format!("https://site{n}.test")];
                assert_eq!(entries.len(), 2);
                for k in ["first", "second"] {
                    assert_eq!(entries[k], value(n, k));
                    verified_entries += 1;
                }
            }
        }
        assert!(verified_entries == written_entries && total_bytes >= 40 * 1024 * 1024);
        drop(reopened);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn origin_storage_delete_and_clear_do_not_replay_stale_keys() {
        let path = test_path("clear");
        // Simulate a crash after a first write, before the catalog commit.
        let (disk, _) = LocalDisk::open(&path).unwrap();
        disk.save("origin", None, &Entries::from([("unpublished".into(), "stale".into())])).unwrap();
        drop(disk);
        let store = OriginStorage::load_or_create(path.clone());
        for key in ["", "b", "c"] {
            store.access("origin", StorageOp::Set(key.into(), "v".into()), 100).unwrap();
        }
        store.profile.persist.as_ref().unwrap().writer.flush().unwrap();
        drop(store);
        let store = OriginStorage::load_or_create(path.clone());
        assert_eq!(store.lock().unwrap()["origin"].len(), 3);
        store.access("origin", StorageOp::Remove("b".into()), 100).unwrap();
        store.profile.persist.as_ref().unwrap().writer.flush().unwrap();
        store.access("origin", StorageOp::Clear, 100).unwrap();
        store.access("origin", StorageOp::Set("new".into(), "value".into()), 100).unwrap();
        drop(store);
        let reopened = OriginStorage::load_or_create(path.clone());
        assert_eq!(reopened.lock().unwrap()["origin"], Entries::from([("new".into(), "value".into())]));
        drop(reopened);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn origin_storage_in_memory_writes_nothing_to_disk() {
        let store = OriginStorage::in_memory();
        store.lock().unwrap().entry("a".into()).or_default().insert("k".into(), "v".into());
        store.mark_dirty();
        assert!(store.path().is_none() && !store.is_dirty());
        assert!(store.flush_if_dirty().is_ok());
    }
}
