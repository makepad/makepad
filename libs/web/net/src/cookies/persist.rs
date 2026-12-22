//! Incremental cookie persistence. The host can coalesce in-memory revisions, but
//! only a successful strict commit acknowledges them, including all removals.

use super::{has_ctl, valid_pair, Cookie, CookieJar, CookieLimits, SameSiteFlag};
use crate::{url::canonical_domain, PublicSuffixList, Url};
use makepad_civil_time::now_secs;
use crate::storage::{self, paged::{self, Direction, Durability, PagedDb, StoreError}};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::ops::Bound::Unbounded;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, OnceLock};

// Persistence: a versioned JSON file of the persistent (non-session) cookies.
//
// {"version":1,"cookies":[{"name":"SOCS","value":"...","domain":"google.com",
//   "host_only":false,"path":"/","expires":1812345678,"created_at":1796500000,
//   "last_access":1796500000,"secure":true,"http_only":false,"same_site":"Lax"}]}
//
// A cookie without a valid `SameSite` attribute adds `"same_site_unspecified":true` to its
// `"Lax"`: readers that know nothing of it keep the cookie as Lax, and a row without it is one
// whose `SameSite` was explicit.

// Keep writing v1 for ordinary jars. Old readers must reject a partitioned
// jar instead of silently turning its cookies into unpartitioned cookies.
const PERSIST_VERSION: i64 = 1;
const PARTITIONED_VERSION: i64 = 2;

fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// A strict JSON reader for the cookie file. Numbers are integers only; any
/// other number, a raw control byte or trailing data makes the file invalid.
struct JsonReader<'a> {
    rest: &'a str,
}

impl JsonReader<'_> {
    fn parse(text: &str) -> Option<Json> {
        let mut reader = JsonReader { rest: text };
        let value = reader.value(0)?;
        reader.ws();
        reader.rest.is_empty().then_some(value)
    }

    fn ws(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\n', '\r']);
    }

    fn eat(&mut self, text: &str) -> bool {
        let Some(rest) = self.rest.strip_prefix(text) else { return false };
        self.rest = rest;
        true
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        self.ws();
        match self.rest.as_bytes().first()? {
            b'{' | b'[' if depth >= 16 => None,
            b'{' => self.list("}", |reader| {
                let key = reader.string()?;
                reader.ws();
                if !reader.eat(":") {
                    return None;
                }
                Some((key, reader.value(depth + 1)?))
            }).map(Json::Obj),
            b'[' => self.list("]", |reader| reader.value(depth + 1)).map(Json::Arr),
            b'"' => self.string().map(Json::Str),
            b't' => self.eat("true").then_some(Json::Bool(true)),
            b'f' => self.eat("false").then_some(Json::Bool(false)),
            b'n' => self.eat("null").then_some(Json::Null),
            b'-' | b'0'..=b'9' => {
                let start = self.rest;
                self.eat("-");
                self.rest = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
                start[..start.len() - self.rest.len()].parse().ok().map(Json::Int)
            }
            _ => None,
        }
    }

    fn list<T>(&mut self, end: &str, item: impl Fn(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        self.rest = &self.rest[1..]; // opening bracket or brace
        self.ws();
        let mut items = Vec::new();
        if self.eat(end) {
            return Some(items);
        }
        loop {
            items.push(item(self)?);
            self.ws();
            if self.eat(end) {
                return Some(items);
            }
            if !self.eat(",") {
                return None;
            }
            self.ws();
        }
    }

    fn hex4(&mut self) -> Option<u16> {
        let (digits, rest) = self.rest.split_at_checked(4)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.rest = rest;
        u16::from_str_radix(digits, 16).ok()
    }

    fn string(&mut self) -> Option<String> {
        self.rest = self.rest.strip_prefix('"')?;
        let mut out = String::new();
        loop {
            // Stops are ASCII, so both slices are on character boundaries.
            let stop = self.rest.bytes().position(|b| b == b'"' || b == b'\\' || b < 0x20)?;
            let (plain, rest) = self.rest.split_at(stop);
            out.push_str(plain);
            if let Some(after) = rest.strip_prefix('"') {
                self.rest = after;
                return Some(out);
            }
            let mut escaped = rest.strip_prefix('\\')?.chars();
            let escape = escaped.next()?;
            self.rest = escaped.as_str();
            out.push(match escape {
                '"' | '\\' | '/' => escape,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let unit = self.hex4()?;
                    if (0xD800..=0xDBFF).contains(&unit) {
                        self.rest = self.rest.strip_prefix("\\u")?;
                        char::decode_utf16([unit, self.hex4()?]).next()?.ok()?
                    } else {
                        char::from_u32(u32::from(unit))?
                    }
                }
                _ => return None,
            });
        }
    }
}

