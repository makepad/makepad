#![forbid(unsafe_code)]
//! CacheStorage (Service Workers §5.4-5.5) is shared by the tabs and workers of one profile.
//! Each persistent origin has one paged index. Keys encode cache creation order and response
//! sequence numbers. Body IDs reference immutable sidecars so keys, Vary and delete operations
//! touch only metadata. A batch publishes its index rows, references and sequence together.
//!
//! A successful persistent mutation callback acknowledges a Strict commit. A power cut can
//! leave an unacknowledged operation either present or absent. A backend without verified
//! directory ordering returns StrictUnavailable through CacheError::Io. In-memory profiles
//! promise only visibility to subsequent requests on the same hub.

use makepad_compact_str::CompactStr;
use makepad_web_net::Headers;
use makepad_web_net::storage::{database, maintain, paged, profile, read_legacy_kv};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound::{Included, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// Hosts can lower the per-origin resource policy via CacheStorageHub::with_quota.
/// The default leaves admission to the underlying storage provider.
pub const CACHE_STORAGE_ORIGIN_QUOTA: usize = usize::MAX;

/// What `match`/`keys`/`delete` compare: a request's URL, method and headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheRequest {
    pub url: String,
    pub method: String,
    pub headers: Headers,
}

/// A stored response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheResponse {
    pub status: u16,
    pub status_text: String,
    /// `basic`, `cors`, `default` or `opaque`.
    pub kind: String,
    pub url: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheQueryOptions {
    pub ignore_search: bool,
    pub ignore_method: bool,
    pub ignore_vary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheError {
    /// An opaque origin has no caches.
    Security,
    QuotaExceeded,
    /// `put` or `add` refused the request or response.
    Type(String),
    NotFound,
    Io(String),
}

pub(crate) enum CacheOp {
    Names,
    Open(String),
    Has(String),
    DeleteCache(String),
    /// The first (or every, `all`) response matching `req` in `cache`, or in every cache in
    /// creation order when `cache` is `None`; every response of the cache when `req` is `None`.
    Match { cache: Option<String>, req: Option<CacheRequest>, opts: CacheQueryOptions, all: bool },
    Keys { cache: String, req: Option<CacheRequest>, opts: CacheQueryOptions },
    /// Adds the pairs as one batch, replacing what matches each request (`addAll`, `put`).
    Put { cache: String, entries: Vec<(CacheRequest, CacheResponse)> },
    Delete { cache: String, req: CacheRequest, opts: CacheQueryOptions },
}

#[derive(Debug)]
pub(crate) enum CacheReply {
    Names(Vec<String>),
    Bool(bool),
    Unit,
    Responses(Vec<CacheResponse>),
    Requests(Vec<CacheRequest>),
}

pub(crate) type CacheCallback = Box<dyn FnOnce(Result<CacheReply, CacheError>) + Send>;
type CacheStores = HashMap<String, Store>;

enum Message {
    Request(Job),
    Fork(Sender<Result<CacheStores, CacheError>>),
}

struct Job {
    origin: String,
    op: CacheOp,
    quota: usize,
    charge: usize,
    done: CacheCallback,
}

impl CacheOp {
    // Account for queued allocations without inspecting body bytes.
    fn charge(&self, origin: &str) -> usize {
        fn headers(fields: &[(CompactStr, CompactStr)]) -> usize {
            std::mem::size_of_val(fields) + crate::headers_js::heap_bytes(fields)
        }
        fn request(q: &CacheRequest) -> usize {
            q.url.capacity() + q.method.capacity() + headers(&q.headers)
        }
        let payload = match self {
            Self::Names => 0,
            Self::Open(name) | Self::Has(name) | Self::DeleteCache(name) => name.capacity(),
            Self::Match { cache, req, .. } => cache.as_ref().map_or(0, String::capacity) + req.as_ref().map_or(0, request),
            Self::Keys { cache, req, .. } => cache.capacity() + req.as_ref().map_or(0, request),
            Self::Delete { cache, req, .. } => cache.capacity() + request(req),
            Self::Put { cache, entries } => cache.capacity() + std::mem::size_of_val(entries.as_slice())
                + entries.iter().map(|(q, r)| request(q) + r.url.capacity() + r.status_text.capacity()
                    + r.kind.capacity() + headers(&r.headers) + r.body.capacity()).sum::<usize>(),
        };
        std::mem::size_of::<Job>() + origin.len() + payload
    }
}

/// The hub's worker owns all its origin handles. It serializes read-modify-write
/// without holding a lock across I/O or calling back while borrowing a database.
pub struct CacheStorageHub {
    dir: Option<PathBuf>,
    remote: Option<(String, crate::storage_broker::Exchange)>,
    quota: usize,
    pending: Arc<AtomicUsize>,
    pending_budget: usize,
    tx: OnceLock<Option<Sender<Message>>>,
    seed: std::sync::Mutex<Option<CacheStores>>,
}

impl Default for CacheStorageHub {
    fn default() -> Self { Self::memory() }
}

impl CacheStorageHub {
    pub fn memory() -> Self { Self::with_dir(None) }
    pub fn profile(profile_dir: PathBuf) -> Self { Self::with_dir(Some(profile_dir)) }

    fn with_dir(dir: Option<PathBuf>) -> Self {
        Self { dir, remote: None, quota: CACHE_STORAGE_ORIGIN_QUOTA, tx: OnceLock::new(), seed: std::sync::Mutex::new(Some(CacheStores::new())),
            pending: Arc::default(), pending_budget: paged::Config::default().tx_dirty_budget }
    }

    pub(crate) fn remote(origin: String, exchange: crate::storage_broker::Exchange) -> Self {
        Self { remote: Some((origin, exchange)), ..Self::memory() }
    }

    /// The broker thread queues the request behind mutations from every
    /// renderer. Only the host supplies the partition and the byte quota.
    pub(crate) fn exchange(&self, key: String, bytes: &[u8]) -> Result<Vec<u8>, crate::SiteError> {
        let op = CacheOp::decode(bytes)?;
        let (tx, rx) = channel();
        self.submit(key, op, Box::new(move |answer| { let _ = tx.send(answer); }));
        CacheReply::encode(&rx.recv().map_err(|_| crate::SiteError::Disconnected)?)
    }

    pub fn with_quota(mut self, bytes: usize) -> Self {
        self.quota = bytes;
        self
    }

    /// Limit bytes waiting behind the running operation. Admit one oversize
    /// job to an empty queue so this never caps an individual response size.
    pub fn with_pending_budget(mut self, bytes: usize) -> Self {
        self.pending_budget = bytes;
        self
    }

    /// Called by the host control worker. Queue the barrier behind accepted
    /// mutations without holding any database or profile locks.
    pub(crate) fn fork(&self) -> Result<Self, CacheError> {
        let child = Self::memory().with_quota(self.quota).with_pending_budget(self.pending_budget);
        let seed = self.seed.lock().unwrap();
        let data = if let Some(stores) = seed.as_ref() {
            fork_stores(stores)?
        } else {
            // If another caller just took the seed to start the worker,
            // wait for its sender rather than seeing an empty cache.
            drop(seed);
            let tx = self.tx.wait().as_ref().ok_or_else(|| CacheError::Io("cache worker unavailable".into()))?;
            let (reply, result) = channel();
            tx.send(Message::Fork(reply)).map_err(|_| CacheError::Io("cache disconnected".into()))?;
            result.recv().map_err(|_| CacheError::Io("cache snapshot unavailable".into()))??
        };
        *child.seed.lock().unwrap() = Some(data);
        Ok(child)
    }

    pub(crate) fn submit(&self, origin: String, op: CacheOp, done: CacheCallback) {
        let charge = op.charge(&origin);
        if self.pending.try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(charge).filter(|sum| used == 0 || *sum <= self.pending_budget)
        }).is_err() {
            done(Err(CacheError::QuotaExceeded));
            return;
        }
        let tx = self.tx.get_or_init(|| {
            let (sender, rx) = channel::<Message>();
            let mut origins = self.seed.lock().unwrap().take().unwrap();
            let dir = self.dir.clone();
            let remote = self.remote.clone();
            let pending = self.pending.clone();
            std::thread::Builder::new().name("web-cache-storage".into()).spawn(move || {
                while let Ok(message) = rx.recv() {
                    let Job { origin, op, quota, charge, done } = match message {
                        Message::Fork(reply) => { let _ = reply.send(fork_stores(&origins)); continue; }
                        Message::Request(job) => job,
                    };
                    pending.fetch_sub(charge, Ordering::Release);
                    let result = if origin.is_empty() || origin == "null" {
                        Err(CacheError::Security)
                    } else if let Some((owner, exchange)) = &remote {
                        if *owner != origin {
                            Err(CacheError::Security)
                        } else {
                            op.encode().map_err(|_| CacheError::QuotaExceeded)
                                .and_then(|bytes| exchange(&bytes).map_err(|_| CacheError::Security))
                                .and_then(|bytes| CacheReply::decode(&bytes)
                                    .unwrap_or_else(|_| Err(CacheError::Io("invalid cache reply".into()))))
                        }
                    } else {
                        let store = match origins.entry(origin) {
                            std::collections::hash_map::Entry::Occupied(e) => Ok(e.into_mut()),
                            std::collections::hash_map::Entry::Vacant(e) => {
                                Store::open(dir.as_deref(), e.key()).map(|store| e.insert(store))
                            }
                        };
                        store.and_then(|s| s.exec(op, quota))
                    };
                    done(result);
                }
            }).ok().map(|_| sender)
        });
        let job = Job { origin, op, done, quota: self.quota, charge };
        let job = match tx {
            Some(tx) => match tx.send(Message::Request(job)) {
                Ok(()) => return,
                Err(e) => match e.0 { Message::Request(job) => job, Message::Fork(_) => unreachable!() },
            },
            None => job,
        };
        self.pending.fetch_sub(charge, Ordering::Release);
        (job.done)(Err(CacheError::Io("CacheStorage worker unavailable".into())));
    }
}

