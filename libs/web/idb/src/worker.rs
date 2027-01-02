#![forbid(unsafe_code)]
//! One pool per profile. A client is bound to a storage key, and owns its
//! transaction and cursor ids. Only owned, VM-independent values cross lanes.
use crate::engine::TransactionLease;
use crate::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock, mpsc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

#[derive(Debug)]
pub enum WorkerCmd {
    Open { ticket: u64, tx: u64 },
    List(u64),
    Begin { tx: u64, ticket: u64, strict: bool },
    Request { tx: u64, task: u64, op: RequestOp },
    Schema { tx: u64, task: u64, change: SchemaChange },
    Commit(u64),
}

#[derive(Debug)]
pub enum WorkerEvent {
    Open(u64, Result<OpenReply, IdbError>),
    List(u64, Result<Vec<(IdbName, u64)>, IdbError>),
    Begun(u64, Result<bool, IdbError>),
    TaskOk(u64, u64, RequestResult),
    TaskErr(u64, u64, IdbError),
    SchemaOk(u64, u64),
    SchemaErr(u64, u64, IdbError),
    Committed(u64),
    TxAbortedAck(u64, Option<IdbError>),
}

#[derive(Debug)]
pub enum OpenReply {
    Pending,
    Blocked { old_version: u64, new_version: Option<u64> },
    Deleted { old_version: u64 },
    Opened { connection: u64, metadata: DbMetadata, upgrade_from: Option<u64> },
}

#[derive(Debug)]
pub enum RequestOp {
    Write { store: IdbName, value: IdbValue, key: Option<IdbKey>, add: bool },
    Remove { store: IdbName, range: Option<IdbKeyRange> },
    Read {
        store: IdbName, index: Option<IdbName>, range: Option<IdbKeyRange>,
        direction: CursorDirection, count: Option<usize>, kind: ReadKind,
    },
    Cursor(CursorOp),
}

#[derive(Debug, Clone, Copy)]
pub enum ReadKind { Get, GetKey, GetAll, GetAllKeys, GetAllRecords, Count }

#[derive(Debug)]
pub enum CursorOp {
    Open {
        id: u64, store: IdbName, index: Option<IdbName>, range: Option<IdbKeyRange>,
        direction: CursorDirection, keys_only: bool,
    },
    Move { id: u64, how: Motion },
    Write(u64, Option<IdbValue>),
}

#[derive(Debug)]
pub enum Motion { Advance(u32), Continue(Option<IdbKey>), Primary(IdbKey, IdbKey) }

#[derive(Debug)]
pub enum RequestResult {
    Undefined,
    Key(IdbKey),
    Count(u64),
    /// Values keep large Blob payloads in their sidecars: a pin, not a copy, crosses the lane.
    Rows(ReadKind, Vec<(CursorRow, Option<IdbValue<IdbBlob>>)>),
    Cursor(CursorReply),
}

#[derive(Debug)]
pub struct CursorReply {
    pub id: u64,
    pub opened: Option<CursorOptions>,
    pub row: Option<CursorRow>,
    pub value: Option<IdbValue<IdbBlob>>,
}

#[derive(Debug, Clone, Copy)]
pub struct CursorOptions {
    pub indexed: bool,
    pub keys_only: bool,
    pub direction: CursorDirection,
}

struct WorkerTx {
    state: TransactionState,
    store: Arc<dyn IdbKvBackend>,
    cursors: HashMap<u64, (Cursor, CursorOptions)>,
}

impl WorkerTx {
    fn new(state: TransactionState, store: Arc<dyn IdbKvBackend>) -> Self {
        Self { state, store, cursors: HashMap::new() }
    }

    fn execute(&mut self, op: RequestOp) -> Result<RequestResult, IdbError> {
        let tx = &mut self.state;
        let kv = self.store.as_ref();
        match op {
            RequestOp::Write { store, mut value, key, add } => {
                tx.put(kv, store, &mut value, key, add).map(RequestResult::Key)
            }
            RequestOp::Remove { store, range } => {
                match range {
                    Some(r) => tx.delete(kv, store, &r)?,
                    None => tx.clear(kv, store)?,
                }
                Ok(RequestResult::Undefined)
            }
            RequestOp::Read { store, index, range, direction, count, kind } => {
                if matches!(kind, ReadKind::Count) {
                    return tx.count(kv, store, index, range.as_ref()).map(RequestResult::Count);
                }
                let rows = tx.rows(kv, &store, index.as_ref(), range.as_ref(), direction, count)?;
                let mut values = Vec::with_capacity(rows.len());
                for row in rows {
                    let value = if matches!(kind, ReadKind::GetKey | ReadKind::GetAllKeys) { None } else {
                        Some(tx.pinned_row(kv, &store, &row)?
                            .ok_or(IdbError::UnknownError)?)
                    };
                    values.push((row, value));
                }
                Ok(RequestResult::Rows(kind, values))
            }
            RequestOp::Cursor(op) => {
                let (id, opened) = match op {
                    CursorOp::Open { id, store, index, range, direction, keys_only } => {
                        let cursor = Cursor::open(kv, tx, &store, index.as_ref(), range, direction)?;
                        let options = CursorOptions { indexed: index.is_some(), keys_only, direction };
                        self.cursors.insert(id, (cursor, options));
                        (id, Some(options))
                    }
                    CursorOp::Move { id, how } => {
                        let (cursor, _) = self.cursors.get_mut(&id).ok_or(IdbError::InvalidStateError)?;
                        match how {
                            Motion::Continue(k) => cursor.continue_to(kv, tx, k.as_ref())?,
                            Motion::Advance(n) => cursor.advance(kv, tx, n)?,
                            Motion::Primary(k, p) => cursor.continue_primary_key(kv, tx, &k, &p)?,
                        }
                        (id, None)
                    }
                    CursorOp::Write(id, value) => {
                        let (cursor, _) = self.cursors.get(&id).ok_or(IdbError::InvalidStateError)?;
                        if let Some(mut value) = value {
                            return cursor.update(kv, tx, &mut value).map(RequestResult::Key);
                        }
                        cursor.delete(kv, tx)?;
                        return Ok(RequestResult::Undefined);
                    }
                };
                let (cursor, options) = &self.cursors[&id];
                let row = cursor.current.clone();
                let value = match &row {
                    Some(row) if !options.keys_only => tx.pinned_row(kv, cursor.source(tx)?.0, row)?,
                    _ => None,
                };
                if row.is_none() { self.cursors.remove(&id); }
                Ok(RequestResult::Cursor(CursorReply { id, opened, row, value }))
            }
        }
    }
}