fn field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

impl CookieJar {
    /// The persistent cookies alive at `now`, oldest first. Session cookies
    /// are never written.
    pub fn to_persistent_json(&self, now: i64) -> String {
        let mut cookies: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| c.expires.is_some_and(|t| t > now))
            .collect();
        cookies.sort_by_key(|c| (c.created_at, c.seq));
        let version = if cookies.iter().any(|c| c.partition_key.is_some()) {
            PARTITIONED_VERSION
        } else {
            PERSIST_VERSION
        };
        let mut out = format!("{{\"version\":{version},\"cookies\":[");
        for (i, c) in cookies.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            c.encode(&mut out, version);
        }
        out.push_str("]}");
        out
    }
    /// Loads a jar written by `to_persistent_json`. A corrupt, truncated or
    /// unknown-version file gives an empty jar; invalid cookies are skipped.
    pub fn from_persistent_json(json: &str, now: i64) -> Self {
        Self::from_persistent_json_with(json, now, PublicSuffixList::default(), CookieLimits::default())
    }
    pub fn from_persistent_json_with(
        json: &str,
        now: i64,
        suffixes: PublicSuffixList,
        limits: CookieLimits,
    ) -> Self {
        let mut jar = Self {
            suffixes,
            limits,
            ..Self::default()
        };
        let _ = jar.import_json(json, now);
        jar
    }

    // Validate the entire document before populating the jar. Migration needs the
    // cause of a bad file, while the public reader returns an empty jar.
    fn import_json(&mut self, json: &str, now: i64) -> paged::Result<()> {
        let Some(Json::Obj(root)) = JsonReader::parse(json) else {
            return Err(StoreError::Corrupt("cookies import"));
        };
        let version = match field(&root, "version") {
            Some(Json::Int(v)) if matches!(*v, PERSIST_VERSION | PARTITIONED_VERSION) => *v,
            _ => return Err(StoreError::Corrupt("cookie file format")),
        };
        let Some(Json::Arr(items)) = field(&root, "cookies") else {
            return Err(StoreError::Corrupt("cookie file format"));
        };
        for item in items {
            let Json::Obj(fields) = item else { continue };
            if let Some(cookie) = self.loaded_cookie(fields, now, version) {
                self.cookies.retain(|c| !c.same_key(&cookie));
                self.cookies.push(cookie);
            }
        }
        // Stable: file order breaks ties in creation time.
        self.cookies.sort_by_key(|c| c.created_at);
        for (seq, c) in self.cookies.iter_mut().enumerate() {
            c.seq = seq as u64;
        }
        self.next_seq = self.cookies.len() as u64;
        self.enforce_all();
        Ok(())
    }
    /// One cookie from the file, re-checked against the rules `store` enforces.
    fn loaded_cookie(&self, fields: &[(String, Json)], now: i64, version: i64) -> Option<Cookie> {
        let text = |k| match field(fields, k)? {
            Json::Str(v) => Some(v.as_str()),
            _ => None,
        };
        let flag = |k| match field(fields, k)? {
            Json::Bool(v) => Some(*v),
            _ => None,
        };
        let int = |k| match field(fields, k)? {
            Json::Int(v) => Some(*v),
            _ => None,
        };
        let (name, value, domain, path) = (text("name")?, text("value")?, text("domain")?, text("path")?);
        let (host_only, secure, http_only) = (flag("host_only")?, flag("secure")?, flag("http_only")?);
        let partition_key = match (version, field(fields, "partition_key")) {
            (PERSIST_VERSION, None) | (PARTITIONED_VERSION, Some(Json::Null)) => None,
            (PARTITIONED_VERSION, Some(Json::Str(key))) if secure => {
                let site = Url::parse(key).ok()?.origin();
                if self.partition_key(&site).as_ref() != Some(key) { return None; }
                Some(key.clone())
            }
            _ => return None,
        };
        let (expires, created_at) = (int("expires")?, int("created_at")?);
        let last_access = int("last_access").unwrap_or(created_at);
        let unspecified = match field(fields, "same_site_unspecified") {
            None => false,
            Some(Json::Bool(unspecified)) => *unspecified,
            Some(_) => return None,
        };
        let same_site = match (text("same_site")?, unspecified) {
            ("Lax", true) => SameSiteFlag::Unspecified,
            (_, true) => return None,
            ("Strict", _) => SameSiteFlag::Strict,
            ("Lax", _) => SameSiteFlag::Lax,
            ("None", _) => SameSiteFlag::None,
            _ => return None,
        };
        if !valid_pair(name, value, self.limits.max_cookie_bytes)
            || expires <= now
            || !path.starts_with('/')
            || !path.is_ascii() || has_ctl(path)
            || canonical_domain(domain).ok().as_deref() != Some(domain)
            || (!host_only
                && (domain.starts_with('[')
                    || domain.parse::<std::net::Ipv4Addr>().is_ok()
                    || self.suffixes.registrable(domain).is_none()))
            || (same_site == SameSiteFlag::None && !secure)
        {
            return None;
        }
        let cookie = Cookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            host_only,
            path: path.into(),
            expires: Some(expires.min(now.saturating_add(self.limits.max_lifetime_secs))),
            created_at,
            last_access,
            seq: 0,
            modified: 0,
            secure,
            http_only,
            same_site,
            partition_key,
        };
        cookie.prefix_rejection(host_only && path == "/").is_none().then_some(cookie)
    }
}

