#![forbid(unsafe_code)]
//! Per-realm IndexedDB request scheduling, event delivery, cursors and durable commits.
use crate::{
    events_js::{dispatch, LiveEvent}, fetch_js::{option, Capability}, idb_js::{self, exception as error, exception_value, readonly},
    js_host::{accessor, arg, field, internal, method, host_parts, with_host, HostClass, WebHost},
    session::{Events, PageSession},
};
use makepad_js::{error::JsResult, vm::Vm, Atom, GcTracer, JsContext, JsException, JsValue, PropFlags};
use makepad_web_idb::*;
use makepad_web_idb::RequestOp as Op;
use std::{collections::{BTreeMap, VecDeque}, sync::{Arc, atomic::{AtomicU64, Ordering}}, time::{Duration, Instant}};

struct Db { obj: JsValue, connection: u64, meta: DbMetadata, worker: usize, closing: bool }

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxPhase { Idle, ExecutingOnWorker, CommitDispatched, CommitReplyPending, AbortPendingAck, Finished }

struct Tx {
    obj: JsValue, db: u64, mode: TxMode, scope: Vec<IdbName>, ticket: Option<u64>,
    active: bool, explicit_commit: bool, phase: TxPhase, abort: Option<JsValue>, open: Option<JsValue>, queue: VecDeque<Task>,
    // A scheduler reservation may need several attempts, but only once per revision.
    revision: u64,
    task: u64, in_flight: Option<JsValue>,
    strict: bool,
    /// The schema an upgrade shows script: what the engine's will be once the queue ran.
    schema: Option<DbMetadata>,
}
impl Tx {
    fn can_abort(&self) -> bool {
        !self.explicit_commit && matches!(self.phase, TxPhase::Idle | TxPhase::ExecutingOnWorker)
    }
}
enum Task { Request(JsValue, Op), Schema(SchemaChange) }
struct Open { request: JsValue, worker: usize, tx: u64, revision: u64 }

#[derive(Clone, Copy)]
enum Ready { Open(u64), List(u64), Transaction(u64) }

/// Keep only references to unsent work here. The data and GC roots stay
/// with the originating requests until the transport accepts them.
struct Client {
    worker: IdbWorker,
    ready: VecDeque<Ready>,
    blocked: VecDeque<Ready>,
    /// `databases()` calls sent and not answered yet. The worker runs a list beside the
    /// commands after it, so an open or delete made later waits for the answer.
    listing: usize,
}
impl Client {
    fn retry(&mut self, work: Ready, submitted: u64, seen: u64) {
        // A release can race the Pending reply, including while it sits unread.
        if submitted == seen { self.blocked.push_back(work); } else { self.ready.push_back(work); }
    }
}