pub(crate) enum Control {
    Abort(u64, Option<u64>),
    CommitReplyAck(u64),
    CancelOpen(u64),
    Close(u64),
    EndVersionchange(u64),
    Disconnect,
}

/// Owned by a worker while executing. No queue mutex is held across an
/// engine call, even on cancellation or when dropping the last lease.
struct Session {
    id: u64,
    engine: Arc<IdbEngine>,
    key: StorageKey,
    connections: HashMap<u64, (u64, u64)>,
    transactions: HashMap<u64, WorkerTx>,
    commits: HashMap<u64, TransactionLease>,
}

impl Session {
    fn new(id: u64, engine: Arc<IdbEngine>, key: StorageKey) -> Self {
        Self { id, engine, key, connections: HashMap::new(), transactions: HashMap::new(), commits: HashMap::new() }
    }

    fn open(&mut self, ticket: u64, tx: u64) -> Result<OpenReply, IdbError> {
        if self.transactions.contains_key(&tx) { return Err(IdbError::InvalidStateError); }
        if self.engine.storage_key(ticket).as_ref() != Some(&self.key) { return Err(IdbError::SecurityError); }
        let (opened, store) = self.engine.poll_open_with_store(ticket)?;
        let (connection, metadata, upgrade_from) = match opened {
            OpenResult::Pending => return Ok(OpenReply::Pending),
            OpenResult::Blocked { old_version, new_version } => return Ok(OpenReply::Blocked { old_version, new_version }),
            OpenResult::Deleted { old_version } => return Ok(OpenReply::Deleted { old_version }),
            OpenResult::Opened { connection, metadata } => (connection, metadata, None),
            OpenResult::Upgrade { connection, old_version, tx: mut state } => {
                state.durability = Durability::Strict;
                let metadata = state.meta_snapshot.clone();
                self.transactions.insert(tx, WorkerTx::new(state, store));
                (connection, metadata, Some(old_version))
            }
        };
        self.connections.insert(connection, (ticket, tx));
        Ok(OpenReply::Opened { connection, metadata, upgrade_from })
    }

    fn begin(&mut self, tx: u64, ticket: u64, strict: bool) -> Result<bool, IdbError> {
        if self.transactions.contains_key(&tx) { return Err(IdbError::InvalidStateError); }
        if self.engine.storage_key(ticket).as_ref() != Some(&self.key) { return Err(IdbError::SecurityError); }
        let Some(mut state) = self.engine.poll_transaction(ticket)? else { return Ok(false) };
        if strict { state.durability = Durability::Strict; }
        self.transactions.insert(tx, WorkerTx::new(state, self.engine.store(&self.key)?));
        Ok(true)
    }

    fn execute(&mut self, cmd: WorkerCmd) -> WorkerEvent {
        if let Some(client) = &self.engine.remote { return client.execute(&self.key, self.id, cmd); }
        match cmd {
            WorkerCmd::Open { ticket, tx } => WorkerEvent::Open(ticket, self.open(ticket, tx)),
            WorkerCmd::List(id) => WorkerEvent::List(id, self.engine.databases(&self.key)),
            WorkerCmd::Begin { tx, ticket, strict } => WorkerEvent::Begun(tx, self.begin(tx, ticket, strict)),
            WorkerCmd::Request { tx, task, op } => {
                match self.transactions.get_mut(&tx).ok_or(IdbError::InvalidStateError).and_then(|t| t.execute(op)) {
                    Ok(value) => WorkerEvent::TaskOk(tx, task, value),
                    Err(e) => WorkerEvent::TaskErr(tx, task, e),
                }
            }
            WorkerCmd::Schema { tx, task, change } => {
                let result = self.transactions.get_mut(&tx).ok_or(IdbError::InvalidStateError)
                    .and_then(|t| change.execute(&mut t.state, t.store.as_ref()));
                match result {
                    Ok(()) => WorkerEvent::SchemaOk(tx, task),
                    Err(e) => WorkerEvent::SchemaErr(tx, task, e),
                }
            }
            WorkerCmd::Commit(tx) => {
                let Some(t) = self.transactions.remove(&tx) else {
                    return WorkerEvent::TxAbortedAck(tx, Some(IdbError::InvalidStateError));
                };
                let (result, lease) = t.state.commit_and_hold(t.store.as_ref(), self.engine.limits.quota_bytes);
                match result {
                    Ok(()) => {
                        self.commits.insert(tx, lease);
                        WorkerEvent::Committed(tx)
                    }
                    Err(e) => WorkerEvent::TxAbortedAck(tx, Some(e)),
                }
            }
        }
    }

    fn control(&mut self, cmd: Control) -> Option<WorkerEvent> {
        if let Some(client) = &self.engine.remote { return client.control(self.id, cmd); }
        match cmd {
            Control::Abort(tx, ticket) => {
                self.transactions.remove(&tx);
                if let Some(ticket) = ticket { self.engine.cancel_transaction(ticket); }
                return Some(WorkerEvent::TxAbortedAck(tx, None));
            }
            Control::CommitReplyAck(tx) => { self.commits.remove(&tx); }
            Control::CancelOpen(ticket) => {
                self.engine.cancel_open(ticket);
                // Promotion may have won just before cancellation. The reply
                // has not been claimed, so the worker must unwind it.
                let promoted = self.connections.iter().find(|(_, (open, _))| *open == ticket);
                if let Some((&connection, &(_, tx))) = promoted {
                    self.transactions.remove(&tx);
                    self.connections.remove(&connection);
                    self.engine.close_connection(connection);
                }
            }
            Control::Close(connection) => self.engine.close_connection(connection),
            Control::EndVersionchange(connection) => self.engine.end_versionchange(connection),
            Control::Disconnect => {
                self.transactions.clear();
                self.commits.clear();
                for (connection, _) in self.connections.drain() {
                    self.engine.close_connection(connection);
                    self.engine.ack_versionchange(connection);
                }
            }
        }
        None
    }
}

