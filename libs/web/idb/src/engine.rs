#![forbid(unsafe_code)]
use crate::storage_iface::OriginStore;
use crate::{
    DbMetadata, IdbError, IdbKvBackend, IdbLimits, IdbName, IdbStorageProvider, StorageKey,
    TransactionState, TxMode,
};
use makepad_web_net::Origin;
use makepad_web_paged_store::{FaultInjectingFs, Profile as PagedProfile, ProfileConfig, StdFs, StorageFs};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};

pub enum OpenResult {
    Pending,
    Blocked { old_version: u64, new_version: Option<u64> },
    Opened { connection: u64, metadata: DbMetadata },
    Upgrade { connection: u64, old_version: u64, tx: TransactionState },
    Deleted { old_version: u64 },
}

/// One database of a shard, with the store that holds it.
#[derive(Clone)]
struct Database {
    name: Arc<IdbName>,
    store: Arc<dyn IdbKvBackend>,
}

impl Database {
    fn current_schema(&self, scope: &[IdbName]) -> Result<DbMetadata, IdbError> {
        let metadata = self.store.snapshot()?.metadata(&self.name)?.ok_or(IdbError::InvalidStateError)?;
        if scope.iter().any(|name| !metadata.stores.contains_key(name)) {
            return Err(IdbError::NotFoundError);
        }
        Ok(metadata)
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Open(Option<u64>),
    Delete,
}

struct Change {
    old: u64,
    new: Option<u64>,
    // A notice remains outstanding until its synchronous versionchange handler has returned.
    // false = awaiting delivery; true = delivered, awaiting acknowledgment.
    notices: BTreeMap<u64, bool>,
    /// The events are over and a connection stayed open: `blocked` fires even if that one closes
    /// before the request is polled again.
    blocked_due: bool,
    blocked_sent: bool,
}

#[derive(PartialEq, Eq)]
enum OpenPhase { Waiting, Reading, Deleting }

struct OpenJob {
    db: Arc<IdbName>,
    operation: Operation,
    change: Option<Change>,
    phase: OpenPhase,
    cancelled: bool,
}

struct Connection {
    db: Database,
    closing: bool,
    upgrading: bool,
}

struct TxJob {
    db: Database,
    connection: u64,
    scope: Arc<[IdbName]>,
    mode: TxMode,
    running: bool,
    wake_on_start: bool,
}

impl TxJob {
    fn conflicts_with(&self, other: &Self) -> bool {
        if self.db.name != other.db.name {
            return false;
        }
        match (self.mode, other.mode) {
            // A retry can reach the worker before an older reader's pending
            // reply. Readers with identical eligibility start in connection
            // order, then run concurrently.
            (TxMode::ReadOnly, TxMode::ReadOnly) =>
                !other.running && self.connection == other.connection && self.scope == other.scope,
            // A reader needs a consistent view only of the stores in its scope.
            // Both scopes were sorted and deduplicated at enqueue time.
            (TxMode::ReadOnly, _) | (_, TxMode::ReadOnly) => {
                self.scope.iter().any(|name| other.scope.binary_search(name).is_ok())
            }
            // Writers commit the entire metadata snapshot, including key generators.
            _ => true,
        }
    }
}

type Wake = Arc<dyn Fn() + Send + Sync>;
/// Each subscriber with the shard it watches; `None` watches all of them.
type Subscribers = Mutex<BTreeMap<u64, (Option<u64>, Wake)>>;

/// The connections, requests and transactions of one storage key. Nothing here is shared with
/// another key but the list of subscribers, which is locked only to copy it.
pub(crate) struct Shard {
    key: StorageKey,
    index: u64,
    state: Mutex<Registry>,
    /// Only the first opening of this storage key may need to recover files.
    store: Mutex<Option<Arc<dyn IdbKvBackend>>>,
    /// Commits and deletes share this gate. Only a profile snapshot needs it exclusively.
    snapshot_gate: Arc<RwLock<()>>,
    subscribers: Arc<Subscribers>,
}

/// Tickets and connections carry their shard's index above this bit, so each finds its shard.
const SHARD_SHIFT: u32 = 40;

impl Shard {
    fn notify(&self) {
        let subscribers = self.subscribers.lock().unwrap();
        let watching = subscribers.values().filter(|(shard, _)| shard.is_none_or(|index| index == self.index));
        let callbacks: Vec<_> = watching.map(|(_, wake)| wake.clone()).collect();
        drop(subscribers);
        for callback in callbacks {
            callback();
        }
    }
}

#[derive(Default)]
struct Shards {
    by_key: HashMap<StorageKey, Arc<Shard>>,
    by_index: Vec<Arc<Shard>>,
}

#[derive(Default)]
struct Registry {
    sequence: u64,
    connections: BTreeMap<u64, Connection>,
    opens: BTreeMap<u64, OpenJob>,
    transactions: BTreeMap<u64, TxJob>,
}

impl Registry {
    fn id(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn connect(&mut self, db: Database, upgrading: bool) -> u64 {
        let id = self.id();
        self.connections.insert(id, Connection { db, closing: false, upgrading });
        id
    }

    fn finish_close(&mut self, id: u64) {
        if self.connections.get(&id).is_some_and(|c| c.closing && !c.upgrading)
            && !self.transactions.values().any(|t| t.connection == id)
        {
            self.connections.remove(&id);
        }
    }
}

/// Releasing the transaction also releases its place in the scheduler. An upgrade connection
/// becomes usable only after its schema batch has been committed.
pub(crate) struct TransactionLease {
    pub(crate) shard: Arc<Shard>,
    _owner: Arc<IdbProfileOwner>,
    connection: u64,
    ticket: Option<u64>,
    pub(crate) committed: bool,
}

impl Drop for TransactionLease {
    fn drop(&mut self) {
        let mut state = self.shard.state.lock().unwrap();
        match self.ticket {
            Some(id) => {
                state.transactions.remove(&id);
            }
            None if !self.committed => {
                state.transactions.retain(|_, job| job.connection != self.connection);
                state.connections.remove(&self.connection);
            }
            None => {
                if let Some(conn) = state.connections.get_mut(&self.connection) {
                    conn.upgrading = false;
                }
            }
        }
        state.finish_close(self.connection);
        drop(state);
        self.shard.notify();
    }
}

/// The filesystem of a profile, that of its older layout, and the profile's budget.
pub type StorageRoots = (Arc<dyn StorageFs>, Option<Arc<dyn StorageFs>>, ProfileConfig);
type OpenStorage = dyn Fn() -> std::io::Result<StorageRoots> + Send + Sync;

/// Shared by every handle to a profile, including the infallible provider constructor.
pub struct IdbProfileOwner {
    pub limits: IdbLimits,
    pub(crate) remote: Option<crate::IdbClient>,
    // Unopened origins inherited at the parent's commit boundary.
    inherited: Mutex<crate::broker::PinnedOrigins>,
    shards: RwLock<Shards>,
    storage: Mutex<Option<ProfileStorage>>,
    /// Opens `storage` on the first access, and again after a failure.
    open: Option<Box<OpenStorage>>,
    profile: Result<Option<Profile>, IdbError>,
    subscribers: Arc<Subscribers>,
    next_subscriber: AtomicU64,
    pub(crate) workers: OnceLock<crate::worker::WorkerPool>,
}

impl Drop for IdbProfileOwner {
    fn drop(&mut self) {
        let Some(workers) = self.workers.get() else { return };
        // Store destructors can flush files. Move both indexes in constant time
        // and release profile ownership only after that final flush.
        let shards = std::mem::take(self.shards.get_mut().unwrap());
        let profile = self.profile.as_mut().ok().and_then(Option::take);
        let storage = self.storage.get_mut().unwrap().take();
        workers.retire(move || {
            drop(shards);
            drop(storage);
            drop(profile);
        });
    }
}

pub struct IdbEngine(Arc<IdbProfileOwner>);

impl std::ops::Deref for IdbEngine {
    type Target = IdbProfileOwner;
    fn deref(&self) -> &Self::Target { &self.0 }
}

/// The owner can outlive the canonical Arc through a transaction or a by-value handle.
struct IdbProfileRegistry {
    profiles: HashMap<PathBuf, ProfileEntry>,
}

#[derive(Default)]
struct ProfileEntry {
    owner: Weak<IdbProfileOwner>,
    handle: Weak<IdbEngine>,
    files: Weak<ProfileFiles>,
}

/// A reopened profile can outpace its previous owner's detached shutdown.
/// Only the first storage operation waits for that owner's file locks.
#[derive(Default)]
struct ProfileFiles {
    busy: Mutex<bool>,
    released: Condvar,
}

#[derive(Clone)]
struct ProfileStorage {
    paged: Arc<PagedProfile>,
    legacy: Option<Arc<dyn StorageFs>>,
}

struct Profile {
    dir: PathBuf,
    files: Arc<ProfileFiles>,
    acquired: OnceLock<()>,
}

impl Profile {
    fn acquire_store_dir(&self) -> &Path {
        self.acquired.get_or_init(|| {
            let busy = self.files.busy.lock().unwrap();
            *self.files.released.wait_while(busy, |busy| *busy).unwrap() = true;
        });
        &self.dir
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if self.acquired.get().is_some() {
            *self.files.busy.lock().unwrap() = false;
            self.files.released.notify_one();
        }
    }
}

impl Default for IdbEngine {
    fn default() -> Self {
        Self::new(IdbStorageProvider::memory(), IdbLimits::default())
    }
}

impl IdbEngine {
    fn create(profile: Result<Option<Profile>, IdbError>, limits: IdbLimits) -> Self {
        Self(Arc::new(IdbProfileOwner {
            limits, profile, remote: None, inherited: Mutex::default(), storage: Mutex::default(), open: None, shards: RwLock::default(), subscribers: Arc::default(), next_subscriber: AtomicU64::new(1),
            workers: OnceLock::new(),
        }))
    }