#[derive(Default)]
pub(crate) struct RequestHost {
    dbs: BTreeMap<u64, Db>, txs: BTreeMap<u64, Tx>, opens: BTreeMap<u64, Open>, lists: BTreeMap<u64, Capability>,
    path_listener: Option<(JsValue, JsValue)>, brand: Option<Atom>, pub(crate) cursors: BTreeMap<u64, LiveCursor>,
    engine: Option<(Arc<IdbEngine>, u64)>, revision: Arc<AtomicU64>, seen: u64, runnable: bool,
    /// Transactions active through their creation checkpoint, and through an IDB event dispatch.
    pending_deactivate: Vec<u64>, dispatching_tx_stack: Vec<u64>,
    clients: Vec<Client>, next_client: usize,
    pending_commit_acks: Vec<(usize, u64)>,
    /// Connections whose versionchange handler ran and awaits the end of its microtask checkpoint.
    acks: Vec<(usize, u64)>,
}
impl RequestHost {
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        if let Some(k) = self.brand { tr.mark_atom(k); }
        if let Some((add, descend)) = self.path_listener { tr.mark_value(add); tr.mark_value(descend); }
        for db in self.dbs.values() { tr.mark_value(db.obj); }
        for tx in self.txs.values() {
            tr.mark_value(tx.obj);
            for v in tx.abort.iter().chain(tx.open.iter()).chain(tx.in_flight.iter()) { tr.mark_value(*v); }
            for task in &tx.queue { if let Task::Request(r, _) = task { tr.mark_value(*r); } }
        }
        for o in self.opens.values() { tr.mark_value(o.request); }
        for c in self.lists.values() { c.trace(tr); }
    }
    pub(crate) fn shutdown(&mut self) {
        if let Some((e, sub)) = &self.engine {
            e.unsubscribe(*sub);
            for (&ticket, o) in &self.opens { self.clients[o.worker].worker.cancel_open(ticket); }
            for t in self.txs.values() { if let Some(id) = t.ticket { e.cancel_transaction(id); } }
        }
        self.flush_acks();
        *self = Self::default();
    }
    /// Only newly created transactions need cleanup at a checkpoint. Those
    /// dispatching an event stay active until its last listener has returned.
    pub(crate) fn deactivate_pending(&mut self) {
        for id in self.pending_deactivate.drain(..) {
            if self.dispatching_tx_stack.contains(&id) { continue; }
            if let Some(tx) = self.txs.get_mut(&id) {
                tx.active = false;
                if tx.queue.is_empty() { self.runnable = true; }
            }
        }
    }
    fn begin_dispatch(&mut self, id: u64) {
        self.dispatching_tx_stack.push(id);
        let tx = self.txs.get_mut(&id).unwrap();
        tx.active = tx.can_abort();
    }
    fn end_dispatch(&mut self, id: u64) {
        let popped = self.dispatching_tx_stack.pop();
        debug_assert_eq!(popped, Some(id));
        if !self.dispatching_tx_stack.contains(&id) {
            self.txs.get_mut(&id).unwrap().active = false;
        }
    }
    /// Dispatch has popped and its listeners' checkpoints have run. Transfer
    /// the commit to the client FIFO now, before a due timer can call abort().
    fn advance(&mut self, id: u64) {
        let tx = self.txs.get_mut(&id).unwrap();
        if tx.phase != TxPhase::Idle || self.dispatching_tx_stack.contains(&id) { return; }
        debug_assert!(tx.ticket.is_none() && tx.in_flight.is_none() && !tx.active);
        if tx.queue.is_empty() { tx.phase = TxPhase::CommitDispatched; }
        // Start the next operation while this turn unwinds. Its reply still
        // gets a fresh JS turn, and older submissions keep their FIFO place.
        let client = &mut self.clients[self.dbs[&tx.db].worker];
        if !client.ready.is_empty() || !tx.submit(id, &mut client.worker, self.seen) {
            client.ready.push_back(Ready::Transaction(id));
            self.runnable = true;
        }
    }
    /// A close issued from a handler's microtask must precede its acknowledgement.
    fn flush_acks(&mut self) {
        for (worker, connection) in self.acks.drain(..) { self.clients[worker].worker.end_versionchange(connection); }
        for (worker, tx) in self.pending_commit_acks.drain(..) { self.clients[worker].worker.commit_reply_ack(tx); }
    }
    pub(crate) fn cleanup_after_turn_error(&mut self) {
        self.deactivate_pending();
        self.flush_acks();
    }
    pub(crate) fn has_pending_work(&self) -> bool {
        self.runnable || self.seen != self.revision.load(Ordering::Acquire) ||
        self.clients.iter().any(|c| c.worker.ready())
    }
    pub(crate) fn next_wakeup(&self) -> Option<Duration> { self.has_pending_work().then_some(Duration::ZERO) }
}
fn host(h: &WebHost) -> &RequestHost { &h.sub.idb.requests }
fn state(h: &mut WebHost) -> &mut RequestHost { &mut h.sub.idb.requests }
fn start(h: &mut WebHost, key: StorageKey) -> usize {
    if host(h).engine.is_none() {
        let e = h.config.shared_idb.clone(); let rev = host(h).revision.clone(); let wake = h.config.wake.clone();
        let sub = e.subscribe(Arc::new(move || { rev.fetch_add(1, Ordering::Release); if let Some(w) = &wake { w(); } }));
        state(h).engine = Some((e, sub));
    }
    state(h).runnable = true;
    if let Some(i) = host(h).clients.iter().position(|c| c.worker.key() == &key) { return i; }
    let worker = IdbWorker::new(h.config.shared_idb.clone(), key, h.config.wake.clone());
    state(h).clients.push(Client { worker, ready: VecDeque::new(), blocked: VecDeque::new(), listing: 0 });
    host(h).clients.len() - 1
}
const MAX_SAFE_INTEGER: f64 = 9007199254740991.0;
fn number(n: u64) -> JsValue { JsValue::from_f64(n as f64) }
fn slots(vm: &mut Vm, v: JsValue) -> &mut Vec<JsValue> {
    vm.host_internal_mut(v.as_obj().unwrap()).expect("IDB host slots")
}
fn brand(vm: &mut Vm, h: &WebHost, obj: JsValue, kind: i32) {
    vm.define_value(obj.as_obj().unwrap(), host(h).brand.unwrap(), JsValue::from_i32(kind), PropFlags::NONE);
}
fn check_brand(vm: &mut Vm, h: &WebHost, obj: JsValue, kind: i32) -> JsResult<()> {
    if obj.as_obj().and_then(|o| vm.get_own(o, host(h).brand.unwrap())).is_some_and(|(s, _)|
        matches!(s,makepad_js::object::SlotValue::Data(v) if v.as_number()==Some(kind as f64))) { Ok(()) }
    else { Err(vm.type_error("Illegal invocation")) }
}
fn request(vm: &mut Vm, h: &mut WebHost, open: bool, source: JsValue, tx: JsValue) -> JsValue {
    let id = h.fresh_id(); let proto = if open { "IDBOpenDBRequest" } else { "IDBRequest" };
    let r = idb_js::alloc_target(vm, h, proto, id); brand(vm, h, r, 1);
    slots(vm, r).extend([source, tx, JsValue::UNDEFINED, JsValue::NULL, JsValue::FALSE]); r
}
fn done(vm: &mut Vm, r: JsValue, result: JsValue, err: JsValue) {
    slots(vm, r)[2..5].copy_from_slice(&[result, err, JsValue::TRUE]);
}
fn factory(cx: &mut JsContext, t: JsValue, a: &[JsValue], delete: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| if idb_js::is_factory(vm, h, t) { Ok(()) } else { Err(vm.type_error("Expected IDBFactory")) })?;
    idb_js::require(cx, a, 1)?;
    let name = idb_js::name_from_js(cx, a[0])?;
    let version = if delete || arg(a, 1).is_undefined() { None } else {
        let n = cx.to_number(a[1])?.trunc();
        if !(1.0..=MAX_SAFE_INTEGER).contains(&n) { return Err(cx.vm.type_error("Invalid database version")); }
        Some(n as u64)
    };
    let (vm, h) = host_parts(cx)?;
    let key = idb_js::storage_key(vm, h).map_err(|e| error(vm, h, e))?; let e = &h.config.shared_idb;
    let ticket = if delete { e.delete_database(&key, name) } else { e.open(&key, name, version) } .map_err(|e| error(vm, h, e))?;
    let worker = start(h, key); let tx = h.fresh_id(); let r = request(vm, h, true, JsValue::NULL, JsValue::NULL);
    state(h).clients[worker].ready.push_back(Ready::Open(ticket));
    state(h).opens.insert(ticket, Open { request: r, worker, tx, revision: 0 }); Ok(r)
}
fn databases(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        let (vm, h) = host_parts(cx)?;
        if !idb_js::is_factory(vm, h, t) { return Err(vm.type_error("Expected IDBFactory")); }
        let key = idb_js::storage_key(vm, h).map_err(|e| error(vm, h, e))?;
        let worker = start(h, key); let id = h.fresh_id();
        state(h).lists.insert(id, cap); state(h).clients[worker].ready.push_back(Ready::List(id));
        Ok(())
    })
}
pub(crate) fn tx_id(vm: &mut Vm, h: &WebHost, v: JsValue) -> JsResult<u64> { check_brand(vm, h, v, 2)?; h.receiver_id(vm, v, HostClass::EventTargetObj) }
/// The schema script sees in a transaction that is not over; an aborted upgrade shows the committed one at once.
pub(crate) fn tx_schema(h: &WebHost, id: u64) -> Result<&DbMetadata, IdbError> {
    let tx = host(h).txs.get(&id).ok_or(IdbError::InvalidStateError)?;
    Ok(tx.schema.as_ref().filter(|_| tx.abort.is_none()).unwrap_or(&host(h).dbs[&tx.db].meta))
}
/// Whether the transaction is over, for script: an aborted one is before its `abort` event.
pub(crate) fn is_finished(h: &WebHost, id: u64) -> bool {
    host(h).txs.get(&id).map_or(true, |t| t.abort.is_some())
}
/// Changes the schema of an upgrade: at once for script, and for the engine after the requests made so far.
pub(crate) fn change_schema(h: &mut WebHost, id: u64, change: SchemaChange) -> Result<(), IdbError> {
    let tx = state(h).txs.get_mut(&id).unwrap();
    change.apply(tx.schema.as_mut().unwrap())?;
    tx.queue.push_back(Task::Schema(change));
    Ok(())
}
/// Gives a transaction up: its queue is refused and its `abort` event fires in a later task.
fn give_up(vm: &mut Vm, h: &mut WebHost, id: u64, reason: JsValue) {
    let s = state(h); s.runnable = true;
    let tx = s.txs.get_mut(&id).unwrap();
    tx.active = false;
    tx.abort = Some(reason);
    tx.phase = TxPhase::AbortPendingAck;
    s.clients[s.dbs[&tx.db].worker].worker.abort(id, tx.ticket.take());
    revert_schema(vm, h, id);
}
/// Shows script the schema from before an upgrade that does not go through.
fn revert_schema(vm: &mut Vm, h: &mut WebHost, id: u64) {
    let tx = &host(h).txs[&id];
    if tx.schema.is_none() { return; }
    let (obj, db) = (tx.obj, &host(h).dbs[&tx.db]);
    let (db, meta) = (db.obj, db.meta.clone());
    slots(vm, db)[2] = internal(vm, db, 1);
    idb_js::revert_handles(vm, h, obj, &meta);
}
pub(crate) fn in_scope(h: &WebHost, id: u64, name: &IdbName) -> bool {
    host(h).txs.get(&id).is_some_and(|t| t.mode == TxMode::VersionChange || t.scope.binary_search(name).is_ok())
}
pub(crate) fn upgrade_tx(h: &WebHost, db: u64) -> Result<(u64, JsValue), IdbError> {
    host(h).txs.iter().find(|(_, t)| t.db == db && t.mode == TxMode::VersionChange)
        .map(|(id, t)| (*id, t.obj)).ok_or(IdbError::InvalidStateError)
}
pub(crate) fn store_names(h: &WebHost, db: u64) -> Result<Vec<IdbName>, IdbError> {
    let m = if let Ok((id, _)) = upgrade_tx(h, db) { tx_schema(h, id)? } else { &host(h).dbs.get(&db).ok_or(IdbError::InvalidStateError)?.meta };
    Ok(m.stores.keys().cloned().collect())
}
pub(crate) fn db_names(vm: &mut Vm, h: &WebHost, db: JsValue) -> JsResult<JsValue> {
    check_brand(vm, h, db, 3)?; let id = h.receiver_id(vm, db, HostClass::EventTargetObj)?;
    if host(h).dbs.contains_key(&id) {
        let names = store_names(h, id).map_err(|e| error(vm, h, e))?; return Ok(idb_js::name_list(vm, h, names));
    }
    Ok(internal(vm, db, 0))
}
pub(crate) fn check_active(h: &WebHost, id: u64, write: bool) -> Result<(), IdbError> {
    let t = host(h).txs.get(&id).ok_or(IdbError::TransactionInactiveError)?;
    if !t.active || !t.can_abort() || h.sub.idb.serializing.contains(&id) { Err(IdbError::TransactionInactiveError) }
    else if write && t.mode == TxMode::ReadOnly { Err(IdbError::ReadOnlyError) } else { Ok(()) }
}
fn make_tx(vm: &mut Vm, h: &mut WebHost, id: u64, db: u64, mode: TxMode, scope: Vec<IdbName>, ticket: Option<u64>, open: Option<JsValue>) -> JsValue {
    let obj = idb_js::alloc_target(vm, h, "IDBTransaction", id);
    vm.temp_roots.push(obj); brand(vm, h, obj, 2);
    let name = vm.new_string(match mode { TxMode::ReadOnly => "readonly", TxMode::ReadWrite => "readwrite", TxMode::VersionChange => "versionchange"});
    readonly(vm, h, obj, "mode", name); let db_obj = host(h).dbs[&db].obj; readonly(vm, h, obj, "db", db_obj);
    slots(vm, obj).extend([JsValue::NULL, JsValue::NULL, number(db)]);
    let list = idb_js::name_list(vm, h, scope.clone()); slots(vm, obj)[1] = list;
    set_durability(vm, h, obj, Durability::Default);
    let schema = open.map(|_| host(h).dbs[&db].meta.clone());
    state(h).txs.insert(id, Tx {
        obj, db, mode, scope, ticket, active: true, explicit_commit: false, phase: TxPhase::Idle,
        abort: None, open, queue: VecDeque::new(), revision: 0,
        task: 0, in_flight: None, strict: false, schema,
    });
    if ticket.is_some() {
        let worker = host(h).dbs[&db].worker;
        state(h).clients[worker].ready.push_back(Ready::Transaction(id));
    }
    state(h).runnable = true; obj
}
#[derive(Clone, Copy)]
enum Durability { Default, Strict, Relaxed }
/// Reports the hint the script asked for.
fn set_durability(vm: &mut Vm, h: &mut WebHost, tx: JsValue, durability: Durability) {
    let value = vm.new_string(match durability { Durability::Default => "default", Durability::Strict => "strict", Durability::Relaxed => "relaxed" });
    readonly(vm, h, tx, "durability", value);
}
fn transaction(cx: &mut JsContext, db: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Expected object store names")); }
    let mode = if arg(a, 1).is_undefined() { Some(TxMode::ReadOnly) } else { match &*cx.to_string(a[1])? {
        "readonly" => Some(TxMode::ReadOnly), "readwrite" => Some(TxMode::ReadWrite), "versionchange" => None,
        _ => return Err(cx.vm.type_error("Invalid transaction mode"))} };
    let mut scope = vec![];
    if a[0].is_object() {
        crate::web_apis::for_each_iterable(cx, a[0], |cx, v| { scope.push(idb_js::name_from_js(cx, v)?); Ok(()) })?;
    } else { scope.push(idb_js::name_from_js(cx, a[0])?); }
    scope.sort(); scope.dedup();
    let durability = match option(cx, arg(a, 2), "durability")? {
        v if v.is_undefined() => Durability::Default,
        v => match &*cx.to_string(v)? {
            "default" => Durability::Default, "strict" => Durability::Strict, "relaxed" => Durability::Relaxed,
            _ => return Err(cx.vm.type_error("Invalid transaction durability")),
        },
    };
    let (vm, h) = host_parts(cx)?;
    check_brand(vm, h, db, 3)?; let id = h.receiver_id(vm, db, HostClass::EventTargetObj)?;
    let d = host(h).dbs.get(&id).filter(|d| !d.closing).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
    if upgrade_tx(h, id).is_ok() { return Err(error(vm, h, IdbError::InvalidStateError)); }
    if scope.is_empty() { return Err(h.dom_exception(vm, "InvalidAccessError", "A transaction needs at least one object store")); }
    if scope.iter().any(|name| !d.meta.stores.contains_key(name)) { return Err(error(vm, h, IdbError::NotFoundError)); }
    let Some(mode) = mode else { return Err(vm.type_error("Invalid transaction mode")) };
    let ticket = h.config.shared_idb.reserve_transaction(d.connection, scope.clone(), mode).map_err(|e| error(vm, h, e))?;
    let db_id = id; let id = h.fresh_id();
    let tx = make_tx(vm, h, id, db_id, mode, scope, Some(ticket), None);
    state(h).pending_deactivate.push(id);
    state(h).txs.get_mut(&id).unwrap().strict = matches!(durability, Durability::Strict);
    set_durability(vm, h, tx, durability);
    Ok(tx)
}
pub(crate) fn enqueue(cx: &mut JsContext, source: JsValue, tx: JsValue, op: Op) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = tx_id(vm, h, tx)?; check_active(h, id, false).map_err(|e| error(vm, h, e))?;
    let r = request(vm, h, false, source, tx); state(h).txs.get_mut(&id).unwrap().queue.push_back(Task::Request(r, op)); Ok(r)
}
/// The frame document an IDB object belongs to; the top document has no entry.
fn target_owner(vm: &Vm, h: &WebHost, target: JsValue) -> Option<makepad_web_dom::NodeId> {
    h.try_id(vm, target, HostClass::EventTargetObj).and_then(|id| h.events.target_owner_frame.get(&id).copied())
}
fn orphaned(h: &WebHost, id: u64) -> bool {
    h.events.target_owner_frame.get(&id).is_some_and(|&doc| !h.is_active_doc(doc))
}
/// A document that has gone keeps nothing open: its transactions abort and its connections close,
/// so no reply settles into it and nothing of it holds up other documents' work.
fn close_orphans(vm: &mut Vm, h: &mut WebHost) {
    if h.events.target_owner_frame.is_empty() { return; }
    let txs: Vec<u64> = host(h).txs.iter()
        .filter(|&(&id, t)| t.abort.is_none() && t.can_abort() && orphaned(h, id)).map(|(&id, _)| id).collect();
    for id in txs { give_up(vm, h, id, JsValue::NULL); }
    let dbs: Vec<u64> = host(h).dbs.iter().filter(|&(&id, d)| !d.closing && orphaned(h, id)).map(|(&id, _)| id).collect();
    for id in dbs { close(h, id); }
}
fn close(h: &mut WebHost, id: u64) {
    if let Some(d) = host(h).dbs.get(&id).filter(|d| !d.closing) { host(h).clients[d.worker].worker.close(d.connection); }
    if !host(h).txs.values().any(|t| t.db == id) {
        state(h).dbs.remove(&id);
    } else if let Some(d) = state(h).dbs.get_mut(&id) { d.closing = true; }
}
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    state(h).brand = Some(vm.atoms.new_private("IndexedDB interface".into()));
    let f = h.bootstrap_root_proto("IDBFactory"); method(vm, f, "open", 1, |c, t, a| factory(c, t, a, false)); method(vm, f, "deleteDatabase", 1, |c, t, a| factory(c, t, a, true));
    method(vm, f, "databases", 0, databases);
    let db = h.bootstrap_root_proto("IDBDatabase"); accessor(vm, db, "version", Some(|c, d, _| with_host(c, |vm, h| { check_brand(vm, h, d, 3)?; Ok(internal(vm, d, 2)) })), None); method(vm, db, "transaction", 1, transaction);
    method(vm, db, "close", 0, |c, d, _| with_host(c, |vm, h| { check_brand(vm, h, d, 3)?; let id = h.receiver_id(vm, d, HostClass::EventTargetObj)?; close(h, id); Ok(JsValue::UNDEFINED) }));
    let tx = h.bootstrap_root_proto("IDBTransaction");
    accessor(vm, tx, "error", Some(|c, t, _| with_host(c, |vm, h| { check_brand(vm, h, t, 2)?; Ok(internal(vm, t, 0)) })), None);
    accessor(vm, tx, "objectStoreNames", Some(|c, t, _| with_host(c, |vm, h| {
        let id = tx_id(vm, h, t)?;
        if let Some(tx) = host(h).txs.get(&id).filter(|t| t.mode == TxMode::VersionChange) {
            let names = store_names(h, tx.db).map_err(|e| error(vm, h, e))?; return Ok(idb_js::name_list(vm, h, names));
        }
        Ok(internal(vm, t, 1))
    })), None);
    method(vm, tx, "abort", 0, |c, t, _| with_host(c, |vm, h| {
        let id = tx_id(vm, h, t)?;
        if !host(h).txs.get(&id).is_some_and(Tx::can_abort) { return Err(error(vm, h, IdbError::InvalidStateError)); }
        give_up(vm, h, id, JsValue::NULL); Ok(JsValue::UNDEFINED)
    }));
    method(vm, tx, "commit", 0, |c, t, _| with_host(c, |vm, h| {
        let id = tx_id(vm, h, t)?; check_active(h, id, false).map_err(|_| error(vm, h, IdbError::InvalidStateError))?;
        let tx = state(h).txs.get_mut(&id).unwrap();
        tx.explicit_commit = true;
        tx.active = false;
        Ok(JsValue::UNDEFINED)
    }));
    let r = h.bootstrap_root_proto("IDBRequest");
    macro_rules! read { ($name:literal,$i:literal) => { accessor(vm, r, $name, Some(|c, t, _| with_host(c, |vm, h| {
        check_brand(vm, h, t, 1)?;
        if $i >= 2 && internal(vm, t, 4) != JsValue::TRUE { return Err(error(vm, h, IdbError::InvalidStateError)); }
        Ok(internal(vm, t, $i))
    })), None) }}
    read!("source", 0); read!("transaction", 1); read!("result", 2); read!("error", 3);
    accessor(vm, r, "readyState", Some(|c, t, _| with_host(c, |vm, h| { check_brand(vm, h, t, 1)?; Ok(vm.new_string(if internal(vm, t, 4) == JsValue::TRUE { "done" } else { "pending" })) })), None);
    let add = crate::js_host::own(vm, h.bootstrap_root_proto("EventTarget"), "addEventListener");
    let listener = vm.new_native_fn("", 1, descend, false);
    state(h).path_listener = Some((add, JsValue::from_obj(listener)));
    let event = vm.alloc_ordinary(Some(h.bootstrap_root_proto("Event")));
    h.install_proto("IDB event path", event);
    for name in ["target", "srcElement"] { accessor(vm, event, name, Some(|c, t, _| with_host(c, |vm, h| {
        h.receiver_id(vm, t, HostClass::Event)?; Ok(internal(vm, t, 1))
    })), None); }
    accessor(vm, event, "eventPhase", Some(|c, t, _| with_host(c, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::Event)?; let ev = &h.live_events[&eid];
        Ok(JsValue::from_i32(if ev.current.is_null() { 0 } else if ev.current == internal(vm, t, 1) { 2 } else if ev.detail == JsValue::TRUE { 3 } else { 1 }))
    })), None);
    method(vm, event, "stopPropagation", 0, |c, t, _| stop_event(c, t, false));
    method(vm, event, "stopImmediatePropagation", 0, |c, t, _| stop_event(c, t, true));
    accessor(vm, event, "cancelBubble", Some(|c, t, _| with_host(c, |vm, h| {
        h.receiver_id(vm, t, HostClass::Event)?; Ok(internal(vm, t, 0))
    })), Some(|c, t, a| if c.vm.truthy(arg(a, 0)) { stop_event(c, t, false) } else { Ok(JsValue::UNDEFINED) }));
    install_cursor(vm, h);
}