// Charge the owned allocations, including nested structured-clone data.
// Walking the graph's flat node table never follows references or copies
// the payload. In particular a large buffer takes constant time to weigh.
fn name_bytes(name: &IdbName) -> usize { name.0.capacity() * 2 }
fn path_bytes(path: &KeyPath) -> usize {
    match path {
        KeyPath::Single(s) => s.capacity(),
        KeyPath::Sequence(v) => v.capacity() * size_of::<String>() + v.iter().map(String::capacity).sum::<usize>(),
    }
}
fn key_bytes(key: &IdbKey) -> usize {
    match key {
        IdbKey::String(v) => v.capacity() * 2,
        IdbKey::Binary(v) => v.capacity(),
        IdbKey::Array(v) => v.capacity() * size_of::<IdbKey>() + v.iter().map(key_bytes).sum::<usize>(),
        _ => 0,
    }
}
fn range_bytes(range: &IdbKeyRange) -> usize {
    range.lower.iter().chain(&range.upper).map(key_bytes).sum()
}
fn row_bytes(row: &CursorRow) -> usize { key_bytes(&row.key) + key_bytes(&row.primary_key) }
/// A pinned sidecar costs its handle. Its payload stays in the file until a reader asks.
fn blob_bytes(blob: &IdbBlob) -> usize {
    match blob { IdbBlob::Inline(bytes) => bytes.capacity(), IdbBlob::Paged(_) => size_of::<BlobPin>() }
}
fn value_bytes<B>(value: &IdbValue<B>, blob: fn(&B) -> usize) -> usize {
    fn atom(a: &IdbAtom) -> usize {
        match a {
            IdbAtom::String(s) => s.capacity() * 2,
            IdbAtom::BigInt { bytes, .. } => bytes.capacity(),
            _ => 0,
        }
    }
    fn props(p: &Vec<(String, IdbAtom)>) -> usize {
        p.capacity() * size_of::<(String, IdbAtom)>() + p.iter().map(|(k, a)| k.capacity() + atom(a)).sum::<usize>()
    }
    atom(&value.root) + value.nodes.capacity() * size_of::<IdbNode<B>>() + value.nodes.iter().map(|node| match node {
        IdbNode::Object(p) => props(p),
        IdbNode::Array { entries, props: p, .. } => props(p) + entries.capacity() * size_of::<(u32, IdbAtom)>()
            + entries.iter().map(|(_, a)| atom(a)).sum::<usize>(),
        IdbNode::Date(_) | IdbNode::View { .. } => 0,
        IdbNode::Geometry { values, .. } => values.capacity() * size_of::<f64>(),
        IdbNode::FileList(files) => files.capacity() * size_of::<u32>(),
        IdbNode::ImageData { space, .. } => space.capacity(),
        IdbNode::Buffer(v) => v.capacity(),
        IdbNode::Map(v) => v.capacity() * size_of::<(IdbAtom, IdbAtom)>()
            + v.iter().map(|(a, b)| atom(a) + atom(b)).sum::<usize>(),
        IdbNode::Set(v) => v.capacity() * size_of::<IdbAtom>() + v.iter().map(atom).sum::<usize>(),
        IdbNode::RegExp { pattern, flags } => pattern.capacity() + flags.capacity(),
        IdbNode::Boxed(a) => atom(a),
        IdbNode::Error { name, message, cause } => name.capacity() + message.capacity() + cause.as_ref().map_or(0, atom),
        IdbNode::Blob { mime, bytes, name, .. } => mime.capacity() + blob(bytes) + name.as_ref().map_or(0, String::capacity),
    }).sum::<usize>()
}

impl WorkerCmd {
    fn bytes(&self) -> usize {
        use SchemaChange::*;
        size_of::<Self>() + match self {
            Self::Schema { change, .. } => match change {
                CreateStore { name, key_path, .. } => name_bytes(name) + key_path.as_ref().map_or(0, path_bytes),
                DeleteStore { name } => name_bytes(name),
                RenameStore { from, to } => name_bytes(from) + name_bytes(to),
                CreateIndex { store, name, key_path, .. } => name_bytes(store) + name_bytes(name) + path_bytes(key_path),
                DeleteIndex { store, name } => name_bytes(store) + name_bytes(name),
                RenameIndex { store, from, to } => name_bytes(store) + name_bytes(from) + name_bytes(to),
            },
            Self::Request { op, .. } => match op {
                RequestOp::Write { store, value, key, .. } => name_bytes(store) + value_bytes(value, Vec::capacity) + key.as_ref().map_or(0, key_bytes),
                RequestOp::Remove { store, range } => name_bytes(store) + range.as_ref().map_or(0, range_bytes),
                RequestOp::Read { store, index, range, .. } | RequestOp::Cursor(CursorOp::Open { store, index, range, .. }) =>
                    name_bytes(store) + index.as_ref().map_or(0, name_bytes) + range.as_ref().map_or(0, range_bytes),
                RequestOp::Cursor(CursorOp::Write(_, v)) => v.as_ref().map_or(0, |v| value_bytes(v, Vec::capacity)),
                RequestOp::Cursor(CursorOp::Move { how, .. }) => match how {
                    Motion::Continue(k) => k.as_ref().map_or(0, key_bytes),
                    Motion::Advance(_) => 0,
                    Motion::Primary(k, p) => key_bytes(k) + key_bytes(p),
                },
            }
            _ => 0,
        }
    }
}

impl WorkerEvent {
    fn bytes(&self) -> usize {
        size_of::<Self>() + match self {
            Self::List(_, Ok(v)) => v.capacity() * size_of::<(IdbName, u64)>() + v.iter().map(|(k, _)| name_bytes(k)).sum::<usize>(),
            Self::Open(_, Ok(OpenReply::Opened { metadata, .. })) => name_bytes(&metadata.name)
                + metadata.stores.iter().map(|(name, store)| {
                    size_of::<(IdbName, StoreMeta)>() + name_bytes(name) + store.key_path.as_ref().map_or(0, path_bytes)
                        + store.indexes.iter().map(|(k, i)| size_of::<(IdbName, IndexMeta)>() + name_bytes(k)
                            + path_bytes(&i.key_path)).sum::<usize>()
                }).sum::<usize>(),
            Self::TaskOk(_, _, result) => match result {
                RequestResult::Rows(_, rows) => rows.capacity() * size_of::<(CursorRow, Option<IdbValue<IdbBlob>>)>()
                    + rows.iter().map(|(r, v)| row_bytes(r) + v.as_ref().map_or(0, |v| value_bytes(v, blob_bytes))).sum::<usize>(),
                RequestResult::Key(k) => key_bytes(k),
                RequestResult::Cursor(c) => c.row.as_ref().map_or(0, row_bytes) + c.value.as_ref().map_or(0, |v| value_bytes(v, blob_bytes)),
                _ => 0,
            },
            _ => 0,
        }
    }
}

