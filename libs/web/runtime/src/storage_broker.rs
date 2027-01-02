#![forbid(unsafe_code)]
//! A document's synchronous Storage endpoint. The browser binds the endpoint to a
//! committed origin, the top-level site and the tab's session store. Requests can
//! select the local or session area, but cannot select a partition or a different tab.
use crate::{DevToolsStorageKind as Kind, DocumentPrincipal, OriginStorage};
use makepad_web_net::origin::{ProfileTag, StorageKey, StorageNamespace, StoragePartition};
use makepad_web_net::{Origin, Url};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use makepad_web_idb::{IdbClient, IdbEngine, IdbError, IdbGrant, IdbSubscription};

#[derive(Debug)]
pub(crate) enum StorageOp {
    Get(String), Key(usize), Length, Set(String, String), Remove(String), Clear, Entries,
}

#[derive(Debug, PartialEq)]
pub(crate) enum StorageValue {
    Text(Option<String>), Length(usize), Changed(bool), Entries(Vec<(String, String)>),
}

#[derive(Debug, PartialEq)]
pub(crate) enum StorageError { Denied, Quota }

impl StorageOp {
    pub(crate) fn apply(self, map: &mut BTreeMap<String, String>, quota: usize, bytes: &mut Option<usize>) -> Result<StorageValue, StorageError> {
        Ok(match self {
            Self::Get(key) => StorageValue::Text(map.get(&key).cloned()),
            Self::Key(index) => StorageValue::Text(map.keys().nth(index).cloned()),
            Self::Length => StorageValue::Length(map.len()),
            Self::Entries => StorageValue::Entries(map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            Self::Set(key, value) => {
                let old = map.get(&key);
                let changed = old != Some(&value);
                if changed {
                    let used = bytes.unwrap_or_else(|| map.iter().map(|(k, v)| k.len() + v.len()).sum());
                    let previous = old.map_or(0, |v| key.len() + v.len());
                    let next = (used - previous).saturating_add(key.len()).saturating_add(value.len());
                    if next > quota { return Err(StorageError::Quota); }
                    map.insert(key, value);
                    *bytes = Some(next);
                }
                StorageValue::Changed(changed)
            }
            Self::Remove(key) => {
                let old = map.remove(&key);
                if let (Some(used), Some(value)) = (bytes, &old) { *used -= key.len() + value.len(); }
                StorageValue::Changed(old.is_some())
            }
            Self::Clear => {
                let changed = !map.is_empty();
                map.clear();
                *bytes = Some(0);
                StorageValue::Changed(changed)
            }
        })
    }
}

/// The live part of the authority. Origin and namespace live only in the
/// typed partition, and no document or process ID goes into a disk key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LiveDocument {
    context_id: u64,
    frame_id: u64,
    doc_incarnation: u64,
    process_incarnation: u64,
}

impl From<&DocumentPrincipal> for LiveDocument {
    fn from(p: &DocumentPrincipal) -> Self {
        Self { context_id: p.context_id, frame_id: p.frame_id,
            doc_incarnation: p.doc_incarnation, process_incarnation: p.process_incarnation }
    }
}

pub(crate) struct StorageObserver {
    pub wire: u64,
    pub url: String,
    pub origin: String,
    pub tx: std::sync::mpsc::Sender<crate::SiteCommand>,
    pub wake: crate::WakeFn,
}

impl std::fmt::Debug for StorageObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StorageObserver").field(&self.wire).finish()
    }
}

#[derive(Debug)]
struct BoundArea {
    idb: std::sync::OnceLock<IdbGrant>,
    observer: std::sync::OnceLock<Arc<StorageObserver>>,
    partition: StoragePartition,
    owner: Option<LiveDocument>,
    key: String,
    local: Arc<OriginStorage>,
    session: Arc<OriginStorage>,
    quota: usize,
}

/// Browser ownership of a grant. Dropping it revokes subsequent renderer requests.
pub struct StorageGrant(Arc<BoundArea>);

pub(crate) type Exchange = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, StorageError> + Send + Sync>;

struct Remote {
    key: StorageKey,
    exchange: Exchange,
    idb: Arc<IdbEngine>,
    caches: Arc<crate::CacheStorageHub>,
    opfs: Exchange,
}

#[derive(Clone)]
pub struct StorageClient(Weak<BoundArea>, Option<Arc<Remote>>);

impl std::fmt::Debug for StorageClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageClient").field("origin", &self.origin()).finish_non_exhaustive()
    }
}