    /// A client handle never opens an origin or falls back to local files.
    pub fn from_client(client: crate::IdbClient, limits: IdbLimits) -> Arc<Self> {
        let mut engine = Self::create(Err(IdbError::SecurityError), limits);
        Arc::get_mut(&mut engine.0).unwrap().remote = Some(client);
        Arc::new(engine)
    }

    /// Called by the renderer channel when a change to this grant may allow
    /// another request to proceed, including a versionchange on a peer.
    pub fn notify_clients(&self) {
        let callbacks: Vec<_> = self.subscribers.lock().unwrap().values().map(|(_, f)| f.clone()).collect();
        for callback in callbacks { callback(); }
    }

    pub(crate) fn pin_origins(&self) -> Result<crate::broker::PinnedOrigins, IdbError> {
        self.profile.as_ref().map_err(|&error| error)?;
        // Lock in shard creation order so no publication can straddle the snapshot.
        let shards = self.shards.read().unwrap();
        let stores: Vec<_> = shards.by_index.iter().map(|s| s.store.lock().unwrap()).collect();
        let _gates: Vec<_> = shards.by_index.iter().map(|s| s.snapshot_gate.write().unwrap()).collect();
        let mut origins = self.inherited.lock().unwrap().clone();
        for (shard, store) in shards.by_index.iter().zip(&stores) {
            let Some(store) = store.as_ref() else { continue };
            let origin = store.snapshot()?;
            let mut pins = Vec::new();
            for (name, _) in origin.databases()? {
                let db = origin.database(&name)?.ok_or(IdbError::InvalidStateError)?;
                pins.push(db.snapshot()?);
            }
            if !pins.is_empty() { origins.insert(shard.key.clone(), Arc::new(pins)); }
        }
        Ok(origins)
    }