const BYTE_BUDGET: usize = 64 * 1024 * 1024;
const COMMANDS: usize = 4096;
const REPLIES: usize = 2048;

struct Queue<T> {
    items: VecDeque<(usize, T)>,
    bytes: usize,
    max_bytes: usize,
    max_count: usize,
}

impl<T> Queue<T> {
    fn new(max_bytes: usize, max_count: usize) -> Self {
        Self { items: VecDeque::new(), bytes: 0, max_bytes, max_count }
    }
    fn fits(&self, bytes: usize) -> bool {
        self.items.is_empty() || (self.items.len() < self.max_count && (self.bytes == 0 || bytes <= self.max_bytes.saturating_sub(self.bytes)))
    }
    fn push(&mut self, bytes: usize, value: T) {
        debug_assert!(self.fits(bytes));
        self.bytes += bytes;
        self.items.push_back((bytes, value));
    }
    fn pop(&mut self) -> Option<T> {
        let (bytes, value) = self.items.pop_front()?;
        self.bytes -= bytes;
        Some(value)
    }
}

type Wake = Arc<dyn Fn() + Send + Sync>;
struct Signal {
    ready: AtomicBool,
    wake: Option<Wake>,
}
impl Signal {
    fn notify(&self) {
        self.ready.store(true, Ordering::Release);
        if let Some(wake) = &self.wake { wake(); }
    }
}

// The engine's transaction leases already enforce database/scope conflicts.
// Transfer just the selected lease and cursors to a disk worker. Even a
// single renderer client can have several independent leases in flight.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Token { Tx(u64), List }

impl WorkerCmd {
    fn token(&self) -> Token {
        match *self {
            Self::List(_) => Token::List,
            Self::Open { tx, .. } | Self::Begin { tx, .. } | Self::Request { tx, .. }
            | Self::Schema { tx, .. } | Self::Commit(tx) => Token::Tx(tx),
        }
    }

    fn backfill(&self) -> bool {
        matches!(self, Self::Schema { change: SchemaChange::CreateIndex { .. }, .. })
    }
}

impl Session {
    fn take_transaction(&mut self, token: Token) -> Self {
        let mut job = Self::new(self.id, self.engine.clone(), self.key.clone());
        if let Token::Tx(tx) = token {
            if let Some(state) = self.transactions.remove(&tx) { job.transactions.insert(tx, state); }
        }
        job
    }

    fn take_control(&mut self, control: &Control) -> Self {
        let mut job = Self::new(self.id, self.engine.clone(), self.key.clone());
        match *control {
            Control::Disconnect => return std::mem::replace(self, job),
            Control::Abort(tx, _) => return self.take_transaction(Token::Tx(tx)),
            Control::CommitReplyAck(tx) => {
                if let Some(lease) = self.commits.remove(&tx) { job.commits.insert(tx, lease); }
            }
            Control::CancelOpen(ticket) => {
                if let Some((&connection, &(_, tx))) = self.connections.iter().find(|(_, (open, _))| *open == ticket) {
                    self.connections.remove(&connection);
                    job = self.take_transaction(Token::Tx(tx));
                    job.connections.insert(connection, (ticket, tx));
                }
            }
            Control::Close(connection) => { self.connections.remove(&connection); }
            Control::EndVersionchange(_) => {}
        }
        job
    }

    fn join(&mut self, part: Self) {
        self.connections.extend(part.connections);
        self.transactions.extend(part.transactions);
        self.commits.extend(part.commits);
    }
}

pub(crate) type Callback = Box<dyn FnOnce(Option<WorkerEvent>) + Send>;
#[derive(Clone, PartialEq, Eq, Hash)]
struct DatabaseToken(StorageKey, Arc<IdbName>);

struct Command {
    database: Option<DatabaseToken>,
    cmd: WorkerCmd,
    callback: Option<Callback>,
}

struct Port {
    session: Session,
    signal: Arc<Signal>,
    revoked: Option<Arc<AtomicBool>>,
    closing: bool,
    scanned: usize,
    skipped: HashSet<Token>,
    controls: VecDeque<(Control, Option<Callback>)>,
    controlling: bool,
    control_ready: bool,
    pending_cmds: Queue<Command>,
    scheduled: [Option<Token>; 2],
    waiting: bool,
    retry: bool,
    busy: HashMap<Token, Option<u64>>,
    replies: Queue<WorkerEvent>,
    // At most one oversized result per executing thread. After overflow
    // only priority abort acknowledgements can add more replies.
    held: VecDeque<(usize, WorkerEvent)>,
}

impl Port {
    fn reply_space_available(&mut self) {
        while let Some(&(bytes, _)) = self.held.front() {
            if !self.replies.fits(bytes) { break; }
            let (_, event) = self.held.pop_front().unwrap();
            self.replies.push(bytes, event);
        }
    }

    fn control_index(&self) -> Option<usize> {
        if self.controlling { return None; }
        self.controls.iter().position(|(control, _)| match control {
            Control::Abort(tx, _) | Control::CommitReplyAck(tx) => !self.busy.contains_key(&Token::Tx(*tx)),
            Control::CancelOpen(ticket) => !self.busy.values().any(|open| *open == Some(*ticket))
                && !self.session.connections.values().any(|(t, tx)| t == ticket && self.busy.contains_key(&Token::Tx(*tx))),
            Control::Disconnect => self.busy.is_empty(),
            Control::Close(_) | Control::EndVersionchange(_) => true,
        })
    }

