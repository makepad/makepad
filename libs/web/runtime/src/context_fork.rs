#![forbid(unsafe_code)]

//! Commit snapshots and physical retention accounting. A profile's storage
//! owner publishes committed batches here and supplies extent identities.
use std::sync::Arc;
use std::collections::{BTreeMap, BTreeSet};
use crate::browser_host::BrowserContextId;
use makepad_web_net as net;
use makepad_web_net::origin::StorageNamespace;
use makepad_web_net::storage::paged;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkOptions {
    /// Optional cap on this fork's private overlay + materialized storage bytes.
    pub max_overlay_bytes: Option<u64>,
    /// Ephemeral forks may be terminated under hard disk/quota emergency to protect parent commits.
    pub ephemeral: bool,
    pub label: Option<String>,
}

impl Default for ForkOptions {
    fn default() -> Self {
        Self { max_overlay_bytes: None, ephemeral: true, label: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkBackingState {
    /// Reading parent immutable commit snapshot + child overlay/tombstones; holds parent pins.
    PinnedSnapshot,
    /// Maintenance worker copying remaining unmaterialized base keys/blobs/OPFS files while
    /// child continues serving reads from its original immutable view + overlay/tombstones.
    Materializing { bytes_copied: u64, bytes_total: u64 },
    /// Atomically swapped to independent materialized storage; zero parent pins held!
    Materialized,
    /// Destroyed or evicted under severe retention pressure.
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkReceipt {
    pub fork_context_id: BrowserContextId,
    pub parent_context_id: BrowserContextId,
    pub fork_namespace: StorageNamespace,
    pub boundary_seq: u64,
    pub backing_state: ForkBackingState,
    pub reserved_headroom_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PhysicalExtentKind {
    RetiredWalSegment { db_uuid: [u8; 16], wal_gen: u64 },
    ReaderPinnedPages { db_uuid: [u8; 16], min_tx_id: u64 },
    DeferredBlob { db_uuid: [u8; 16], blob_id: u64 },
    DeletedDbIncarnation { db_uuid: [u8; 16] },
    OpfsCoWVersion { file_id: u64, version: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkRetentionEntry {
    pub fork_context_id: BrowserContextId,
    pub backing_state: ForkBackingState,
    /// Physical bytes that become immediately reclaimable once this fork materializes or drops.
    pub reclaimable_bytes: u64,
    /// Private overlay + spill bytes owned exclusively by this fork.
    pub overlay_bytes: u64,
    pub ephemeral: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPressureReport {
    pub retired_wal_bytes: u64,
    pub reader_pinned_page_bytes: u64,
    pub deferred_blob_bytes: u64,
    pub deleted_incarnation_bytes: u64,
    pub opfs_cow_bytes: u64,
    pub fork_overlay_bytes: u64,
    /// Sum of deduplicated shared physical extents + all fork overlays (never double-counted!).
    pub total_retained_bytes: u64,
    pub profile_retention_budget_bytes: u64,
    /// Headroom strictly reserved for parent commits, WAL checkpoints, recovery, and fork materialization.
    pub reserved_parent_headroom_bytes: u64,
    pub available_for_new_forks_bytes: u64,
    pub holding_forks: Vec<ForkRetentionEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkAdmissionError {
    ParentNotFound,
    ParentDestroying,
    InsufficientRetentionHeadroom { required_bytes: u64, available_bytes: u64 },
    ResourcePressure(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionActionReport {
    pub started_materializations: Vec<BrowserContextId>,
    pub completed_materializations: Vec<BrowserContextId>,
    pub terminated_ephemeral_forks: Vec<BrowserContextId>,
    pub bytes_reclaimed: u64,
    pub new_forks_denied: bool,
}

/// Pure, deduplicated profile retention & fork-admission coordinator (`§4.3`).
/// One per profile. Extent holders are supplied by the WAL, blob and OPFS owners.
pub struct RetentionController {
    profile_quota_bytes: u64,
    free_disk_bytes: u64,
    reserved_parent_headroom_bytes: u64,
    min_fork_reserve_bytes: u64,
    high_watermark_pct: u8,
    boundary: u64,
    committed: BTreeMap<BrowserContextId, Snapshot>,
    no_space: bool,
    /// Each shared physical extent counted ONCE regardless of how many forks pin it.
    extents: BTreeMap<PhysicalExtentKind, (u64, BTreeSet<BrowserContextId>)>,
    forks: BTreeMap<BrowserContextId, ForkRecord>,
}

/// Keys include the store and its partition-qualified opaque key. Child
/// deletion is distinct from absence in an overlay.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StorageKey {
    IndexedDb(Vec<u8>),
    Cookies(Vec<u8>),
    LocalStorage(Vec<u8>),
    CacheStorage(Vec<u8>),
    Opfs(Vec<u8>),
}

type Entries = BTreeMap<StorageKey, Arc<[u8]>>;
type Snapshot = Arc<Entries>;

struct ForkRecord {
    base: Snapshot,
    overlay: BTreeMap<StorageKey, Option<Arc<[u8]>>>,
    overlay_bytes: u64,
    state: ForkBackingState,
    opts: ForkOptions,
}

impl ForkRecord {
    fn snapshot(&self) -> Snapshot {
        if self.overlay.is_empty() { return self.base.clone(); }
        let mut view = self.base.clone();
        RetentionController::apply(&mut view, self.overlay.clone());
        view
    }

    fn remaining_bytes(&self) -> u64 {
        self.base.iter().filter(|(k, _)| !self.overlay.contains_key(*k))
            .fold(0u64, |sum, (_, v)| sum.saturating_add(v.len() as u64))
    }
}

/// A worker can take an immutable view, copy without the profile lock, then
/// publish into the original fork. Overlay writes continue during the copy.
pub struct Materialization {
    fork: BrowserContextId,
    base: Snapshot,
    copied: Entries,
}

impl Materialization {
    pub fn copy_base(&mut self) {
        self.copied = self.base.iter().map(|(key, value)| (key.clone(), Arc::from(value.as_ref()))).collect();
    }
}

impl RetentionController {
    pub fn new(profile_quota_bytes: u64, free_disk_bytes: u64, reserved_parent_headroom_bytes: u64,
        min_fork_reserve_bytes: u64) -> Self {
        Self {
            profile_quota_bytes, free_disk_bytes, reserved_parent_headroom_bytes, min_fork_reserve_bytes,
            high_watermark_pct: 75, extents: BTreeMap::new(), forks: BTreeMap::new(),
            committed: BTreeMap::new(), boundary: 0, no_space: false,
        }
    }

    pub fn set_free_disk_bytes(&mut self, free: u64) {
        self.free_disk_bytes = free;
        self.no_space = free == 0;
    }

    /// Called by the maintenance worker when independent storage cannot grow.
    pub fn report_no_space(&mut self) { self.no_space = true; }

    /// Publish one atomic commit. Parent commits never consume fork admission
    /// credit. An extant snapshot keeps its immutable version of every value.
    pub fn commit(&mut self, ctx: BrowserContextId, changes: BTreeMap<StorageKey, Option<Arc<[u8]>>>)
        -> Result<u64, ForkAdmissionError> {
        let next = self.boundary.checked_add(1).ok_or(ForkAdmissionError::ResourcePressure(u64::MAX))?;
        if let Some(fork) = self.forks.get_mut(&ctx) {
            if fork.state == ForkBackingState::Terminated { return Err(ForkAdmissionError::ParentDestroying); }
            let mut size = fork.overlay_bytes;
            for (key, value) in &changes {
                let old = if fork.state == ForkBackingState::Materialized {
                    fork.base.get(key)
                } else {
                    fork.overlay.get(key).and_then(Option::as_ref)
                };
                size = size.saturating_sub(old.map_or(0, |v| v.len() as u64))
                    .saturating_add(value.as_ref().map_or(0, |v| v.len() as u64));
            }
            if fork.opts.max_overlay_bytes.is_some_and(|max| size > max) {
                return Err(ForkAdmissionError::ResourcePressure(size));
            }
            fork.overlay_bytes = size;
            if fork.state == ForkBackingState::Materialized {
                Self::apply(&mut fork.base, changes);
            } else {
                fork.overlay.extend(changes);
            }
        } else {
            Self::apply(self.committed.entry(ctx).or_default(), changes);
        }
        self.boundary = next;
        Ok(next)
    }

    fn apply(view: &mut Snapshot, changes: BTreeMap<StorageKey, Option<Arc<[u8]>>>) {
        let entries = Arc::make_mut(view);
        for (key, value) in changes {
            if let Some(v) = value { entries.insert(key, v); } else { entries.remove(&key); }
        }
    }

    pub fn read(&self, ctx: BrowserContextId, key: &StorageKey) -> Option<&[u8]> {
        if let Some(fork) = self.forks.get(&ctx) {
            if let Some(value) = fork.overlay.get(key) { return value.as_deref(); }
            return fork.base.get(key).map(AsRef::as_ref);
        }
        self.committed.get(&ctx)?.get(key).map(AsRef::as_ref)
    }

    /// The host validates parent liveness and allocates an unused child ID.
    pub fn admit_fork(&mut self, parent: BrowserContextId, child: BrowserContextId, opts: ForkOptions)
        -> Result<ForkReceipt, ForkAdmissionError> {
        if parent == child || self.forks.contains_key(&child) || self.committed.contains_key(&child) {
            return Err(ForkAdmissionError::ResourcePressure(child.0));
        }
        let available = self.report().available_for_new_forks_bytes;
        if self.no_space || available < self.min_fork_reserve_bytes {
            return Err(ForkAdmissionError::InsufficientRetentionHeadroom {
                required_bytes: self.min_fork_reserve_bytes, available_bytes: available,
            });
        }
        let base = if let Some(fork) = self.forks.get(&parent) {
            if fork.state == ForkBackingState::Terminated { return Err(ForkAdmissionError::ParentDestroying); }
            fork.snapshot()
        } else {
            self.committed.entry(parent).or_default().clone()
        };
        let state = ForkBackingState::PinnedSnapshot;
        self.forks.insert(child, ForkRecord { base, overlay: BTreeMap::new(), overlay_bytes: 0, state, opts });
        for (_, holders) in self.extents.values_mut() {
            if holders.contains(&parent) { holders.insert(child); }
        }
        Ok(ForkReceipt {
            fork_context_id: child, parent_context_id: parent, fork_namespace: StorageNamespace::transient(),
            boundary_seq: self.boundary, backing_state: state, reserved_headroom_bytes: self.reserved_parent_headroom_bytes,
        })
    }

    pub fn pin_extent(&mut self, extent: PhysicalExtentKind, bytes: u64, fork_id: BrowserContextId) -> bool {
        if !matches!(self.forks.get(&fork_id).map(|f| f.state),
            Some(ForkBackingState::PinnedSnapshot | ForkBackingState::Materializing { .. })) { return false; }
        let (size, holders) = self.extents.entry(extent).or_insert_with(|| (bytes, BTreeSet::new()));
        *size == bytes && holders.insert(fork_id)
    }

    pub fn report(&self) -> RetentionPressureReport {
        let budget = self.profile_quota_bytes.min(self.free_disk_bytes).saturating_sub(self.reserved_parent_headroom_bytes);
        let mut report = RetentionPressureReport {
            profile_retention_budget_bytes: budget,
            reserved_parent_headroom_bytes: self.reserved_parent_headroom_bytes,
            ..Default::default()
        };
        let mut exclusive = BTreeMap::<BrowserContextId, u64>::new();
        for (extent, &(size, ref holders)) in &self.extents {
            let category = match extent {
                PhysicalExtentKind::RetiredWalSegment { .. } => &mut report.retired_wal_bytes,
                PhysicalExtentKind::ReaderPinnedPages { .. } => &mut report.reader_pinned_page_bytes,
                PhysicalExtentKind::DeferredBlob { .. } => &mut report.deferred_blob_bytes,
                PhysicalExtentKind::DeletedDbIncarnation { .. } => &mut report.deleted_incarnation_bytes,
                PhysicalExtentKind::OpfsCoWVersion { .. } => &mut report.opfs_cow_bytes,
            };
            *category = category.saturating_add(size);
            report.total_retained_bytes = report.total_retained_bytes.saturating_add(size);
            if holders.len() == 1 {
                let held = exclusive.entry(*holders.first().unwrap()).or_default();
                *held = held.saturating_add(size);
            }
        }
        for (&id, fork) in &self.forks {
            if fork.state == ForkBackingState::Terminated { continue; }
            report.fork_overlay_bytes = report.fork_overlay_bytes.saturating_add(fork.overlay_bytes);
            report.holding_forks.push(ForkRetentionEntry {
                fork_context_id: id, backing_state: fork.state, reclaimable_bytes: exclusive.get(&id).copied().unwrap_or(0),
                overlay_bytes: fork.overlay_bytes, ephemeral: fork.opts.ephemeral,
            });
        }
        report.total_retained_bytes = report.total_retained_bytes.saturating_add(report.fork_overlay_bytes);
        report.available_for_new_forks_bytes = budget.saturating_sub(report.total_retained_bytes);
        report
    }

    pub fn plan_relief(&mut self) -> RetentionActionReport {
        let report = self.report();
        let budget = report.profile_retention_budget_bytes;
        let mut actions = RetentionActionReport {
            new_forks_denied: self.no_space || report.available_for_new_forks_bytes < self.min_fork_reserve_bytes,
            ..Default::default()
        };
        if u128::from(report.total_retained_bytes) * 100 < u128::from(budget) * u128::from(self.high_watermark_pct) {
            return actions;
        }
        let rank = |f: &&ForkRetentionEntry| (std::cmp::Reverse(f.reclaimable_bytes), f.fork_context_id);
        if !self.no_space {
            let mut candidates: Vec<_> = report.holding_forks.iter()
                .filter(|f| f.backing_state == ForkBackingState::PinnedSnapshot).collect();
            candidates.sort_unstable_by_key(rank);
            for entry in candidates {
                let fork = self.forks.get_mut(&entry.fork_context_id).unwrap();
                let bytes_total = fork.remaining_bytes();
                if fork.opts.max_overlay_bytes.is_some_and(|max| bytes_total.saturating_add(fork.overlay_bytes) > max) {
                    continue;
                }
                fork.state = ForkBackingState::Materializing { bytes_copied: 0, bytes_total };
                actions.started_materializations.push(entry.fork_context_id);
                return actions;
            }
        }
        if report.total_retained_bytes > budget {
            actions.new_forks_denied = true;
            if let Some(entry) = report.holding_forks.iter().filter(|f| f.ephemeral).min_by_key(rank) {
                self.terminate(entry.fork_context_id);
                actions.terminated_ephemeral_forks.push(entry.fork_context_id);
                actions.bytes_reclaimed = report.total_retained_bytes.saturating_sub(self.report().total_retained_bytes);
            }
        }
        actions
    }

    fn unpin(&mut self, id: BrowserContextId) -> Vec<PhysicalExtentKind> {
        let mut freed = Vec::new();
        self.extents.retain(|extent, (_, holders)| {
            if holders.remove(&id) && holders.is_empty() { freed.push(*extent); return false; }
            true
        });
        freed
    }

    pub fn materialization(&self, id: BrowserContextId) -> Result<Materialization, ForkAdmissionError> {
        let fork = self.forks.get(&id).ok_or(ForkAdmissionError::ParentNotFound)?;
        if !matches!(fork.state, ForkBackingState::Materializing { .. }) {
            return Err(ForkAdmissionError::ParentDestroying);
        }
        Ok(Materialization { fork: id, base: fork.base.clone(), copied: BTreeMap::new() })
    }

    /// The latest overlay wins, including tombstones written during copying.
    pub fn publish(&mut self, work: Materialization) -> Result<Vec<PhysicalExtentKind>, ForkAdmissionError> {
        let id = work.fork;
        let fork = self.forks.get_mut(&id).ok_or(ForkAdmissionError::ParentNotFound)?;
        if !matches!(fork.state, ForkBackingState::Materializing { .. }) || !Arc::ptr_eq(&fork.base, &work.base) {
            return Err(ForkAdmissionError::ParentDestroying);
        }
        let size = fork.remaining_bytes().saturating_add(fork.overlay_bytes);
        if work.copied.len() != work.base.len() || fork.opts.max_overlay_bytes.is_some_and(|max| size > max) {
            return Err(ForkAdmissionError::ResourcePressure(size));
        }
        let mut base = Arc::new(work.copied);
        Self::apply(&mut base, std::mem::take(&mut fork.overlay));
        fork.base = base;
        fork.overlay_bytes = size;
        fork.state = ForkBackingState::Materialized;
        Ok(self.unpin(id))
    }

    /// Convenience for a storage owner already running on its maintenance worker.
    pub fn finish_materialization(&mut self, id: BrowserContextId) -> Result<Vec<PhysicalExtentKind>, ForkAdmissionError> {
        let mut work = self.materialization(id)?;
        work.copy_base();
        self.publish(work)
    }

    pub fn terminate(&mut self, id: BrowserContextId) -> Vec<PhysicalExtentKind> {
        self.committed.remove(&id);
        if let Some(fork) = self.forks.get_mut(&id) {
            fork.state = ForkBackingState::Terminated;
            fork.base = Snapshot::default();
            fork.overlay.clear();
            fork.overlay_bytes = 0;
        }
        self.unpin(id)
    }
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

/// Dynamic HSTS belongs to the namespace. Only this store lives on its
/// filesystem, so a fork can recover its last strictly committed generation
/// without copying other network state or reconstructing expiration times.
pub(crate) struct ProfileHsts {
    fs: paged::FaultInjectingFs,
    rules: net::HstsStore,
}

impl ProfileHsts {
    pub(crate) fn open(parent: Option<&Self>) -> Result<Arc<Self>, crate::HostError> {
        let fs = parent.map(|policy| policy.fs.power_cut()).unwrap_or_default();
        fs.trace(false);
        let rules = paged::Profile::open(Arc::new(fs.clone())).and_then(|owner| net::HstsStore::open(&owner))
            .map_err(|e| crate::HostError::ResourcePressure(format!("HSTS profile: {e}")))?;
        Ok(Arc::new(Self { fs, rules }))
    }

    pub(crate) fn upgrade_cached(&self, url: &net::Url) -> Option<net::Url> {
        net::HstsStore::preload_upgrade(url).or_else(|| self.rules.upgrade_cached(url, now_seconds()))
    }

    pub(crate) fn transport(self: &Arc<Self>, network: Arc<dyn net::NetTransport>) -> Arc<dyn net::NetTransport> {
        Arc::new(HstsTransport { policy: self.clone(), network })
    }
}

struct HstsTransport {
    policy: Arc<ProfileHsts>,
    network: Arc<dyn net::NetTransport>,
}

impl HstsTransport {
    fn redirect(&self, url: &net::Url) -> Option<net::Headers> {
        let secure = net::HstsStore::preload_upgrade(url).or_else(|| self.policy.rules.upgrade(url, now_seconds()))?;
        Some(vec![("Location".into(), secure.as_str().into()), ("Cache-Control".into(), "no-store".into())])
    }

    fn observe(&self, url: &net::Url, headers: &net::Headers) {
        if let Err(e) = self.policy.rules.observe(url, headers, now_seconds()) {
            eprintln!("HSTS observation failed: {e}");
        }
    }
}

impl net::NetTransport for HstsTransport {
    fn round_trip(&self, req: &net::RawHttpRequest, limits: &net::NetLimits)
        -> Result<net::RawHttpResponse, net::NetError> {
        if let Some(headers) = self.redirect(&req.url) {
            let mut response = net::RawHttpResponse::new(307, []);
            response.headers = headers;
            return Ok(response);
        }
        let response = self.network.round_trip(req, limits)?;
        self.observe(&req.url, &response.headers);
        Ok(response)
    }

    fn round_trip_stream(&self, req: net::StreamRequest, cancel: net::CancelToken)
        -> Result<net::StreamResponse, net::NetError> {
        if cancel.is_cancelled() { return Err(net::NetError::Aborted); }
        if let Some(headers) = self.redirect(&req.url) {
            let head = net::StreamHead { status: 307, status_text: None, headers, peer_ip: None };
            let (writer, body) = net::IncomingBody::pipe(req.window, cancel)?;
            writer.finish(Vec::new())?;
            return Ok(net::StreamResponse { head, body });
        }
        let url = req.url.clone();
        let response = self.network.round_trip_stream(req, cancel)?;
        self.observe(&url, &response.head.headers);
        Ok(response)
    }
}

/// Host-only pins for the live stores. The fork gets its own directory tree
/// and independently writable store handles. No path or pin crosses IPC.
pub(crate) struct ContextForkManifest {
    pub idb: makepad_web_idb::IdbPinId,
    pub files: Vec<crate::opfs_store::OpfsSnapshotEntry>,
    _parent_store: Arc<crate::opfs_store::OpfsStore>,
}

impl ContextForkManifest {
    pub(crate) fn capture(
        broker: &makepad_web_idb::IdbBroker, parent: &Arc<crate::ProfileId>, child: &Arc<crate::ProfileId>,
        source: &crate::HostServiceBundle, dest: &mut crate::HostServiceBundle, hosts: &BTreeSet<String>,
    ) -> Result<Self, crate::HostError> {
        let failure = |e| crate::HostError::ResourcePressure(format!("IndexedDB snapshot: {e:?}"));
        let cache = source.shared_cache_storage.fork()
            .map_err(|e| crate::HostError::ResourcePressure(format!("CacheStorage snapshot: {e:?}")))?;
        let (_, store) = crate::opfs_store::profile_storage(parent);
        let (opfs, files) = store.fork().map_err(|e| crate::HostError::ResourcePressure(e.message()))?;
        let pin = broker.pin_snapshot(parent.0).map_err(failure)?;
        dest.shared_idb = broker.fork_namespace(pin, child.0).map_err(|e| {
            let _ = broker.unpin_snapshot(pin);
            failure(e)
        })?;
        dest.shared_cache_storage = Arc::new(cache);
        dest.shared_storage = source.shared_storage.as_ref().map(|area| Arc::new(area.fork(parent.0, child.0)));
        dest.shared_cookies = source.shared_cookies.as_ref().map(|jar| Arc::new(copy_jar(jar, hosts)));
        let _attached = crate::opfs_store::attach_profile_opfs(child, opfs);
        Ok(Self { idb: pin, files, _parent_store: store })
    }
}

fn copy_jar(source: &makepad_web_net::SharedCookieJar, hosts: &BTreeSet<String>) -> makepad_web_net::SharedCookieJar {
    use makepad_web_net::{CookieJar, SharedCookieJar, Url};
    let now = now_seconds();
    let jar = source.lock().unwrap_or_else(|e| e.into_inner());
    let mut copy = CookieJar::from_persistent_json(&jar.to_persistent_json(now), now);
    // Session cookies deliberately never appear in the persistence format.
    // Revalidate them through the ordinary HTTP parser, preserving CHIPS.
    for host in hosts {
        let Ok(url) = Url::parse(&format!("https://{host}/")) else { continue };
        for cookie in jar.cookies_for_host(host).into_iter().filter(|c| c.expires.is_none()) {
            let mut field = format!("{}={}; Path={}; SameSite={:?}", cookie.name, cookie.value, cookie.path, cookie.same_site);
            if !cookie.host_only { field.push_str(&format!("; Domain={}", cookie.domain)); }
            if cookie.secure { field.push_str("; Secure"); }
            if cookie.http_only { field.push_str("; HttpOnly"); }
            let top = if let Some(partition) = cookie.partition_key {
                let Ok(site) = Url::parse(&partition) else { continue };
                field.push_str("; Partitioned");
                site.origin()
            } else { url.origin() };
            copy.set_from_response_for_site(&url, &field, true, &top);
        }
    }
    SharedCookieJar::new(copy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::{SharedCookieJar, Url};

    #[test]
    fn w2a_context_fork_retains_hsts_and_isolates_revocation() {
        let origin = Url::parse("https://a.test/").unwrap();
        let child = Url::parse("http://sub.a.test/").unwrap();
        let mut network = net::MockTransport::default();
        let mut response = net::RawHttpResponse::new(200, []);
        response.headers.push(("Strict-Transport-Security".into(), "max-age=600; includeSubDomains".into()));
        network.insert("GET", &origin, response);
        let parent = ProfileHsts::open(None).unwrap();
        let transport = parent.transport(Arc::new(network));
        let request = net::RawHttpRequest { method: "GET".into(), url: origin.clone(), headers: Vec::new(), body: Vec::new() };
        assert_eq!(transport.round_trip(&request, &Default::default()).unwrap().status, 200);
        let fork = ProfileHsts::open(Some(&parent)).unwrap();
        assert_eq!(fork.upgrade_cached(&child).unwrap().to_string(), "https://sub.a.test/");
        parent.rules.observe(&origin, &vec![("Strict-Transport-Security".into(), "max-age=0".into())], now_seconds()).unwrap();
        assert!(parent.upgrade_cached(&child).is_none());
        let transport = fork.transport(Arc::new(net::MockTransport::default()));
        let mut reply = transport.round_trip_stream(net::StreamRequest::new("GET", child), net::CancelToken::new()).unwrap();
        assert_eq!(reply.head.status, 307);
        assert_eq!(reply.head.headers[0].1, "https://sub.a.test/");
        assert!(reply.body.next_chunk().unwrap().is_none());
    }

    #[test]
    fn w2a_context_fork_preserves_session_and_persistent_cookies_and_rekeys_storage() {
        let jar = SharedCookieJar::default();
        let url = Url::parse("https://a.test/").unwrap();
        {
            let mut cookies = jar.lock().unwrap();
            assert!(cookies.set_cookie(&url, "token=a; Secure; HttpOnly; SameSite=Strict; Path=/"));
            assert!(cookies.set_cookie(&url, "long=b; Max-Age=600; Path=/"));
        }
        let fork = copy_jar(&jar, &BTreeSet::from(["a.test".into()]));
        let mut copied = fork.lock().unwrap();
        assert_eq!(copied.len(), 2);
        assert!(copied.cookie_header(&url).contains("token=a"));
        assert!(!copied.cookie_header_for_js(&url).contains("token=a"));
        copied.clear();
        assert_eq!(jar.lock().unwrap().len(), 2);

        let area = crate::OriginStorage::new();
        let parent = StorageNamespace::Transient(1);
        let child = StorageNamespace::Transient(2);
        let key = |n: u128| format!("transient {n:032x}\nhttps://a.test");
        for n in [1, 3] {
            area.lock().unwrap().entry(key(n)).or_default().insert("name".into(), n.to_string());
        }
        let snapshot = area.fork(parent, child);
        assert_eq!(snapshot.lock().unwrap().len(), 1);
        assert_eq!(snapshot.lock().unwrap()[&key(2)]["name"], "1");
        snapshot.lock().unwrap().clear();
        assert_eq!(area.lock().unwrap().len(), 2);
    }
}