    pub(crate) fn inherit(&self, origins: crate::broker::PinnedOrigins) {
        *self.inherited.lock().unwrap() = origins;
    }

    pub(crate) fn materialize(&self) -> Result<(), IdbError> {
        let keys: Vec<_> = self.inherited.lock().unwrap().keys().cloned().collect();
        for key in keys { self.store(key)?; }
        Ok(())
    }

    /// Open a paged profile on a host-provided filesystem. Both roots are
    /// already scoped to their respective storage directories.
    pub fn with_filesystem(fs: Arc<dyn StorageFs>, legacy: Option<Arc<dyn StorageFs>>,
        limits: IdbLimits, config: ProfileConfig) -> Result<Self, IdbError> {
        let engine = Self::create(Ok(None), limits);
        let paged = PagedProfile::open_with_config(fs, config)?;
        *engine.storage.lock().unwrap() = Some(ProfileStorage { paged, legacy });
        Ok(engine)
    }

    /// [`Self::with_filesystem`] on what `open` returns, called when a page first uses a database.
    pub fn deferred(open: impl Fn() -> std::io::Result<StorageRoots> + Send + Sync + 'static, limits: IdbLimits) -> Self {
        let mut engine = Self::create(Ok(None), limits);
        Arc::get_mut(&mut engine.0).unwrap().open = Some(Box::new(open));
        engine
    }

    fn profile_storage(&self) -> Result<ProfileStorage, IdbError> {
        let profile = self.profile.as_ref().map_err(|&error| error)?;
        let mut storage = self.storage.lock().unwrap();
        if let Some(ready) = storage.as_ref() { return Ok(ready.clone()) }
        if let Some(open) = &self.open {
            let (fs, legacy, config) = open()?;
            let paged = PagedProfile::open_with_config(fs, config)?;
            return Ok(storage.insert(ProfileStorage { paged, legacy }).clone());
        }
        let (fs, legacy): (Arc<dyn StorageFs>, Option<Arc<dyn StorageFs>>) = match profile {
            Some(profile) => {
                let root = profile.acquire_store_dir();
                let legacy = root.join("indexeddb");
                let old = if legacy.try_exists()? {
                    Some(Arc::new(StdFs::existing(&legacy)?) as Arc<dyn StorageFs>)
                } else { None };
                (Arc::new(StdFs::new(root.join("idb"))?), old)
            }
            None => {
                let memory = FaultInjectingFs::new();
                memory.trace(false);
                (Arc::new(memory), None)
            }
        };
        let paged = PagedProfile::open(fs)?;
        Ok(storage.insert(ProfileStorage { paged, legacy }).clone())
    }

    /// A memory engine with an injected backend for one storage key.
    pub fn with_backend(key: StorageKey, backend: Arc<dyn IdbKvBackend>) -> Self {
        let engine = Self::default();
        *engine.shard(key).store.lock().unwrap() = Some(backend);
        engine
    }

    pub fn new(provider: IdbStorageProvider, limits: IdbLimits) -> Self {
        let Some(dir) = provider.profile_dir else { return Self::create(Ok(None), limits) };
        match Self::open_profile(dir, limits) {
            Ok(engine) => Self(engine.0.clone()),
            // Existing callers receive the open error on access. Never switch to a memory store.
            Err(error) => Self::create(Err(error), limits),
        }
    }