    fn closed(&self) -> bool {
        self.closing || self.revoked.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn next(&mut self, id: u64, databases: &mut HashMap<DatabaseToken, HashSet<u64>>) -> Option<usize> {
        if self.closed() || self.controlling || self.control_ready || !self.held.is_empty()
            || self.replies.items.len() + self.busy.len() >= self.replies.max_count
            || !self.replies.fits(size_of::<WorkerEvent>()) { return None; }
        // A producer filling a blocked FIFO only checks the new tail.
        // Revisit skipped tokens when a worker releases one.
        if self.scanned == 0 { self.skipped.clear(); }
        while let Some((_, work)) = self.pending_cmds.items.get_mut(self.scanned) {
            let cmd = &work.cmd;
            let token = cmd.token();
            if !self.skipped.contains(&token) && self.scheduled[cmd.backfill() as usize].is_none() && !self.scheduled.contains(&Some(token))
                && !self.busy.contains_key(&token) {
                if let Token::Tx(tx) = token {
                    if let Some(t) = self.session.transactions.get(&tx) {
                        work.database.get_or_insert_with(|| DatabaseToken(self.session.key.clone(),
                            Arc::new(t.state.meta_snapshot.name.clone())));
                    }
                }
                if let Some(waiters) = work.database.as_ref().and_then(|db| databases.get_mut(db)) {
                    waiters.insert(id);
                } else {
                    return Some(self.scanned);
                }
            }
            self.skipped.insert(token);
            self.scanned += 1;
        }
        None
    }
}

type Job = Box<dyn FnOnce() + Send>;

// One cleanup slot per active grant. A burst of revocations sets a single
// bit and never competes for packet credits or queues more work.
#[derive(Default)]
pub(crate) struct Grants(Vec<(Arc<AtomicBool>, Job)>);

impl Grants {
    pub(crate) fn track(&mut self, revoked: Arc<AtomicBool>, cleanup: impl FnOnce() + Send + 'static) {
        self.0.push((revoked, Box::new(cleanup)));
    }

    fn sweep(&mut self) {
        for (_, cleanup) in self.0.extract_if(.., |(flag, _)| flag.load(Ordering::Acquire)) { cleanup(); }
    }
}

type Packet = Box<dyn FnOnce(&mut Grants) + Send>;

struct Dispatch {
    next_id: u64,
    ports: HashMap<u64, Port>,
    // One execution token per database, including across different grants.
    // Waiters keep their data in the bounded port FIFO until it is released.
    databases: HashMap<DatabaseToken, HashSet<u64>>,
    commands: Queue<(u64, Command)>,
    backfills: Queue<(u64, Command)>,
    controls: VecDeque<u64>,
    capacity_waiters: VecDeque<u64>,
    packets: Queue<Packet>,
    sweep: bool,
    charged: usize,
    outstanding: usize,
    stopping: bool,
}

impl Dispatch {
    fn schedule(&mut self, id: u64) {
        let port = self.ports.get_mut(&id).unwrap();
        if port.control_index().is_some() {
            if !port.control_ready {
                port.control_ready = true;
                self.controls.push_back(id);
            }
        } else if !port.pending_cmds.items.is_empty() && !port.waiting {
            port.waiting = true;
            self.capacity_waiters.push_back(id);
        }
    }

    fn release(&mut self, database: Option<DatabaseToken>) {
        let Some(database) = database else { return };
        for id in self.databases.remove(&database).unwrap() {
            if let Some(port) = self.ports.get_mut(&id) {
                port.scanned = 0;
                self.schedule(id);
            }
        }
    }

    fn admit(&mut self) -> Vec<Arc<Signal>> {
        let mut wake = Vec::new();
        for _ in 0..self.capacity_waiters.len() {
            let id = self.capacity_waiters.pop_front().unwrap();
            let Some(port) = self.ports.get_mut(&id) else { continue };
            port.waiting = false;
            let Some(index) = port.next(id, &mut self.databases) else { continue };
            let (bytes, work) = &port.pending_cmds.items[index];
            let backfill = work.cmd.backfill();
            let target = if backfill { &mut self.backfills } else { &mut self.commands };
            if !target.fits(*bytes) {
                port.waiting = true;
                self.capacity_waiters.push_back(id);
                continue;
            }
            let (bytes, work) = port.pending_cmds.items.remove(index).unwrap();
            port.pending_cmds.bytes -= bytes;
            port.scheduled[backfill as usize] = Some(work.cmd.token());
            if let Some(db) = &work.database { self.databases.insert(db.clone(), HashSet::new()); }
            target.push(bytes, (id, work));
            if std::mem::take(&mut port.retry) { wake.push(port.signal.clone()); }
        }
        wake
    }
}

#[derive(Clone, Copy)]
enum Role { Control, Disk, Backfill, Broker }

struct Lane {
    queue: Mutex<Dispatch>,
    work: Condvar,
    /// Disk workers, besides the thread for controls.
    disks: usize,
    staffed: Once,
    backfill: Once,
}

/// How many commands run at once on a machine of `cores`.
fn disk_workers(cores: usize) -> usize {
    if cores <= 6 { cores.clamp(1, 2) } else { 4 }
}

impl Lane {
    /// A lane without threads: its first request starts them ([`Self::staff`]).
    fn new(disks: usize) -> Arc<Self> {
        Arc::new(Self {
            disks, staffed: Once::new(), backfill: Once::new(),
            queue: Mutex::new(Dispatch {
                next_id: 0, ports: HashMap::new(), databases: HashMap::new(), commands: Queue::new(BYTE_BUDGET, COMMANDS),
                backfills: Queue::new(BYTE_BUDGET, COMMANDS), controls: VecDeque::new(),
                capacity_waiters: VecDeque::new(), stopping: false,
                packets: Queue::new(BYTE_BUDGET, COMMANDS), sweep: false, outstanding: 0, charged: 0,
            }),
            work: Condvar::new(),
        })
    }

    /// The threads for what is about to be queued, a `backfill` or anything else.
    fn staff(self: &Arc<Self>, backfill: bool) {
        self.staffed.call_once(|| {
            self.start_thread("idb-control", Role::Control);
            for _ in 0..self.disks { self.start_thread("idb-worker", Role::Disk); }
        });
        if backfill { self.backfill.call_once(|| self.start_thread("idb-backfill", Role::Backfill)); }
    }

    fn start_thread(self: &Arc<Self>, name: &str, role: Role) {
        let lane = self.clone();
        thread::Builder::new().name(name.into()).spawn(move || lane.run(role)).expect("IndexedDB worker");
    }