fn fork_stores(stores: &CacheStores) -> Result<CacheStores, CacheError> {
    stores.iter().map(|(origin, store)| {
        let map = match store {
            Store::Memory(map) => map.clone(),
            Store::Disk(_) => {
                let mut map = BTreeMap::new();
                for (key, mut bytes) in store.rows("")? {
                    if key.starts_with("e/") {
                        let entry = load_entry(&bytes, true)?;
                        let body = store.body(entry.blob.unwrap())?;
                        bytes = encode(&entry, &body);
                    }
                    map.insert(key, Arc::new(bytes));
                }
                map
            }
        };
        Ok((origin.clone(), Store::Memory(map)))
    }).collect()
}

enum Store {
    Memory(BTreeMap<String, Arc<Vec<u8>>>),
    Disk(paged::PagedDb),
}

enum Change {
    Set(String, Vec<u8>),
    Put(String, Entry),
    Delete(String),
}

struct Entry {
    seq: u64,
    req: CacheRequest,
    resp: CacheResponse,
    blob: Option<paged::BlobId>,
}

impl From<paged::StoreError> for CacheError {
    fn from(e: paged::StoreError) -> Self {
        if let paged::StoreError::Io(err) = &e {
            use std::io::ErrorKind;
            if matches!(err.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge) {
                return Self::QuotaExceeded;
            }
        }
        Self::Io(e.to_string())
    }
}