    /// Open one scheduler and one quota authority per canonical profile. A second opener
    /// cannot change the limits of existing transactions.
    pub fn open_profile(dir: impl AsRef<Path>, limits: IdbLimits) -> Result<Arc<Self>, IdbError> {
        static REGISTRY: OnceLock<Mutex<IdbProfileRegistry>> = OnceLock::new();
        let dir = dir.as_ref();
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.recursive(true).create(dir)?;
        let dir = dir.canonicalize().map_err(|_| IdbError::UnknownError)?;
        let registry = REGISTRY.get_or_init(|| Mutex::new(IdbProfileRegistry { profiles: HashMap::new() }));
        let mut registry = registry.lock().unwrap();
        registry.profiles.retain(|_, entry| entry.files.strong_count() != 0);
        let entry = registry.profiles.entry(dir.clone()).or_default();
        let engine = if let Some(owner) = entry.owner.upgrade() {
            if owner.limits != limits { return Err(IdbError::InvalidStateError); }
            if let Some(engine) = entry.handle.upgrade() { return Ok(engine); }
            Arc::new(Self(owner))
        } else {
            let files = entry.files.upgrade().unwrap_or_default();
            entry.files = Arc::downgrade(&files);
            let profile = Profile { dir: dir.clone(), files, acquired: OnceLock::new() };
            let engine = Arc::new(Self::create(Ok(Some(profile)), limits));
            entry.owner = Arc::downgrade(&engine.0);
            engine
        };
        entry.handle = Arc::downgrade(&engine);
        Ok(engine)
    }

    fn shard(&self, key: StorageKey) -> Arc<Shard> {
        if let Some(shard) = self.shards.read().unwrap().by_key.get(&key) {
            return shard.clone();
        }
        let mut shards = self.shards.write().unwrap();
        let Shards { by_key, by_index } = &mut *shards;
        let shard = by_key.entry(key).or_insert_with_key(|key| {
            let index = by_index.len() as u64;
            let shard = Arc::new(Shard {
                key: key.clone(),
                index,
                state: Mutex::new(Registry { sequence: index << SHARD_SHIFT, ..Registry::default() }),
                store: Mutex::default(),
                snapshot_gate: Arc::default(),
                subscribers: self.subscribers.clone(),
            });
            by_index.push(shard.clone());
            shard
        });
        shard.clone()
    }

    /// The shard a ticket or connection belongs to.
    fn shard_of(&self, id: u64) -> Option<Arc<Shard>> {
        self.shards.read().unwrap().by_index.get((id >> SHARD_SHIFT) as usize).cloned()
    }

    pub(crate) fn storage_key(&self, id: u64) -> Option<StorageKey> {
        self.shard_of(id).map(|shard| shard.key.clone())
    }

    /// Share the registry's name with the executor before a transaction
    /// exists. A renderer only has a ticket, its host resolves the database.
    pub(crate) fn ticket_database(&self, ticket: u64) -> Option<Arc<IdbName>> {
        let shard = self.shard_of(ticket)?;
        let state = shard.state.lock().unwrap();
        state.opens.get(&ticket).map(|job| job.db.clone())
            .or_else(|| state.transactions.get(&ticket).map(|job| job.db.name.clone()))
    }

    pub fn store(&self, key: impl Into<StorageKey>) -> Result<Arc<dyn IdbKvBackend>, IdbError> {
        let key = key.into();
        if matches!(key.origin(), Origin::Opaque(_)) { return Err(IdbError::SecurityError); }
        let shard = self.shard(key);
        let mut slot = shard.store.lock().unwrap();
        if let Some(store) = slot.as_ref() { return Ok(store.clone()); }
        let storage = self.profile_storage()?;
        let key = shard.key.to_string();
        let base = self.inherited.lock().unwrap().get(&shard.key).cloned();
        if let Some(base) = base {
            crate::broker::copy_origin(&storage.paged, key.as_bytes(), &base)?;
            self.inherited.lock().unwrap().remove(&shard.key);
        }
        crate::migrate::migrate(&storage.paged, storage.legacy.as_deref(), key.as_bytes())?;
        let store = OriginStore::open(storage.paged, key.as_bytes(), Arc::downgrade(&self.0), shard.snapshot_gate.clone())?;
        Ok(slot.insert(Arc::new(store)).clone())
    }

    /// Calls back after every change that may let a request of any storage key proceed.
    pub fn subscribe(&self, callback: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.add_subscriber(None, callback)
    }

    /// Like [`Self::subscribe`] for one storage key, so other keys' work never wakes the caller.
    pub fn subscribe_key(&self, key: impl Into<StorageKey>, callback: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.add_subscriber(Some(self.shard(key.into()).index), callback)
    }

    fn add_subscriber(&self, shard: Option<u64>, callback: Wake) -> u64 {
        let id = self.next_subscriber.fetch_add(1, Ordering::Relaxed);
        self.subscribers.lock().unwrap().insert(id, (shard, callback));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subscribers.lock().unwrap().remove(&id);
    }

