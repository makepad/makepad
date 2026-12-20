#![forbid(unsafe_code)]

//! Each browser grant owns a renderer endpoint. Only database names and
//! worker tickets cross IPC. Profile paths and partition keys never do.
use crate::*;
use crate::schema::{Reader, Writer};
use crate::worker::{Control, PacketCredit, WorkerPool};
use makepad_web_net::origin::{StorageNamespace, StoragePartition};
use paged_store::{Direction, FaultInjectingFs, Profile, ProfileConfig, ReadSnapshot};
use std::collections::{HashMap, HashSet};
use std::ops::Bound::Unbounded;
use std::sync::{Arc, Mutex, Weak};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) type PinnedOrigins = HashMap<StorageKey, Arc<Vec<ReadSnapshot>>>;

/// First access materializes this origin only. References in the graph
/// are digests. Stream each sidecar once regardless of alias count.
pub(crate) fn copy_origin(profile: &Arc<Profile>, origin: &[u8], pins: &[ReadSnapshot]) -> Result<(), IdbError> {
    let path = Profile::origin_path(origin);
    let mut created = Vec::new();
    let result = (|| {
        for pin in pins {
            let stage = profile.stage_in(&path, &pin.app_header().app_tag, Default::default())?;
            let mut writer = stage.database().write()?;
            writer.set_app_header(pin.app_header().clone())?;
            let mut rows = pin.scan(Unbounded, Unbounded, Direction::Next)?;
            while let Some((key, value)) = rows.next_row(pin)? {
                if key.first() == Some(&2) && !value.starts_with(b"IDBV02\0") {
                    let mut blobs = std::collections::BTreeMap::new();
                    crate::wire_codec::count_blobs(&value, &mut blobs)?;
                    for (id, info) in blobs {
                        for _ in 0..info.refcount {
                            if writer.blob_info(id)?.is_some() { writer.inc_blob_ref(id)?; }
                            else { writer.stage_blob_from(id, info.byte_len, pin.pin_blob(id)?.open_reader())?; }
                        }
                    }
                }
                writer.put(&key, &value)?;
            }
            writer.commit(paged_store::Durability::Relaxed)?;
            created.push(stage.promote()?);
        }
        Ok(())
    })();
    if result.is_err() {
        for db in created { db.delete_database()?; }
    }
    result
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct IdbPinId(u64);

struct Snapshot {
    source: StorageNamespace,
    origins: PinnedOrigins,
    limits: IdbLimits,
}

struct Namespace {
    engine: Arc<IdbEngine>,
    grants: Vec<(Option<u64>, Weak<Endpoint>)>,
    base: Option<IdbPinId>,
}

#[derive(Default)]
struct Registry {
    spaces: HashMap<StorageNamespace, Namespace>,
    pins: HashMap<IdbPinId, Snapshot>,
    next_pin: u64,
}

/// All fresh namespaces draw cache and dirty-page admission credits from
/// this broker. Page identities remain private to each PagedDb incarnation.
#[derive(Default)]
pub struct IdbBroker {
    registry: Mutex<Registry>,
    config: ProfileConfig,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct IdbCloseReport {
    pub aborted_transactions: usize,
    pub released_pins: usize,
    pub open_handles_after: usize,
}

impl IdbBroker {
    pub fn new(config: ProfileConfig) -> Self {
        Self { config, registry: Mutex::default() }
    }

    fn memory(&self, limits: IdbLimits) -> Result<Arc<IdbEngine>, IdbError> {
        let fs = FaultInjectingFs::new();
        fs.trace(false);
        Ok(Arc::new(IdbEngine::with_filesystem(Arc::new(fs), None, limits, self.config.clone())?))
    }

    pub fn attach(&self, namespace: StorageNamespace, engine: Arc<IdbEngine>) -> Result<(), IdbError> {
        if engine.remote.is_some() { return Err(IdbError::SecurityError); }
        let mut state = self.registry.lock().unwrap();
        if state.spaces.contains_key(&namespace)
            || state.spaces.values().any(|entry| std::ptr::eq(&**entry.engine, &**engine)) {
            return Err(IdbError::InvalidStateError);
        }
        state.spaces.insert(namespace, Namespace { engine, grants: Vec::new(), base: None });
        Ok(())
    }

    pub fn open_namespace(&self, namespace: StorageNamespace, limits: IdbLimits) -> Result<Arc<IdbEngine>, IdbError> {
        let mut state = self.registry.lock().unwrap();
        if let Some(space) = state.spaces.get(&namespace) { return Ok(space.engine.clone()); }
        let engine = self.memory(limits)?;
        state.spaces.insert(namespace, Namespace { engine: engine.clone(), grants: Vec::new(), base: None });
        Ok(engine)
    }

    pub fn grant(&self, partition: &StoragePartition) -> Result<IdbGrant, IdbError> {
        self.issue(partition, None)
    }

    pub fn grant_for_context(&self, partition: &StoragePartition, context: u64) -> Result<IdbGrant, IdbError> {
        self.issue(partition, Some(context))
    }

    fn issue(&self, partition: &StoragePartition, context: Option<u64>) -> Result<IdbGrant, IdbError> {
        let mut state = self.registry.lock().unwrap();
        let space = state.spaces.get_mut(&partition.namespace()).ok_or(IdbError::SecurityError)?;
        let grant = IdbGrant::new(space.engine.clone(), partition)?;
        space.grants.retain(|(_, entry)| entry.strong_count() > 0);
        space.grants.push((context, Arc::downgrade(&grant.0)));
        Ok(grant)
    }

    /// Multiple contexts may share one namespace. Draining any one of
    /// them must still abort its transactions and revoke all its grants.
    pub fn close_context(&self, namespace: StorageNamespace, context: u64) -> usize {
        let mut state = self.registry.lock().unwrap();
        let Some(space) = state.spaces.get_mut(&namespace) else { return 0 };
        let drained: Vec<_> = space.grants.extract_if(.., |(id, _)| *id == Some(context))
            .filter_map(|(_, weak)| weak.upgrade()).collect();
        drop(state);
        drained.into_iter().map(|grant| grant.revoke()).sum()
    }

    pub fn pin_snapshot(&self, namespace: StorageNamespace) -> Result<IdbPinId, IdbError> {
        let engine = self.registry.lock().unwrap().spaces.get(&namespace)
            .ok_or(IdbError::InvalidStateError)?.engine.clone();
        let origins = engine.pin_origins()?;
        let mut state = self.registry.lock().unwrap();
        if !state.spaces.get(&namespace).is_some_and(|entry| Arc::ptr_eq(&entry.engine, &engine)) {
            return Err(IdbError::InvalidStateError);
        }
        state.next_pin = state.next_pin.checked_add(1).ok_or(IdbError::QuotaExceededError)?;
        let id = IdbPinId(state.next_pin);
        state.pins.insert(id, Snapshot { source: namespace, origins, limits: engine.limits });
        Ok(id)
    }

    pub fn fork_namespace(&self, pin: IdbPinId, child: StorageNamespace) -> Result<Arc<IdbEngine>, IdbError> {
        let mut state = self.registry.lock().unwrap();
        if state.spaces.contains_key(&child) || state.spaces.values().any(|s| s.base == Some(pin)) {
            return Err(IdbError::InvalidStateError);
        }
        let base = state.pins.get(&pin).ok_or(IdbError::InvalidStateError)?;
        let engine = self.memory(base.limits)?;
        engine.inherit(base.origins.clone());
        state.spaces.insert(child, Namespace { engine: engine.clone(), grants: Vec::new(), base: Some(pin) });
        Ok(engine)
    }

    pub fn unpin_snapshot(&self, pin: IdbPinId) -> Result<usize, IdbError> {
        let engine = self.registry.lock().unwrap().spaces.values()
            .find(|s| s.base == Some(pin)).map(|s| s.engine.clone());
        if let Some(engine) = engine { engine.materialize()?; }
        let mut state = self.registry.lock().unwrap();
        if let Some(space) = state.spaces.values_mut().find(|s| s.base == Some(pin)) { space.base = None; }
        let snapshot = state.pins.remove(&pin).ok_or(IdbError::InvalidStateError)?;
        drop(state);
        Ok(snapshot.origins.values().map(|pins| pins.len()).sum())
    }

    pub fn close_namespace(&self, namespace: StorageNamespace) -> IdbCloseReport {
        let mut state = self.registry.lock().unwrap();
        let Some(space) = state.spaces.remove(&namespace) else { return IdbCloseReport::default() };
        let attached: HashSet<_> = state.spaces.values().filter_map(|s| s.base).collect();
        let expired: Vec<_> = state.pins.extract_if(|pin, entry| {
            Some(*pin) == space.base || entry.source == namespace && !attached.contains(pin)
        }).map(|(_, entry)| entry).collect();
        drop(state);
        space.engine.inherit(PinnedOrigins::default());
        let mut report = IdbCloseReport::default();
        for grant in space.grants.into_iter().filter_map(|(_, weak)| weak.upgrade()) {
            report.aborted_transactions += grant.revoke();
            report.open_handles_after += usize::from(!grant.revoked.load(Ordering::Acquire));
        }
        report.released_pins = expired.iter().flat_map(|p| p.origins.values()).map(|pins| pins.len()).sum();
        report
    }
}

pub struct IdbSubscription {
    engine: Weak<IdbEngine>,
    peer: Weak<Endpoint>,
    id: u64,
}

impl Drop for IdbSubscription {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.upgrade() { engine.unsubscribe(self.id); }
        if let Some(peer) = self.peer.upgrade() { peer.revoke(); }
    }
}

/// A host-only revocation handle. The IPC dispatcher owns it and drops it
/// on EOF or tab replacement. Remote clients have no way to acquire another.
pub struct IdbGrant(Arc<Endpoint>);
struct Endpoint {
    // Revocation and IPC admission never wait for the coordinator, even
    // when an engine notification calls back into the owner of the grant.
    revoked: Arc<AtomicBool>,
    engine: Weak<IdbEngine>,
    active: AtomicUsize,
    peer: Mutex<Option<Peer>>,
}

struct Peer {
    key: StorageKey,
    engine: Arc<IdbEngine>,
    tracked: bool,
    opens: HashSet<u64>,
    notices: HashSet<u64>,
    reservations: HashSet<u64>,
    workers: HashMap<u64, IdbWorker>,
    connections: HashMap<u64, (u64, u64, u64)>,
    active: HashMap<(u64, u64), u64>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        for c in self.notices.drain() { self.engine.ack_versionchange(c); }
        for ticket in self.opens.drain() { self.engine.cancel_open(ticket); }
        for ticket in self.reservations.drain() { self.engine.cancel_transaction(ticket); }
        // Each worker's Drop queues its priority disconnect.
    }
}