impl Cookie {
    fn encode(&self, out: &mut String, version: i64) {
        out.push_str("{\"name\":");
        json_string(out, &self.name);
        out.push_str(",\"value\":");
        json_string(out, &self.value);
        out.push_str(",\"domain\":");
        json_string(out, &self.domain);
        if version == PARTITIONED_VERSION {
            out.push_str(",\"partition_key\":");
            match &self.partition_key {
                Some(key) => json_string(out, key),
                None => out.push_str("null"),
            }
        }
        let _ = write!(out,
            ",\"host_only\":{},\"path\":",
            self.host_only
        );
        json_string(out, &self.path);
        let _ = write!(out,
            ",\"expires\":{},\"created_at\":{},\"last_access\":{},\"secure\":{},\"http_only\":{},\"same_site\":\"{}\"",
            self.expires.unwrap_or(0),
            self.created_at,
            self.last_access,
            self.secure,
            self.http_only,
            match self.same_site {
                SameSiteFlag::Strict => "Strict",
                SameSiteFlag::Lax | SameSiteFlag::Unspecified => "Lax",
                SameSiteFlag::None => "None",
            }
        );
        if self.same_site == SameSiteFlag::Unspecified {
            out.push_str(",\"same_site_unspecified\":true");
        }
        out.push('}');
    }

    fn put(&self, tx: &mut paged::WriteTx<'_>) -> paged::Result<()> {
        let mut value = String::new();
        self.encode(&mut value, PARTITIONED_VERSION);
        tx.put(&self.seq.to_be_bytes(), value.as_bytes())
    }
}

struct CookieDisk {
    db: PagedDb,
    saved: BTreeSet<u64>,
    revision: u64,
    next_expiry: i64,
}