    pub fn databases(&self, key: impl Into<StorageKey>) -> Result<Vec<(IdbName, u64)>, IdbError> {
        self.store(key)?.snapshot()?.databases()
    }

    pub fn open(&self, key: impl Into<StorageKey>, name: impl Into<IdbName>, version: Option<u64>) -> Result<u64, IdbError> {
        if let Some(remote) = &self.remote { return remote.open(key.into(), name.into(), version, false); }
        self.enqueue(key.into(), name.into(), Operation::Open(version))
    }

    pub fn delete_database(&self, key: impl Into<StorageKey>, name: impl Into<IdbName>) -> Result<u64, IdbError> {
        if let Some(remote) = &self.remote { return remote.open(key.into(), name.into(), None, true); }
        self.enqueue(key.into(), name.into(), Operation::Delete)
    }

    fn enqueue(&self, key: StorageKey, name: IdbName, operation: Operation) -> Result<u64, IdbError> {
        self.profile.as_ref().map_err(|&error| error)?;
        if matches!(key.origin(), Origin::Opaque(_)) {
            return Err(IdbError::SecurityError);
        }
        if matches!(operation, Operation::Open(Some(0))) {
            return Err(IdbError::TypeError);
        }
        let shard = self.shard(key);
        let mut state = shard.state.lock().unwrap();
        let id = state.id();
        state.opens.insert(id, OpenJob { db: name.into(), operation, change: None, phase: OpenPhase::Waiting, cancelled: false });
        drop(state);
        shard.notify();
        Ok(id)
    }

    pub fn cancel_open(&self, ticket: u64) {
        if let Some(remote) = &self.remote { return remote.cancel_open(ticket); }
        let Some(shard) = self.shard_of(ticket) else { return };
        let mut state = shard.state.lock().unwrap();
        let Some(job) = state.opens.get_mut(&ticket) else { return };
        if job.phase == OpenPhase::Deleting { return; }
        job.cancelled = true;
        if let Some(change) = &mut job.change {
            change.notices.retain(|_, delivered| *delivered);
        }
        if job.change.as_ref().is_none_or(|change| change.notices.is_empty()) {
            state.opens.remove(&ticket);
        }
        drop(state);
        shard.notify();
    }

    pub fn take_versionchange(&self, connection: u64) -> Option<(u64, Option<u64>)> {
        if let Some(remote) = &self.remote { return remote.take_versionchange(connection); }
        let shard = self.shard_of(connection)?;
        let mut state = shard.state.lock().unwrap();
        for job in state.opens.values_mut() {
            if let Some(change) = &mut job.change {
                if let Some(delivered) = change.notices.get_mut(&connection) {
                    if !*delivered {
                        *delivered = true;
                        return Some((change.old, change.new));
                    }
                }
            }
        }
        None
    }

    /// The versionchange handler has returned.
    pub fn ack_versionchange(&self, connection: u64) {
        self.end_notice(connection, false);
    }

    /// The versionchange handler has returned and its microtasks have run. A connection still open
    /// when the last handler gets here owes the request a `blocked` event, whenever it closes.
    pub fn end_versionchange(&self, connection: u64) {
        self.end_notice(connection, true);
    }

    fn end_notice(&self, connection: u64, settled: bool) {
        let Some(shard) = self.shard_of(connection) else { return };
        let mut state = shard.state.lock().unwrap();
        let Registry { opens, connections, .. } = &mut *state;
        opens.retain(|_, job| {
            let Some(change) = &mut job.change else { return true };
            if change.notices.get(&connection) != Some(&true) { return true; }
            change.notices.remove(&connection);
            if change.notices.is_empty() {
                if job.cancelled { return false; }
                if settled {
                    change.blocked_due |= connections.values().any(|c| !c.closing && c.db.name == job.db);
                }
            }
            true
        });
        drop(state);
        shard.notify();
    }

    pub fn close_connection(&self, connection: u64) {
        let Some(shard) = self.shard_of(connection) else { return };
        let mut state = shard.state.lock().unwrap();
        if let Some(conn) = state.connections.get_mut(&connection) {
            conn.closing = true;
        }
        for change in state.opens.values_mut().filter_map(|j| j.change.as_mut()) {
            if change.notices.get(&connection) == Some(&false) {
                change.notices.remove(&connection);
            }
        }
        state.finish_close(connection);
        drop(state);
        shard.notify();
    }

    pub fn poll_open(&self, ticket: u64) -> Result<OpenResult, IdbError> {
        self.poll_open_with_store(ticket).map(|(result, _)| result)
    }

    pub(crate) fn poll_open_with_store(&self, ticket: u64) -> Result<(OpenResult, Arc<dyn IdbKvBackend>), IdbError> {
        let shard = self.shard_of(ticket).ok_or(IdbError::InvalidStateError)?;
        // The first open can read a disk snapshot. It runs on the request worker, outside
        // the connection registry; enqueue only reserves the request's FIFO position.
        let store = self.store(&shard.key).inspect_err(|_| self.cancel_open(ticket))?;
        let result = self.advance_open(&shard, store.clone(), ticket).inspect_err(|_| self.cancel_open(ticket))?;
        Ok((result, store))
    }