fn fire(cx: &mut JsContext, target: JsValue, kind: &str, versions: Option<(u64, Option<u64>)>) -> JsResult<bool> {
    let event = with_host(cx, |vm, h| {
        let live = LiveEvent::new(kind, kind == "error" || kind == "abort", kind == "error", JsValue::NULL);
        let class = if versions.is_some() { "IDBVersionChangeEvent" } else { "Event" };
        let (_, v) = h.new_event(vm, class, live);
        if let Some((old, new)) = versions { readonly(vm, h, v, "oldVersion", number(old)); readonly(vm, h, v, "newVersion", new.map_or(JsValue::NULL, number)); }
        Ok(v)
    })?;
    dispatch(cx, target, event)
}
/// Keep the transaction active across all listeners and their checkpoints,
/// including an error event that script may still cancel.
fn request_event(cx: &mut JsContext, id: u64, target: JsValue, failure: Option<JsValue>, versions: Option<(u64, Option<u64>)>) -> JsResult<()> {
    let (path, errors) = with_host(cx, |_, h| {
        state(h).begin_dispatch(id);
        let t = &host(h).txs[&id];
        Ok(([target, t.obj, host(h).dbs[&t.db].obj], h.events.exceptions_reported))
    })?;
    let result = if versions.is_some() { fire(cx, target, "upgradeneeded", versions) }
        else { fire_path(cx, if failure.is_some() { "error" } else { "success" }, &path) };
    let (vm, h) = host_parts(cx)?;
    state(h).end_dispatch(id);
    let tx = &host(h).txs[&id];
    if h.events.exceptions_reported != errors && tx.can_abort() {
        let e = exception_value(vm, h, IdbError::AbortError); give_up(vm, h, id, e);
    } else if let Some(e) = failure.filter(|_| matches!(result, Ok(true)) && tx.abort.is_none()) {
        // An unhandled request failure still aborts an explicit commit.
        give_up(vm, h, id, e);
    } else if result.is_err() && tx.can_abort() {
        give_up(vm, h, id, JsValue::NULL);
    }
    state(h).advance(id);
    result.map(|_| ())
}
// Traverse the IDB parent chain with one event, preserving cancellation and the original target.
fn fire_path(cx: &mut JsContext, kind: &str, path: &[JsValue]) -> JsResult<bool> {
    let target = path[0];
    let (eid, ev) = with_host(cx, |vm, h| {
        let (eid, v) = h.new_event(vm, "IDB event path", LiveEvent::new(kind, matches!(kind, "error" | "abort"), kind == "error", JsValue::NULL));
        slots(vm, v).push(JsValue::FALSE); slots(vm, v).extend_from_slice(path); Ok((eid, v))
    })?;
    cx.root(ev);
    let (add, listener) = with_host(cx, |_, h| Ok(host(h).path_listener.unwrap()))?;
    let name = cx.vm.new_string(kind); cx.root(name);
    for &parent in &path[1..] {
        cx.call(add, parent, &[name, listener])?;
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, parent, HostClass::EventTargetObj)?;
            // The native dispatcher calls capture listeners first. Descend to the next
            // target at the start of its bubble phase, before user bubble listeners.
            let listeners = h.host_event_targets.get_mut(&id).unwrap();
            if listeners.last().is_some_and(|l| Some(l.callback) == listener.as_obj()) { listeners.rotate_right(1); }
            Ok(())
        })?;
    }
    dispatch(cx, *path.last().unwrap(), ev)?;
    let (vm, h) = host_parts(cx)?;
    vm.set_object_proto(ev.as_obj().unwrap(), Some(h.proto(vm, "Event")));
    slots(vm, ev).clear();
    let event = h.live_events.get_mut(&eid).unwrap(); event.target = target;
    Ok(!event.event.default_prevented())
}
fn descend(cx: &mut JsContext, parent: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let ev = arg(args, 0);
    let next = with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, ev, HostClass::Event)?;
        let child = slots(vm, ev).windows(2).skip(1).find(|edge| edge[1] == parent).map(|edge| edge[0]);
        Ok(child.map(|child| {
            let outer = h.live_events.get_mut(&eid).unwrap();
            let mut inner = LiveEvent::new(&outer.event.event_type, outer.event.bubbles, outer.event.cancelable, JsValue::NULL);
            inner.time_stamp = outer.time_stamp;
            if outer.event.default_prevented() { inner.event.prevent_default(); }
            (child, eid, std::mem::replace(outer, inner))
        }))
    })?;
    if let Some((child, eid, mut outer)) = next {
        let result = dispatch(cx, child, ev);
        with_host(cx, |vm, h| {
            let inner = h.live_events.get_mut(&eid).unwrap();
            if inner.event.default_prevented() { outer.event.prevent_default(); }
            if !outer.event.bubbles || internal(vm, ev, 0) == JsValue::TRUE { outer.stop_immediate = true; outer.event.stop_propagation(); }
            outer.detail = JsValue::TRUE; *inner = outer; Ok(())
        })?;
        result?;
    }
    Ok(JsValue::UNDEFINED)
}
fn stop_event(cx: &mut JsContext, t: JsValue, immediate: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| { let eid = h.receiver_id(vm, t, HostClass::Event)?;
        let ev = h.live_events.get_mut(&eid).unwrap();
        if immediate { ev.stop_immediate = true; ev.event.stop_immediate_propagation(); } else { ev.event.stop_propagation(); }
        if let Some(v) = slots(vm, t).first_mut() { *v = JsValue::TRUE; } Ok(JsValue::UNDEFINED) })
}
/// Runs `f` in the window that made `target`, whose interfaces what it makes belongs to.
fn in_window_of<'c, R>(cx: &mut JsContext<'c>, target: JsValue, f: impl FnOnce(&mut JsContext<'c>) -> JsResult<R>) -> JsResult<R> {
    let frame = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, target, HostClass::EventTargetObj)?;
        Ok(h.events.target_owner_frame.get(&id).and_then(|&doc| h.frames.frame_of_doc(doc)))
    })?;
    crate::frames::with_frame(cx, frame.map(Some), f)
}
fn finish(cx: &mut JsContext, id: u64, err: Option<JsValue>) -> JsResult<()> {
    let (t, db) = with_host(cx, |vm, h| {
        if err.is_some() && host(h).txs[&id].abort.is_none() { revert_schema(vm, h, id); }
        let mut t = state(h).txs.remove(&id).unwrap();
        let db = state(h).dbs.get_mut(&t.db).unwrap();
        if let Some(schema) = t.schema.take().filter(|_| err.is_none()) { db.meta = schema; }
        let db = db.obj;
        t.phase = TxPhase::Finished;
        Ok((t, db))
    })?;
    if with_host(cx, |_, h| Ok(orphaned(h, id)))? {
        // Nothing settles into a document that has gone; its connection still closes.
        return with_host(cx, |_, h| {
            if t.open.is_some() || host(h).dbs.get(&t.db).is_some_and(|d| d.closing) { close(h, t.db); }
            Ok(())
        });
    }
    cx.root(t.obj); cx.root(db);
    if let Some(r) = t.open { cx.root(r); }
    if let Some(e) = err { cx.root(e); }
    let pending = t.in_flight.into_iter().chain(t.queue.into_iter().filter_map(|task| match task {
        Task::Request(r, _) => Some(r), Task::Schema(_) => None,
    })).collect::<Vec<_>>();
    for &r in &pending { cx.root(r); }
    if t.open.is_some() && err.is_none() {
        let names = with_host(cx, |vm, h| Ok(idb_js::name_list(vm, h, host(h).dbs[&t.db].meta.stores.keys().cloned().collect())))?;
        slots(cx.vm, db)[0] = names; slots(cx.vm, t.obj)[1] = names;
    }
    slots(cx.vm, t.obj)[0] = err.unwrap_or(JsValue::NULL);
    // A fatal callback error stops script, but the remaining requests still
    // need their final state and a closing connection must be released.
    let mut result = Ok(());
    for r in pending {
        let e = with_host(cx, |vm, h| Ok(exception_value(vm, h, IdbError::AbortError)))?;
        done(cx.vm, r, JsValue::UNDEFINED, e);
        if result.is_ok() { result = fire_path(cx, "error", &[r, t.obj, db]).map(|_| ()); }
    }
    if result.is_ok() {
        result = fire_path(cx, if err.is_some() { "abort" } else { "complete" }, &[t.obj, db]).map(|_| ());
    }
    if let Some(r) = t.open {
        slots(cx.vm, r)[1] = JsValue::NULL;
        let closed = with_host(cx, |_, h| Ok(host(h).dbs.get(&t.db).is_none_or(|d| d.closing)))?;
        let e = if err.is_some() || closed { with_host(cx, |vm, h| Ok(exception_value(vm, h, IdbError::AbortError)))? } else { JsValue::NULL };
        done(cx.vm, r, if e.is_null() { db } else { JsValue::UNDEFINED }, e);
        if !e.is_null() { with_host(cx, |_, h| { close(h, t.db); Ok(()) })?; }
        if result.is_ok() { result = fire(cx, r, if e.is_null() { "success" } else { "error" }, None).map(|_| ()); }
    }
    with_host(cx, |_, h| { if host(h).dbs.get(&t.db).is_some_and(|d| d.closing) { close(h, t.db); } result })
}
fn handle_reply(cx: &mut JsContext, reply: WorkerEvent) -> JsResult<()> {
    match reply {
        WorkerEvent::List(id, list) => {
            let cap = with_host(cx, |_, h| Ok(state(h).lists.remove(&id).unwrap()))?;
            if !with_host(cx, |_, h| Ok(h.frame_task_live(cap.owner())))? { return Ok(()); }
            cap.root(cx);
            crate::frames::with_frame(cx, cap.owner().frame.map(Some), |cx| {
                let result = with_host(cx, |vm, h| {
                    let mut values = vec![];
                    for (name, version) in list.map_err(|e| error(vm, h, e))? {
                        let o = vm.alloc_ordinary(Some(vm.realm.object_proto));
                        let v = JsValue::from_obj(o); vm.temp_roots.push(v);
                        let name = vm.new_string_utf16(name.as_utf16()); field(vm, o, "name", name); field(vm, o, "version", number(version)); values.push(v);
                    }
                    Ok(JsValue::from_obj(vm.new_array(values)))
                });
                cap.settle(cx, result)
            })?;
        }
        WorkerEvent::Open(ticket, result) => {
            let (request, worker, tx) = with_host(cx, |_, h| {
                let s = state(h);
                let o = s.opens.get_mut(&ticket).unwrap();
                let info = (o.request, o.worker, o.tx);
                if matches!(result, Ok(OpenReply::Pending | OpenReply::Blocked { .. })) {
                    s.clients[o.worker].retry(Ready::Open(ticket), o.revision, s.seen);
                } else { s.opens.remove(&ticket); }
                Ok(info)
            })?;
            cx.root(request);
            in_window_of(cx, request, |cx| opened(cx, worker, tx, request, result))?;
        }
        WorkerEvent::Begun(id, result) => with_host(cx, |vm, h| {
            let s = state(h);
            let Some(t) = s.txs.get_mut(&id).filter(|t| t.phase == TxPhase::Idle) else { return Ok(()) };
            match result {
                Ok(true) => {
                    t.ticket = None;
                    s.advance(id);
                }
                Ok(false) => s.clients[s.dbs[&t.db].worker].retry(Ready::Transaction(id), t.revision, s.seen),
                Err(error) => {
                    let e = exception_value(vm, h, error);
                    give_up(vm, h, id, e);
                }
            }
            Ok(())
        })?,
        WorkerEvent::Committed(id) => {
            // Register before entering the realm or executing any fallible VM work.
            let obj = with_host(cx, |_, h| {
                let s = state(h);
                let t = s.txs.get_mut(&id).unwrap();
                t.phase = TxPhase::CommitReplyPending;
                s.pending_commit_acks.push((s.dbs[&t.db].worker, id));
                Ok(t.obj)
            })?;
            in_window_of(cx, obj, |cx| finish(cx, id, None))?;
        }
        WorkerEvent::TxAbortedAck(id, error) => {
            let (obj, reason) = with_host(cx, |vm, h| {
                let t = &host(h).txs[&id];
                let (obj, reason) = (t.obj, t.abort);
                Ok((obj, reason.unwrap_or_else(|| exception_value(vm, h, error.unwrap_or(IdbError::AbortError)))))
            })?;
            cx.root(reason);
            in_window_of(cx, obj, |cx| finish(cx, id, Some(reason)))?;
        }
        WorkerEvent::TaskOk(id, task, value) => settled(cx, id, task, Ok(Some(value)))?,
        WorkerEvent::TaskErr(id, task, e) => settled(cx, id, task, Err(e))?,
        WorkerEvent::SchemaOk(id, task) => settled(cx, id, task, Ok(None))?,
        WorkerEvent::SchemaErr(id, task, e) => settled(cx, id, task, Err(e))?,
    }
    Ok(())
}

