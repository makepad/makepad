//! CacheStorage (Service Workers §5.4-5.5) as a pure-Rust store shared by the tabs and service
//! workers of a profile: per origin, named caches of request/response pairs in an
//! `Arc<dyn KvStore>` (`DiskKvStore` under `<profile>/cache_storage/`, or in memory).
//!
//! Layout of an origin's store:
//! - `s` holds the next sequence number;
//! - `n/<hex name>` a cache, its value the cache's creation sequence (its `keys()` order);
//! - `e/<hex name>/<hex url>/<seq>` one entry, `url` without its fragment. Hex keeps prefixes,
//!   so `ignoreSearch` scans the prefix of the URL without its query and filters exactly.
//!
//! Every operation runs on the hub's one worker thread, in the order it was queued, so a page's
//! UI thread never waits on disk; the answer comes back through the caller's callback. A lookup
//! scans the entries of one URL (or one path for `ignoreSearch`); `keys()`/`matchAll()` without a
//! request scan the cache. A write rewrites the origin's snapshot (`DiskKvStore`), so writes cost
//! O(origin bytes); the 128 MiB origin quota bounds that.

use makepad_web_net::{DiskKvStore, KvOp, KvStore, MemoryKvStore};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

/// The bytes one origin's caches may hold, keys and bodies together.
pub const CACHE_STORAGE_ORIGIN_QUOTA: usize = 128 * 1024 * 1024;

/// What `match`/`keys`/`delete` compare: a request's URL, method and headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
}

/// A stored response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheResponse {
    pub status: u16,
    pub status_text: String,
    /// `basic`, `cors`, `default` or `opaque`.
    pub kind: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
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
type Job = Box<dyn FnOnce(&HubInner) + Send>;

/// The profile's CacheStorage: one per profile, shared by its tabs and service workers.
pub struct CacheStorageHub {
    inner: Arc<HubInner>,
    tx: Mutex<Option<Sender<Job>>>,
}

impl Default for CacheStorageHub {
    fn default() -> Self { Self::memory() }
}

impl CacheStorageHub {
    /// Caches that live as long as the hub.
    pub fn memory() -> Self { Self::with_dir(None) }

    /// Caches persisted under `<profile_dir>/cache_storage/`, one file per origin.
    pub fn profile(profile_dir: PathBuf) -> Self { Self::with_dir(Some(profile_dir.join("cache_storage"))) }

    fn with_dir(dir: Option<PathBuf>) -> Self {
        let inner = HubInner { dir, quota: CACHE_STORAGE_ORIGIN_QUOTA, origins: Mutex::default() };
        Self { inner: Arc::new(inner), tx: Mutex::default() }
    }

    /// The same hub with another per-origin quota.
    pub fn with_quota(self, bytes: usize) -> Self {
        let inner = HubInner { dir: self.inner.dir.clone(), quota: bytes, origins: Mutex::default() };
        Self { inner: Arc::new(inner), tx: Mutex::default() }
    }

    /// Queues `op` for `origin` (serialized, never opaque); `done` runs on the hub's thread.
    pub(crate) fn submit(&self, origin: String, op: CacheOp, done: CacheCallback) {
        let job: Job = Box::new(move |inner| done(inner.exec(&origin, op)));
        let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx.is_none() {
            let (sender, rx) = channel::<Job>();
            let inner = self.inner.clone();
            let spawned = std::thread::Builder::new().name("web-cache-storage".into())
                .spawn(move || while let Ok(job) = rx.recv() { job(&inner) });
            if spawned.is_ok() { *tx = Some(sender); }
        }
        let job = match tx.as_ref() {
            Some(sender) => match sender.send(job) { Ok(()) => return, Err(e) => e.0 },
            None => job,
        };
        drop(tx);
        // No worker thread: answer here rather than drop the operation.
        job(&self.inner);
    }
}

struct OriginCaches {
    kv: Arc<dyn KvStore>,
    /// Holds the read-modify-write of one operation (tabs and workers write concurrently).
    write: Mutex<()>,
}

pub(crate) struct HubInner {
    dir: Option<PathBuf>,
    quota: usize,
    origins: Mutex<HashMap<String, Arc<OriginCaches>>>,
}

struct Entry {
    seq: u64,
    req: CacheRequest,
    resp: CacheResponse,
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
pub(crate) fn vary_fields(headers: &[(String, String)]) -> Vec<String> {
    headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("vary"))
        .flat_map(|(_, v)| v.split(','))
        .map(|f| f.trim().to_ascii_lowercase())
        .filter(|f| !f.is_empty())
        .collect()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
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
    fn pairs(&mut self, p: &[(String, String)]) {
        self.u64(p.len() as u64);
        for (k, v) in p { self.str(k); self.str(v); }
    }
}