    fn run(&self, role: Role) {
        let mut grants = Grants::default();
        loop {
            let mut queue = self.queue.lock().unwrap();
            let job = loop {
                let job = match role {
                    // A rollback may discard staged files. Disk workers also take
                    // priority controls so one cleanup cannot strand the rest.
                    Role::Control | Role::Disk if !queue.controls.is_empty() => queue.controls.pop_front().map(|id| {
                        let port = queue.ports.get_mut(&id).unwrap();
                        port.control_ready = false;
                        let index = port.control_index().unwrap();
                        let (control, callback) = port.controls.remove(index).unwrap();
                        port.controlling = true;
                        (id, port.session.take_control(&control), Err(control), callback, None)
                    }),
                    Role::Control => None,
                    Role::Disk | Role::Backfill => {
                        let backfill = matches!(role, Role::Backfill);
                        let fifo = if backfill { &queue.backfills } else { &queue.commands };
                        // A priority control may have overtaken admission.
                        let index = fifo.items.iter().position(|(_, (id, _))| {
                            queue.ports.get(id).is_none_or(|port| !port.controlling && !port.control_ready)
                        });
                        if let Some(index) = index {
                            let fifo = if backfill { &mut queue.backfills } else { &mut queue.commands };
                            let (bytes, (id, mut work)) = fifo.items.remove(index).unwrap();
                            fifo.bytes -= bytes;
                            let Some(port) = queue.ports.get_mut(&id).filter(|p| !p.closed()) else {
                                queue.release(work.database.take());
                                let wake = queue.admit();
                                drop(queue);
                                self.work.notify_all();
                                for signal in wake { signal.notify(); }
                                drop(work);
                                queue = self.queue.lock().unwrap();
                                continue;
                            };
                            port.scheduled[backfill as usize] = None;
                            port.scanned = 0;
                            let Command { cmd, callback, database } = work;
                            let open = match cmd { WorkerCmd::Open { ticket, .. } => Some(ticket), _ => None };
                            assert!(port.busy.insert(cmd.token(), open).is_none());
                            let session = port.session.take_transaction(cmd.token());
                            queue.schedule(id);
                            Some((id, session, Ok(cmd), callback, database))
                        } else { None }
                    }
                    Role::Broker => {
                        if std::mem::take(&mut queue.sweep) {
                            drop(queue);
                            grants.sweep();
                            queue = self.queue.lock().unwrap();
                            continue;
                        }
                        if let Some(packet) = queue.packets.pop() {
                            drop(queue);
                            packet(&mut grants);
                            queue = self.queue.lock().unwrap();
                            continue;
                        }
                        None
                    }
                };
                if let Some(job) = job { break job; }
                if queue.stopping { return; }
                queue = self.work.wait(queue).unwrap();
            };
            let wake = queue.admit();
            drop(queue);
            self.work.notify_all();
            for signal in wake { signal.notify(); }
            let (id, mut session, job, callback, database) = job;
            let (token, event) = match job {
                Ok(cmd) => (Some(cmd.token()), Some(session.execute(cmd))),
                Err(Control::Disconnect) => {
                    let port = self.queue.lock().unwrap().ports.remove(&id);
                    drop(port);
                    session.control(Control::Disconnect);
                    if let Some(done) = callback { done(None); }
                    continue;
                }
                Err(control) => (None, session.control(control)),
            };
            let bytes = if callback.is_none() { event.as_ref().map_or(0, WorkerEvent::bytes) } else { 0 };
            let mut queue = self.queue.lock().unwrap();
            let port = queue.ports.get_mut(&id).unwrap();
            port.session.join(session);
            port.scanned = 0;
            if let Some(token) = token { port.busy.remove(&token); } else { port.controlling = false; }
            let mut event = event;
            let signal = if callback.is_none() {
                event.take().map(|event| {
                    if port.held.is_empty() && port.replies.fits(bytes) {
                        port.replies.push(bytes, event);
                    } else {
                        port.held.push_back((bytes, event));
                    }
                    port.signal.clone()
                })
            } else { None };
            queue.release(database);
            queue.schedule(id);
            let wake = queue.admit();
            drop(queue);
            self.work.notify_all();
            if let Some(signal) = signal { signal.notify(); }
            for signal in wake { signal.notify(); }
            if let Some(done) = callback { done(event); }
        }
    }
}

pub(crate) struct WorkerPool {
    lane: Arc<Lane>,
    broker: OnceLock<()>,
    pending: Arc<Mutex<HashMap<[u8; 16], Job>>>,
    maintenance: OnceLock<mpsc::SyncSender<Job>>,
}

impl WorkerPool {
    pub(crate) fn new() -> Self {
        let disks = disk_workers(thread::available_parallelism().map_or(1, |n| n.get()));
        Self { lane: Lane::new(disks), broker: Default::default(), maintenance: OnceLock::new(), pending: Arc::default() }
    }

    fn maintenance(&self) -> &mpsc::SyncSender<Job> {
        self.maintenance.get_or_init(|| {
            // One coalesced maintenance batch and final profile cleanup.
            let (maintenance, jobs) = mpsc::sync_channel::<Job>(2);
            thread::Builder::new().name("idb-maintenance".into()).spawn(move || {
                for job in jobs { job(); }
            }).expect("IndexedDB maintenance");
            maintenance
        })
    }

    pub(crate) fn dispatch(&self, bytes: usize, work: impl FnOnce(PacketCredit, &mut Grants) + Send + 'static) -> Result<(), IdbError> {
        self.broker.get_or_init(|| self.lane.start_thread("idb-broker", Role::Broker));
        let mut queue = self.lane.queue.lock().unwrap();
        if queue.outstanding >= COMMANDS || queue.charged > 0 && bytes > BYTE_BUDGET.saturating_sub(queue.charged) {
            return Err(IdbError::QuotaExceededError);
        }
        queue.charged += bytes;
        queue.outstanding += 1;
        let credit = PacketCredit { lane: self.lane.clone(), bytes };
        queue.packets.push(bytes, Box::new(move |grants| work(credit, grants)));
        drop(queue);
        self.lane.work.notify_all();
        Ok(())
    }

    pub(crate) fn disconnect(&self) {
        self.lane.queue.lock().unwrap().sweep = true;
        self.lane.work.notify_all();
    }

    pub(crate) fn maintain(&self, uuid: [u8; 16], work: impl FnOnce() + Send + 'static) {
        let mut pending = self.pending.lock().unwrap();
        let wake = pending.is_empty();
        pending.insert(uuid, Box::new(work));
        if !wake { return; }
        drop(pending);
        let batch = self.pending.clone();
        let drain = move || {
            let jobs = std::mem::take(&mut *batch.lock().unwrap());
            for job in jobs.into_values() { job(); }
        };
        if self.maintenance().try_send(Box::new(drain)).is_err() {
            eprintln!("IndexedDB maintenance unavailable");
            self.pending.lock().unwrap().clear();
        }
    }