fn settled(cx: &mut JsContext, id: u64, task: u64, result: Result<Option<RequestResult>, IdbError>) -> JsResult<()> {
    let request = with_host(cx, |vm, h| {
        let s = state(h);
        let Some(t) = s.txs.get_mut(&id) else { return Ok(None) };
        // Aborted requests stay rooted until the rollback acknowledgement.
        if t.phase != TxPhase::ExecutingOnWorker || t.task != task { return Ok(None); }
        t.phase = TxPhase::Idle;
        if let Some(req) = t.in_flight.take() { return Ok(Some(req)); }
        if let Err(e) = result.as_ref() {
            let reason = exception_value(vm, h, *e);
            give_up(vm, h, id, reason);
        } else { s.advance(id); }
        Ok(None)
    })?;
    let Some(req) = request else { return Ok(()) };
    cx.root(req);
    in_window_of(cx, req, |cx| {
        let value = match result {
            Ok(Some(value)) => idb_js::request_result(cx, req, value),
            Err(e) => with_host(cx, |vm, h| Err(error(vm, h, e))),
            Ok(None) => unreachable!("schema change with a request"),
        };
        match value {
            Ok(v) => { done(cx.vm, req, v, JsValue::NULL); request_event(cx, id, req, None, None) }
            Err(JsException::Thrown(e)) => {
                done(cx.vm, req, JsValue::UNDEFINED, e);
                request_event(cx, id, req, Some(e), None)
            }
            Err(e) => {
                with_host(cx, |vm, h| {
                    let t = state(h).txs.get_mut(&id).unwrap();
                    if t.can_abort() {
                        t.in_flight = Some(req);
                        give_up(vm, h, id, JsValue::NULL);
                    } else { state(h).advance(id); }
                    Ok(())
                })?;
                Err(e)
            }
        }
    })
}