impl CookieDisk {
    fn open(owner: &Arc<paged::Profile>, legacy: Option<&Path>, now: i64) -> paged::Result<(Self, CookieJar)> {
        let db = storage::database(owner, b"security", b"cookies")?;
        if db.snapshot()?.app_header().app_version == 0 {
            let mut tx = db.write()?;
            let mut mode = Durability::Relaxed;
            let exists = legacy.map(Path::try_exists).transpose()?.unwrap_or(false);
            if let Some(path) = legacy.filter(|_| exists) {
                let json = std::fs::read_to_string(path)?;
                let mut jar = CookieJar::default();
                jar.import_json(&json, now)?;
                for cookie in &jar.cookies { cookie.put(&mut tx)?; }
                mode = Durability::Strict;
            }
            tx.set_app_header(paged::AppMetaHeader { app_version: 1, ..Default::default() })?;
            tx.commit(mode)?;
        }
        if let Some(path) = legacy.filter(|p| p.file_name().is_some_and(|n| n == "cookies.json")) {
            if path.try_exists()? { std::fs::remove_file(path)?; }
        }
        let mut jar = CookieJar::default();
        let snapshot = db.snapshot()?;
        let mut cursor = snapshot.scan(Unbounded, Unbounded, Direction::Next)?;
        let mut saved = BTreeSet::new();
        while let Some((key, bytes)) = cursor.next_row(&snapshot)? {
            let seq = u64::from_be_bytes(key.try_into().map_err(|_| StoreError::Corrupt("cookie key"))?);
            saved.insert(seq);
            let Some(Json::Obj(fields)) = std::str::from_utf8(&bytes).ok().and_then(JsonReader::parse) else { continue };
            if let Some(mut c) = jar.loaded_cookie(&fields, now, PARTITIONED_VERSION) {
                c.seq = seq;
                jar.next_seq = seq.checked_add(1).ok_or(StoreError::Overflow)?;
                jar.cookies.push(c);
            }
        }
        drop(snapshot);
        jar.enforce_all();
        let mut disk = Self { db, saved, revision: 0, next_expiry: 0 };
        // Expired or invalid authority is durably retired, even if the clock rolls back.
        disk.apply(Batch::new(&jar, 0, now))?;
        Ok((disk, jar))
    }

    fn apply(&mut self, snapshot: Batch) -> paged::Result<()> {
        let mut removed = self.saved.difference(&snapshot.live).peekable();
        if removed.peek().is_some() || !snapshot.changed.is_empty() {
            let mut tx = self.db.write()?;
            for seq in removed { tx.delete(&seq.to_be_bytes())?; }
            for cookie in snapshot.changed { cookie.put(&mut tx)?; }
            tx.commit(Durability::Strict)?;
            storage::maintain(&self.db);
        }
        self.revision = snapshot.revision;
        self.saved = snapshot.live;
        self.next_expiry = snapshot.next_expiry;
        Ok(())
    }
}

/// At most one in-flight version and one current jar. Only modified cookie
/// payloads are copied. The set difference also catches quota evictions and
/// a persistent cookie replaced with a session cookie.
struct Batch {
    revision: u64,
    live: BTreeSet<u64>,
    changed: Vec<Cookie>,
    next_expiry: i64,
}

impl Batch {
    fn new(jar: &CookieJar, saved: u64, now: i64) -> Self {
        let mut batch = Self { revision: jar.persistent_rev, live: BTreeSet::new(), changed: Vec::new(), next_expiry: i64::MAX };
        for cookie in &jar.cookies {
            let Some(expiry) = cookie.expires.filter(|t| *t > now) else { continue };
            batch.live.insert(cookie.seq);
            batch.next_expiry = batch.next_expiry.min(expiry);
            if cookie.modified > saved { batch.changed.push(cookie.clone()); }
        }
        batch
    }
}

struct PersistSink {
    path: PathBuf,
    disk: Mutex<Option<Result<CookieDisk, String>>>,
    failed: AtomicBool,
    durable: AtomicU64,
}

pub struct SharedCookieJar {
    store: Arc<Store>,
    writer: OnceLock<Option<SyncSender<()>>>,
}

impl std::fmt::Debug for SharedCookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCookieJar").field("persistent", &self.path().is_some()).finish_non_exhaustive()
    }
}