    pub(crate) fn retire(&self, drop_stores: impl FnOnce() + Send + 'static) {
        // The retiring owner cannot have any active worker sessions.
        if let Err(error) = self.maintenance().try_send(Box::new(drop_stores)) {
            let job = match error {
                mpsc::TrySendError::Full(job) | mpsc::TrySendError::Disconnected(job) => job,
            };
            job();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.lane.queue.lock().unwrap().stopping = true;
        self.lane.work.notify_all();
    }
}

// Includes packets waiting for disk execution or reply delivery.
pub(crate) struct PacketCredit {
    lane: Arc<Lane>,
    bytes: usize,
}

impl Drop for PacketCredit {
    fn drop(&mut self) {
        let mut queue = self.lane.queue.lock().unwrap();
        queue.charged -= self.bytes;
        queue.outstanding -= 1;
    }
}

/// Client end of a shared worker lane. The caller retains a refused command
/// at the head of its source queue and retries on the next capacity wake.
pub struct IdbWorker {
    lane: Arc<Lane>,
    id: u64,
    signal: Arc<Signal>,
    engine: Arc<IdbEngine>,
    key: StorageKey,
    opens: HashSet<u64>,
    reservations: HashMap<u64, u64>,
}

impl IdbWorker {
    pub fn new(engine: Arc<IdbEngine>, key: StorageKey, wake: Option<Wake>) -> Self {
        Self::connect(engine, key, wake, None)
    }

    pub(crate) fn brokered(engine: Arc<IdbEngine>, key: StorageKey, revoked: Arc<AtomicBool>) -> Self {
        Self::connect(engine, key, None, Some(revoked))
    }

    fn connect(engine: Arc<IdbEngine>, key: StorageKey, wake: Option<Wake>, revoked: Option<Arc<AtomicBool>>) -> Self {
        let lane = engine.workers.get_or_init(WorkerPool::new).lane.clone();
        let signal = Arc::new(Signal { ready: AtomicBool::new(false), wake });
        let mut queue = lane.queue.lock().unwrap();
        queue.next_id += 1;
        let id = queue.next_id;
        let pending_cmds = Queue::new(queue.commands.max_bytes, queue.commands.max_count);
        // The same grant can have several clients, each with a separate
        // worker pool. A lane-local ID would alias their remote transactions.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let remote_id = NEXT.fetch_add(1, Ordering::Relaxed);
        queue.ports.insert(id, Port {
            session: Session::new(remote_id, engine.clone(), key.clone()),
            signal: signal.clone(), pending_cmds, replies: Queue::new(BYTE_BUDGET, REPLIES),
            revoked, closing: false, scanned: 0, skipped: HashSet::new(),
            controls: VecDeque::new(), scheduled: [None; 2], waiting: false, retry: false,
            held: VecDeque::new(), busy: HashMap::new(), controlling: false, control_ready: false,
        });
        drop(queue);
        Self { lane, id, signal, engine, key, opens: HashSet::new(), reservations: HashMap::new() }
    }

    pub(crate) fn port_id(&self) -> u64 { self.id }
    pub fn key(&self) -> &StorageKey { &self.key }
    pub fn ready(&self) -> bool { self.signal.ready.load(Ordering::Acquire) }

    pub fn try_send(&mut self, cmd: WorkerCmd) -> Result<(), WorkerCmd> {
        self.submit(cmd, None)
    }

    pub(crate) fn submit(&mut self, cmd: WorkerCmd, callback: Option<Callback>) -> Result<(), WorkerCmd> {
        let bytes = cmd.bytes();
        let database = match cmd {
            WorkerCmd::Open { ticket, .. } | WorkerCmd::Begin { ticket, .. } =>
                self.engine.ticket_database(ticket).map(|name| DatabaseToken(self.key.clone(), name)),
            _ => None,
        };
        let mut queue = self.lane.queue.lock().unwrap();
        let port = queue.ports.get_mut(&self.id).unwrap();
        if !port.pending_cmds.fits(bytes) {
            port.retry = callback.is_none();
            return Err(cmd);
        }
        if callback.is_none() {
            match cmd {
                WorkerCmd::Open { ticket, .. } => { self.opens.insert(ticket); }
                WorkerCmd::Begin { ticket, tx, .. } => { self.reservations.insert(tx, ticket); }
                _ => {}
            }
        }
        self.lane.staff(cmd.backfill());
        port.pending_cmds.push(bytes, Command { cmd, callback, database });
        queue.schedule(self.id);
        let wake = queue.admit();
        drop(queue);
        self.lane.work.notify_all();
        for signal in wake { signal.notify(); }
        Ok(())
    }

    pub fn receive(&mut self) -> Option<WorkerEvent> {
        loop {
            let mut queue = self.lane.queue.lock().unwrap();
            let port = queue.ports.get_mut(&self.id).unwrap();
            let event = port.replies.pop();
            port.reply_space_available();
            self.signal.ready.store(!port.replies.items.is_empty(), Ordering::Release);
            queue.schedule(self.id);
            let wake = queue.admit();
            drop(queue);
            self.lane.work.notify_all();
            for signal in wake { signal.notify(); }
            match event.as_ref()? {
                WorkerEvent::Open(ticket, result) => {
                    if !self.opens.contains(ticket) { continue; }
                    if !matches!(result, Ok(OpenReply::Pending | OpenReply::Blocked { .. })) { self.opens.remove(ticket); }
                }
                WorkerEvent::Begun(tx, result) if !matches!(result, Ok(false)) => { self.reservations.remove(tx); }
                _ => {}
            }
            return event;
        }
    }

    fn control(&self, control: Control) { self.submit_control(control, None); }

    pub(crate) fn submit_control(&self, control: Control, callback: Option<Callback>) {
        let mut queue = self.lane.queue.lock().unwrap();
        if matches!(control, Control::Disconnect) && callback.is_none() && !self.lane.staffed.is_completed() {
            // It asked for nothing: there is nothing to end, and no thread to end it.
            let port = queue.ports.remove(&self.id);
            drop(queue);
            return drop(port);
        }
        self.lane.staff(false);
        let port = queue.ports.get_mut(&self.id).unwrap();
        if matches!(control, Control::Disconnect) { port.closing = true; }
        port.controls.push_back((control, callback));
        queue.schedule(self.id);
        drop(queue);
        self.lane.work.notify_all();
    }