/// Tells an open or delete request what the engine answered.
/// A request whose document has gone settles nothing; a connection it opened still belongs to
/// that document, so the next step closes it and aborts its upgrade.
fn opened(cx: &mut JsContext, worker: usize, tx: u64, request: JsValue, res: Result<OpenReply, IdbError>) -> JsResult<()> {
    let owner = with_host(cx, |vm, h| Ok(target_owner(vm, h, request)))?;
    let silent = with_host(cx, |_, h| Ok(owner.is_some_and(|doc| !h.is_active_doc(doc))))?;
    let adopt = |h: &mut WebHost, id: u64| match owner {
        Some(doc) => { h.events.target_owner_frame.insert(id, doc); }
        None => { h.events.target_owner_frame.remove(&id); }
    };
    if silent && !matches!(res, Ok(OpenReply::Opened { .. })) { return Ok(()); }
    match res {
        Err(e) => { let err = with_host(cx, |vm, h| Ok(exception_value(vm, h, e)))?;
            done(cx.vm, request, JsValue::UNDEFINED, err); fire(cx, request, "error", None)?; }
        Ok(OpenReply::Pending) => {}
        Ok(OpenReply::Blocked { old_version, new_version }) => { fire(cx, request, "blocked", Some((old_version, new_version)))?; }
        Ok(OpenReply::Deleted { old_version }) => { done(cx.vm, request, JsValue::UNDEFINED, JsValue::NULL); fire(cx, request, "success", Some((old_version, None)))?; }
        Ok(OpenReply::Opened { connection, metadata, upgrade_from }) => {
            let version = metadata.version; let original = upgrade_from.unwrap_or(version);
            let (db_id, db) = with_host(cx, |vm, h| {
                let id = h.fresh_id(); let db = idb_js::alloc_target(vm, h, "IDBDatabase", id); adopt(h, id);
                vm.temp_roots.push(db); brand(vm, h, db, 3);
                let names = idb_js::name_list(vm, h, metadata.stores.keys().cloned().collect()); slots(vm, db).extend([names, number(original)]);
                state(h).dbs.insert(id, Db { obj: db, connection, meta: metadata, worker, closing: false });
                let name = vm.new_string_utf16(host(h).dbs[&id].meta.name.as_utf16()); readonly(vm, h, db, "name", name); slots(vm, db).push(number(version)); Ok((id, db))
            })?;
            if !silent { done(cx.vm, request, db, JsValue::NULL); }
            if let Some(old) = upgrade_from {
                let t = with_host(cx, |vm, h| {
                    let scope = host(h).dbs[&db_id].meta.stores.keys().cloned().collect();
                    let t = make_tx(vm, h, tx, db_id, TxMode::VersionChange, scope, None, Some(request));
                    adopt(h, tx);
                    Ok(t)
                })?;
                if silent { return Ok(()); }
                slots(cx.vm, request)[1] = t; request_event(cx, tx, request, None, Some((old, Some(version))))?;
            } else if !silent { fire(cx, request, "success", None)?; }
        }
    }
    Ok(())
}
impl Tx {
    fn submit(&mut self, id: u64, worker: &mut IdbWorker, revision: u64) -> bool {
        if self.phase == TxPhase::CommitDispatched {
            return worker.try_send(WorkerCmd::Commit(id)).is_ok();
        }
        if self.phase != TxPhase::Idle { return true; }
        if let Some(ticket) = self.ticket {
            if worker.try_send(WorkerCmd::Begin { tx: id, ticket, strict: self.strict }).is_err() { return false; }
            self.revision = revision;
            return true;
        }
        let next = self.queue.pop_front().expect("ready transaction task");
        let task = self.task + 1;
        let (request, cmd) = match next {
            Task::Request(r, op) => (Some(r), WorkerCmd::Request { tx: id, task, op }),
            Task::Schema(change) => (None, WorkerCmd::Schema { tx: id, task, change }),
        };
        if let Err(cmd) = worker.try_send(cmd) {
            self.queue.push_front(match cmd {
                WorkerCmd::Request { op, .. } => Task::Request(request.unwrap(), op),
                WorkerCmd::Schema { change, .. } => Task::Schema(change),
                _ => unreachable!(),
            });
            return false;
        }
        self.task = task;
        self.in_flight = request;
        self.phase = TxPhase::ExecutingOnWorker;
        true
    }
}