struct Store {
    jar: Mutex<CookieJar>,
    // UI revocations racing a network operation take effect before the next
    // reader or writer can observe the jar.
    clears: SyncSender<String>,
    pending: Mutex<std::sync::mpsc::Receiver<String>>,
    persist: Option<PersistSink>,
}

impl Default for SharedCookieJar {
    fn default() -> Self { Self::in_memory() }
}

impl SharedCookieJar {
    pub fn in_memory() -> Self { Self::new(CookieJar::default()) }

    pub fn new(jar: CookieJar) -> Self { Self::with_store(jar, None) }

    fn with_store(jar: CookieJar, persist: Option<PersistSink>) -> Self {
        let (clears, pending) = sync_channel(jar.limits.max_total.max(1));
        Self { store: Arc::new(Store { jar: Mutex::new(jar), clears, pending: Mutex::new(pending), persist }), writer: OnceLock::new() }
    }

    pub fn load_or_create(path: PathBuf) -> Self {
        // A standalone export path outside a browser profile has its own namespace.
        let root = if path.file_name().is_some_and(|n| n == "cookies.json") {
            path.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else { path.with_extension("store") };
        let opened = storage::profile(&root).and_then(|owner| CookieDisk::open(&owner, Some(&path), now_secs()));
        let (disk, jar) = match opened {
            Ok((disk, jar)) => (Ok(disk), jar),
            Err(e) => {
                eprintln!("[web-net] cookie store unavailable: {e}");
                (Err(e.to_string()), CookieJar::default())
            }
        };
        let failed = AtomicBool::new(disk.is_err());
        Self::with_store(jar, Some(PersistSink { path, disk: Mutex::new(Some(disk)), failed, durable: AtomicU64::new(0) }))
    }

    pub fn path(&self) -> Option<&Path> { self.store.persist.as_ref().map(|p| p.path.as_path()) }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, CookieJar>> { self.store.lock() }

    /// The UI can skip a contended count without waiting for a network worker.
    pub fn try_count_for_host(&self, host: &str) -> Option<usize> {
        let mut jar = self.store.jar.try_lock().ok()?;
        self.store.drain_clears(&mut jar);
        Some(jar.count_for_host(host))
    }

    /// Queue a revocation if a network operation is inside the jar. The return
    /// value reports immediate removals only. The profile worker owns the
    /// subsequent durable acknowledgement.
    pub fn clear_for_host_soon(&self, host: &str) -> io::Result<usize> {
        let result = if let Ok(mut jar) = self.store.jar.try_lock() {
            self.store.drain_clears(&mut jar);
            jar.clear_for_host(host)
        } else {
            self.store.clears.try_send(host.to_owned()).map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
            0
        };
        self.flush_soon();
        Ok(result)
    }

    pub fn durable_revision(&self) -> u64 {
        self.store.persist.as_ref().map_or(0, |sink| sink.durable.load(Ordering::Acquire))
    }

    /// A failed revision remains dirty. No caller may treat it as durable.
    pub fn persistence_failed(&self) -> bool {
        self.store.persist.as_ref().is_some_and(|sink| sink.failed.load(Ordering::Acquire))
    }

    /// A wake is never an acknowledgement. The worker takes the newest version
    /// after acquiring the write gate so an older job cannot undo a deletion.
    pub fn flush_soon(&self) {
        if self.store.persist.is_none() { return; }
        let writer = self.writer.get_or_init(|| {
            let (wake, changed) = sync_channel(1);
            let store = self.store.clone();
            let write = move || while changed.recv().is_ok() { store.flush_or_log() };
            std::thread::Builder::new().name("cookie-store".into()).spawn(write).ok().map(|_| wake)
        });
        if let Some(wake) = writer {
            if !matches!(wake.try_send(()), Err(std::sync::mpsc::TrySendError::Disconnected(_))) { return; }
        }
        if let Some(sink) = &self.store.persist { sink.failed.store(true, Ordering::Release); }
        eprintln!("[web-net] cookie worker unavailable, changes await profile flush");
    }

    /// Worker-only durable barrier for every edit preceding this call,
    /// including expiry, sign-out, deletion and bulk clear.
    pub fn flush_if_dirty(&self) -> io::Result<()> { self.store.flush_if_dirty() }
}

impl Drop for SharedCookieJar {
    fn drop(&mut self) {
        self.writer.take();
        self.store.flush_or_log();
        if let Some(sink) = &self.store.persist {
            // A queued wake can outlive the sender. Release the database now
            // so the next profile opener cannot race a retiring worker.
            sink.disk.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
}

impl Store {
    fn lock(&self) -> LockResult<MutexGuard<'_, CookieJar>> {
        let mut jar = self.jar.lock()?;
        self.drain_clears(&mut jar);
        Ok(jar)
    }

    fn drain_clears(&self, jar: &mut CookieJar) {
        // Only the owner of the jar guard ever consumes from this receiver.
        if let Ok(pending) = self.pending.try_lock() {
            for host in pending.try_iter() { jar.clear_for_host(&host); }
        }
    }

    fn flush_or_log(&self) {
        if let Err(err) = self.flush_if_dirty() {
            eprintln!("[web-net] cookie store write failed: {err}");
        }
    }

    fn flush_if_dirty(&self) -> io::Result<()> {
        let Some(sink) = &self.persist else { return Ok(()) };
        let mut disk = sink.disk.lock().unwrap_or_else(|e| e.into_inner());
        let Some(disk) = disk.as_mut() else { return Ok(()) };
        let disk = disk.as_mut().map_err(|e| io::Error::other(e.clone()))?;
        let now = now_secs();
        let snapshot = {
            let mut jar = self.lock().unwrap_or_else(|e| e.into_inner());
            if jar.persistent_rev == disk.revision && now < disk.next_expiry { return Ok(()); }
            if now >= disk.next_expiry { jar.discard(|c, _| c.expires.is_some_and(|t| t <= now)); }
            Batch::new(&jar, disk.revision, now)
        };
        let result = disk.apply(snapshot).map_err(io::Error::other);
        if result.is_ok() { sink.durable.store(disk.revision, Ordering::Release); }
        sink.failed.store(result.is_err(), Ordering::Release);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paged::{FaultInjectingFs, FsCaps, Profile};

    #[test]
    fn legacy_reader_validates_escapes_nesting_and_integer_syntax() {
        let doc = r#" [ "\ud834\udd1e", {"n": -42}, false, null ] "#;
        let Some(Json::Arr(items)) = JsonReader::parse(doc) else { panic!("valid cookie JSON") };
        assert!(matches!(&items[0], Json::Str(s) if s == "\u{1d11e}"));
        let nested = |n| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        assert!(JsonReader::parse(&nested(16)).is_some());
        assert!(JsonReader::parse(&nested(17)).is_none());
        for invalid in [
            "[0,]", "[1e3]", "[2.5]", "true false", "{\"n\":4,}", "\"raw\tcontrol\"",
            r#""\ud834""#, r#""\udd1e""#, r#""\ud834\u0061""#, r#""\u+123""#,
        ] {
            assert!(JsonReader::parse(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn a_busy_jar_queues_ui_revocation_ahead_of_the_next_reader() {
        let jar = SharedCookieJar::in_memory();
        let mut busy = jar.lock().unwrap();
        assert!(busy.set_cookie(&Url::parse("https://site.test/").unwrap(), "k=v; Secure"));
        assert_eq!(jar.try_count_for_host("site.test"), None);
        jar.clear_for_host_soon("site.test").unwrap();
        drop(busy);
        assert!(jar.lock().unwrap().is_empty());
    }

    #[test]
    fn deleted_cookies_do_not_resurrect_after_power_loss() -> paged::Result<()> {
        let url = Url::parse("https://accounts.test/").unwrap();
        for operation in ["delete", "expire", "clear", "session", "sign-out"] {
            let fs = Arc::new(FaultInjectingFs::new());
            let owner = Profile::open(fs.clone())?;
            let (mut disk, mut jar) = CookieDisk::open(&owner, None, 100)?;
            assert!(jar.set_cookie_at(&url, "token=old; Max-Age=20; Secure", 100));
            disk.apply(Batch::new(&jar, 0, 100))?;
            let restored = || -> paged::Result<CookieJar> {
                let recovered = Profile::open(Arc::new(fs.power_cut()))?;
                Ok(CookieDisk::open(&recovered, None, 101)?.1)
            };
            assert_eq!(restored()?.cookie_header_at(&url, 101), "token=old");
            match operation {
                "delete" => assert!(jar.delete_cookie("accounts.test", true, "/", "token")),
                "expire" => {}
                "clear" => jar.clear(),
                "session" => assert!(jar.set_cookie_at(&url, "token=session", 101)),
                _ => assert!(jar.set_cookie_at(&url, "token=; Max-Age=0", 101)),
            }
            disk.apply(Batch::new(&jar, disk.revision, if operation == "expire" { 121 } else { 101 }))?;
            assert!(restored()?.is_empty(), "{operation} must survive a power cut and clock rollback");
        }
        Ok(())
    }

    #[test]
    fn unspecified_samesite_keeps_its_unsafe_window_across_a_reopen() -> paged::Result<()> {
        use crate::cookies::SiteContext::{LaxNavigation, UnsafeNavigation};
        let url = Url::parse("https://rp.test/callback").unwrap();
        let fs = Arc::new(FaultInjectingFs::new());
        let owner = Profile::open(fs.clone())?;
        let (mut disk, mut jar) = CookieDisk::open(&owner, None, 1000)?;
        assert!(jar.set_cookie_at(&url, "unset=1; Secure; Max-Age=3600", 1000));
        assert!(jar.set_cookie_at(&url, "lax=1; Secure; SameSite=Lax; Max-Age=3600", 1000));
        disk.apply(Batch::new(&jar, 0, 1000))?;
        let mut restored = CookieDisk::open(&Profile::open(Arc::new(fs.power_cut()))?, None, 1001)?.1;
        let send = |jar: &mut CookieJar, context, now| jar.select_mut(&url, &url.origin(), context, now, None);
        assert_eq!(send(&mut restored, UnsafeNavigation, 1120), "unset=1", "created at 1000, not at the reopen");
        assert_eq!(send(&mut restored, UnsafeNavigation, 1121), "");
        assert_eq!(send(&mut restored, LaxNavigation, 1121), "unset=1; lax=1");
        let json = restored.to_persistent_json(1001);
        assert!(json.contains(r#""same_site":"Lax","same_site_unspecified":true"#), "{json}");
        assert_eq!(CookieJar::from_persistent_json(&json, 1001).to_persistent_json(1001), json);
        // A row from before the flag: its `Lax` stays explicit, and older readers ignore the flag.
        let mut legacy = CookieJar::from_persistent_json(&json.replace(r#","same_site_unspecified":true"#, ""), 1001);
        assert_eq!(send(&mut legacy, UnsafeNavigation, 1001), "");
        for bad in [r#""same_site_unspecified":1"#, r#""same_site_unspecified":"yes""#] {
            let bad = json.replace(r#""same_site_unspecified":true"#, bad);
            assert_eq!(CookieJar::from_persistent_json(&bad, 1001).len(), 1, "{bad}");
        }
        let strict = json.replace(r#""same_site":"Lax","same_site_unspecified""#, r#""same_site":"Strict","same_site_unspecified""#);
        assert_eq!(CookieJar::from_persistent_json(&strict, 1001).len(), 1);
        Ok(())
    }

    #[test]
    fn cookie_barrier_cannot_acknowledge_unverified_storage() -> paged::Result<()> {
        let fs = Arc::new(FaultInjectingFs::with_caps(FsCaps::windows(), 111));
        let owner = Profile::open(fs)?;
        let (mut disk, mut jar) = CookieDisk::open(&owner, None, 100)?;
        assert!(jar.set_cookie_at(&Url::parse("https://a.test/").unwrap(), "k=v; Max-Age=10", 100));
        assert!(matches!(disk.apply(Batch::new(&jar, 0, 100)), Err(StoreError::StrictUnavailable)));
        assert_eq!(disk.revision, 0);
        Ok(())
    }
}