impl StorageGrant {
    /// Compatibility for embedders whose stores already belong to a single
    /// profile. Keep their version-1 keys readable until profile migration.
    pub fn for_document(top: &Url, document: &Url, local: Arc<OriginStorage>, session: Arc<OriginStorage>, quota: usize) -> Option<Self> {
        let namespace = match local.path().and_then(|path| path.parent()) {
            Some(root) => StorageNamespace::Persistent(ProfileTag::from_root(root)),
            None => StorageNamespace::transient(),
        };
        Self::for_context(namespace, top, document, local, session, quota)
    }

    pub(crate) fn for_context(namespace: StorageNamespace, top: &Url, document: &Url,
        local: Arc<OriginStorage>, session: Arc<OriginStorage>, quota: usize) -> Option<Self> {
        let partition = namespace.storage_partition(&top.origin(), &document.origin())?;
        Some(Self::bind(partition, None, local, session, quota))
    }

    pub(crate) fn bind_broker(&self, broker: &makepad_web_idb::IdbBroker, context: u64) -> Result<(), IdbError> {
        let grant = broker.grant_for_context(&self.0.partition, context)?;
        self.0.idb.set(grant).map_err(|_| IdbError::InvalidStateError)
    }

    /// Only the browser issues a grant, from the committed principal and
    /// top-level origin. Renderer messages carry neither a profile nor a key.
    pub fn for_principal(top: &Origin, principal: &DocumentPrincipal, local: Arc<OriginStorage>,
        session: Arc<OriginStorage>, quota: usize) -> Option<Self> {
        let partition = principal.storage_partition(top)?;
        if matches!(partition.namespace(), StorageNamespace::Transient(_)) && (local.path().is_some() || session.path().is_some()) {
            return None;
        }
        Some(Self::bind(partition, Some(principal.into()), local, session, quota))
    }

    fn bind(partition: StoragePartition, owner: Option<LiveDocument>, local: Arc<OriginStorage>,
        session: Arc<OriginStorage>, quota: usize) -> Self {
        let area = partition.key().to_string();
        let key = match (owner, partition.namespace()) {
            (None, _) => area,
            (_, StorageNamespace::Persistent(ProfileTag(tag))) => format!("profile {tag:032x}\n{area}"),
            (_, StorageNamespace::Transient(id)) => format!("transient {id:032x}\n{area}"),
        };
        Self(Arc::new(BoundArea { idb: Default::default(), observer: Default::default(), partition, owner, key, local, session, quota }))
    }

    /// Registers the trusted placement. The renderer cannot choose a recipient,
    /// the area being observed, or the origin of the resulting event.
    pub fn observe(&self, wire: u64, url: &Url, tx: std::sync::mpsc::Sender<crate::SiteCommand>, wake: crate::WakeFn) {
        if self.origin() != &url.origin() { return; }
        self.0.observer.get_or_init(|| {
            let observer = Arc::new(StorageObserver { wire, url: url.to_string(), origin: self.origin().to_string(), tx, wake });
            self.0.local.observe(&self.0.key, &observer);
            observer
        });
    }

    /// Only a profile owner may bind the IDB endpoint. It takes its key
    /// directly from this grant, never from a renderer request.
    pub fn bind_idb(&self, engine: Arc<IdbEngine>) -> Result<(), IdbError> {
        let grant = IdbGrant::new(engine, &self.0.partition)?;
        self.0.idb.set(grant).map_err(|_| IdbError::InvalidStateError)
    }

    pub fn origin(&self) -> &Origin { self.0.partition.origin() }

    pub fn partition(&self) -> &StoragePartition { &self.0.partition }

    /// Revalidate the live document before handing its endpoint to a new consumer.
    pub fn client_for(&self, top: &Origin, principal: &DocumentPrincipal) -> Option<StorageClient> {
        (self.0.owner == Some(principal.into()) && principal.storage_partition(top)? == self.0.partition)
            .then(|| StorageClient(Arc::downgrade(&self.0), None))
    }

    /// Compatibility endpoint for `for_document`. A principal-bound grant
    /// requires `client_for` and gives no access through this path.
    pub fn client(&self) -> StorageClient {
        StorageClient(if self.0.owner.is_none() { Arc::downgrade(&self.0) } else { Weak::new() }, None)
    }
}

impl StorageClient {
    pub(crate) fn remote(key: StorageKey, exchange: Exchange, idb_exchange: Exchange, cache_exchange: Exchange, opfs: Exchange) -> Self {
        let client = IdbClient::new(key.clone(), Arc::new(move |bytes| {
            idb_exchange(bytes).map_err(|_| IdbError::UnknownError)
        }));
        let idb = IdbEngine::from_client(client, Default::default());
        let caches = Arc::new(crate::CacheStorageHub::remote(key.origin().to_string(), cache_exchange));
        Self(Weak::new(), Some(Arc::new(Remote { key, exchange, idb, caches, opfs })))
    }