struct Dec<'a>(&'a [u8]);
impl Dec<'_> {
    fn u64(&mut self) -> Option<u64> {
        let (head, rest) = self.0.split_at_checked(8)?;
        self.0 = rest;
        Some(u64::from_le_bytes(head.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = usize::try_from(self.u64()?).ok()?;
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head.to_vec())
    }
    fn str(&mut self) -> Option<String> { String::from_utf8(self.bytes()?).ok() }
    fn pairs(&mut self) -> Option<Vec<(String, String)>> {
        let n = self.u64()?;
        let mut out = Vec::new();
        for _ in 0..n { out.push((self.str()?, self.str()?)); }
        Some(out)
    }
}

fn encode(e: &Entry) -> Vec<u8> {
    let mut w = Enc(Vec::with_capacity(e.resp.body.len() + 256));
    w.u64(e.seq);
    w.str(&e.req.url); w.str(&e.req.method); w.pairs(&e.req.headers);
    w.u64(u64::from(e.resp.status)); w.str(&e.resp.status_text); w.str(&e.resp.kind); w.str(&e.resp.url);
    w.pairs(&e.resp.headers); w.bytes(&e.resp.body);
    w.0
}

fn decode(bytes: &[u8]) -> Option<Entry> {
    let mut r = Dec(bytes);
    let seq = r.u64()?;
    let req = CacheRequest { url: r.str()?, method: r.str()?, headers: r.pairs()? };
    let status = u16::try_from(r.u64()?).ok()?;
    let resp = CacheResponse { status, status_text: r.str()?, kind: r.str()?, url: r.str()?, headers: r.pairs()?, body: r.bytes()? };
    Some(Entry { seq, req, resp })
}

fn name_key(name: &str) -> String { format!("n/{}", hex(name)) }
fn entries_prefix(name: &str) -> String { format!("e/{}/", hex(name)) }

impl HubInner {
    fn origin(&self, origin: &str) -> Result<Arc<OriginCaches>, CacheError> {
        if origin.is_empty() || origin == "null" { return Err(CacheError::Security); }
        let mut map = self.origins.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(o) = map.get(origin) { return Ok(o.clone()); }
        let kv: Arc<dyn KvStore> = match &self.dir {
            Some(dir) => Arc::new(DiskKvStore::open_in(dir, origin).map_err(|e| CacheError::Io(e.to_string()))?),
            None => Arc::new(MemoryKvStore::default()),
        };
        let o = Arc::new(OriginCaches { kv, write: Mutex::new(()) });
        map.insert(origin.to_owned(), o.clone());
        Ok(o)
    }

    /// The origin's cache names in creation order.
    fn names(kv: &dyn KvStore) -> Vec<String> {
        let mut named: Vec<(u64, String)> = kv.list_prefix("n/").into_iter().filter_map(|k| {
            let seq = kv.get(&k).and_then(|v| Dec(&v).u64())?;
            Some((seq, unhex(&k[2..])?))
        }).collect();
        named.sort();
        named.into_iter().map(|(_, n)| n).collect()
    }

    /// The entries of `cache` whose key starts with `url_prefix` (hex), in insertion order.
    fn entries(kv: &dyn KvStore, cache: &str, url_prefix: &str) -> Vec<(String, Entry)> {
        let prefix = format!("{}{url_prefix}", entries_prefix(cache));
        let mut out: Vec<(String, Entry)> = kv.list_prefix(&prefix).into_iter()
            .filter_map(|k| { let e = decode(&kv.get(&k)?)?; Some((k, e)) }).collect();
        out.sort_by_key(|(_, e)| e.seq);
        out
    }

    /// Service Workers §5.4.4 "Query Cache": the entries of `cache` matching `q`.
    fn query(kv: &dyn KvStore, cache: &str, q: Option<&CacheRequest>, opts: CacheQueryOptions) -> Vec<(String, Entry)> {
        let Some(q) = q else { return Self::entries(kv, cache, "") };
        if !opts.ignore_method && q.method != "GET" { return vec![]; }
        let prefix = if opts.ignore_search { hex(without_query(&q.url)) } else { format!("{}/", hex(without_fragment(&q.url))) };
        Self::entries(kv, cache, &prefix).into_iter().filter(|(_, e)| matches(q, &e.req, &e.resp, opts)).collect()
    }