impl RequestHost {
    fn schedule(&mut self) -> Option<WorkerEvent> {
        self.runnable = false;
        let rev = self.revision.load(Ordering::Acquire);
        if rev != self.seen {
            for client in &mut self.clients { client.ready.append(&mut client.blocked); }
            self.seen = rev;
        }
        // At most one submission per client and one JS reply per turn. A
        // full client keeps its FIFO head without stalling other storage keys.
        for _ in 0..self.clients.len() {
            let i = self.next_client;
            self.next_client = (i + 1) % self.clients.len();
            let client = &mut self.clients[i];
            if let Some(&next) = client.ready.front() {
                let sent = match next {
                    Ready::List(id) => {
                        let sent = client.worker.try_send(WorkerCmd::List(id)).is_ok();
                        client.listing += usize::from(sent);
                        sent
                    }
                    Ready::Open(_) if client.listing > 0 => false,
                    Ready::Open(ticket) => {
                        let o = self.opens.get_mut(&ticket).unwrap();
                        o.revision = rev;
                        client.worker.try_send(WorkerCmd::Open { ticket, tx: o.tx }).is_ok()
                    }
                    Ready::Transaction(id) => match self.txs.get_mut(&id) {
                        Some(t) if self.dispatching_tx_stack.contains(&id) || t.active => false,
                        Some(t) => t.submit(id, &mut client.worker, rev),
                        None => true, // Aborted while waiting for capacity.
                    }
                };
                if sent {
                    client.ready.pop_front();
                    self.runnable |= !client.ready.is_empty();
                }
            }
            if client.worker.ready() {
                // Capacity wakes can arrive between submission and receive.
                self.runnable = true;
                if let Some(reply) = client.worker.receive() {
                    client.listing -= usize::from(matches!(reply, WorkerEvent::List(..)));
                    return Some(reply);
                }
            }
        }
        None
    }
}

