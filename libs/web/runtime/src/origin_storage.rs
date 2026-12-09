#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard};

pub const MAX_PERSIST_ORIGINS: usize = 512;
pub const MAX_ORIGIN_PERSIST_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_TOTAL_PERSIST_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 34 * 1024 * 1024;
const EMPTY_JSON: &str = r#"{"version":1,"origins":{}}"#;

type Entries = BTreeMap<String, String>;
type Origins = HashMap<String, Entries>;

#[derive(Debug)]
struct PersistSink {
    path: PathBuf,
    io_lock: Mutex<()>,
    flushed_rev: AtomicU64,
}

/// Origin-scoped key/value storage shared across tabs in a profile.
#[derive(Debug)]
pub struct OriginStorage {
    data: Mutex<Origins>,
    revision: AtomicU64,
    persist: Option<PersistSink>,
}

impl Default for OriginStorage {
    fn default() -> Self { Self::in_memory() }
}

impl Drop for OriginStorage {
    fn drop(&mut self) { let _ = self.flush_if_dirty(); }
}

impl OriginStorage {
    pub fn new() -> Self { Self::in_memory() }

    pub fn in_memory() -> Self {
        Self { data: Mutex::default(), revision: AtomicU64::new(0), persist: None }
    }

    /// Missing, unreadable, oversized and corrupt profiles start empty.
    pub fn load_or_create(path: PathBuf) -> Self {
        let data = File::open(&path).ok().and_then(|file| {
            if file.metadata().ok()?.len() > MAX_FILE_BYTES as u64 { return None; }
            let mut json = String::new();
            file.take(MAX_FILE_BYTES as u64 + 1).read_to_string(&mut json).ok()?;
            parse(&json)
        }).unwrap_or_default();
        Self { data: Mutex::new(data), revision: AtomicU64::new(0),
            persist: Some(PersistSink { path, io_lock: Mutex::new(()), flushed_rev: AtomicU64::new(0) }) }
    }

    pub fn path(&self) -> Option<&Path> { self.persist.as_ref().map(|s| s.path.as_path()) }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, Origins>> { self.data.lock() }

    /// Call while holding the data lock after a mutation.
    pub fn mark_dirty(&self) {
        if self.persist.is_some() { self.revision.fetch_add(1, Ordering::Release); }
    }

    pub fn is_dirty(&self) -> bool {
        self.persist.as_ref().is_some_and(|s| s.flushed_rev.load(Ordering::Acquire) != self.revision.load(Ordering::Acquire))
    }

    /// A snapshot and its revision are taken under the same lock. Concurrent flushes may
    /// finish in either order; only a newer revision may replace the file.
    pub fn flush_if_dirty(&self) -> io::Result<()> {
        let Some(sink) = &self.persist else { return Ok(()) };
        let (revision, json) = {
            let origins = self.lock().unwrap_or_else(|e| e.into_inner());
            let revision = self.revision.load(Ordering::Acquire);
            if revision == sink.flushed_rev.load(Ordering::Acquire) { return Ok(()); }
            match serialize(&origins) {
                Ok(json) => (revision, json),
                Err(err) => {
                    // Advance flushed_rev so after_turn does not re-serialize on every frame;
                    // the existing on-disk file stays intact until the next mutating change.
                    sink.flushed_rev.store(revision, Ordering::Release);
                    eprintln!("makepad-web-runtime: skipping localStorage flush: {err}");
                    return Err(err);
                }
            }
        };
        let _io = sink.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if revision <= sink.flushed_rev.load(Ordering::Acquire) { return Ok(()); }
        if let Some(dir) = sink.path.parent().filter(|p| !p.as_os_str().is_empty()) { fs::create_dir_all(dir)?; }
        let mut tmp = sink.path.as_os_str().to_os_string();
        tmp.push(format!(".tmp.{}.{revision}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        let written = file.write_all(json.as_bytes()).and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = written.and_then(|()| fs::rename(&tmp, &sink.path)) {
            let _ = fs::remove_file(tmp);
            return Err(err);
        }
        sink.flushed_rev.store(revision, Ordering::Release);
        Ok(())
    }

    pub fn clear_origin(&self, origin: &str) -> io::Result<bool> {
        let changed = {
            let mut origins = self.lock().unwrap_or_else(|e| e.into_inner());
            let changed = origins.remove(origin).is_some_and(|entries| !entries.is_empty());
            if changed { self.mark_dirty(); }
            changed
        };
        self.flush_if_dirty()?;
        Ok(changed)
    }

    /// A bounded version-1 document. An unrepresentable in-memory profile yields an
    /// empty document here; flushing it instead returns an error and preserves the disk copy.
    pub fn to_persistent_json(&self) -> String {
        serialize(&self.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_else(|_| EMPTY_JSON.into())
    }

    pub fn from_persistent_json(json: &str) -> Origins { parse(json).unwrap_or_default() }
}

fn too_large() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "origin storage exceeds persistence limits") }

