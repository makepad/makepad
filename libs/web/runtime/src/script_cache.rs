//! The browser's encrypted store of compiled classic scripts. A fetch worker
//! can warm the VM cache only after it has the complete, public response.
//! The site runs the ordinary script checks and compiler, then returns a
//! permit for that exact content. Only the profile writer encodes or saves.
#![forbid(unsafe_code)]

use crate::{devtools_net::FetchTelemetry, fetch_worker::DecodedPayload};
use makepad_js::{code_cache::ScriptKey, CodeCache};
use makepad_web_net::{http_cache, storage, HttpProtocol, Origin};
use storage::paged::{self, BlobId, Direction, Durability, PagedDb};
use std::collections::{HashMap, HashSet};
use std::ops::Bound::{Excluded, Included};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::SyncSender, Arc, Mutex, OnceLock};

/// Prefix, response origin, requesting origin and source digest. Neither
/// the document URL nor its query is part of the stored data.
type RowId = [u8; 49];

pub(crate) struct Permit {
    key: ScriptKey,
    row: RowId,
    epoch: u64,
}

#[derive(Clone, Copy)]
struct Record {
    blob: BlobId,
    bytes: u64,
    used: u64,
}

#[derive(Default)]
struct Index {
    records: HashMap<RowId, Record>,
    // Let the VM cache evict a script even before the next write round.
    pending: HashMap<RowId, ScriptKey>,
    cleared: HashSet<Option<u128>>,
    epoch: u64,
    tick: u64,
}

fn evict(records: &mut HashMap<RowId, Record>) -> Vec<(RowId, Record)> {
    let mut total: u64 = records.values().map(|r| r.bytes).sum();
    let fits = |count, bytes| count <= CodeCache::DISK_MAX_ENTRIES && bytes <= CodeCache::DISK_BUDGET_BYTES as u64;
    if fits(records.len(), total) { return Vec::new(); }
    let mut oldest: Vec<_> = records.iter().map(|(id, r)| (r.used, *id)).collect();
    oldest.sort_unstable();
    let mut removed = Vec::new();
    for (_, id) in oldest {
        if fits(records.len(), total) { break; }
        let record = records.remove(&id).unwrap();
        total -= record.bytes;
        removed.push((id, record));
    }
    removed
}

impl Index {
    fn clearing(&self, row: &RowId) -> bool {
        !self.cleared.is_empty() && (self.cleared.contains(&None)
            || self.cleared.contains(&Some(u128::from_le_bytes(row[1..17].try_into().unwrap())))
            || self.cleared.contains(&Some(u128::from_le_bytes(row[17..33].try_into().unwrap()))))
    }
}

/// One cache per trusted browser profile. Transient profiles never open
/// storage, even if a standalone JS cache directory was set in the shell.
pub struct ScriptCache {
    pub(crate) code: Arc<CodeCache>,
    root: Option<PathBuf>,
    db: OnceLock<PagedDb>,
    index: Mutex<Index>,
    wake: SyncSender<()>,
}

impl ScriptCache {
    pub fn new(root: Option<PathBuf>, wake: SyncSender<()>) -> Self {
        let code = Arc::new(CodeCache::new(CodeCache::DEFAULT_BUDGET_BYTES, CodeCache::DEFAULT_MIN_SOURCE_LEN));
        let root = root.filter(|_| cfg!(not(target_arch = "wasm32")));
        Self { code, root, wake, db: OnceLock::new(), index: Mutex::default() }
    }

    fn origin(&self, origin: &Origin) -> u128 { self.code.key_for(&origin.to_string(), false).digest }

    /// Begin on the fetch worker, before a response can clear site data.
    pub(crate) fn begin(&self, origin: Option<&Origin>) -> Option<(u128, u64)> {
        self.db.get()?;
        let origin @ Origin::Tuple { scheme, .. } = origin? else { return None };
        if scheme != "https" { return None; }
        Some((self.origin(origin), self.index.lock().unwrap().epoch))
    }