    fn advance_open(&self, shard: &Arc<Shard>, store: Arc<dyn IdbKvBackend>, ticket: u64) -> Result<OpenResult, IdbError> {
        let mut state = shard.state.lock().unwrap();
        let job = state.opens.get(&ticket).ok_or(IdbError::InvalidStateError)?;
        let db = Database { name: job.db.clone(), store };
        if job.phase != OpenPhase::Waiting || job.cancelled
            || job.change.as_ref().is_some_and(|c| !c.notices.is_empty())
            || state.opens.range(..ticket).any(|(_, j)| j.db == db.name)
            || state.connections.values().any(|c| c.db.name == db.name && c.upgrading)
        {
            return Ok(OpenResult::Pending);
        }
        let operation = job.operation;
        let mut had_peers = state.connections.values().any(|c| c.db.name == db.name);
        state.opens.get_mut(&ticket).unwrap().phase = OpenPhase::Reading;
        drop(state);
        // The ticket stays at the head of the FIFO during the read. Cancellation
        // can still remove it, so never publish a connection without reclaiming it.
        let (mut metadata, new_version, mut state) = loop {
            let snapshot = db.store.snapshot()?;
            let metadata = snapshot.metadata(&db.name)?.unwrap_or_else(|| DbMetadata::new((*db.name).clone()));
            let old = metadata.version;
            let new = match operation {
                Operation::Open(v) => Some(v.unwrap_or(old.max(1))),
                Operation::Delete => None,
            };
            if let Some(version) = new {
                if version < old { return Err(IdbError::VersionError); }
                if old == 0 && self.limits.at_database_limit(&snapshot) {
                    return Err(IdbError::QuotaExceededError);
                }
            }
            drop(snapshot);
            let mut state = shard.state.lock().unwrap();
            if !state.opens.contains_key(&ticket) { return Err(IdbError::InvalidStateError); }
            if new == Some(old) {
                state.opens.remove(&ticket);
                let connection = state.connect(db, false);
                drop(state);
                shard.notify();
                return Ok(OpenResult::Opened { connection, metadata });
            }
            // The last peer may have committed a key generator and closed
            // during the read. An upgrade must start from that final image.
            if had_peers && new.is_some() && !state.connections.values().any(|c| c.db.name == db.name) {
                had_peers = false;
                continue;
            }
            break (metadata, new, state);
        };
        let old_version = metadata.version;
        let peers: Vec<_> =
            state.connections.iter().filter(|(_, c)| c.db.name == db.name).map(|(&id, c)| (id, c.closing)).collect();
        let job = state.opens.get_mut(&ticket).unwrap();
        job.phase = OpenPhase::Waiting;
        if let Some(change) = &mut job.change {
            if !change.blocked_sent && (change.blocked_due || !peers.is_empty()) {
                change.blocked_sent = true;
                drop(state);
                if peers.is_empty() {
                    // No connection is left whose close would have the request polled again.
                    shard.notify();
                }
                return Ok(OpenResult::Blocked { old_version, new_version });
            }
        }
        if !peers.is_empty() {
            if job.change.is_none() {
                let notices = peers.iter().filter(|(_, closing)| !closing).map(|(id, _)| (*id, false)).collect();
                job.change = Some(Change {
                    old: old_version,
                    new: new_version,
                    notices,
                    blocked_due: false,
                    blocked_sent: false,
                });
                drop(state);
                shard.notify();
            }
            return Ok(OpenResult::Pending);
        }
        if let Some(version) = new_version {
            state.opens.remove(&ticket);
            let connection = state.connect(db, true);
            drop(state);
            metadata.version = version;
            let scope = metadata.stores.keys().cloned().collect();
            let tx = self.transaction(shard, metadata, scope, TxMode::VersionChange, connection, None)?;
            return Ok(OpenResult::Upgrade { connection, old_version, tx });
        }
        // Keep the FIFO position reserved until the atomic deletion completes, but release the
        // registry mutex before any I/O so open connections can progress.
        job.phase = OpenPhase::Deleting;
        drop(state);
        let erased = if old_version == 0 { Ok(()) } else { db.store.snapshot().and_then(|s| s.erase(&db.name)) };
        shard.state.lock().unwrap().opens.remove(&ticket);
        shard.notify();
        erased?;
        Ok(OpenResult::Deleted { old_version })
    }

    pub fn queue_transaction(&self, connection: u64, scope: Vec<IdbName>, mode: TxMode) -> Result<u64, IdbError> {
        let shard = self.shard_of(connection).ok_or(IdbError::InvalidStateError)?;
        let state = shard.state.lock().unwrap();
        let conn = state.connections.get(&connection).ok_or(IdbError::InvalidStateError)?;
        if conn.closing || conn.upgrading || mode == TxMode::VersionChange {
            return Err(IdbError::InvalidStateError);
        }
        if scope.is_empty() { return Err(IdbError::InvalidAccessError); }
        let db = conn.db.clone();
        drop(state);
        db.current_schema(&scope)?;
        self.reserve_transaction(connection, scope, mode)
    }