type Response = Result<Vec<u8>, IdbError>;
type Deliver = Box<dyn FnOnce(Response) + Send>;

// A disconnected port can discard queued commands. Even then every admitted
// packet settles exactly once and releases its byte and count credits.
struct Answer {
    deliver: Option<Deliver>,
    _credit: PacketCredit,
}

impl Answer {
    fn send(mut self, result: Response) { self.deliver.take().unwrap()(result); }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(deliver) = self.deliver.take() { deliver(Err(IdbError::SecurityError)); }
    }
}

impl Endpoint {
    fn revoke(self: &Arc<Self>) -> usize {
        if self.revoked.swap(true, Ordering::AcqRel) { return 0; }
        let count = self.active.load(Ordering::Acquire);
        if let Some(engine) = self.engine.upgrade() {
            if let Some(pool) = engine.workers.get() {
                pool.disconnect();
            }
        }
        count
    }

    fn live(&self) -> bool { !self.revoked.load(Ordering::Acquire) }

    fn exchange(self: &Arc<Self>, request: &[u8]) -> Response {
        let (send, reply) = std::sync::mpsc::sync_channel(1);
        self.dispatch(request.to_vec(), Box::new(move |result| { let _ = send.send(result); }))?;
        reply.recv().map_err(|_| IdbError::UnknownError)?
    }