fn hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() { out.push_str(&format!("{b:02x}")); }
    out
}

fn unhex(s: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

fn without_fragment(url: &str) -> &str { url.split('#').next().unwrap_or(url) }
fn without_query(url: &str) -> &str { let u = without_fragment(url); u.split('?').next().unwrap_or(u) }

/// The field names of a response's `Vary` headers, lowercased.
pub(crate) fn vary_fields(headers: &[(CompactStr, CompactStr)]) -> Vec<String> {
    headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("vary"))
        .flat_map(|(_, v)| v.split(','))
        .map(|f| f.trim().to_ascii_lowercase())
        .filter(|f| !f.is_empty())
        .collect()
}

fn header<'a>(headers: &'a [(CompactStr, CompactStr)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Service Workers §5.4.2 "request matches cached item".
fn matches(q: &CacheRequest, req: &CacheRequest, resp: &CacheResponse, opts: CacheQueryOptions) -> bool {
    let (a, b) = if opts.ignore_search { (without_query(&q.url), without_query(&req.url)) }
        else { (without_fragment(&q.url), without_fragment(&req.url)) };
    if a != b { return false; }
    if opts.ignore_vary { return true; }
    vary_fields(&resp.headers).iter().all(|f| f != "*" && header(&q.headers, f) == header(&req.headers, f))
}

// ----- the entry encoding: length-prefixed fields -----

struct Enc(Vec<u8>);
impl Enc {
    fn u64(&mut self, v: u64) { self.0.extend_from_slice(&v.to_le_bytes()); }
    fn bytes(&mut self, b: &[u8]) { self.u64(b.len() as u64); self.0.extend_from_slice(b); }
    fn str(&mut self, s: &str) { self.bytes(s.as_bytes()); }
    fn pairs(&mut self, p: &[(CompactStr, CompactStr)]) {
        self.u64(p.len() as u64);
        for (k, v) in p { self.str(k); self.str(v); }
    }
}

struct Dec<'a>(&'a [u8]);
impl<'a> Dec<'a> {
    fn u64(&mut self) -> Option<u64> {
        let (head, rest) = self.0.split_at_checked(8)?;
        self.0 = rest;
        Some(u64::from_le_bytes(head.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = usize::try_from(self.u64()?).ok()?;
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
    fn str(&mut self) -> Option<&'a str> { std::str::from_utf8(self.bytes()?).ok() }
    fn string(&mut self) -> Option<String> { self.str().map(str::to_owned) }
    fn pairs(&mut self) -> Option<Headers> {
        let n = self.u64()?;
        let mut out = Vec::new();
        for _ in 0..n { out.push((self.str()?.into(), self.str()?.into())); }
        Some(out)
    }
}

fn encode(e: &Entry, body: &[u8]) -> Vec<u8> {
    let mut w = Enc(Vec::with_capacity(body.len() + 256));
    w.u64(e.seq);
    w.str(&e.req.url); w.str(&e.req.method); w.pairs(&e.req.headers);
    w.u64(u64::from(e.resp.status)); w.str(&e.resp.status_text); w.str(&e.resp.kind); w.str(&e.resp.url);
    w.pairs(&e.resp.headers); w.bytes(body);
    w.0
}

fn decode(bytes: &[u8]) -> Option<Entry> {
    let mut r = Dec(bytes);
    let seq = r.u64()?;
    let req = CacheRequest { url: r.string()?, method: r.string()?, headers: r.pairs()? };
    let status = u16::try_from(r.u64()?).ok()?;
    let resp = CacheResponse { status, status_text: r.string()?, kind: r.string()?, url: r.string()?, headers: r.pairs()?, body: r.bytes()?.to_vec() };
    r.0.is_empty().then_some(Entry { seq, req, resp, blob: None })
}

fn name_key(name: &str) -> String { format!("n/{}", hex(name)) }
fn entries_prefix(name: &str) -> String { format!("e/{}/", hex(name)) }

fn load_entry(bytes: &[u8], sidecar: bool) -> paged::Result<Entry> {
    let bad = paged::StoreError::Corrupt("invalid CacheStorage entry");
    let Some(mut entry) = decode(bytes) else { return Err(bad) };
    if sidecar {
        let id = std::mem::take(&mut entry.resp.body).try_into().map_err(|_| bad)?;
        entry.blob = Some(id);
    }
    Ok(entry)
}

fn stage_entry(tx: &mut paged::WriteTx<'_>, key: &str, entry: &Entry) -> paged::Result<()> {
    let id = tx.stage_blob(&entry.resp.body)?;
    tx.put(key.as_bytes(), &encode(entry, &id))
}

fn migrate(db: &paged::PagedDb, root: &Path, origin: &str) -> paged::Result<()> {
    match db.snapshot()?.app_header().app_version {
        1 => return Ok(()),
        0 => {}
        _ => return Err(paged::StoreError::Corrupt("unknown CacheStorage version")),
    }
    let mut tx = db.write()?;
    let old = read_legacy_kv(&root.join("cache_storage"), origin, |key, value| {
        if key.starts_with("e/") {
            stage_entry(&mut tx, &key, &load_entry(&value, false)?)
        } else if (key == "s" || key.starts_with("n/")) && value.len() == 8 {
            tx.put(key.as_bytes(), &value)
        } else {
            Err(paged::StoreError::Corrupt("invalid legacy CacheStorage record"))
        }
    })?;
    // The marker is part of the import transaction. A crash before it retries
    // from the original. A crash after it cannot replay a stale snapshot.
    tx.set_app_header(paged::AppMetaHeader { app_version: 1, app_tag: Vec::new() })?;
    tx.commit(paged::Durability::Strict)?;
    if let Some(old) = old {
        if let Err(e) = std::fs::remove_file(old) { eprintln!("CacheStorage legacy cleanup deferred: {e}"); }
    }
    Ok(())
}

impl Store {
    fn open(root: Option<&Path>, origin: &str) -> Result<Self, CacheError> {
        let Some(root) = root else { return Ok(Self::Memory(BTreeMap::new())) };
        let profile = profile(root)?;
        let db = database(&profile, format!("cache-storage\0{origin}").as_bytes(), b"cache-v1")?;
        migrate(&db, root, origin)?;
        Ok(Self::Disk(db))
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
        Ok(match self {
            Self::Memory(map) => map.get(key).map(|v| (**v).clone()),
            Self::Disk(db) => db.snapshot()?.get(key.as_bytes())?,
        })
    }

    fn rows(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>, CacheError> {
        match self {
            Self::Memory(map) => Ok(map.range(prefix.to_owned()..).take_while(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| (k.clone(), (**v).clone())).collect()),
            Self::Disk(db) => {
                let snapshot = db.snapshot()?;
                let mut cursor = snapshot.scan(Included(prefix.as_bytes()), Unbounded, paged::Direction::Next)?;
                let mut rows = Vec::new();
                while let Some((key, value)) = cursor.next_row(&snapshot)? {
                    if !key.starts_with(prefix.as_bytes()) { break; }
                    rows.push((String::from_utf8(key).map_err(|_| paged::StoreError::Corrupt("cache key"))?, value));
                }
                Ok(rows)
            }
        }
    }

    fn body(&self, id: paged::BlobId) -> Result<Vec<u8>, CacheError> {
        let Self::Disk(db) = self else { return Err(CacheError::NotFound) };
        let pin = db.snapshot()?.pin_blob(id)?;
        let len = usize::try_from(pin.len()).map_err(|_| CacheError::QuotaExceeded)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(len).map_err(|_| CacheError::QuotaExceeded)?;
        bytes.resize(len, 0);
        pin.read_exact_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    fn response(&self, mut entry: Entry) -> Result<CacheResponse, CacheError> {
        if let Some(id) = entry.blob { entry.resp.body = self.body(id)?; }
        Ok(entry.resp)
    }

    fn apply(&mut self, changes: Vec<Change>, quota: usize) -> Result<(), CacheError> {
        if changes.is_empty() { return Ok(()); }
        match self {
            Self::Memory(map) => {
                let mut updates = Vec::with_capacity(changes.len());
                let mut delta = 0i128;
                for change in changes {
                    let (key, value) = match change {
                        Change::Delete(key) => (key, None),
                        Change::Set(key, bytes) => (key, Some(bytes)),
                        Change::Put(key, entry) => (key, Some(encode(&entry, &entry.resp.body))),
                    };
                    if let Some(old) = map.get(&key) { delta -= (key.len() + old.len()) as i128; }
                    if let Some(next) = &value { delta += (key.len() + next.len()) as i128; }
                    updates.push((key, value));
                }
                if quota != usize::MAX && delta > 0 {
                    let used: usize = map.iter().map(|(k, v)| k.len() + v.len()).sum();
                    if used as i128 + delta > quota as i128 { return Err(CacheError::QuotaExceeded); }
                }
                for (key, value) in updates {
                    match value { Some(v) => map.insert(key, Arc::new(v)), None => map.remove(&key) };
                }
            }
            Self::Disk(db) => {
                let result = Self::publish(db, changes, quota);
                let anchor = db.frontiers().ok().map(|f| f.ckpt_seq);
                maintain(db);
                // Committed deletions cannot be collected until a checkpoint.
                // Avoid revisiting every pending tombstone on every put.
                if db.blob_gc_pending() && (result.is_err() || db.frontiers().ok().map(|f| f.ckpt_seq) != anchor) {
                    if let Err(e) = db.collect_blobs() { eprintln!("CacheStorage blob cleanup deferred: {e}"); }
                }
                result?;
            }
        }
        Ok(())
    }

    fn publish(db: &paged::PagedDb, changes: Vec<Change>, quota: usize) -> Result<(), CacheError> {
        let mut tx = db.write()?;
        let used = {
            let snap = db.snapshot()?;
            i128::from(snap.live_kv_bytes()) + i128::from(snap.live_blob_bytes())
        };
        for change in changes {
            match change {
                Change::Delete(key) => {
                    if key.starts_with("e/") {
                        if let Some(value) = tx.get(key.as_bytes())? {
                            let entry = load_entry(&value, true)?;
                            tx.dec_blob_ref(entry.blob.unwrap())?;
                        }
                    }
                    tx.delete(key.as_bytes())?;
                }
                Change::Set(key, value) => tx.put(key.as_bytes(), &value)?,
                Change::Put(key, entry) => stage_entry(&mut tx, &key, &entry)?,
            }
        }
        let delta = tx.byte_delta();
        let growth = delta.kv + delta.blobs;
        if growth > 0 && used + growth > quota as i128 { return Err(CacheError::QuotaExceeded); }
        tx.commit(paged::Durability::Strict)?;
        Ok(())
    }

    fn names(&self) -> Result<Vec<String>, CacheError> {
        let mut named = Vec::new();
        for (k, v) in self.rows("n/")? {
            let seq = Dec(&v).u64().ok_or(paged::StoreError::Corrupt("cache sequence"))?;
            named.push((seq, unhex(&k[2..]).ok_or(paged::StoreError::Corrupt("cache name"))?));
        }
        named.sort();
        Ok(named.into_iter().map(|(_, n)| n).collect())
    }

    /// The entries of one URL (or path, when ignoring search), in insertion order.
    fn query(&self, cache: &str, q: Option<&CacheRequest>, opts: CacheQueryOptions) -> Result<Vec<(String, Entry)>, CacheError> {
        let mut prefix = entries_prefix(cache);
        if let Some(q) = q {
            if !opts.ignore_method && q.method != "GET" { return Ok(Vec::new()); }
            if opts.ignore_search { prefix += &hex(without_query(&q.url)); }
            else { prefix += &format!("{}/", hex(without_fragment(&q.url))); }
        }
        let mut out = Vec::new();
        for (key, value) in self.rows(&prefix)? {
            let entry = load_entry(&value, matches!(self, Self::Disk(_)))?;
            if q.is_none_or(|q| matches(q, &entry.req, &entry.resp, opts)) { out.push((key, entry)); }
        }
        out.sort_by_key(|(_, entry)| entry.seq);
        Ok(out)
    }

    fn exec(&mut self, op: CacheOp, quota: usize) -> Result<CacheReply, CacheError> {
        Ok(match op {
            CacheOp::Names => CacheReply::Names(self.names()?),
            CacheOp::Has(name) => CacheReply::Bool(self.get(&name_key(&name))?.is_some()),
            CacheOp::Open(name) => {
                if self.get(&name_key(&name))?.is_none() {
                    let seq = self.next_seq()?;
                    let next = seq.checked_add(1).ok_or(CacheError::QuotaExceeded)?;
                    self.apply(vec![Change::Set("s".into(), next.to_le_bytes().to_vec()),
                        Change::Set(name_key(&name), seq.to_le_bytes().to_vec())], quota)?;
                }
                CacheReply::Unit
            }
            CacheOp::DeleteCache(name) => {
                if self.get(&name_key(&name))?.is_none() { return Ok(CacheReply::Bool(false)); }
                let mut ops = vec![Change::Delete(name_key(&name))];
                ops.extend(self.rows(&entries_prefix(&name))?.into_iter().map(|(k, _)| Change::Delete(k)));
                self.apply(ops, quota)?;
                CacheReply::Bool(true)
            }
            CacheOp::Match { cache, req, opts, all } => {
                let caches = match cache {
                    Some(c) if self.get(&name_key(&c))?.is_some() => vec![c],
                    Some(_) => vec![],
                    None => self.names()?,
                };
                let mut found = Vec::new();
                for c in caches {
                    for (_, e) in self.query(&c, req.as_ref(), opts)? {
                        found.push(self.response(e)?);
                        if !all { return Ok(CacheReply::Responses(found)); }
                    }
                }
                CacheReply::Responses(found)
            }
            CacheOp::Keys { cache, req, opts } => {
                if self.get(&name_key(&cache))?.is_none() { return Err(CacheError::NotFound); }
                CacheReply::Requests(self.query(&cache, req.as_ref(), opts)?.into_iter().map(|(_, e)| e.req).collect())
            }
            CacheOp::Delete { cache, req, opts } => {
                let ops: Vec<_> = self.query(&cache, Some(&req), opts)?.into_iter().map(|(k, _)| Change::Delete(k)).collect();
                let changed = !ops.is_empty();
                self.apply(ops, quota)?;
                CacheReply::Bool(changed)
            }
            CacheOp::Put { cache, entries } => { self.put(&cache, entries, quota)?; CacheReply::Unit }
        })
    }

    fn next_seq(&self) -> Result<u64, CacheError> {
        let Some(value) = self.get("s")? else { return Ok(1) };
        Ok(Dec(&value).u64().ok_or(paged::StoreError::Corrupt("cache sequence"))?)
    }

    /// Service Workers §5.4.5 "Batch Cache Operations".
    fn put(&mut self, cache: &str, entries: Vec<(CacheRequest, CacheResponse)>, quota: usize) -> Result<(), CacheError> {
        if self.get(&name_key(cache))?.is_none() { return Err(CacheError::NotFound); }
        for (i, (req, resp)) in entries.iter().enumerate() {
            if resp.body.len() > quota { return Err(CacheError::QuotaExceeded); }
            if entries[..i].iter().any(|(r, resp)| matches(req, r, resp, CacheQueryOptions::default())) {
                return Err(CacheError::Type("addAll() was given the same request twice".into()));
            }
        }
        let mut seq = self.next_seq()?;
        let mut removed = HashSet::new();
        let mut ops = Vec::new();
        for (req, resp) in entries {
            for (k, _) in self.query(cache, Some(&req), CacheQueryOptions::default())? { removed.insert(k); }
            let key = format!("{}{}/{seq:016x}", entries_prefix(cache), hex(without_fragment(&req.url)));
            ops.push(Change::Put(key, Entry { seq, req, resp, blob: None }));
            seq = seq.checked_add(1).ok_or(CacheError::QuotaExceeded)?;
        }
        let mut batch: Vec<_> = removed.into_iter().map(Change::Delete).collect();
        batch.extend(ops);
        batch.push(Change::Set("s".into(), seq.to_le_bytes().to_vec()));
        self.apply(batch, quota)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paged::{Fault, FaultInjectingFs, Op, Profile};

    const ORIGIN: &str = "https://app.example";

    fn disk(fs: &FaultInjectingFs) -> Store {
        let profile = Profile::open(Arc::new(fs.clone())).unwrap();
        Store::Disk(database(&profile, ORIGIN.as_bytes(), b"cache-v1").unwrap())
    }

    fn pair(url: &str, body: &[u8]) -> (CacheRequest, CacheResponse) {
        (CacheRequest { url: format!("{ORIGIN}/{url}"), method: "GET".into(), ..Default::default() },
            CacheResponse { status: 200, body: body.to_vec(), ..Default::default() })
    }

    fn put(body: &[u8]) -> CacheOp {
        CacheOp::Put { cache: "v1".into(), entries: vec![pair("a", body), pair("b", body)] }
    }

    fn bodies(store: &mut Store) -> Vec<Vec<u8>> {
        let op = CacheOp::Match { cache: None, req: None, opts: Default::default(), all: true };
        let CacheReply::Responses(responses) = store.exec(op, usize::MAX).unwrap() else { panic!("missing responses") };
        responses.into_iter().map(|r| r.body).collect()
    }

    #[test]
    fn w2a_cache_fork_follows_enqueued_mutations_and_preserves_child_writes() {
        let hub = CacheStorageHub::memory();
        let send = |hub: &CacheStorageHub, op| {
            let (done, result) = channel();
            hub.submit(ORIGIN.into(), op, Box::new(move |reply| done.send(reply).unwrap()));
            result
        };
        send(&hub, CacheOp::Open("v1".into())).recv().unwrap().unwrap();
        let queued = send(&hub, put(b"parent"));
        let child = hub.fork().unwrap();
        queued.recv().unwrap().unwrap();
        let nested = child.fork().unwrap();
        send(&child, put(b"child")).recv().unwrap().unwrap();
        for (area, expected) in [(&hub, &b"parent"[..]), (&child, b"child"), (&nested, b"parent")] {
            let op = CacheOp::Match { cache: None, req: None, opts: Default::default(), all: true };
            let CacheReply::Responses(entries) = send(area, op).recv().unwrap().unwrap() else { panic!("entries") };
            assert_eq!(entries.len(), 2);
            assert!(entries.iter().all(|e| e.body == expected));
        }
    }

    #[test]
    fn cache_storage_pending_budget_allows_one_oversize_batch_and_reports_pressure() {
        let hub = CacheStorageHub::memory().with_pending_budget(1);
        let (ready, waiting) = channel();
        let (release, proceed) = channel();
        hub.submit(ORIGIN.into(), CacheOp::Open("v1".into()), Box::new(move |result| {
            ready.send(result).unwrap();
            proceed.recv().unwrap();
        }));
        waiting.recv().unwrap().unwrap();
        let (saved, accepted) = channel();
        hub.submit(ORIGIN.into(), put(b"batch"), Box::new(move |result| saved.send(result).unwrap()));
        let (rejected, pressure) = channel();
        hub.submit(ORIGIN.into(), CacheOp::Names, Box::new(move |result| rejected.send(result).unwrap()));
        assert_eq!(pressure.try_recv().unwrap().unwrap_err(), CacheError::QuotaExceeded);
        release.send(()).unwrap();
        accepted.recv().unwrap().unwrap();
        assert_eq!(hub.pending.load(Ordering::Acquire), 0);
    }

    #[test]
    fn cache_storage_acknowledged_batch_survives_power_loss_and_failed_replacement() {
        let fs = FaultInjectingFs::new();
        let mut store = disk(&fs);
        store.exec(CacheOp::Open("v1".into()), usize::MAX).unwrap();
        store.exec(put(b"first"), usize::MAX).unwrap();
        let Store::Disk(db) = &store else { unreachable!() };
        assert_eq!(db.snapshot().unwrap().live_blob_count().unwrap(), 1);
        assert_eq!(db.frontiers().unwrap().durable_tx_id, db.frontiers().unwrap().published_tx_id);
        let mut recovered = disk(&fs.power_cut());
        assert_eq!(bodies(&mut recovered), [b"first", b"first"]);

        fs.inject(Op::Sync, "/w.", 0, Fault::LoseDirty);
        assert!(matches!(store.exec(put(b"second"), usize::MAX), Err(CacheError::Io(_))));
        let mut recovered = disk(&fs.power_cut());
        assert_eq!(bodies(&mut recovered), [b"first", b"first"]);
        store.exec(CacheOp::DeleteCache("v1".into()), usize::MAX).unwrap();
        let mut recovered = disk(&fs.power_cut());
        assert!(bodies(&mut recovered).is_empty());
        let Store::Disk(db) = recovered else { unreachable!() };
        assert_eq!(db.snapshot().unwrap().live_blob_count().unwrap(), 0);
    }

    #[test]
    fn cache_storage_keys_do_not_read_bodies_and_quota_rejection_is_atomic() {
        let fs = FaultInjectingFs::new();
        let mut store = disk(&fs);
        store.exec(CacheOp::Open("v1".into()), usize::MAX).unwrap();
        store.exec(put(b"old"), usize::MAX).unwrap();
        fs.clear_events();
        let keys = CacheOp::Keys { cache: "v1".into(), req: None, opts: Default::default() };
        assert!(matches!(store.exec(keys, usize::MAX).unwrap(), CacheReply::Requests(v) if v.len() == 2));
        assert!(!fs.events().iter().any(|e| e.op == Op::Read && e.path.contains("/b/")));
        assert_eq!(store.exec(put(&[0; 512]), 512).unwrap_err(), CacheError::QuotaExceeded);
        fs.inject(Op::Write, "/b/", 0, Fault::NoSpace);
        assert_eq!(store.exec(put(b"over capacity"), usize::MAX).unwrap_err(), CacheError::QuotaExceeded);
        assert_eq!(bodies(&mut disk(&fs.power_cut())), [b"old", b"old"]);
        let mut unsupported = disk(&FaultInjectingFs::with_caps(paged::FsCaps::windows(), 111));
        assert!(matches!(unsupported.exec(CacheOp::Open("v1".into()), usize::MAX),
            Err(CacheError::Io(e)) if e.contains("StrictUnavailable")));
        assert!(unsupported.names().unwrap().is_empty());
    }

    #[test]
    fn cache_storage_legacy_retry_and_committed_marker_prevent_reimport() {
        use makepad_web_net::{DiskKvStore, KvOp, KvStore};
        use std::fs;
        let root = std::env::temp_dir().join(format!("web-cache-upgrade-{}", std::process::id()));
        let dir = root.join("cache_storage");
        let (req, resp) = pair("old", b"legacy");
        let key = format!("{}{}/0000000000000002", entries_prefix("v1"), hex(&req.url));
        let entry = Entry { seq: 2, req, resp, blob: None };
        DiskKvStore::open_in(&dir, ORIGIN).unwrap().apply_batch(&[
            KvOp::Put(name_key("v1"), 1u64.to_le_bytes().to_vec()),
            KvOp::Put("s".into(), 3u64.to_le_bytes().to_vec()),
            KvOp::Put(key, encode(&entry, &entry.resp.body)),
        ]).unwrap();
        let legacy = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let original = fs::read(&legacy).unwrap();
        fs::write(&legacy, &original[..original.len()-1]).unwrap();
        assert!(matches!(Store::open(Some(&root), ORIGIN), Err(CacheError::Io(_))));
        assert!(legacy.exists());
        fs::write(&legacy, &original).unwrap();
        let mut store = Store::open(Some(&root), ORIGIN).unwrap();
        assert_eq!(bodies(&mut store), [b"legacy"]);
        assert!(!legacy.exists());
        store.exec(CacheOp::DeleteCache("v1".into()), usize::MAX).unwrap();
        drop(store);
        fs::write(&legacy, original).unwrap();
        let mut reopened = Store::open(Some(&root), ORIGIN).unwrap();
        assert!(bodies(&mut reopened).is_empty());
        drop(reopened);
        fs::remove_dir_all(root).unwrap();
    }
}