    /// A miss does no disk I/O. A hit is decoded and verified off the
    /// script thread. A different charset or compiler mode always misses.
    pub(crate) fn prepare(&self, (owner, epoch): (u128, u64), payload: &DecodedPayload,
        net: &FetchTelemetry) -> Option<Box<Permit>> {
        let DecodedPayload::Bytes { bytes, final_url, status: 200, redirected: false, manual_redirect: false, .. } = payload else { return None };
        if bytes.len() < CodeCache::DEFAULT_MIN_SOURCE_LEN || net.method != "GET" || net.timing.protocol == HttpProtocol::Local
            || net.redirect_count != 0 || final_url.scheme() != "https" || !final_url.username().is_empty() || !final_url.password().is_empty()
            || !http_cache::public_script(&net.request_headers, &net.response_headers) { return None; }
        let source = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
        let key = self.code.key_for(source, true);
        let mut row = [b's'; 49];
        row[1..17].copy_from_slice(&self.origin(&final_url.origin()).to_le_bytes());
        row[17..33].copy_from_slice(&owner.to_le_bytes());
        row[33..].copy_from_slice(&key.digest.to_le_bytes());
        let record = {
            let mut index = self.index.lock().unwrap();
            if epoch != index.epoch || index.clearing(&row) || index.pending.contains_key(&row) { return None; }
            index.tick = index.tick.saturating_add(1);
            let tick = index.tick;
            index.records.get_mut(&row).map(|record| { record.used = tick; *record })
        };
        if let Some(record) = record {
            if self.code.get(&key).is_some() { return None; }
            let load = || {
                if record.bytes > CodeCache::DISK_BUDGET_BYTES as u64 { return None; }
                let pin = self.db.get()?.snapshot().ok()?.pin_blob(record.blob).ok()?;
                if pin.len() != record.bytes { return None; }
                let mut bytes = vec![0; pin.len() as usize];
                pin.read_exact_at(&mut bytes, 0).ok()?;
                self.code.preload(key, &bytes).then_some(())
            };
            if load().is_some() { return None; }
        }
        Some(Box::new(Permit { key, row, epoch }))
    }

    /// On the site, only look up a shared compiled result. Skip failed
    /// scripts, stale responses and scripts the VM cache did not retain.
    pub(crate) fn compiled(&self, permit: &Permit) {
        if self.code.get(&permit.key).is_none() { return; }
        let mut index = self.index.lock().unwrap();
        if index.epoch != permit.epoch || index.clearing(&permit.row) { return; }
        if index.pending.len() >= CodeCache::DISK_MAX_ENTRIES { return; }
        index.pending.insert(permit.row, permit.key);
        let _ = self.wake.try_send(());
    }

    /// Invalidate before returning to Fetch. A late script completion
    /// from a request before the clear cannot repopulate the index.
    pub fn clear(&self, origin: Option<&Origin>) {
        let origin = origin.filter(|_| self.db.get().is_some()).map(|origin| self.origin(origin));
        let mut index = self.index.lock().unwrap();
        index.epoch += 1;
        if origin.is_none() || index.cleared.len() >= CodeCache::DISK_MAX_ENTRIES {
            index.cleared.clear();
            index.cleared.insert(None);
        } else if !index.cleared.contains(&None) {
            index.cleared.insert(origin);
        }
        let _ = self.wake.try_send(());
    }