    fn dispatch(self: &Arc<Self>, bytes: Vec<u8>, deliver: Deliver) -> Result<(), IdbError> {
        if !self.live() { return Err(IdbError::SecurityError); }
        let engine = self.engine.upgrade().ok_or(IdbError::SecurityError)?;
        let endpoint = Arc::downgrade(self);
        // The count budget includes the fixed request envelope. A large
        // write cannot consume the bytes needed for close/abort/ack.
        let charge = bytes.capacity().saturating_sub(size_of::<Request>());
        engine.workers.get_or_init(WorkerPool::new).dispatch(charge, move |credit, grants| {
            let answer = Answer { deliver: Some(deliver), _credit: credit };
            let Some(endpoint) = endpoint.upgrade() else { return };
            let request = (|| {
                let mut r = Reader(&bytes);
                if r.u8()? != 1 { return Err(IdbError::DataError); }
                let request = Request::decode(&mut r)?;
                r.end()?;
                Ok(request)
            })();
            let request = match request {
                Ok(request) => request,
                Err(error) => return answer.send(Err(error)),
            };
            let mut answer = Some(answer);
            let result = {
                let mut guard = endpoint.peer.lock().unwrap();
                let Some(peer) = guard.as_mut() else { return };
                if !endpoint.live() { return; }
                if !peer.tracked {
                    peer.tracked = true;
                    let owner = endpoint.clone();
                    grants.track(endpoint.revoked.clone(), move || {
                        let peer = owner.peer.lock().unwrap().take();
                        drop(peer);
                    });
                }
                let result = peer.perform(request, &endpoint, &mut answer);
                endpoint.active.store(peer.reservations.len() + peer.active.len(), Ordering::Release);
                result
            };
            if let Some(answer) = answer {
                if endpoint.live() { answer.send(Self::encode(result)); }
            }
        })
    }