fn step(cx: &mut JsContext) -> JsResult<()> {
    let reply = with_host(cx, |vm, h| {
        close_orphans(vm, h);
        Ok(state(h).schedule())
    })?;
    if let Some(reply) = reply { return handle_reply(cx, reply); }
    let event = with_host(cx, |_, h| Ok(host(h).dbs.values().filter(|d| !d.closing).find_map(|d|
        h.config.shared_idb.take_versionchange(d.connection).map(|v| (d.worker, d.connection, d.obj, v)))))?;
    if let Some((worker, connection, db, v)) = event {
        let r = in_window_of(cx, db, |cx| fire(cx, db, "versionchange", Some(v)));
        with_host(cx, |_, h| { state(h).acks.push((worker, connection)); state(h).runnable = true; Ok(()) })?;
        return r.map(|_| ());
    }
    Ok(())
}
impl PageSession {
    /// Run ready tasks between frames. Each request gets its own JS turn and
    /// checkpoint. Yield to due timers and bound the share of a frame taken by
    /// a long cursor chain, leaving remaining work runnable for the next poll.
    pub(crate) fn step_idb(&mut self, events: &mut Events) {
        if !host(&self.host).has_pending_work() { return; }
        let doc = self.document;
        let started = Instant::now();
        loop {
            let Some(r) = self.script_entry(step) else { return };
            let failed = r.is_err();
            if let Err(e) = r {
                state(&mut self.host).cleanup_after_turn_error();
                self.report_error(e);
            }
            self.microtasks(events);
            state(&mut self.host).flush_acks();
            self.after_turn(events);
            if failed || self.document != doc || !host(&self.host).has_pending_work()
                || started.elapsed() >= Duration::from_millis(1)
                || self.host.timers.next_wakeup(self.host.clock.now()) == Some(Duration::ZERO) { break; }
        }
    }
}

pub(crate) struct LiveCursor {
    current: Option<CursorRow>, indexed: bool, keys_only: bool, direction: CursorDirection, pending: bool,
}