    fn open(&self, root: &Path) -> paged::Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        if !paged::ProfileEncryption::required(root)? { return Err(paged::StoreError::Invalid("unencrypted browser profile")); }
        let db = storage::database(&storage::profile(root)?, b"http-cache", b"scripts-v1")?;
        let view = db.snapshot()?;
        let seed = match view.get(b"key")? {
            Some(key) => key.try_into().map_err(|_| paged::StoreError::Corrupt("script cache key"))?,
            None => {
                let mut key = [0; 16];
                crate::web_apis::system_random(&mut key)?;
                let mut tx = db.write()?;
                tx.put(b"key", &key)?;
                tx.commit(Durability::Relaxed)?;
                key
            }
        };
        let mut records = HashMap::new();
        let mut tick = 0;
        let mut cursor = view.scan(Included(b"s"), Excluded(b"t"), Direction::Next)?;
        while let Some((id, value)) = cursor.next_row(&view)? {
            let (Ok(id), 40) = (RowId::try_from(id), value.len()) else { continue };
            let blob = value[..32].try_into().unwrap();
            let Some(info) = view.blob_info(blob)? else { continue };
            let used = u64::from_le_bytes(value[32..].try_into().unwrap());
            tick = tick.max(used);
            records.insert(id, Record { blob, bytes: info.byte_len, used });
        }
        drop(view);
        let wake = self.wake.clone();
        db.on_reclaim(move |_| { let _ = wake.try_send(()); });
        self.code.set_profile_key(seed);
        let mut index = self.index.lock().unwrap();
        index.records = records;
        index.tick = tick;
        self.db.set(db).map_err(|_| paged::StoreError::Busy)?;
        Ok(())
    }

    /// Called only on the browser profile writer.
    pub fn flush(&self) -> paged::Result<()> {
        let Some(root) = &self.root else { return Ok(()) };
        if self.db.get().is_none() {
            self.open(root)?;
        }
        let db = self.db.get().unwrap();
        let (removed, mut next, pending, epoch, mut tick, clearing) = {
            let mut index = self.index.lock().unwrap();
            if index.pending.is_empty() && index.cleared.is_empty() {
                drop(index);
                if db.blob_gc_pending() { db.collect_blobs()?; }
                return Ok(());
            }
            let mut next = index.records.clone();
            let mut pending = std::mem::take(&mut index.pending);
            pending.retain(|row, _| !index.clearing(row));
            let removed: Vec<_> = next.extract_if(|row, _| index.clearing(row)).collect();
            (removed, next, pending, index.epoch, index.tick, !index.cleared.is_empty())
        };
        let mut tx = db.write()?;
        let mut retired = !removed.is_empty();
        for (row, record) in removed {
            tx.delete(&row)?;
            tx.dec_blob_ref(record.blob)?;
        }
        for (row, key) in pending {
            let Some(bytes) = self.code.encode_resident(&key) else { continue };
            if bytes.len() > CodeCache::DISK_BUDGET_BYTES { continue; }
            tick = tick.saturating_add(1);
            let blob = tx.stage_blob(&bytes)?;
            let mut data = blob.to_vec();
            data.extend_from_slice(&tick.to_le_bytes());
            tx.put(&row, &data)?;
            if let Some(prior) = next.insert(row, Record { blob, bytes: bytes.len() as u64, used: tick }) {
                retired = true;
                tx.dec_blob_ref(prior.blob)?;
            }
        }
        for (id, record) in evict(&mut next) {
            retired = true;
            tx.delete(&id)?;
            tx.dec_blob_ref(record.blob)?;
        }
        tx.commit(Durability::Relaxed)?;
        if clearing { self.code.clear(); }
        {
            let mut index = self.index.lock().unwrap();
            if index.epoch == epoch { index.cleared.clear(); }
            index.tick = index.tick.max(tick);
            index.records = next;
        }
        // Old sidecars cannot be reclaimed while referenced by the last
        // checkpoint, even if the remaining metadata fits the page budget.
        if retired { db.try_checkpoint()?; } else { storage::maintain(db); }
        if db.blob_gc_pending() { db.collect_blobs()?; }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::{fetch_worker::ResourceKind, PageSession, RuntimeConfig};
    use makepad_web_net::{MockTransport, RawHttpResponse, Url};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    use std::{sync::mpsc::sync_channel, time::Duration};

    #[test]
    fn utf8_uses_the_fetch_buffer_and_other_encodings_preserve_decoding() {
        use crate::charset::{decode_script, decode_text_with_fallback, Charset};
        let body = b"var script = 'test';".to_vec();
        let allocation = body.as_ptr();
        let (source, charset) = decode_script(body, Some("text/javascript; charset=UTF-8"), Some("latin1"));
        assert_eq!(charset, Charset::Utf8);
        assert_eq!(source.as_ptr(), allocation);
        for bytes in [b"\xef\xbb\xbftext".as_slice(), b"\x80", b"\xff\xfet\x00", b"\xc3\xa9"] {
            for fallback in [None, Some("latin1")] {
                assert_eq!(decode_script(bytes.to_vec(), None, fallback).0, decode_text_with_fallback(bytes, None, fallback));
            }
        }
    }

    #[test]
    fn profile_evicts_oldest_by_count_and_compiled_size() {
        let id = |n: u64| {
            let mut id = [b's'; 49];
            id[1..9].copy_from_slice(&n.to_le_bytes());
            id
        };
        let mut records: HashMap<_, _> = (0..=CodeCache::DISK_MAX_ENTRIES as u64)
            .map(|n| (id(n), Record { used: n, blob: [0; 32], bytes: 1 })).collect();
        records.get_mut(&id(0)).unwrap().used = u64::MAX;
        assert_eq!(evict(&mut records)[0].0, id(1), "a recent read keeps the first entry");
        assert_eq!(records.len(), CodeCache::DISK_MAX_ENTRIES);
        records.get_mut(&id(0)).unwrap().bytes = CodeCache::DISK_BUDGET_BYTES as u64;
        assert_eq!(evict(&mut records).len(), CodeCache::DISK_MAX_ENTRIES - 1);
        assert_eq!(records.len(), 1);
        assert!(records.contains_key(&id(0)));
    }

    fn response() -> (String, DecodedPayload, FetchTelemetry) {
        let url = Url::parse("https://example.test/script.js").unwrap();
        let source = format!("/*{}*/ function answer() {{ return 42 }}; globalThis.result = answer()", "x".repeat(CodeCache::DEFAULT_MIN_SOURCE_LEN));
        let mut net = FetchTelemetry::begin("GET", ResourceKind::Script { script_id: 1 });
        net.response_headers = vec![("Cache-Control".into(), "public, max-age=600".into()), ("Content-Type".into(), "text/javascript".into())];
        let payload = DecodedPayload::Bytes {
            bytes: source.as_bytes().to_vec(), headers: net.response_headers.clone(), content_type: Some("text/javascript".into()),
            final_url: url, status: 200, status_text: None, redirected: false, manual_redirect: false, same_origin_chain: true,
        };
        (source, payload, net)
    }

    #[test]
    fn only_public_direct_uncredentialed_scripts_are_eligible() {
        let (_, mut payload, mut net) = response();
        let cache = ScriptCache::new(None, sync_channel(1).0);
        assert!(cache.begin(Some(&Url::parse("https://example.test/").unwrap().origin())).is_none());
        let eligible = |payload: &DecodedPayload, net: &FetchTelemetry| cache.prepare((0, 0), payload, net).is_some();
        assert!(eligible(&payload, &net));
        for (header, value) in [("Cache-Control", "no-store"), ("Cache-Control", "private"),
            ("Cache-Control", "no-cache"), ("Set-Cookie", "a=1"), ("Vary", "*"), ("Vary", "Accept, Cookie")]
        {
            net.response_headers.push((header.into(), value.into()));
            assert!(!eligible(&payload, &net), "{header}: {value}");
            net.response_headers.pop();
        }
        for name in ["Cookie", "Authorization", "Proxy-Authorization"] {
            net.request_headers.push((name.into(), "a".into()));
            assert!(!eligible(&payload, &net));
            net.request_headers.pop();
        }
        if let DecodedPayload::Bytes { redirected, .. } = &mut payload { *redirected = true; }
        assert!(!eligible(&payload, &net));
    }

    #[test]
    fn encrypted_profile_reopens_and_warms_an_external_script() {
        struct TestProfile(PathBuf);
        impl Drop for TestProfile {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let mut random = [0; 16];
        crate::web_apis::system_random(&mut random).unwrap();
        let dir = std::env::temp_dir().join(format!("web-script-cache-{}", paged::base32(&random)));
        let plaintext = ScriptCache::new(Some(dir.clone()), sync_channel(1).0);
        assert!(plaintext.flush().is_err());
        assert!(!dir.exists(), "a missing encryption marker cannot create an unencrypted store");
        let _cleanup = TestProfile(dir.clone());
        let _encryption = paged::enable_encryption(&dir, [31; 32]).unwrap();
        let (source, payload, net) = response();
        let url = Url::parse("https://example.test/script.js").unwrap();
        let (wake, ready) = sync_channel(1);
        let visit = |cache: &Arc<ScriptCache>| {
            let mut transport = MockTransport::default();
            let mut answer = RawHttpResponse::new(200, source.as_bytes().to_vec());
            answer.headers = net.response_headers.clone();
            transport.insert("GET", &url, answer);
            let config = RuntimeConfig { script_cache: Some(cache.clone()), ..Default::default() };
            let mut page = PageSession::with_transport(Size::new(320., 200.), config, transport);
            page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
                html: "<script src=script.js></script><script>document.title = String(result)</script>".into() }, &mut FixedTextMeasurer);
            page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(1));
            assert_eq!(page.title(), "42");
        };
        {
            let cache = Arc::new(ScriptCache::new(Some(dir.clone()), wake));
            assert!(cache.begin(Some(&url.origin())).is_none(), "cold profile must not block a fetch");
            cache.flush().unwrap();
            visit(&cache);
            assert_eq!(cache.code.stats().misses, 1);
            assert!(ready.try_recv().is_ok());
            assert!(cache.index.lock().unwrap().records.is_empty(), "only the writer saves");
            cache.flush().unwrap();
            assert_eq!(cache.index.lock().unwrap().records.len(), 1);
        }
        // The retiring fetch pool can briefly own the profile. Reopen
        // only once the final owner has released the database.
        assert_eq!(ready.recv_timeout(Duration::from_secs(1)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        {
            let cache = Arc::new(ScriptCache::new(Some(dir.clone()), sync_channel(1).0));
            cache.flush().unwrap();
            assert_eq!(cache.code.stats().entries, 0, "opening is metadata only");
            visit(&cache);
            assert_eq!(cache.code.stats().disk_hits, 1, "the fetched script hydrated without recompiling");
            assert!(cache.index.lock().unwrap().pending.is_empty(), "a hit does not rewrite the bundle");
            let other = Url::parse("https://other.test/").unwrap().origin();
            let context = cache.begin(Some(&other)).unwrap();
            let permit = cache.prepare(context, &payload, &net).expect("a new partition");
            cache.clear(Some(&url.origin()));
            cache.compiled(&permit);
            assert!(cache.prepare(context, &payload, &net).is_none());
            cache.flush().unwrap();
            assert!(cache.index.lock().unwrap().records.is_empty(), "a late completion cannot undo a clear");
        }
    }
}