    /// The caller already checked the scope against the connection's schema.
    /// Reserve FIFO order without reading storage, even during upgrade success
    /// dispatch. The lease still gates execution until the commit is acknowledged.
    pub fn reserve_transaction(&self, connection: u64, mut scope: Vec<IdbName>, mode: TxMode) -> Result<u64, IdbError> {
        if let Some(remote) = &self.remote { return remote.reserve(connection, scope, mode); }
        let shard = self.shard_of(connection).ok_or(IdbError::InvalidStateError)?;
        scope.sort();
        scope.dedup();
        let scope: Arc<[IdbName]> = scope.into();
        let mut state = shard.state.lock().unwrap();
        let conn = state.connections.get(&connection).ok_or(IdbError::InvalidStateError)?;
        if conn.closing || mode == TxMode::VersionChange { return Err(IdbError::InvalidStateError); }
        if scope.is_empty() { return Err(IdbError::InvalidAccessError); }
        let db = conn.db.clone();
        let id = state.id();
        state.transactions.insert(id, TxJob { db, connection, scope, mode, running: false, wake_on_start: false });
        drop(state);
        shard.notify();
        Ok(id)
    }

    pub fn cancel_transaction(&self, ticket: u64) {
        if let Some(remote) = &self.remote { return remote.cancel_transaction(ticket); }
        let Some(shard) = self.shard_of(ticket) else { return };
        let mut state = shard.state.lock().unwrap();
        if let Some(job) = state.transactions.get(&ticket) {
            if job.running {
                return;
            }
            let connection = job.connection;
            state.transactions.remove(&ticket);
            state.finish_close(connection);
        }
        drop(state);
        shard.notify();
    }

    pub fn poll_transaction(&self, ticket: u64) -> Result<Option<TransactionState>, IdbError> {
        let shard = self.shard_of(ticket).ok_or(IdbError::InvalidStateError)?;
        let mut state = shard.state.lock().unwrap();
        let job = state.transactions.get(&ticket).ok_or(IdbError::InvalidStateError)?;
        if job.running { return Err(IdbError::InvalidStateError); }
        if state.connections[&job.connection].upgrading { return Ok(None); }
        if let Some((&id, other)) = state.transactions.range(..ticket).find(|(_, other)| job.conflicts_with(other)) {
            if job.mode == TxMode::ReadOnly && other.mode == TxMode::ReadOnly {
                state.transactions.get_mut(&id).unwrap().wake_on_start = true;
            }
            return Ok(None);
        }
        let (db, scope) = (job.db.clone(), job.scope.clone());
        drop(state);
        let metadata = db.current_schema(&scope).inspect_err(|_| self.cancel_transaction(ticket))?;
        // No earlier job can enter the queue, but a cancel or another poll
        // may have claimed this ticket during the read.
        let mut state = shard.state.lock().unwrap();
        let job = state.transactions.get_mut(&ticket).ok_or(IdbError::InvalidStateError)?;
        if job.running { return Err(IdbError::InvalidStateError); }
        job.running = true;
        let (mode, connection, wake) = (job.mode, job.connection, job.wake_on_start);
        drop(state);
        let tx = self.transaction(&shard, metadata, scope.to_vec(), mode, connection, Some(ticket))?;
        if wake { shard.notify(); }
        Ok(Some(tx))
    }