pub(crate) fn cursor_result(cx: &mut JsContext, req: JsValue, reply: CursorReply) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let CursorReply { id, opened, row, value } = reply;
    let obj = if let Some(CursorOptions { indexed, keys_only, direction }) = opened {
        if row.is_none() { return Ok(JsValue::NULL); }
        let dir = vm.new_string(match direction { CursorDirection::Next => "next", CursorDirection::Prev => "prev",
            CursorDirection::NextUnique => "nextunique", CursorDirection::PrevUnique => "prevunique"});
        let slots = vec![req, internal(vm, req, 0), internal(vm, req, 1), JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED, dir];
        let obj = idb_js::alloc_cursor(vm, h, keys_only, id, slots);
        state(h).cursors.insert(id, LiveCursor { current: None, indexed, keys_only, direction, pending: false });
        obj
    } else { internal(vm, req, 2) };
    vm.temp_roots.push(obj);
    let live = state(h).cursors.get_mut(&id).unwrap();
    live.pending = false;
    live.current = row;
    let Some(row) = &live.current else {
        slots(vm, obj)[3..6].fill(JsValue::UNDEFINED);
        return Ok(JsValue::NULL);
    };
    let key = idb_js::key_to_js(vm, &row.key); slots(vm, obj)[3] = key;
    let pk = idb_js::key_to_js(vm, &row.primary_key); slots(vm, obj)[4] = pk;
    if let Some(value) = value { let value = idb_js::value_to_js(cx, value)?; slots(cx.vm, obj)[5] = value; }
    Ok(obj)
}
/// The receiver check comes before any argument is converted.
fn check_cursor(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    with_host(cx, |vm, h| idb_js::cursor_id(vm, h, t).map(|_| ()))
}
/// A cursor move before its keys are converted: conversion comes after every state check.
enum Move { Advance(u32), Continue(JsValue), Primary(JsValue, JsValue) }
fn move_cursor(cx: &mut JsContext, obj: JsValue, how: Move) -> JsResult<JsValue> {
    let (id, req, tx) = with_host(cx, |vm, h| {
        let id = idb_js::cursor_id(vm, h, obj)?; let req = internal(vm, obj, 0); let tx = tx_id(vm, h, internal(vm, obj, 2))?;
        check_active(h, tx, false).map_err(|e| error(vm, h, e))?;
        idb_js::source(vm, h, internal(vm, obj, 1))?;
        let live = &host(h).cursors[&id];
        if matches!(how, Move::Primary(..)) && (!live.indexed || matches!(live.direction, CursorDirection::NextUnique | CursorDirection::PrevUnique)) {
            return Err(error(vm, h, IdbError::InvalidAccessError));
        }
        if live.current.is_none() || live.pending { return Err(error(vm, h, IdbError::InvalidStateError)); }
        Ok((id, req, tx))
    })?;
    let how = match how {
        Move::Advance(n) => Motion::Advance(n),
        Move::Continue(v) => Motion::Continue(if v.is_undefined() { None } else { Some(idb_js::key_from_js(cx, v)?) }),
        Move::Primary(k, p) => { let k = idb_js::key_from_js(cx, k)?; Motion::Primary(k, idb_js::key_from_js(cx, p)?) }
    };
    let (vm, h) = host_parts(cx)?;
    let live = &host(h).cursors[&id];
    let row = live.current.as_ref().filter(|_| !live.pending).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
    let reverse = matches!(live.direction, CursorDirection::Prev | CursorDirection::PrevUnique);
    let ord = match &how {
        Motion::Primary(k, p) => Some((k, p).cmp(&(&row.key, &row.primary_key))),
        Motion::Continue(Some(k)) => Some(k.cmp(&row.key)), _ => None,
    };
    if ord.is_some_and(|o| if reverse { !o.is_lt() } else { !o.is_gt() }) { return Err(error(vm, h, IdbError::DataError)); }
    state(h).cursors.get_mut(&id).unwrap().pending = true; slots(vm, req)[4] = JsValue::FALSE;
    state(h).txs.get_mut(&tx).unwrap().queue.push_back(Task::Request(req, Op::Cursor(CursorOp::Move { id, how }))); Ok(JsValue::UNDEFINED)
}
fn write_cursor(cx: &mut JsContext, obj: JsValue, value: Option<JsValue>) -> JsResult<JsValue> {
    let (id, tx, store) = with_host(cx, |vm, h| {
        let id = idb_js::cursor_id(vm, h, obj)?; let tx = internal(vm, obj, 2);
        check_active(h, tx_id(vm, h, tx)?, true).map_err(|e| error(vm, h, e))?;
        let live = &host(h).cursors[&id];
        let store = idb_js::source(vm, h, internal(vm, obj, 1))?.store;
        if live.pending || live.keys_only || live.current.is_none() { return Err(error(vm, h, IdbError::InvalidStateError)); }
        Ok((id, tx, store))
    })?;
    let tx_num = with_host(cx, |vm, h| tx_id(vm, h, tx))?;
    let value = value.map(|v| idb_js::clone_for_tx(cx, v, tx_num)).transpose()?;
    if let Some(record) = &value { with_host(cx, |vm, h| {
        let live = &host(h).cursors[&id];
        let meta = tx_schema(h, tx_num).map_err(|e| error(vm, h, e))? .stores.get(&store)
            .ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
        if let Some(path) = &meta.key_path {
            let k = record.extract_key(path, h.config.shared_idb.limits.quota_bytes).map_err(|e| error(vm, h, e))?;
            if k.as_ref() != live.current.as_ref().map(|r| &r.primary_key) { return Err(error(vm, h, IdbError::DataError)); }
        }
        Ok(())
    })?; }
    enqueue(cx, obj, tx, Op::Cursor(CursorOp::Write(id, value)))
}
fn install_cursor(vm: &mut Vm, h: &WebHost) {
    let p = h.bootstrap_root_proto("IDBCursor");
    macro_rules! read { ($p:expr,$name:literal,$i:literal) => { accessor(vm, $p, $name, Some(|c, t, _| with_host(c, |vm, h| {
        idb_js::cursor_id(vm, h, t)?; Ok(internal(vm, t, $i))
    })), None) }}
    read!(p, "request", 0); read!(p, "source", 1); read!(p, "key", 3); read!(p, "primaryKey", 4); read!(p, "direction", 6);
    read!(h.bootstrap_root_proto("IDBCursorWithValue"), "value", 5);
    method(vm, p, "advance", 1, |c, t, a| { check_cursor(c, t)?; idb_js::require(c, a, 1)?; let n = c.to_number(arg(a, 0))?.trunc();
        if !(1.0..=u32::MAX as f64).contains(&n) { return Err(c.vm.type_error("Invalid cursor advance")); }
        move_cursor(c, t, Move::Advance(n as u32)) });
    method(vm, p, "continue", 0, |c, t, a| { check_cursor(c, t)?; move_cursor(c, t, Move::Continue(arg(a, 0))) });
    method(vm, p, "continuePrimaryKey", 2, |c, t, a| {
        check_cursor(c, t)?; idb_js::require(c, a, 2)?;
        move_cursor(c, t, Move::Primary(arg(a, 0), arg(a, 1))) });
    method(vm, p, "delete", 0, |c, t, _| write_cursor(c, t, None)); method(vm, p, "update", 1, |c, t, a| {
        if a.is_empty() { return Err(c.vm.type_error("Missing cursor value")); } write_cursor(c, t, Some(a[0])) });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_idb_dispatch_pop_preserves_outer_activation() {
        let mut host = RequestHost::default();
        for id in 1..=3 {
            host.txs.insert(id, Tx {
                obj: JsValue::UNDEFINED, db: 0, mode: TxMode::ReadOnly, scope: vec![], ticket: None, revision: 0, task: 0, in_flight: None,
                active: true, explicit_commit: false, phase: TxPhase::Idle, abort: None, open: None, queue: VecDeque::new(),
                strict: false, schema: None,
            });
            host.pending_deactivate.push(id);
        }
        host.begin_dispatch(1);
        host.begin_dispatch(2);
        host.begin_dispatch(1);
        host.cleanup_after_turn_error();
        assert!(host.runnable && host.pending_deactivate.is_empty());
        assert!(!host.txs[&3].active);
        host.end_dispatch(1);
        assert!(host.txs[&1].active && host.txs[&2].active);
        host.end_dispatch(2);
        assert!(host.txs[&1].active && !host.txs[&2].active);
        host.end_dispatch(1);
        assert!(!host.txs[&1].active);
        host.txs.get_mut(&1).unwrap().explicit_commit = true;
        host.begin_dispatch(1);
        assert!(!host.txs[&1].active);
        host.end_dispatch(1);
    }
}