    fn exec(&self, origin: &str, op: CacheOp) -> Result<CacheReply, CacheError> {
        let o = self.origin(origin)?;
        let kv = &*o.kv;
        let _write = o.write.lock().unwrap_or_else(|e| e.into_inner());
        let io = |e: makepad_web_net::NetError| CacheError::Io(e.to_string());
        Ok(match op {
            CacheOp::Names => CacheReply::Names(Self::names(kv)),
            CacheOp::Has(name) => CacheReply::Bool(kv.get(&name_key(&name)).is_some()),
            CacheOp::Open(name) => {
                if kv.get(&name_key(&name)).is_none() {
                    let seq = self.next_seq(kv);
                    kv.apply_batch(&[KvOp::Put("s".into(), (seq + 1).to_le_bytes().to_vec()),
                        KvOp::Put(name_key(&name), seq.to_le_bytes().to_vec())]).map_err(io)?;
                }
                CacheReply::Unit
            }
            CacheOp::DeleteCache(name) => {
                if kv.get(&name_key(&name)).is_none() { return Ok(CacheReply::Bool(false)); }
                let mut ops = vec![KvOp::Delete(name_key(&name))];
                ops.extend(kv.list_prefix(&entries_prefix(&name)).into_iter().map(KvOp::Delete));
                kv.apply_batch(&ops).map_err(io)?;
                CacheReply::Bool(true)
            }
            CacheOp::Match { cache, req, opts, all } => {
                let caches = match cache {
                    Some(c) if kv.get(&name_key(&c)).is_some() => vec![c],
                    Some(_) => vec![],
                    None => Self::names(kv),
                };
                let mut found = Vec::new();
                for c in caches {
                    for (_, e) in Self::query(kv, &c, req.as_ref(), opts) {
                        found.push(e.resp);
                        if !all { return Ok(CacheReply::Responses(found)); }
                    }
                }
                CacheReply::Responses(found)
            }
            CacheOp::Keys { cache, req, opts } => {
                if kv.get(&name_key(&cache)).is_none() { return Err(CacheError::NotFound); }
                CacheReply::Requests(Self::query(kv, &cache, req.as_ref(), opts).into_iter().map(|(_, e)| e.req).collect())
            }
            CacheOp::Delete { cache, req, opts } => {
                let ops: Vec<KvOp> = Self::query(kv, &cache, Some(&req), opts).into_iter().map(|(k, _)| KvOp::Delete(k)).collect();
                kv.apply_batch(&ops).map_err(io)?;
                CacheReply::Bool(!ops.is_empty())
            }
            CacheOp::Put { cache, entries } => { self.put(kv, &cache, entries)?; CacheReply::Unit }
        })
    }

    fn next_seq(&self, kv: &dyn KvStore) -> u64 {
        kv.get("s").and_then(|v| Dec(&v).u64()).unwrap_or(1)
    }

    /// Service Workers §5.4.5 "Batch Cache Operations" for puts: each request first removes
    /// what it matches (later pairs of the same batch included), then all land together.
    fn put(&self, kv: &dyn KvStore, cache: &str, entries: Vec<(CacheRequest, CacheResponse)>) -> Result<(), CacheError> {
        if kv.get(&name_key(cache)).is_none() { return Err(CacheError::NotFound); }
        for (i, (req, _)) in entries.iter().enumerate() {
            if entries[..i].iter().any(|(r, resp)| matches(req, r, resp, CacheQueryOptions::default())) {
                return Err(CacheError::Type("addAll() was given the same request twice".into()));
            }
        }
        let mut seq = self.next_seq(kv);
        let mut removed: HashMap<String, usize> = HashMap::new();
        let mut ops = Vec::new();
        let mut added = 0usize;
        for (req, resp) in entries {
            for (k, e) in Self::query(kv, cache, Some(&req), CacheQueryOptions::default()) {
                let size = k.len() + encode(&e).len();
                removed.insert(k, size);
            }
            let key = format!("{}{}/{seq:016x}", entries_prefix(cache), hex(without_fragment(&req.url)));
            let value = encode(&Entry { seq, req, resp });
            added += key.len() + value.len();
            ops.push(KvOp::Put(key, value));
            seq += 1;
        }
        let freed: usize = removed.values().sum();
        if kv.approx_bytes().saturating_sub(freed).saturating_add(added) > self.quota {
            return Err(CacheError::QuotaExceeded);
        }
        let mut batch: Vec<KvOp> = removed.into_keys().map(KvOp::Delete).collect();
        batch.extend(ops);
        batch.push(KvOp::Put("s".into(), seq.to_le_bytes().to_vec()));
        kv.apply_batch(&batch).map_err(|e| CacheError::Io(e.to_string()))
    }
}