    fn transaction(
        &self,
        shard: &Arc<Shard>,
        metadata: DbMetadata,
        scope: Vec<IdbName>,
        mode: TxMode,
        connection: u64,
        ticket: Option<u64>,
    ) -> Result<TransactionState, IdbError> {
        let lease = TransactionLease { _owner: self.0.clone(), shard: shard.clone(), connection, ticket, committed: false };
        let storage = self.store(&shard.key)?.snapshot()?.begin(&metadata, mode)?;
        Ok(TransactionState::new(shard.key.origin().to_string(), metadata, mode, scope, self.limits, lease, storage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{Durability, IdbCommit, IdbSnapshot};

    struct CheckedBackend {
        store: Arc<dyn IdbKvBackend>,
        shard: OnceLock<Weak<Shard>>,
        after_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl IdbKvBackend for CheckedBackend {
        fn snapshot(&self) -> Result<IdbSnapshot, IdbError> {
            let shard = self.shard.get().unwrap().upgrade().unwrap();
            assert!(shard.state.try_lock().is_ok(), "registry held across snapshot");
            let snapshot = self.store.snapshot()?;
            let callback = self.after_read.lock().unwrap().take();
            if let Some(callback) = callback { callback(); }
            Ok(snapshot)
        }

        fn commit(&self, ops: IdbCommit<'_>, durability: Durability) -> Result<(), IdbError> {
            let shard = self.shard.get().unwrap().upgrade().unwrap();
            assert!(shard.state.try_lock().is_ok(), "registry held across commit");
            self.store.commit(ops, durability)
        }
    }

    #[test]
    fn metadata_reads_allow_cancellation_and_the_last_peer_to_finish() {
        let site = Origin::Tuple { scheme: "https".into(), host: "db.example".into(), port: 443 };
        let backend = Arc::new(CheckedBackend {
            store: IdbEngine::default().store(&site).unwrap(), shard: OnceLock::new(), after_read: Mutex::default(),
        });
        let engine = Arc::new(IdbEngine::with_backend((&site).into(), backend.clone()));
        backend.shard.set(Arc::downgrade(&engine.shard((&site).into()))).unwrap();
        let quota = engine.limits.quota_bytes;

        let first = engine.open(&site, "db", None).unwrap();
        let other = engine.clone();
        *backend.after_read.lock().unwrap() = Some(Box::new(move || {
            assert!(matches!(other.poll_open(first), Ok(OpenResult::Pending)));
            other.cancel_open(first);
        }));
        assert!(matches!(engine.poll_open(first), Err(IdbError::InvalidStateError)));

        let open = engine.open(&site, "db", None).unwrap();
        let Ok(OpenResult::Upgrade { connection, mut tx, .. }) = engine.poll_open(open) else { panic!("upgrade") };
        tx.create_object_store("s", None, true).unwrap();
        let (result, lease) = tx.commit_and_hold(backend.as_ref(), quota);
        result.unwrap();
        *backend.after_read.lock().unwrap() = Some(Box::new(|| panic!("reservation read storage")));
        let ticket = engine.reserve_transaction(connection, vec!["s".into()], TxMode::ReadWrite).unwrap();
        assert!(engine.poll_transaction(ticket).unwrap().is_none());
        drop(lease);
        let other = engine.clone();
        *backend.after_read.lock().unwrap() = Some(Box::new(move || other.cancel_transaction(ticket)));
        assert!(matches!(engine.poll_transaction(ticket), Err(IdbError::InvalidStateError)));

        let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadWrite).unwrap();
        let mut writer = engine.poll_transaction(ticket).unwrap().unwrap();
        writer.add(backend.as_ref(), "s", &mut crate::IdbAtom::Null.into(), None).unwrap();
        let upgrade = engine.open(&site, "db", Some(2)).unwrap();
        let (other, store) = (engine.clone(), backend.clone());
        *backend.after_read.lock().unwrap() = Some(Box::new(move || {
            writer.commit(store.as_ref(), quota).unwrap();
            other.close_connection(connection);
        }));
        let Ok(OpenResult::Upgrade { tx, .. }) = engine.poll_open(upgrade) else { panic!("second upgrade") };
        assert_eq!(tx.meta_snapshot.stores[&IdbName::from("s")].key_generator, 2);
    }

    #[test]
    fn deferred_storage_opens_at_the_first_use_and_again_after_a_failure() {
        let site = Origin::Tuple { scheme: "https".into(), host: "db.example".into(), port: 443 };
        let opened = Arc::new(AtomicU64::new(0));
        let count = opened.clone();
        let engine = IdbEngine::deferred(move || {
            if count.fetch_add(1, Ordering::Relaxed) == 0 { return Err(std::io::ErrorKind::PermissionDenied.into()); }
            Ok((Arc::new(FaultInjectingFs::new()) as Arc<dyn StorageFs>, None, ProfileConfig::default()))
        }, IdbLimits::default());
        assert_eq!(opened.load(Ordering::Relaxed), 0);
        assert!(engine.store(&site).is_err());
        engine.store(&site).unwrap();
        engine.store(&site).unwrap();
        assert_eq!(opened.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn one_origin_works_while_every_lock_of_another_is_held() {
        let engine = IdbEngine::default();
        let site = |host: &str| Origin::Tuple { scheme: "https".into(), host: host.into(), port: 443 };
        let (busy, free) = (site("busy.example"), site("free.example"));
        let waiting = engine.open(&busy, "db", None).unwrap();
        let shard = engine.shard((&busy).into());
        let _registry = shard.state.lock().unwrap();
        let _snapshot = shard.snapshot_gate.write().unwrap();

        let store = engine.store(&free).unwrap();
        let ticket = engine.open(&free, "db", None).unwrap();
        let Ok(OpenResult::Upgrade { connection, mut tx, .. }) = engine.poll_open(ticket) else { panic!("new database") };
        tx.create_object_store("items", None, true).unwrap();
        tx.commit(store.as_ref(), engine.limits.quota_bytes).unwrap();
        let ticket = engine.queue_transaction(connection, vec!["items".into()], TxMode::ReadWrite).unwrap();
        let mut tx = engine.poll_transaction(ticket).unwrap().unwrap();
        tx.add(store.as_ref(), "items", &mut crate::IdbAtom::Null.into(), None).unwrap();
        tx.commit(store.as_ref(), engine.limits.quota_bytes).unwrap();
        engine.close_connection(connection);
        let ticket = engine.delete_database(&free, "db").unwrap();
        assert!(matches!(engine.poll_open(ticket), Ok(OpenResult::Deleted { old_version: 1 })));
        assert_ne!(waiting >> SHARD_SHIFT, ticket >> SHARD_SHIFT);
    }
}