fn serialize(origins: &Origins) -> io::Result<String> {
    let mut sorted = BTreeMap::new();
    for (origin, entries) in origins.iter().filter(|(_, entries)| !entries.is_empty()) {
        if sorted.len() == MAX_PERSIST_ORIGINS { return Err(too_large()); }
        sorted.insert(origin, entries);
    }
    let mut total = 0usize;
    let mut out = String::from(r#"{"version":1,"origins":{"#);
    for (i, (origin, entries)) in sorted.into_iter().enumerate() {
        let bytes: usize = entries.iter().map(|(k, v)| k.len() + v.len()).sum();
        total = total.saturating_add(origin.len()).saturating_add(bytes);
        if bytes > MAX_ORIGIN_PERSIST_BYTES || total > MAX_TOTAL_PERSIST_BYTES { return Err(too_large()); }
        if i > 0 { out.push(','); }
        quote(&mut out, origin)?;
        out.push_str(":{");
        for (j, (key, value)) in entries.iter().enumerate() {
            if j > 0 { out.push(','); }
            quote(&mut out, key)?;
            out.push(':');
            quote(&mut out, value)?;
        }
        out.push('}');
    }
    out.push_str("}}");
    if out.len() > MAX_FILE_BYTES { return Err(too_large()); }
    Ok(out)
}

fn quote(out: &mut String, s: &str) -> io::Result<()> {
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
        if out.len() > MAX_FILE_BYTES { return Err(too_large()); }
    }
    out.push('"');
    Ok(())
}

// The version-1 grammar has exactly three object levels. Unexpected containers are
// rejected at their opening token, so untrusted input never controls recursion depth.
struct Reader<'a>(&'a str);
impl Reader<'_> {
    fn token(&mut self, token: char) -> bool {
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

    fn string(&mut self) -> Option<String> {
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

    fn object(&mut self, mut member: impl FnMut(&mut Self, String) -> Option<()>) -> Option<()> {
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
        let mut total = 0;
        self.object(|r, origin| {
            if origins.len() == MAX_PERSIST_ORIGINS || origins.contains_key(&origin) { return None; }
            let mut entries = Entries::new();
            let mut bytes = 0;
            total += origin.len();
            if total > MAX_TOTAL_PERSIST_BYTES { return None; }
            r.object(|r, key| {
                let value = r.string()?;
                let size = key.len() + value.len();
                bytes += size;
                total += size;
                if bytes > MAX_ORIGIN_PERSIST_BYTES || total > MAX_TOTAL_PERSIST_BYTES || entries.insert(key, value).is_some() { return None; }
                Some(())
            })?;
            origins.insert(origin, entries);
            Some(())
        })?;
        origins.retain(|_, entries| !entries.is_empty());
        Some(origins)
    }
}

fn parse(json: &str) -> Option<Origins> {
    if json.len() > MAX_FILE_BYTES { return None; }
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
        assert!(!store.is_dirty());
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains(r"\u0000") && json.contains(r"\u007f"));
        assert_eq!(OriginStorage::load_or_create(path.clone()).lock().unwrap()["https://a.test"][key], value);
        assert_eq!(OriginStorage::from_persistent_json(&json.replace('🚀', r"\uD83D\uDE80"))["https://a.test"][key], value);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "only the completed snapshot remains");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn origin_storage_corrupt_truncated_and_oversized_files_start_empty() {
        let path = test_path("corrupt");
        for bad in [r#"{"version":1,"origins":{"a":{"k":"v"}"#, r#"{"version":2,"origins":{"a":{"k":"v"}}}"#,
            r#"{"version":1,"origins":{"a":{"k":"\uD800"}}}"#, r#"{"version":1,"origins":{"a":{"k":2}}}"#] {
            fs::write(&path, bad).unwrap();
            assert!(OriginStorage::load_or_create(path.clone()).lock().unwrap().is_empty(), "{bad}");
        }
        File::create(&path).unwrap().set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        let store = OriginStorage::load_or_create(path.clone());
        assert!(store.lock().unwrap().is_empty());
        fs::write(&path, EMPTY_JSON).unwrap();
        store.lock().unwrap().entry("a".into()).or_default().insert("k".into(), "x".repeat(MAX_ORIGIN_PERSIST_BYTES));
        store.mark_dirty();
        assert!(store.flush_if_dirty().is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), EMPTY_JSON, "a rejected snapshot preserves the file");
        drop(store);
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
