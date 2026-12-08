#![forbid(unsafe_code)]
use crate::tx::{hex, metadata_key};
use crate::{decode_metadata, DbMetadata, IdbError, IdbLimits, IdbStorageProvider, TransactionState, TxMode};
use makepad_web_net::{KvOp, KvStore, Origin};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

pub enum OpenResult {
    Pending,
    Blocked { old_version: u64, new_version: Option<u64> },
    Opened { connection: u64, metadata: DbMetadata },
    Upgrade { connection: u64, old_version: u64, tx: TransactionState },
    Deleted { old_version: u64 },
}

#[derive(Clone, PartialEq, Eq)]
struct DbId {
    origin: Origin,
    name: String,
}

#[derive(Clone)]
struct Database {
    id: DbId,
    store: Arc<dyn KvStore>,
    write_gate: Arc<Mutex<()>>,
}

impl Database {
    fn metadata(&self) -> Result<Option<DbMetadata>, IdbError> {
        self.store.get(&metadata_key(&self.id.name)).map(|bytes| decode_metadata(&bytes)).transpose()
    }

    fn erase(&self) -> Result<(), IdbError> {
        let _guard = self.write_gate.lock().unwrap();
        let namespace = hex(self.id.name.as_bytes());
        let mut keys = self.store.list_prefix(&format!("d/{namespace}/"));
        keys.extend(self.store.list_prefix(&format!("i/{namespace}/")));
        keys.push(metadata_key(&self.id.name));
        self.store.apply_batch(&keys.into_iter().map(KvOp::Delete).collect::<Vec<_>>())?;
        Ok(())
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
    blocked_sent: bool,
}

struct OpenJob {
    db: DbId,
    operation: Operation,
    change: Option<Change>,
    deleting: bool,
}

struct Connection {
    db: Database,
    closing: bool,
    upgrading: bool,
}

struct TxJob {
    db: Database,
    connection: u64,
    scope: Vec<String>,
    mode: TxMode,
    running: bool,
}

type Wake = Arc<dyn Fn() + Send + Sync>;
type Shared = Arc<Mutex<Registry>>;

#[derive(Default)]
struct Registry {
    sequence: u64,
    gates: HashMap<Origin, Arc<Mutex<()>>>,
    connections: BTreeMap<u64, Connection>,
    opens: BTreeMap<u64, OpenJob>,
    transactions: BTreeMap<u64, TxJob>,
    subscribers: BTreeMap<u64, Wake>,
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

fn notify(shared: &Shared) {
    let callbacks: Vec<_> = shared.lock().unwrap().subscribers.values().cloned().collect();
    for callback in callbacks {
        callback();
    }
}

/// Releasing the transaction also releases its place in the scheduler. An upgrade connection
/// becomes usable only after its schema batch has been made durable.
pub(crate) struct TransactionLease {
    shared: Shared,
    connection: u64,
    ticket: Option<u64>,
    pub(crate) write_gate: Arc<Mutex<()>>,
    pub(crate) committed: bool,
}

impl Drop for TransactionLease {
    fn drop(&mut self) {
        let mut state = self.shared.lock().unwrap();
        match self.ticket {
            Some(id) => {
                state.transactions.remove(&id);
            }
            None if !self.committed => {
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
        notify(&self.shared);
    }
}

pub struct IdbEngine {
    pub limits: IdbLimits,
    provider: IdbStorageProvider,
    registry: Shared,
}

impl Default for IdbEngine {
    fn default() -> Self {
        Self::new(IdbStorageProvider::memory(), IdbLimits::default())
    }
}

impl IdbEngine {
    pub fn new(provider: IdbStorageProvider, limits: IdbLimits) -> Self {
        Self { provider, limits, registry: Shared::default() }
    }

    pub fn store(&self, origin: &Origin) -> Result<Arc<dyn KvStore>, IdbError> {
        self.provider.store(origin)
    }

    pub fn subscribe(&self, callback: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let mut state = self.registry.lock().unwrap();
        let id = state.id();
        state.subscribers.insert(id, callback);
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.registry.lock().unwrap().subscribers.remove(&id);
    }

    pub fn databases(&self, origin: &Origin) -> Result<Vec<(String, u64)>, IdbError> {
        let store = self.store(origin)?;
        let gate = self.registry.lock().unwrap().gates.entry(origin.clone()).or_default().clone();
        let _guard = gate.lock().unwrap();
        store
            .list_prefix("m/")
            .into_iter()
            .map(|key| {
                let metadata = decode_metadata(&store.get(&key).ok_or(IdbError::UnknownError)?)?;
                Ok((metadata.name, metadata.version))
            })
            .collect()
    }

    pub fn open(&self, origin: &Origin, name: &str, version: Option<u64>) -> Result<u64, IdbError> {
        if matches!(origin, Origin::Opaque(_)) {
            return Err(IdbError::SecurityError);
        }
        if version == Some(0) {
            return Err(IdbError::TypeError);
        }
        self.enqueue(origin, name, Operation::Open(version))
    }

    pub fn delete_database(&self, origin: &Origin, name: &str) -> Result<u64, IdbError> {
        self.enqueue(origin, name, Operation::Delete)
    }

    fn enqueue(&self, origin: &Origin, name: &str, operation: Operation) -> Result<u64, IdbError> {
        if matches!(origin, Origin::Opaque(_)) {
            return Err(IdbError::SecurityError);
        }
        let mut state = self.registry.lock().unwrap();
        let db = DbId { origin: origin.clone(), name: name.into() };
        let id = state.id();
        state.opens.insert(id, OpenJob { db, operation, change: None, deleting: false });
        drop(state);
        notify(&self.registry);
        Ok(id)
    }

    pub fn cancel_open(&self, ticket: u64) {
        let mut state = self.registry.lock().unwrap();
        if state.opens.get(&ticket).is_some_and(|j| !j.deleting) {
            state.opens.remove(&ticket);
        }
        drop(state);
        notify(&self.registry);
    }

    pub fn take_versionchange(&self, connection: u64) -> Option<(u64, Option<u64>)> {
        let mut state = self.registry.lock().unwrap();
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

    pub fn ack_versionchange(&self, connection: u64) {
        let mut state = self.registry.lock().unwrap();
        for change in state.opens.values_mut().filter_map(|j| j.change.as_mut()) {
            if change.notices.get(&connection) == Some(&true) {
                change.notices.remove(&connection);
            }
        }
        drop(state);
        notify(&self.registry);
    }

    pub fn close_connection(&self, connection: u64) {
        let mut state = self.registry.lock().unwrap();
        if let Some(conn) = state.connections.get_mut(&connection) {
            conn.closing = true;
        }
        for change in state.opens.values_mut().filter_map(|j| j.change.as_mut()) {
            change.notices.remove(&connection);
        }
        state.finish_close(connection);
        drop(state);
        notify(&self.registry);
    }

    pub fn poll_open(&self, ticket: u64) -> Result<OpenResult, IdbError> {
        // The first open can read a disk snapshot. It runs on the request worker, outside
        // the connection registry; enqueue only reserves the request's FIFO position.
        let id = self.registry.lock().unwrap().opens.get(&ticket).ok_or(IdbError::InvalidStateError)?.db.clone();
        let store = self.store(&id.origin).inspect_err(|_| self.cancel_open(ticket))?;
        let mut state = self.registry.lock().unwrap();
        let write_gate = state.gates.entry(id.origin.clone()).or_default().clone();
        let db = Database { id, store, write_gate };
        let job = state.opens.get(&ticket).ok_or(IdbError::InvalidStateError)?;
        if job.deleting
            || state.opens.range(..ticket).any(|(_, j)| j.db == db.id)
            || state.connections.values().any(|c| c.db.id == db.id && c.upgrading)
        {
            return Ok(OpenResult::Pending);
        }
        let mut metadata = match db.metadata() {
            Ok(value) => value.unwrap_or_else(|| DbMetadata::new(db.id.name.clone())),
            Err(error) => {
                drop(state);
                self.cancel_open(ticket);
                return Err(error);
            }
        };
        let old_version = metadata.version;
        let new_version = match job.operation {
            Operation::Open(v) => Some(v.unwrap_or(old_version.max(1))),
            Operation::Delete => None,
        };
        if let Some(version) = new_version {
            if version < old_version
                || (old_version == 0 && db.store.list_prefix("m/").len() >= self.limits.max_databases)
            {
                let error = if version < old_version { IdbError::VersionError } else { IdbError::QuotaExceededError };
                state.opens.remove(&ticket);
                drop(state);
                notify(&self.registry);
                return Err(error);
            }
            if version == old_version {
                state.opens.remove(&ticket);
                let connection = state.connect(db, false);
                drop(state);
                notify(&self.registry);
                return Ok(OpenResult::Opened { connection, metadata });
            }
        }
        let peers: Vec<_> =
            state.connections.iter().filter(|(_, c)| c.db.id == db.id).map(|(&id, c)| (id, c.closing)).collect();
        if !peers.is_empty() {
            let job = state.opens.get_mut(&ticket).unwrap();
            if job.change.is_none() {
                let notices = peers.iter().filter(|(_, closing)| !closing).map(|(id, _)| (*id, false)).collect();
                job.change = Some(Change { old: old_version, new: new_version, notices, blocked_sent: false });
                drop(state);
                notify(&self.registry);
                return Ok(OpenResult::Pending);
            }
            let change = job.change.as_mut().unwrap();
            if change.notices.is_empty() && !change.blocked_sent {
                change.blocked_sent = true;
                return Ok(OpenResult::Blocked { old_version, new_version });
            }
            return Ok(OpenResult::Pending);
        }
        if let Some(version) = new_version {
            state.opens.remove(&ticket);
            let connection = state.connect(db.clone(), true);
            metadata.version = version;
            let scope = metadata.stores.keys().cloned().collect();
            drop(state);
            let tx = self.transaction(&db, metadata, scope, TxMode::VersionChange, connection, None);
            return Ok(OpenResult::Upgrade { connection, old_version, tx });
        }
        // Keep the FIFO position reserved until the atomic deletion completes, but release the
        // registry mutex before any I/O so other origins and open connections can progress.
        state.opens.get_mut(&ticket).unwrap().deleting = true;
        drop(state);
        let erased = if old_version == 0 { Ok(()) } else { db.erase() };
        self.registry.lock().unwrap().opens.remove(&ticket);
        notify(&self.registry);
        erased?;
        Ok(OpenResult::Deleted { old_version })
    }

    pub fn queue_transaction(&self, connection: u64, mut scope: Vec<String>, mode: TxMode) -> Result<u64, IdbError> {
        let mut state = self.registry.lock().unwrap();
        let conn = state.connections.get(&connection).ok_or(IdbError::InvalidStateError)?;
        if conn.closing || conn.upgrading || mode == TxMode::VersionChange {
            return Err(IdbError::InvalidStateError);
        }
        if scope.is_empty() {
            return Err(IdbError::InvalidAccessError);
        }
        let db = conn.db.clone();
        let metadata = db.metadata()?.ok_or(IdbError::InvalidStateError)?;
        if scope.iter().any(|name| !metadata.stores.contains_key(name)) {
            return Err(IdbError::NotFoundError);
        }
        scope.sort();
        scope.dedup();
        let id = state.id();
        state.transactions.insert(id, TxJob { db, connection, scope, mode, running: false });
        drop(state);
        notify(&self.registry);
        Ok(id)
    }

    pub fn cancel_transaction(&self, ticket: u64) {
        let mut state = self.registry.lock().unwrap();
        if let Some(job) = state.transactions.get(&ticket) {
            if job.running {
                return;
            }
            let connection = job.connection;
            state.transactions.remove(&ticket);
            state.finish_close(connection);
        }
        drop(state);
        notify(&self.registry);
    }

    pub fn poll_transaction(&self, ticket: u64) -> Result<Option<TransactionState>, IdbError> {
        let mut state = self.registry.lock().unwrap();
        let job = state.transactions.get(&ticket).ok_or(IdbError::InvalidStateError)?;
        if job.running {
            return Err(IdbError::InvalidStateError);
        }
        // Writers stage a complete metadata snapshot (including key generators). Serialize them
        // database-wide; readers share their consistent committed view until a writer is queued.
        if state.transactions.range(..ticket).any(|(_, other)| {
            other.db.id == job.db.id && (other.mode != TxMode::ReadOnly || job.mode != TxMode::ReadOnly)
        }) {
            return Ok(None);
        }
        let job = state.transactions.get_mut(&ticket).unwrap();
        let metadata = match job.db.metadata().and_then(|m| m.ok_or(IdbError::InvalidStateError)) {
            Ok(metadata) => metadata,
            Err(error) => {
                drop(state);
                self.cancel_transaction(ticket);
                return Err(error);
            }
        };
        job.running = true;
        let tx = self.transaction(&job.db, metadata, job.scope.clone(), job.mode, job.connection, Some(ticket));
        Ok(Some(tx))
    }

    fn transaction(
        &self,
        db: &Database,
        metadata: DbMetadata,
        scope: Vec<String>,
        mode: TxMode,
        connection: u64,
        ticket: Option<u64>,
    ) -> TransactionState {
        let lease = TransactionLease {
            shared: self.registry.clone(),
            connection,
            ticket,
            write_gate: db.write_gate.clone(),
            committed: false,
        };
        TransactionState::new(db.id.origin.to_string(), metadata, mode, scope, self.limits, lease)
    }
}

/// Disk-facing tasks for an event loop. Ids are supplied by the caller.
pub enum IdbIoRequest {
    Open(u64, Origin), Commit(u64, TransactionState, Arc<dyn KvStore>), List(u64, Origin),
}
pub enum IdbIoReply {
    Open(u64, Result<(OpenResult, Arc<dyn KvStore>), IdbError>),
    Commit(u64, Result<(), IdbError>), List(u64, Result<Vec<(String, u64)>, IdbError>),
}

// Navigation may drop the mailbox even after a successful reply was sent.
struct Delivery { engine: Arc<IdbEngine>, reply: Option<IdbIoReply> }
impl Drop for Delivery {
    fn drop(&mut self) {
        if let Some(IdbIoReply::Open(_, Ok((OpenResult::Opened { connection, .. } |
                OpenResult::Upgrade { connection, .. }, _)))) = self.reply.take() {
            self.engine.close_connection(connection);
        }
    }
}

use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};
pub struct IdbWorker {
    send: mpsc::SyncSender<IdbIoRequest>,
    replies: mpsc::Receiver<Delivery>,
    ready: Arc<AtomicBool>,
}
impl IdbWorker {
    pub fn new(engine: Arc<IdbEngine>, wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let (send, jobs) = mpsc::sync_channel(1);
        let (out, replies) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv() {
                let reply = match job {
                    IdbIoRequest::Open(id, origin) => IdbIoReply::Open(id, engine.poll_open(id)
                        .and_then(|result| Ok((result, engine.store(&origin)?)))),
                    IdbIoRequest::Commit(id, tx, store) => IdbIoReply::Commit(id, tx.commit(store.as_ref(), engine.limits.quota_bytes)),
                    IdbIoRequest::List(id, origin) => IdbIoReply::List(id, engine.databases(&origin)),
                };
                if out.send(Delivery { engine: engine.clone(), reply: Some(reply) }).is_err() { break; }
                flag.store(true, Ordering::Release);
                if let Some(wake) = &wake { wake(); }
            }
        });
        Self { send, replies, ready }
    }
    pub fn ready(&self) -> bool { self.ready.load(Ordering::Acquire) }
    pub fn receive(&self) -> Option<IdbIoReply> {
        self.ready.store(false, Ordering::Release);
        self.replies.try_recv().ok().and_then(|mut delivery| delivery.reply.take())
    }
    pub fn try_send(&self, job: IdbIoRequest) -> Result<(), mpsc::TrySendError<IdbIoRequest>> { self.send.try_send(job) }
}