    pub fn abort(&mut self, tx: u64, ticket: Option<u64>) {
        self.reservations.remove(&tx);
        self.control(Control::Abort(tx, ticket));
    }
    pub fn commit_reply_ack(&self, tx: u64) { self.control(Control::CommitReplyAck(tx)); }
    pub fn close(&self, connection: u64) { self.control(Control::Close(connection)); }
    pub fn end_versionchange(&self, connection: u64) { self.control(Control::EndVersionchange(connection)); }
    pub fn cancel_open(&mut self, ticket: u64) {
        self.opens.remove(&ticket);
        // Invalidate the reservation even if the worker is inside snapshot().
        self.engine.cancel_open(ticket);
        self.control(Control::CancelOpen(ticket));
    }
}

impl Drop for IdbWorker {
    fn drop(&mut self) {
        for ticket in self.opens.drain() { self.engine.cancel_open(ticket); }
        for (_, ticket) in self.reservations.drain() { self.engine.cancel_transaction(ticket); }
        self.control(Control::Disconnect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Origin;
    use std::time::Duration;

    #[test]
    fn threads_start_with_the_first_request() {
        assert_eq!([1, 2, 6, 8].map(disk_workers), [1, 2, 2, 4]);
        let engine = Arc::new(IdbEngine::default());
        let site = Origin::Tuple { scheme: "https".into(), host: "idle.example".into(), port: 443 };
        let (send, wakes) = mpsc::channel();
        let wake: Wake = Arc::new(move || { let _ = send.send(()); });
        let idle = IdbWorker::new(engine.clone(), StorageKey::from(&site), None);
        let mut client = IdbWorker::new(engine, StorageKey::from(&site), Some(wake));
        let lane = client.lane.clone();
        drop(idle);
        assert_eq!(lane.queue.lock().unwrap().ports.len(), 1, "a client that asked for nothing leaves at once");
        assert!(!lane.staffed.is_completed());
        client.try_send(WorkerCmd::List(1)).unwrap();
        wakes.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(matches!(client.receive(), Some(WorkerEvent::List(1, Ok(_)))));
        assert!(lane.staffed.is_completed() && !lane.backfill.is_completed(), "no index is being made");
    }

    #[test]
    fn fifo_capacity_wakes_and_oversized_progress_in_both_directions() {
        let engine = Arc::new(IdbEngine::default());
        let site = Origin::Tuple { scheme: "https".into(), host: "queues.example".into(), port: 443 };
        let key = StorageKey::from(&site);
        let (send, wakes) = mpsc::channel();
        let wake: Wake = Arc::new(move || { let _ = send.send(()); });
        let mut client = IdbWorker::new(engine.clone(), key.clone(), Some(wake));
        let timeout = Duration::from_secs(2);
        let receive = |client: &mut IdbWorker| loop {
            if let Some(reply) = client.receive() { break reply; }
            wakes.recv_timeout(timeout).expect("worker progress");
        };
        let ticket = engine.open(&key, "db", None).unwrap();
        client.try_send(WorkerCmd::Open { ticket, tx: 1 }).unwrap();
        assert!(matches!(receive(&mut client), WorkerEvent::Open(_, Ok(OpenReply::Opened { .. }))));
        client.try_send(WorkerCmd::Schema { tx: 1, task: 1, change: SchemaChange::CreateStore {
            name: "items".into(), key_path: None, auto_increment: true,
        }}).unwrap();
        assert!(matches!(receive(&mut client), WorkerEvent::SchemaOk(1, 1)));

        let write = |task, len| WorkerCmd::Request { tx: 1, task, op: RequestOp::Write {
            store: "items".into(), value: IdbAtom::String(vec![7; len]).into(), key: None, add: false,
        }};
        let read = WorkerCmd::Request { tx: 1, task: 4, op: RequestOp::Read {
            store: "items".into(), index: None, range: None, direction: CursorDirection::Next,
            count: None, kind: ReadKind::GetAll,
        }};
        // Scale the soft budgets down. A full inbox parks the head of the
        // retry FIFO and a large write fills it even when the shard is idle.
        let budget = write(2, 1).bytes();
        {
            let mut queue = client.lane.queue.lock().unwrap();
            queue.commands.max_bytes = budget;
            let port = queue.ports.get_mut(&client.id).unwrap();
            port.pending_cmds = Queue::new(budget, 2);
            port.replies = Queue::new(size_of::<WorkerEvent>() * 2, 1);
        }
        client.try_send(write(2, 1)).unwrap();
        client.try_send(write(3, 4096)).unwrap();
        let read = client.try_send(read).expect_err("cannot overtake the retained write");

        // Fill the inbox before asking a peer for a reply. Independent
        // jobs can finish in either order, even on the same origin.
        while !client.ready() { wakes.recv_timeout(timeout).expect("first write"); }
        let (send, peer_wake) = mpsc::channel();
        let mut peer = IdbWorker::new(engine, key, Some(Arc::new(move || { let _ = send.send(()); })));
        peer.try_send(WorkerCmd::List(9)).unwrap();
        peer_wake.recv_timeout(timeout).unwrap();
        assert!(matches!(peer.receive(), Some(WorkerEvent::List(9, Ok(_)))));
        assert!(matches!(client.receive(), Some(WorkerEvent::TaskOk(1, 2, RequestResult::Key(IdbKey::Number(1.0))))));
        assert!(client.ready(), "freeing retry space must wake the client");
        client.try_send(read).unwrap();
        client.try_send(WorkerCmd::List(10)).unwrap_err();
        assert!(matches!(receive(&mut client), WorkerEvent::TaskOk(1, 3, RequestResult::Key(IdbKey::Number(2.0)))));
        client.try_send(WorkerCmd::List(10)).unwrap();
        let WorkerEvent::TaskOk(1, 4, RequestResult::Rows(_, rows)) = receive(&mut client) else { panic!("large getAll") };
        assert_eq!(rows.len(), 2);
        let root = |i: usize| rows[i].1.as_ref().map(|v| &v.root);
        assert_eq!(root(0), Some(&IdbAtom::String(vec![7])));
        assert_eq!(root(1), Some(&IdbAtom::String(vec![7; 4096])));
        assert!(matches!(receive(&mut client), WorkerEvent::List(10, Ok(_))));
    }
}