    fn encode(result: Result<Reply, IdbError>) -> Response {
        let mut reply = Writer(vec![1]);
        match result {
            Ok(value) => { reply.u8(0); value.encode(&mut reply)?; }
            Err(error) => { reply.u8(1); error.encode(&mut reply)?; }
        }
        Ok(reply.0)
    }
}

impl Drop for IdbGrant {
    fn drop(&mut self) { self.0.revoke(); }
}

impl std::fmt::Debug for IdbGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("IdbGrant") }
}

impl IdbGrant {
    pub fn new(engine: Arc<IdbEngine>, partition: &StoragePartition) -> Result<Self, IdbError> {
        if engine.remote.is_some() || matches!(partition.origin(), makepad_web_net::Origin::Opaque(_)) {
            return Err(IdbError::SecurityError);
        }
        let key = StorageKey::from(partition);
        Ok(Self(Arc::new(Endpoint {
            engine: Arc::downgrade(&engine), revoked: Arc::default(), active: AtomicUsize::new(0),
            peer: Mutex::new(Some(Peer {
                key, engine, tracked: false, opens: HashSet::new(), notices: HashSet::new(), reservations: HashSet::new(),
                workers: HashMap::new(), connections: HashMap::new(), active: HashMap::new(),
            })),
        })))
    }

    pub fn exchange(&self, request: &[u8]) -> Result<Vec<u8>, IdbError> { self.0.exchange(request) }