    pub(crate) fn remote_profile(&self, id: &crate::ProfileId) -> Option<Arc<crate::ProfileId>> {
        let remote = self.1.as_ref()?;
        Some(crate::opfs_store::remote_profile(id, remote.key.origin().to_string(), remote.opfs.clone()))
    }

    pub(crate) fn remote_cache(&self) -> Option<Arc<crate::CacheStorageHub>> {
        Some(self.1.as_ref()?.caches.clone())
    }

    pub(crate) fn bound_idb(&self) -> Option<Arc<IdbEngine>> {
        if let Some(remote) = &self.1 { return Some(remote.idb.clone()); }
        self.0.upgrade()?.idb.get()?.client().ok()
    }

    pub(crate) fn idb_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Option<IdbSubscription> {
        self.0.upgrade()?.idb.get()?.watch_peer(wake)
    }

    pub(crate) fn dispatch_idb(&self, bytes: Vec<u8>,
        deliver: impl FnOnce(Result<Vec<u8>, IdbError>) + Send + 'static) -> Result<(), StorageError> {
        let area = self.0.upgrade().ok_or(StorageError::Denied)?;
        area.idb.get().ok_or(StorageError::Denied)?.dispatch(bytes, deliver).map_err(|_| StorageError::Denied)
    }

    pub(crate) fn exchange(&self, bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        if let Some(remote) = &self.1 { return (remote.exchange)(bytes); }
        self.0.upgrade().ok_or(StorageError::Denied)?.exchange(bytes)
    }

    /// Validate once at commit, including for readers outside the JS Storage
    /// API. A disconnected endpoint denies access instead of falling back to
    /// an unbrokered store. Hosted frames take their top site from the broker.
    pub(crate) fn restrict_to_document(&mut self, namespace: StorageNamespace, origin: &Origin, embedded: bool) {
        if self.1.as_ref().is_some_and(|remote| remote.key.origin() != origin) { self.1 = None; }
        let Some(area) = self.0.upgrade() else { return };
        if area.owner.is_some() && (area.partition.namespace() != namespace || area.partition.origin() != origin
            || !embedded && area.partition.key().is_third_party()) {
            self.0 = Weak::new();
        }
    }

    pub(crate) fn origin(&self) -> Option<Origin> {
        if let Some(remote) = &self.1 { return Some(remote.key.origin().clone()); }
        Some(self.0.upgrade()?.partition.origin().clone())
    }

    pub(crate) fn allows(&self, origin: &Origin) -> bool {
        self.origin().as_ref() == Some(origin)
    }

    pub(crate) fn key(&self) -> Option<StorageKey> {
        if let Some(remote) = &self.1 { return Some(remote.key.clone()); }
        Some(StorageKey::from(&self.0.upgrade()?.partition))
    }

    pub(crate) fn partition_key(&self, origin: &Origin) -> Option<StorageKey> {
        self.key().filter(|key| key.origin() == origin)
    }

    pub(crate) fn request(&self, origin: &Origin, kind: Kind, op: StorageOp) -> Result<StorageValue, StorageError> {
        use crate::site_wire::codec::{encode_storage_request, decode_storage_reply};
        if !self.allows(origin) { return Err(StorageError::Denied); }
        let bytes = encode_storage_request(origin.clone(), kind, op).map_err(|_| StorageError::Denied)?;
        let reply = self.exchange(&bytes)?;
        decode_storage_reply(&reply).map_err(|_| StorageError::Denied)?
    }
}

impl BoundArea {
    fn exchange(&self, bytes: &[u8]) -> Result<Vec<u8>, StorageError> {
        use crate::site_wire::codec::{decode_storage_request, encode_storage_reply};
        let (origin, kind, op) = decode_storage_request(bytes).map_err(|_| StorageError::Denied)?;
        let result = if &origin == self.partition.origin() {
            let store = if kind == Kind::Local { &self.local } else { &self.session };
            let source = if kind == Kind::Local { self.observer.get() } else { None };
            store.access_from(&self.key, op, self.quota, source)
        } else { Err(StorageError::Denied) };
        encode_storage_reply(result).map_err(|_| StorageError::Denied)
    }
}

impl crate::js_host::WebHost {
    /// Hosted frames inherit their top-level site from the browser's grant.
    pub(crate) fn storage_key(&self, origin: &Origin) -> Option<StorageKey> {
        if let Some(client) = &self.config.storage_client { return client.partition_key(origin); }
        if let Some(creator) = self.config.worker_scope.as_ref().and_then(|s| s.creator.as_ref()) {
            return creator.partition.as_ref().filter(|key| key.origin() == origin).cloned();
        }
        StorageKey::from_origins(&self.page.origin, origin)
    }

    /// A popup is hosted by its opener but has a top-level storage partition of its own.
    pub(crate) fn context_storage_key(&self, context: Option<makepad_web_dom::NodeId>, origin: &Origin) -> Option<StorageKey> {
        use crate::frame_proxy::{context_doc, top_context_of};
        let top = context_doc(self, top_context_of(self, context)).unwrap_or(self.page.doc);
        // A service worker serves every page of the origin that registered it.
        if top == self.page.doc && self.sub.sw_cache.scope.is_none() { self.storage_key(origin) }
        else { StorageKey::from_origins(&self.document_origin(top), origin) }
    }

    pub(crate) fn storage_request(&mut self, doc: Option<makepad_web_dom::NodeId>, kind: Kind, op: StorageOp)
        -> Result<StorageValue, StorageError> {
        let origin = doc.map_or_else(|| self.page.origin.clone(), |doc| self.document_origin(doc));
        let quota = self.config.storage_quota_bytes;
        if let Origin::Tuple { .. } = origin {
            if let Some(client) = &self.config.storage_client { return client.request(&origin, kind, op); }
            let key = self.storage_key(&origin).ok_or(StorageError::Denied)?;
            let store = if kind == Kind::Local { &self.local_storage } else { &self.session_storage };
            store.access(&key.to_string(), op, quota)
        } else {
            let which = usize::from(kind == Kind::Session);
            let map = match doc {
                Some(d) => self.frames.opaque_storage.entry((d, which)).or_default(),
                None => &mut self.opaque_storage[which],
            };
            op.apply(map, quota, &mut None)
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_and_local_clients_keep_the_granted_storage_and_idb_partition() {
        let frame = Url::parse("https://widget.test:8443/").unwrap();
        let origin = frame.origin();
        let local = Arc::default();
        let engine = Arc::new(IdbEngine::default());
        let grants = ["https://widget.test/", "https://sub.news.test/", "https://shop.test/"].map(|site| {
            let top = Url::parse(site).unwrap();
            let grant = StorageGrant::for_document(&top, &frame, Arc::clone(&local), Arc::default(), 64).unwrap();
            grant.bind_idb(engine.clone()).unwrap();
            grant
        });
        for (index, grant) in grants.iter().enumerate() {
            let host = grant.client();
            let key = host.partition_key(&origin).unwrap();
            let placement = StorageKey::parse(&key.to_string()).unwrap();
            let storage = host.clone();
            let idb = Arc::downgrade(&grant.0);
            let denied: Exchange = Arc::new(|_| Err(StorageError::Denied));
            let remote = StorageClient::remote(placement, Arc::new(move |bytes| storage.exchange(bytes)),
                Arc::new(move |bytes| idb.upgrade().ok_or(StorageError::Denied)?.idb.get().unwrap()
                    .exchange(bytes).map_err(|_| StorageError::Denied)), denied.clone(), denied);
            assert_eq!(remote.partition_key(&origin), Some(key.clone()));
            let get = || StorageOp::Get("k".into());
            assert_eq!(host.request(&origin, Kind::Local, get()), Ok(StorageValue::Text(None)));
            let value = index.to_string();
            let set = StorageOp::Set("k".into(), value.clone());
            assert_eq!(remote.request(&origin, Kind::Local, set), Ok(StorageValue::Changed(true)));
            assert_eq!(host.request(&origin, Kind::Local, get()), Ok(StorageValue::Text(Some(value))));
            for client in [&host, &remote] {
                let db = client.bound_idb().unwrap();
                for other in &grants {
                    let requested = other.partition().key();
                    let result = db.open(requested, "db", None);
                    if requested == &key { db.cancel_open(result.unwrap()); }
                    else { assert_eq!(result, Err(IdbError::SecurityError)); }
                }
            }
        }
    }

    #[test]
    fn broker_checks_the_bound_origin_and_revokes_a_closed_endpoint() {
        let local = Arc::default();
        let top = Url::parse("https://site-a.test/").unwrap();
        let child = Url::parse("https://embed.test/").unwrap();
        let grant = StorageGrant::for_document(&top, &child, Arc::clone(&local), Arc::default(), 64).unwrap();
        let client = grant.client();
        assert_eq!(client.partition_key(&top.origin()), None);
        assert_eq!(client.partition_key(&child.origin()), StorageKey::from_origins(&top.origin(), &child.origin()));
        assert_eq!(client.request(&top.origin(), Kind::Local, StorageOp::Set("k".into(),"v".into())), Err(StorageError::Denied));
        assert!(local.lock().unwrap().is_empty());
        assert_eq!(client.request(&child.origin(), Kind::Local, StorageOp::Set("k".into(),"v".into())), Ok(StorageValue::Changed(true)));
        drop(grant);
        assert_eq!(client.partition_key(&child.origin()), None);
        assert_eq!(client.request(&child.origin(), Kind::Local, StorageOp::Get("k".into())), Err(StorageError::Denied));
    }
}