    /// Queue a version-1 exchange without waiting on the IPC reader. On
    /// refusal the caller still owns delivery of the transport error.
    pub fn dispatch(&self, bytes: Vec<u8>, deliver: impl FnOnce(Result<Vec<u8>, IdbError>) + Send + 'static)
        -> Result<(), IdbError> {
        self.0.dispatch(bytes, Box::new(deliver))
    }

    /// The IPC writer holds this subscription until disconnect. Revoke
    /// pending opens and transactions even if the host retains a crashed tab.
    pub fn watch_peer(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Option<IdbSubscription> {
        let peer = self.0.peer.lock().unwrap();
        let peer = peer.as_ref()?;
        if !self.0.live() { return None; }
        let id = peer.engine.subscribe_key(&peer.key, wake);
        Some(IdbSubscription { engine: Arc::downgrade(&peer.engine), peer: Arc::downgrade(&self.0), id })
    }

    pub fn client(&self) -> Result<Arc<IdbEngine>, IdbError> {
        let weak = Arc::downgrade(&self.0);
        let peer = self.0.peer.lock().unwrap();
        let peer = peer.as_ref().ok_or(IdbError::SecurityError)?;
        if !self.0.live() { return Err(IdbError::SecurityError); }
        let client = IdbClient::new(peer.key.clone(), Arc::new(move |bytes| {
            weak.upgrade().ok_or(IdbError::SecurityError)?.exchange(bytes)
        }));
        let engine = IdbEngine::from_client(client, peer.engine.limits);
        let target = Arc::downgrade(&engine);
        let id = peer.engine.subscribe_key(&peer.key, Arc::new(move || {
            if let Some(engine) = target.upgrade() { engine.notify_clients(); }
        }));
        engine.remote.as_ref().unwrap().subscription.lock().unwrap()
            .replace(IdbSubscription { engine: Arc::downgrade(&peer.engine), peer: Weak::new(), id });
        Ok(engine)
    }
}

enum Request {
    Open(IdbName, Option<u64>, bool),
    CancelOpen(u64),
    Reserve(u64, Vec<IdbName>, bool),
    CancelTransaction(u64),
    Change(u64),
    Execute(u64, WorkerCmd),
    Control(u64, Control),
}

enum Reply {
    Ticket(u64),
    Change(Option<(u64, Option<u64>)>),
    Event(Option<WorkerEvent>),
}

impl Peer {
    fn perform(&mut self, request: Request, endpoint: &Arc<Endpoint>, answer: &mut Option<Answer>) -> Result<Reply, IdbError> {
        let owns = |connection| self.connections.contains_key(&connection);
        match request {
            Request::Open(name, version, delete) => {
                let ticket = if delete {
                    self.engine.delete_database(&self.key, name)?
                } else { self.engine.open(&self.key, name, version)? };
                self.opens.insert(ticket);
                Ok(Reply::Ticket(ticket))
            }
            Request::Reserve(connection, scope, write) if owns(connection) => {
                let mode = if write { TxMode::ReadWrite } else { TxMode::ReadOnly };
                let ticket = self.engine.reserve_transaction(connection, scope, mode)?;
                self.reservations.insert(ticket);
                Ok(Reply::Ticket(ticket))
            }
            Request::Change(connection) if owns(connection) => {
                let notice = self.engine.take_versionchange(connection);
                if notice.is_some() { self.notices.insert(connection); }
                Ok(Reply::Change(notice))
            }
            Request::CancelOpen(ticket) if self.opens.remove(&ticket) => {
                self.engine.cancel_open(ticket);
                Ok(Reply::Event(None))
            }
            Request::CancelTransaction(ticket) if self.reservations.remove(&ticket) => {
                self.engine.cancel_transaction(ticket);
                Ok(Reply::Event(None))
            }
            Request::Execute(id, cmd) => {
                match &cmd {
                    WorkerCmd::Open { ticket, .. } if !self.opens.contains(ticket) => return Err(IdbError::SecurityError),
                    WorkerCmd::Begin { ticket, .. } if !self.reservations.contains(ticket) => return Err(IdbError::SecurityError),
                    _ => {}
                }
                let worker = self.workers.entry(id).or_insert_with(|| {
                    IdbWorker::brokered(self.engine.clone(), self.key.clone(), endpoint.revoked.clone())
                });
                let begin = if let WorkerCmd::Begin { ticket, .. } = cmd { Some(ticket) } else { None };
                let open = if let WorkerCmd::Open { tx, .. } = cmd { Some(tx) } else { None };
                let port = worker.port_id();
                let endpoint = Arc::downgrade(endpoint);
                let answer = answer.take().unwrap();
                worker.submit(cmd, Some(Box::new(move |event| {
                    let Some(endpoint) = endpoint.upgrade() else { return };
                    {
                        let mut guard = endpoint.peer.lock().unwrap();
                        let Some(peer) = guard.as_mut() else { return };
                        if peer.workers.get(&id).map(IdbWorker::port_id) != Some(port) { return; }
                        match &event {
                            Some(WorkerEvent::Open(t, result)) => {
                                if !matches!(result, Ok(OpenReply::Pending | OpenReply::Blocked { .. })) {
                                    peer.opens.remove(t);
                                }
                                if let Ok(OpenReply::Opened { connection, upgrade_from, .. }) = result {
                                    let tx = open.unwrap();
                                    peer.connections.insert(*connection, (id, *t, tx));
                                    if upgrade_from.is_some() { peer.active.insert((id, tx), *t); }
                                }
                            }
                            Some(WorkerEvent::Begun(tx, result)) => {
                                if !matches!(result, Ok(false)) { peer.reservations.remove(&begin.unwrap()); }
                                if matches!(result, Ok(true)) { peer.active.insert((id, *tx), begin.unwrap()); }
                            }
                            Some(WorkerEvent::Committed(tx) | WorkerEvent::TxAbortedAck(tx, _)) => {
                                peer.active.remove(&(id, *tx));
                            }
                            _ => {}
                        }
                        endpoint.active.store(peer.reservations.len() + peer.active.len(), Ordering::Release);
                    }
                    if !endpoint.live() { return; }
                    // Encoding can read pinned sidecars. Keep it on this worker.
                    let result = Endpoint::encode(Ok(Reply::Event(event)));
                    if endpoint.live() { answer.send(result); }
                }))).map_err(|_| IdbError::QuotaExceededError)?;
                Ok(Reply::Event(None))
            }
            Request::Control(id, control) => {
                let worker = self.workers.get(&id).ok_or(IdbError::InvalidStateError)?;
                match control {
                    Control::Abort(tx, ticket) => {
                        // Begin may have promoted a reservation before script
                        // consumed its reply. Only the matching lease may abort it.
                        if ticket.is_some_and(|t| !self.reservations.remove(&t) && self.active.get(&(id, tx)) != Some(&t)) {
                            return Err(IdbError::SecurityError);
                        }
                        self.active.remove(&(id, tx));
                    }
                    Control::Close(c) => {
                        if !self.connections.get(&c).is_some_and(|&(owner, _, _)| owner == id) { return Err(IdbError::SecurityError); }
                        self.connections.remove(&c);
                    }
                    Control::EndVersionchange(c) if !self.notices.remove(&c) => return Err(IdbError::SecurityError),
                    Control::CancelOpen(t) => {
                        if !self.opens.remove(&t) {
                            let (&connection, &(_, _, tx)) = self.connections.iter().find(|(_, (owner, ticket, _))|
                                *owner == id && *ticket == t).ok_or(IdbError::SecurityError)?;
                            self.connections.remove(&connection);
                            self.active.remove(&(id, tx));
                        }
                    }
                    Control::Disconnect => {
                        self.connections.retain(|_, (owner, _, _)| *owner != id);
                        self.active.retain(|(owner, _), _| *owner != id);
                        self.workers.remove(&id);
                        return Ok(Reply::Event(None));
                    }
                    _ => {}
                }
                let endpoint = Arc::downgrade(endpoint);
                let answer = answer.take().unwrap();
                worker.submit_control(control, Some(Box::new(move |event| {
                    if endpoint.upgrade().is_some_and(|e| e.live()) {
                        answer.send(Endpoint::encode(Ok(Reply::Event(event))));
                    }
                })));
                Ok(Reply::Event(None))
            }
            _ => Err(IdbError::SecurityError),
        }
    }
}

type Exchange = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, IdbError> + Send + Sync>;

pub struct IdbClient {
    key: StorageKey,
    exchange: Exchange,
    subscription: Mutex<Option<IdbSubscription>>,
}

impl IdbClient {
    pub fn new(key: StorageKey, exchange: Exchange) -> Self {
        Self { key, exchange, subscription: Mutex::default() }
    }

    fn call(&self, request: Request) -> Result<Reply, IdbError> {
        let mut bytes = Writer(vec![1]);
        request.encode(&mut bytes)?;
        // An EOF during a commit has an indeterminate outcome. Never replay it.
        let response = (self.exchange)(&bytes.0)?;
        let mut r = Reader(&response);
        if r.u8()? != 1 { return Err(IdbError::UnknownError); }
        if r.bool()? { return Err(IdbError::decode(&mut r)?); }
        let reply = Reply::decode(&mut r)?;
        r.end()?;
        Ok(reply)
    }

    pub(crate) fn open(&self, key: StorageKey, name: IdbName, version: Option<u64>, delete: bool) -> Result<u64, IdbError> {
        if key != self.key { return Err(IdbError::SecurityError); }
        let Reply::Ticket(t) = self.call(Request::Open(name, version, delete))? else { return Err(IdbError::UnknownError) };
        Ok(t)
    }

    pub(crate) fn reserve(&self, connection: u64, scope: Vec<IdbName>, mode: TxMode) -> Result<u64, IdbError> {
        if mode == TxMode::VersionChange { return Err(IdbError::InvalidStateError); }
        let Reply::Ticket(t) = self.call(Request::Reserve(connection, scope, mode == TxMode::ReadWrite))?
            else { return Err(IdbError::UnknownError) };
        Ok(t)
    }

    pub(crate) fn cancel_open(&self, ticket: u64) { let _ = self.call(Request::CancelOpen(ticket)); }
    pub(crate) fn cancel_transaction(&self, ticket: u64) { let _ = self.call(Request::CancelTransaction(ticket)); }
    pub(crate) fn take_versionchange(&self, connection: u64) -> Option<(u64, Option<u64>)> {
        let Reply::Change(change) = self.call(Request::Change(connection)).ok()? else { return None };
        change
    }

    pub(crate) fn execute(&self, key: &StorageKey, id: u64, cmd: WorkerCmd) -> WorkerEvent {
        let error = if key == &self.key { IdbError::UnknownError } else { IdbError::SecurityError };
        let failure = match cmd {
            WorkerCmd::Open { ticket, .. } => WorkerEvent::Open(ticket, Err(error)),
            WorkerCmd::Begin { tx, .. } => WorkerEvent::Begun(tx, Err(error)),
            WorkerCmd::List(id) => WorkerEvent::List(id, Err(error)),
            WorkerCmd::Request { tx, task, .. } => WorkerEvent::TaskErr(tx, task, error),
            WorkerCmd::Schema { tx, task, .. } => WorkerEvent::SchemaErr(tx, task, error),
            WorkerCmd::Commit(tx) => WorkerEvent::TxAbortedAck(tx, Some(error)),
        };
        if key == &self.key {
            if let Ok(Reply::Event(Some(event))) = self.call(Request::Execute(id, cmd)) { return event; }
        }
        failure
    }

    pub(crate) fn control(&self, id: u64, control: Control) -> Option<WorkerEvent> {
        let abort = match control { Control::Abort(tx, _) => Some(tx), _ => None };
        match self.call(Request::Control(id, control)) {
            Ok(Reply::Event(event)) => event,
            _ => abort.map(|tx| WorkerEvent::TxAbortedAck(tx, Some(IdbError::UnknownError))),
        }
    }
}

trait Transfer: Sized {
    fn encode(&self, out: &mut Writer) -> Result<(), IdbError>;
    fn decode(input: &mut Reader<'_>) -> Result<Self, IdbError>;
}

macro_rules! transfer {
    ($ty:ty, $value:ident, $out:ident, $encode:block, $input:ident, $decode:expr) => {
        impl Transfer for $ty {
            fn encode(&self, $out: &mut Writer) -> Result<(), IdbError> {
                let $value = self;
                $encode
                Ok(())
            }
            fn decode($input: &mut Reader<'_>) -> Result<Self, IdbError> { Ok($decode) }
        }
    };
}

macro_rules! variants {
    ($ty:ty, $($tag:literal => $variant:ident $(($($field:ident),+))? $({$($named:ident),+})?),+ $(,)?) => {
        transfer!($ty, value, out, {
            match value {
                $(Self::$variant $(($($field),+))? $({$($named),+})? => {
                    out.u8($tag);
                    $($($field.encode(out)?;)+)?
                    $($($named.encode(out)?;)+)?
                })+
            }
        }, input, match input.u8()? {
            $($tag => Self::$variant $(( $(variants!(@read $field input)),+ ))?
                $({$($named: Transfer::decode(input)?),+})?,)+
            _ => return Err(IdbError::DataError),
        });
    };
    (@read $field:ident $input:ident) => { Transfer::decode($input)? };
}

variants!(Request, 0 => Open(name,version,delete), 1 => CancelOpen(t), 2 => Reserve(c,scope,write),
    3 => CancelTransaction(t), 4 => Change(c), 5 => Execute(id,cmd), 6 => Control(id,control));
variants!(Reply, 0 => Ticket(id), 1 => Change(change), 2 => Event(event));
variants!(WorkerCmd, 0 => Open { ticket, tx }, 1 => List(id), 2 => Begin { tx, ticket, strict },
    3 => Request { tx, task, op }, 4 => Schema { tx, task, change }, 5 => Commit(tx));
variants!(WorkerEvent, 0 => Open(ticket,r), 1 => List(id,r), 2 => Begun(tx,r), 3 => TaskOk(tx,id,r),
    4 => TaskErr(tx,id,error), 5 => SchemaOk(tx,id), 6 => SchemaErr(tx,id,error),
    7 => Committed(tx), 8 => TxAbortedAck(tx,error));
variants!(Control, 0 => Abort(tx,ticket), 1 => CommitReplyAck(tx), 2 => CancelOpen(ticket),
    3 => Close(c), 4 => EndVersionchange(c), 5 => Disconnect);
variants!(OpenReply, 0 => Pending, 1 => Blocked { old_version, new_version },
    2 => Deleted { old_version }, 3 => Opened { connection, metadata, upgrade_from });
variants!(RequestOp, 0 => Write { store, value, key, add }, 1 => Remove { store, range },
    2 => Read { store, index, range, direction, count, kind }, 3 => Cursor(op));
variants!(CursorOp, 0 => Open { id, store, index, range, direction, keys_only },
    1 => Move { id, how }, 2 => Write(id,value));
variants!(Motion, 0 => Advance(n), 1 => Continue(key), 2 => Primary(key,primary));
variants!(ReadKind, 0 => Get, 1 => GetKey, 2 => GetAll, 3 => GetAllKeys, 4 => GetAllRecords, 5 => Count);
variants!(CursorDirection, 0 => Next, 1 => NextUnique, 2 => Prev, 3 => PrevUnique);
variants!(RequestResult, 0 => Undefined, 1 => Key(key), 2 => Count(count), 3 => Rows(kind,rows), 4 => Cursor(reply));
variants!(SchemaChange, 0 => CreateStore { name, key_path, auto_increment }, 1 => DeleteStore { name },
    2 => RenameStore { from, to }, 3 => CreateIndex { store, name, key_path, unique, multi_entry },
    4 => DeleteIndex { store, name }, 5 => RenameIndex { store, from, to });
variants!(KeyPath, 0 => Single(path), 1 => Sequence(paths));
idb_errors!(variants);

transfer!(u64, v, w, { w.u64(*v); }, r, r.u64()?);
transfer!(u32, v, w, { w.u32(*v); }, r, r.u32()?);
transfer!(usize, v, w, { w.u64(*v as u64); }, r, r.u64()?.try_into().map_err(|_| IdbError::DataError)?);
transfer!(bool, v, w, { w.u8((*v).into()); }, r, r.bool()?);
transfer!(String, v, w, { w.bytes(v.as_bytes())?; }, r, r.string()?);
transfer!(IdbName, v, w, { w.utf16(v.as_utf16())?; }, r, Self(r.utf16()?));
transfer!(DbMetadata, v, w, { w.bytes(&encode_metadata(v)?)?; }, r, decode_metadata(r.bytes()?)?);
transfer!(IdbValue, v, w, { w.bytes(&encode_value(v)?)?; }, r, decode_value(r.bytes()?)?);
transfer!(IdbValue<IdbBlob>, v, w, { crate::wire_codec::write_reply_value(v, w)?; }, r,
    crate::wire_codec::read_reply_value(r.bytes()?)?);
transfer!(IdbKey, v, w, { w.bytes(&encode_key(v))?; }, r, decode_key(r.bytes()?)?);
transfer!(IdbKeyRange, v, w, {
    v.lower.encode(w)?; v.upper.encode(w)?; v.lower_open.encode(w)?; v.upper_open.encode(w)?;
}, r, match (Option::decode(r)?, Option::decode(r)?, r.bool()?, r.bool()?) {
    (Some(a), Some(b), lo, hi) => Self::bound(a, b, lo, hi)?,
    (None, Some(b), _, hi) => Self::upper_bound(b, hi),
    (Some(a), None, lo, _) => Self::lower_bound(a, lo),
    _ => return Err(IdbError::DataError),
});

macro_rules! fields {
    ($ty:ty, $($key:ident),+) => {
        transfer!($ty, v, w, { $(v.$key.encode(w)?;)+ }, r, Self { $($key: Transfer::decode(r)?),+ });
    };
}
fields!(CursorOptions, indexed, keys_only, direction);
fields!(CursorRow, key, primary_key);
fields!(CursorReply, id, opened, row, value);

impl<T: Transfer> Transfer for Vec<T> {
    fn encode(&self, w: &mut Writer) -> Result<(), IdbError> {
        w.count(self.len())?;
        for entry in self { entry.encode(w)?; }
        Ok(())
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, IdbError> { r.list(T::decode) }
}

impl<T: Transfer> Transfer for Option<T> {
    fn encode(&self, w: &mut Writer) -> Result<(), IdbError> {
        w.u8(self.is_some().into());
        if let Some(value) = self { value.encode(w)?; }
        Ok(())
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, IdbError> { r.bool()?.then(|| T::decode(r)).transpose() }
}

impl<T: Transfer> Transfer for Result<T, IdbError> {
    fn encode(&self, w: &mut Writer) -> Result<(), IdbError> {
        w.u8(self.is_ok().into());
        match self { Ok(v) => v.encode(w), Err(e) => e.encode(w) }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, IdbError> {
        Ok(if r.bool()? { Ok(T::decode(r)?) } else { Err(IdbError::decode(r)?) })
    }
}

impl<T: Transfer, U: Transfer> Transfer for (T, U) {
    fn encode(&self, w: &mut Writer) -> Result<(), IdbError> {
        self.0.encode(w)?;
        self.1.encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, IdbError> { Ok((T::decode(r)?, U::decode(r)?)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_preserves_dom_strings_and_distinguishes_internal_errors() {
        let name = IdbName(vec![0xd800, 0x0061, 0xdc00]);
        let mut bytes = Writer(Vec::new());
        name.encode(&mut bytes).unwrap();
        assert_eq!(bytes.0, [3, 0, 0, 0, 0, 216, 97, 0, 0, 220]);
        assert_eq!(IdbName::decode(&mut Reader(&bytes.0)), Ok(name));
        for n in 0..bytes.0.len() {
            assert_eq!(IdbName::decode(&mut Reader(&bytes.0[..n])), Err(IdbError::DataError));
        }
        for (error, tag) in [(IdbError::StrictUnavailable, 10), (IdbError::UnknownError, 14)] {
            bytes.0.clear();
            error.encode(&mut bytes).unwrap();
            assert_eq!(bytes.0, [tag]);
            assert_eq!(IdbError::decode(&mut Reader(&bytes.0)), Ok(error));
            assert_eq!(error.name(), "UnknownError");
        }
        assert_eq!(IdbError::decode(&mut Reader(&[16])), Err(IdbError::DataError));
    }
}
