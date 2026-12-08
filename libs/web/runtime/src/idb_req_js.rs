#![forbid(unsafe_code)]
//! Per-realm IndexedDB request scheduling, event delivery, cursors and durable commits.
use crate::{
    events_js::{dispatch, LiveEvent}, fetch_js::Capability, idb_js::{self, exception as error, exception_value, readonly, Op},
    js_host::{accessor, arg, field, internal, method, prop, with_host, HostClass, WebHost},
    session::{Events, PageSession},
};
use makepad_js::{error::JsResult, vm::Vm, Atom, ObjectKind, GcTracer, JsContext, JsException, JsValue, PropFlags};
use makepad_web_idb::*;
use makepad_web_net::{KvStore, Origin};
use std::{collections::{BTreeMap, VecDeque}, sync::{Arc, atomic::{AtomicU64, Ordering}, mpsc}, time::Duration};

struct Db { obj: JsValue, connection: u64, meta: DbMetadata, kv: Arc<dyn KvStore>, closing: bool }
struct Tx {
    obj: JsValue, db: u64, mode: TxMode, scope: Vec<String>, state: Option<TransactionState>, ticket: Option<u64>,
    active: bool, committing: bool, abort: Option<JsValue>, open: Option<JsValue>, queue: VecDeque<(JsValue, Op)>,
}
struct Open { request: JsValue, ticket: u64, origin: Origin, revision: Option<u64>, waiting: bool }
#[derive(Default)]
pub(crate) struct RequestHost {
    dbs: BTreeMap<u64, Db>, txs: BTreeMap<u64, Tx>, opens: BTreeMap<u64, Open>, lists: BTreeMap<u64, Capability>,
    path_listener: Option<(JsValue, JsValue)>, brand: Option<Atom>, pub(crate) cursors: BTreeMap<u64, LiveCursor>,
    engine: Option<(Arc<IdbEngine>, u64)>, revision: Arc<AtomicU64>, seen: u64, runnable: bool,
    dispatching_tx: Option<u64>, jobs: VecDeque<IdbIoRequest>, worker: Option<IdbWorker>, busy: bool,
}
impl RequestHost {
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        if let Some(k) = self.brand { tr.mark_atom(k); }
        if let Some((add, descend)) = self.path_listener { tr.mark_value(add); tr.mark_value(descend); }
        for db in self.dbs.values() { tr.mark_value(db.obj); }
        for tx in self.txs.values() {
            tr.mark_value(tx.obj);
            for v in tx.abort.iter().chain(tx.open.iter()) { tr.mark_value(*v); }
            for (r, _) in &tx.queue { tr.mark_value(*r); }
        }
        for o in self.opens.values() { tr.mark_value(o.request); }
        for c in self.lists.values() { c.trace(tr); }
    }
    pub(crate) fn shutdown(&mut self) {
        if let Some((e, sub)) = self.engine.take() {
            e.unsubscribe(sub);
            for o in self.opens.values() { e.cancel_open(o.ticket); }
            for t in self.txs.values() { if let Some(id) = t.ticket { e.cancel_transaction(id); } }
            for db in self.dbs.values() { e.close_connection(db.connection); }
        }
        *self = Self::default();
    }
    pub(crate) fn has_pending_work(&self) -> bool {
        self.runnable || self.seen != self.revision.load(Ordering::Acquire) ||
        self.worker.as_ref().is_some_and(|w| w.ready())
    }
    pub(crate) fn next_wakeup(&self) -> Option<Duration> { self.has_pending_work().then_some(Duration::ZERO) }
}
fn host(h: &WebHost) -> &RequestHost { &h.sub.idb.requests }
fn state(h: &mut WebHost) -> &mut RequestHost { &mut h.sub.idb.requests }
fn start(h: &mut WebHost) {
    if host(h).engine.is_none() {
        let e = h.config.shared_idb.clone(); let rev = host(h).revision.clone(); let wake = h.config.wake.clone();
        let sub = e.subscribe(Arc::new(move || { rev.fetch_add(1, Ordering::Release); if let Some(w) = &wake { w(); } }));
        state(h).worker = Some(IdbWorker::new(e.clone(), h.config.wake.clone()));
        state(h).engine = Some((e, sub));
    }
    state(h).runnable = true;
}
fn number(n: u64) -> JsValue { JsValue::from_f64(n as f64) }
fn slots(vm: &mut Vm, v: JsValue) -> &mut Vec<JsValue> {
    match &mut vm.heap.obj_mut(v.as_obj().unwrap()).kind { ObjectKind::Host { internal, .. } => internal, _ => unreachable!()}
}
fn brand(vm: &mut Vm, h: &WebHost, obj: JsValue, kind: i32) {
    vm.define_value(obj.as_obj().unwrap(), host(h).brand.unwrap(), JsValue::from_i32(kind), PropFlags::NONE);
}
fn check_brand(vm: &mut Vm, h: &WebHost, obj: JsValue, kind: i32) -> JsResult<()> {
    if obj.as_obj().and_then(|o| vm.get_own(o, host(h).brand.unwrap())).is_some_and(|(s, _)|
        matches!(s,makepad_js::object::SlotValue::Data(v) if v.as_number()==Some(kind as f64))) { Ok(()) }
    else { Err(vm.type_error("Incompatible IndexedDB receiver")) }
}
fn request(vm: &mut Vm, h: &mut WebHost, open: bool, source: JsValue, tx: JsValue) -> JsValue {
    let id = h.fresh_id(); let proto = if open { "IDBOpenDBRequest" } else { "IDBRequest" };
    let r = idb_js::alloc_target(vm, h, proto, id); brand(vm, h, r, 1);
    slots(vm, r).extend([source, tx, JsValue::UNDEFINED, JsValue::NULL, JsValue::FALSE]); r
}
fn done(vm: &mut Vm, r: JsValue, result: JsValue, err: JsValue) {
    slots(vm, r)[2..5].copy_from_slice(&[result, err, JsValue::TRUE]);
}
fn factory(cx: &mut JsContext, a: &[JsValue], delete: bool) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Expected a database name")); }
    let name = cx.to_string(a[0])?.to_string();
    let version = if delete || arg(a, 1).is_undefined() { None } else {
        let n = cx.to_number(a[1])?.trunc();
        if !(1.0..(u64::MAX as f64)).contains(&n) { return Err(cx.vm.type_error("Invalid database version")); }
        Some(n as u64)
    };
    with_host(cx, |vm, h| {
        let origin = idb_js::caller_origin(vm, h); let e = &h.config.shared_idb;
        let ticket = if delete { e.delete_database(&origin, &name) } else { e.open(&origin, &name, version) } .map_err(|e| error(vm, h, e))?;
        start(h); let r = request(vm, h, true, JsValue::NULL, JsValue::NULL);
        state(h).opens.insert(ticket, Open { request: r, ticket, origin, revision: None, waiting: false }); Ok(r)
    })
}
fn databases(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    with_host(cx, |vm, h| {
        start(h); let id = h.fresh_id(); let origin = idb_js::caller_origin(vm, h);
        state(h).lists.insert(id, cap); state(h).jobs.push_back(IdbIoRequest::List(id, origin));
        Ok(JsValue::from_obj(cap.promise()))
    })
}
pub(crate) fn tx_id(vm: &mut Vm, h: &WebHost, v: JsValue) -> JsResult<u64> { check_brand(vm, h, v, 2)?; h.receiver_id(vm, v, HostClass::EventTargetObj) }
pub(crate) fn tx_schema(h: &WebHost, id: u64) -> Result<&DbMetadata, IdbError> {
    let tx = host(h).txs.get(&id).ok_or(IdbError::InvalidStateError)?;
    Ok(tx.state.as_ref().map(|t| &t.meta_snapshot).unwrap_or(&host(h).dbs[&tx.db].meta))
}
pub(crate) fn in_scope(h: &WebHost, id: u64, name: &str) -> bool {
    host(h).txs.get(&id).is_some_and(|t| t.mode == TxMode::VersionChange || t.scope.iter().any(|s| s == name))
}
pub(crate) fn upgrade_tx(h: &WebHost, db: u64) -> Result<(u64, JsValue), IdbError> {
    host(h).txs.iter().find(|(_, t)| t.db == db && t.mode == TxMode::VersionChange)
        .map(|(id, t)| (*id, t.obj)).ok_or(IdbError::InvalidStateError)
}
pub(crate) fn store_names(h: &WebHost, db: u64) -> Result<Vec<String>, IdbError> {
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
    if !t.active || t.committing || t.abort.is_some() || h.sub.idb.serializing.contains(&id) { Err(IdbError::TransactionInactiveError) }
    else if write && t.mode == TxMode::ReadOnly { Err(IdbError::ReadOnlyError) } else { Ok(()) }
}
pub(crate) fn with_tx<R>( h: &mut WebHost, id: u64, f: impl FnOnce(&mut TransactionState, &dyn KvStore) -> Result<R, IdbError>) -> Result<R, IdbError> {
    let s = state(h); let t = s.txs.get_mut(&id).ok_or(IdbError::TransactionInactiveError)?;
    f(t.state.as_mut().ok_or(IdbError::TransactionInactiveError)?, s.dbs[&t.db].kv.as_ref())
}
fn make_tx(vm: &mut Vm, h: &mut WebHost, db: u64, mode: TxMode, scope: Vec<String>, ticket: Option<u64>, tx: Option<TransactionState>, open: Option<JsValue>) -> (u64, JsValue) {
    let id = h.fresh_id(); let obj = idb_js::alloc_target(vm, h, "IDBTransaction", id);
    vm.temp_roots.push(obj); brand(vm, h, obj, 2);
    let name = vm.new_string(match mode { TxMode::ReadOnly => "readonly", TxMode::ReadWrite => "readwrite", TxMode::VersionChange => "versionchange"});
    readonly(vm, obj, "mode", name); readonly(vm, obj, "db", host(h).dbs[&db].obj);
    slots(vm, obj).extend([JsValue::NULL, JsValue::NULL]);
    let list = idb_js::name_list(vm, h, scope.clone()); slots(vm, obj)[1] = list;
    state(h).txs.insert(id, Tx { obj, db, mode, scope, state: tx, ticket, active: true, committing: false, abort: None, open, queue: Default::default()});
    state(h).runnable = true; (id, obj)
}
fn transaction(cx: &mut JsContext, db: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Expected object store names")); }
    let mode = if arg(a, 1).is_undefined() { TxMode::ReadOnly } else { match &*cx.to_string(a[1])? {
        "readonly" => TxMode::ReadOnly, "readwrite" => TxMode::ReadWrite, _ => return Err(cx.vm.type_error("Invalid transaction mode"))} };
    let mut scope = vec![];
    if cx.vm.is_array(a[0]) {
        let len = prop(cx, a[0], "length")?.as_number().unwrap() as usize;
        for i in 0..len { let v = cx.get_index(a[0], i)?; scope.push(cx.to_string(v)?.to_string()); }
    } else { scope.push(cx.to_string(a[0])?.to_string()); }
    scope.sort(); scope.dedup();
    with_host(cx, |vm, h| {
        check_brand(vm, h, db, 3)?; let id = h.receiver_id(vm, db, HostClass::EventTargetObj)?;
        let d = host(h).dbs.get(&id).filter(|d| !d.closing).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
        if upgrade_tx(h, id).is_ok() { return Err(error(vm, h, IdbError::InvalidStateError)); }
        let ticket = h.config.shared_idb.queue_transaction(d.connection, scope.clone(), mode).map_err(|e| error(vm, h, e))?;
        Ok(make_tx(vm, h, id, mode, scope, Some(ticket), None, None).1)
    })
}
pub(crate) fn enqueue(cx: &mut JsContext, source: JsValue, tx: JsValue, op: Op) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = tx_id(vm, h, tx)?; check_active(h, id, false).map_err(|e| error(vm, h, e))?;
        let r = request(vm, h, false, source, tx); state(h).txs.get_mut(&id).unwrap().queue.push_back((r, op)); Ok(r)
    })
}
fn close(h: &mut WebHost, id: u64) {
    if let Some(d) = host(h).dbs.get(&id).filter(|d| !d.closing) { h.config.shared_idb.close_connection(d.connection); }
    if !host(h).txs.values().any(|t| t.db == id) {
        state(h).dbs.remove(&id);
    } else if let Some(d) = state(h).dbs.get_mut(&id) { d.closing = true; }
}
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    state(h).brand = Some(vm.atoms.new_private("IndexedDB interface".into()));
    let f = h.protos["IDBFactory"]; method(vm, f, "open", 1, |c, _, a| factory(c, a, false)); method(vm, f, "deleteDatabase", 1, |c, _, a| factory(c, a, true));
    method(vm, f, "databases", 0, databases);
    let db = h.protos["IDBDatabase"]; accessor(vm, db, "version", Some(|c, d, _| with_host(c, |vm, h| { check_brand(vm, h, d, 3)?; Ok(internal(vm, d, 2)) })), None); method(vm, db, "transaction", 1, transaction);
    method(vm, db, "close", 0, |c, d, _| with_host(c, |vm, h| { check_brand(vm, h, d, 3)?; let id = h.receiver_id(vm, d, HostClass::EventTargetObj)?; close(h, id); Ok(JsValue::UNDEFINED) }));
    let tx = h.protos["IDBTransaction"];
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
        if !host(h).txs.get(&id).is_some_and(|t| !t.committing && t.abort.is_none()) { return Err(error(vm, h, IdbError::InvalidStateError)); }
        state(h).runnable = true; state(h).txs.get_mut(&id).unwrap().abort = Some(JsValue::NULL); Ok(JsValue::UNDEFINED)
    }));
    method(vm, tx, "commit", 0, |c, t, _| with_host(c, |vm, h| {
        let id = tx_id(vm, h, t)?; check_active(h, id, false).map_err(|_| error(vm, h, IdbError::InvalidStateError))?;
        state(h).txs.get_mut(&id).unwrap().committing = true; Ok(JsValue::UNDEFINED)
    }));
    let r = h.protos["IDBRequest"];
    macro_rules! read { ($name:literal,$i:literal) => { accessor(vm, r, $name, Some(|c, t, _| with_host(c, |vm, h| {
        check_brand(vm, h, t, 1)?;
        if $i >= 2 && internal(vm, t, 4) != JsValue::TRUE { return Err(error(vm, h, IdbError::InvalidStateError)); }
        Ok(internal(vm, t, $i))
    })), None) }}
    read!("source", 0); read!("transaction", 1); read!("result", 2); read!("error", 3);
    accessor(vm, r, "readyState", Some(|c, t, _| with_host(c, |vm, h| { check_brand(vm, h, t, 1)?; Ok(vm.new_string(if internal(vm, t, 4) == JsValue::TRUE { "done" } else { "pending" })) })), None);
    let add = crate::js_host::own(vm, h.protos["EventTarget"], "addEventListener");
    let listener = vm.new_native_fn("", 1, descend, false);
    state(h).path_listener = Some((add, JsValue::from_obj(listener)));
    let event = vm.alloc_object(Some(h.protos["Event"]), ObjectKind::Ordinary);
    h.protos.insert("IDB event path", event);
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
        if let Some((old, new)) = versions { readonly(vm, v, "oldVersion", number(old)); readonly(vm, v, "newVersion", new.map_or(JsValue::NULL, number)); }
        Ok(v)
    })?;
    dispatch(cx, target, event)
}
fn request_event(cx: &mut JsContext, id: u64, target: JsValue, kind: &str, versions: Option<(u64, Option<u64>)>) -> JsResult<()> {
    let errors = with_host(cx, |_, h| { state(h).dispatching_tx = Some(id); Ok(h.js_errors) })?;
    if versions.is_some() { fire(cx, target, kind, versions)?; } else {
        let path = with_host(cx, |_, h| { let t = &host(h).txs[&id]; Ok([target, t.obj, host(h).dbs[&t.db].obj]) })?;
        fire_path(cx, kind, &path)?;
    }
    with_host(cx, |vm, h| {
        if h.js_errors != errors {
            let e = exception_value(vm, h, IdbError::AbortError); state(h).txs.get_mut(&id).unwrap().abort = Some(e);
        }
        Ok(())
    })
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
    with_host(cx, |vm, h| {
        vm.set_object_proto(ev.as_obj().unwrap(), Some(h.protos["Event"]));
        slots(vm, ev).clear();
        let event = h.live_events.get_mut(&eid).unwrap(); event.target = target;
        Ok(!event.event.default_prevented())
    })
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
fn finish(cx: &mut JsContext, id: u64, err: Option<JsValue>) -> JsResult<()> {
    let (t, db) = with_host(cx, |_, h| {
        let t = state(h).txs.remove(&id).unwrap(); let db = host(h).dbs[&t.db].obj;
        if let Some(ticket) = t.ticket { h.config.shared_idb.cancel_transaction(ticket); }
        Ok((t, db))
    })?;
    cx.root(t.obj); cx.root(db);
    if let Some(r) = t.open { cx.root(r); }
    if let Some(e) = err { cx.root(e); }
    for (r, _) in &t.queue { cx.root(*r); }
    if t.open.is_some() {
        if err.is_some() { slots(cx.vm, db)[2] = internal(cx.vm, db, 1); }
        else { let names = with_host(cx, |vm, h| Ok(idb_js::name_list(vm, h, host(h).dbs[&t.db].meta.stores.keys().cloned().collect())))?;
            slots(cx.vm, db)[0] = names; slots(cx.vm, t.obj)[1] = names; }
    }
    drop(t.state);
    slots(cx.vm, t.obj)[0] = err.unwrap_or(JsValue::NULL);
    for (r, _) in t.queue {
        let e = with_host(cx, |vm, h| Ok(exception_value(vm, h, IdbError::AbortError)))?;
        done(cx.vm, r, JsValue::UNDEFINED, e); fire_path(cx, "error", &[r, t.obj, db])?;
    }
    fire_path(cx, if err.is_some() { "abort" } else { "complete" }, &[t.obj, db])?;
    if let Some(r) = t.open {
        slots(cx.vm, r)[1] = JsValue::NULL;
        let e = if err.is_some() { with_host(cx, |vm, h| Ok(exception_value(vm, h, IdbError::AbortError)))? } else { JsValue::NULL };
        done(cx.vm, r, if e.is_null() { db } else { JsValue::UNDEFINED }, e);
        if err.is_some() { with_host(cx, |_, h| { close(h, t.db); Ok(()) })?; }
        fire(cx, r, if e.is_null() { "success" } else { "error" }, None)?;
    }
    with_host(cx, |_, h| { if host(h).dbs.get(&t.db).is_some_and(|d| d.closing) { close(h, t.db); } Ok(()) })
}
fn handle_reply(cx: &mut JsContext, reply: IdbIoReply) -> JsResult<()> {
    match reply {
        IdbIoReply::List(id, list) => {
            let cap = with_host(cx, |_, h| Ok(state(h).lists.remove(&id).unwrap()))?;
            cap.root(cx);
            let result = with_host(cx, |vm, h| {
                let mut values = vec![];
                for (name, version) in list.map_err(|e| error(vm, h, e))? {
                    let o = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Ordinary);
                    let v = JsValue::from_obj(o); vm.temp_roots.push(v);
                    let name = vm.new_string(&name); field(vm, o, "name", name); field(vm, o, "version", number(version)); values.push(v);
                }
                Ok(JsValue::from_obj(vm.new_array(values)))
            });
            cap.settle(cx, result)?;
        }
        IdbIoReply::Commit(id, r) => {
            let err = r.err().map(|e| with_host(cx, |vm, h| Ok(exception_value(vm, h, e)))).transpose()?;
            finish(cx, id, err)?;
        }
        IdbIoReply::Open(id, res) => {
            let request = with_host(cx, |_, h| {
                let o = state(h).opens.get_mut(&id).unwrap(); o.waiting = false; Ok(o.request)
            })?; cx.root(request);
            let mut retain = false;
            match res {
                Err(e) => { let err = with_host(cx, |vm, h| Ok(exception_value(vm, h, e)))?;
                    done(cx.vm, request, JsValue::UNDEFINED, err); fire(cx, request, "error", None)?; }
                Ok((OpenResult::Pending, _)) => retain = true,
                Ok((OpenResult::Blocked { old_version, new_version }, _)) => { retain = true; fire(cx, request, "blocked", Some((old_version, new_version)))?; }
                Ok((OpenResult::Deleted { old_version }, _)) => { done(cx.vm, request, JsValue::UNDEFINED, JsValue::NULL); fire(cx, request, "success", Some((old_version, None)))?; }
                Ok((opened, kv)) => {
                    let (connection, metadata, upgrade) = match opened {
                        OpenResult::Opened { connection, metadata } => (connection, metadata, None),
                        OpenResult::Upgrade { connection, old_version, tx } =>(connection, tx.meta_snapshot.clone(), Some((old_version, tx))),
                        _ => unreachable!()
                    };
                    let version = metadata.version; let original = upgrade.as_ref().map_or(version, |(old, _)| *old);
                    let (db_id, db) = with_host(cx, |vm, h| {
                        let id = h.fresh_id(); let db = idb_js::alloc_target(vm, h, "IDBDatabase", id);
                        vm.temp_roots.push(db); brand(vm, h, db, 3);
                        let names = idb_js::name_list(vm, h, metadata.stores.keys().cloned().collect()); slots(vm, db).extend([names, number(original)]);
                        state(h).dbs.insert(id, Db { obj: db, connection, meta: metadata, kv, closing: false });
                        let name = vm.new_string(&host(h).dbs[&id].meta.name); readonly(vm, db, "name", name); slots(vm, db).push(number(version)); Ok((id, db))
                    })?;
                    done(cx.vm, request, db, JsValue::NULL);
                    if let Some((old, tx)) = upgrade {
                        let (id, t) = with_host(cx, |vm, h| Ok(make_tx(vm, h, db_id, TxMode::VersionChange, tx.scope.clone(), None, Some(tx), Some(request))))?;
                        slots(cx.vm, request)[1] = t; request_event(cx, id, request, "upgradeneeded", Some((old, Some(version))))?;
                    } else { fire(cx, request, "success", None)?; }
                }
            }
            if !retain { with_host(cx, |_, h| { state(h).opens.remove(&id); Ok(()) })?; }
        }
    }
    Ok(())
}
fn schedule(h: &mut WebHost) -> Option<IdbIoReply> {
    let s = state(h);
    let rev = s.revision.load(Ordering::Acquire);
    s.seen = rev;
    s.runnable = false;
    for o in s.opens.values_mut().filter(|o| !o.waiting && o.revision != Some(rev)) {
        let (ticket, origin) = (o.ticket, o.origin.clone());
        o.waiting = true; o.revision = Some(rev);
        s.jobs.push_back(IdbIoRequest::Open(ticket, origin));
    }
    let worker = s.worker.as_ref()?;
    let reply = worker.receive();
    if reply.is_some() { s.busy = false; s.runnable = true; }
    if !s.busy {
        if let Some(job) = s.jobs.pop_front() {
            match worker.try_send(job) {
                Ok(()) => s.busy = true,
                Err(mpsc::TrySendError::Full(job)) => { s.jobs.push_front(job); s.runnable = true; }
                Err(mpsc::TrySendError::Disconnected(_)) => unreachable!("IDB worker ended unexpectedly"),
            }
        }
    }
    reply
}
fn step(cx: &mut JsContext) -> JsResult<()> {
    let reply = with_host(cx, |_, h| Ok(schedule(h)))?;
    if let Some(reply) = reply { return handle_reply(cx, reply); }
    let event = with_host(cx, |_, h| Ok(host(h).dbs.values().find_map(|d|
        h.config.shared_idb.take_versionchange(d.connection).map(|v| (d.connection, d.obj, v)))))?;
    if let Some((connection, db, v)) = event {
        let r = fire(cx, db, "versionchange", Some(v));
        with_host(cx, |_, h| { h.config.shared_idb.ack_versionchange(connection); state(h).runnable = true; Ok(()) })?;
        return r.map(|_| ());
    }
    let ids = with_host(cx, |_, h| Ok(host(h).txs.keys().copied().collect::<Vec<_>>()))?;
    for id in ids {
        let abort = with_host(cx, |_, h| Ok(host(h).txs[&id].abort))?;
        if abort.is_some() { return finish(cx, id, abort); }
        let ready = with_host(cx, |vm, h| {
            if let Some(ticket) = host(h).txs[&id].ticket {
                let tx = match h.config.shared_idb.poll_transaction(ticket) {
                    Ok(Some(tx)) => tx,
                    Ok(None) => return Ok(false),
                    Err(e) => {
                        let e = exception_value(vm, h, e); state(h).txs.get_mut(&id).unwrap().abort = Some(e);
                        state(h).runnable = true; return Ok(false);
                    }
                };
                let t = state(h).txs.get_mut(&id).unwrap(); t.ticket = None; t.state = Some(tx);
            }
            Ok(host(h).txs[&id].state.is_some())
        })?;
        if !ready { continue; }
        let task = with_host(cx, |_, h| { state(h).runnable = true; Ok(state(h).txs.get_mut(&id).unwrap().queue.pop_front()) })?;
        if let Some((req, op)) = task {
            cx.root(req);
            let result = with_host(cx, |vm, h| {
                state(h).dispatching_tx = Some(id); state(h).txs.get_mut(&id).unwrap().active = true;
                op.execute(vm, h, id, req)
            });
            match result {
                Ok(v) => { done(cx.vm, req, v, JsValue::NULL); request_event(cx, id, req, "success", None)?; }
                Err(JsException::Thrown(e)) => {
                    done(cx.vm, req, JsValue::UNDEFINED, e);
                    let (tx, db, errors) = with_host(cx, |_, h| { let t = &host(h).txs[&id]; Ok((t.obj, host(h).dbs[&t.db].obj, h.js_errors)) })?;
                    if fire_path(cx, "error", &[req, tx, db])? || with_host(cx, |_, h| Ok(h.js_errors != errors))? {
                        with_host(cx, |_, h| { state(h).txs.get_mut(&id).unwrap().abort = Some(e); Ok(()) })?;
                    }
                }
                Err(e) => return Err(e)
            }
        } else {
            with_host(cx, |_, h| {
                let t = state(h).txs.get_mut(&id).unwrap(); t.committing = true; let tx = t.state.take().unwrap(); let db = t.db;
                let d = state(h).dbs.get_mut(&db).unwrap(); let kv = d.kv.clone();
                if tx.mode == TxMode::VersionChange { d.meta = tx.meta_snapshot.clone(); }
                state(h).jobs.push_back(IdbIoRequest::Commit(id, tx, kv)); Ok(())
            })?;
        }
        break;
    }
    Ok(())
}
impl PageSession {
    pub(crate) fn step_idb(&mut self, events: &mut Events) {
        if !host(&self.host).has_pending_work() { return; }
        for tx in state(&mut self.host).txs.values_mut() { tx.active = false; }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let r = js.with_context(Some(&mut self.host), |cx| { let m = cx.root_mark(); let r = step(cx); cx.root_reset(m); r });
        let dispatch = state(&mut self.host).dispatching_tx.take();
        self.record_ops();
        if let Err(e) = r {
            if let Some(tx) = dispatch.and_then(|id| state(&mut self.host).txs.get_mut(&id)) {
                tx.abort = Some(JsValue::NULL);
                state(&mut self.host).runnable = true;
            }
            self.report_error(e);
        }
        self.microtasks(events);
        for t in state(&mut self.host).txs.values_mut() { t.active = false; }
        self.after_turn(events);
    }
}

pub(crate) struct LiveCursor {
    cursor: Cursor, store: String, indexed: bool, keys_only: bool, direction: CursorDirection, pending: bool,
}
pub(crate) enum CursorOp {
    Open { store: String, index: Option<String>, range: Option<IdbKeyRange>, direction: CursorDirection, keys_only: bool},
    Move(u64, Motion), Write(u64, Option<IdbValue>),
}
pub(crate) enum Motion { Advance(u32), Continue(Option<IdbKey>), Primary(IdbKey, IdbKey)}
impl CursorOp {
    pub(crate) fn execute(self, vm: &mut Vm, h: &mut WebHost, tx: u64, req: JsValue) -> JsResult<JsValue> {
        let (obj, id) = match self {
            Self::Open { store, index, range, direction, keys_only } => {
                let cursor = with_tx(h, tx, |t, kv| Cursor::open(kv, t, &store, index.as_deref(), range, direction)).map_err(|e| error(vm, h, e))?;
                if cursor.current.is_none() { return Ok(JsValue::NULL); }
                let id = h.fresh_id(); let proto = if keys_only { "IDBCursor" } else { "IDBCursorWithValue" };
                let dir = vm.new_string(match direction { CursorDirection::Next => "next", CursorDirection::Prev => "prev",
                    CursorDirection::NextUnique => "nextunique", CursorDirection::PrevUnique => "prevunique"});
                let slots = vec![ req, internal(vm, req, 0), internal(vm, req, 1), JsValue::UNDEFINED, JsValue::UNDEFINED, JsValue::UNDEFINED, dir];
                let obj = idb_js::alloc_cursor(vm, h, proto, id, slots);
                state(h).cursors.insert(id, LiveCursor { cursor, store, indexed: index.is_some(), keys_only, direction, pending: false });
                (obj, id)
            }
            Self::Move(id, how) => {
                let mut live = state(h).cursors.remove(&id).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
                let r = with_tx(h, tx, |t, kv| match how {
                    Motion::Continue(k) => live.cursor.continue_to(kv, t, k.as_ref()),
                    Motion::Advance(n) => live.cursor.advance(kv, t, n),
                    Motion::Primary(k, p) => live.cursor.continue_primary_key(kv, t, &k, &p),
                });
                live.pending = false; state(h).cursors.insert(id, live); r.map_err(|e| error(vm, h, e))?;
                (internal(vm, req, 2), id)
            }
            Self::Write(id, mut value) => {
                let live = state(h).cursors.remove(&id).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
                let r = with_tx(h, tx, |t, kv| match value.as_mut() { Some(v) => live.cursor.update(kv, t, v).map(Some),
                    None => live.cursor.delete(kv, t).map(|_| None)});
                state(h).cursors.insert(id, live);
                return match r.map_err(|e| error(vm, h, e))? { Some(k) => idb_js::key_to_js(vm, h, &k), None => Ok(JsValue::UNDEFINED)};
            }
        };
        vm.temp_roots.push(obj);
        let live = &host(h).cursors[&id];
        let Some(row) = live.cursor.current.clone() else { return Ok(JsValue::NULL) };
        let store = live.store.clone(); let keys = live.keys_only;
        let key = idb_js::key_to_js(vm, h, &row.key)?; slots(vm, obj)[3] = key;
        let pk = idb_js::key_to_js(vm, h, &row.primary_key)?; slots(vm, obj)[4] = pk;
        if !keys {
            let value = with_tx(h, tx, |t, kv| t.get(kv, &store, &IdbKeyRange::only(row.primary_key))).map_err(|e| error(vm, h, e))?;
            if let Some(value) = value { let value = idb_js::value_to_js(vm, h, &value)?; slots(vm, obj)[5] = value; }
        }
        Ok(obj)
    }
}
fn move_cursor(cx: &mut JsContext, obj: JsValue, how: Motion) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = idb_js::cursor_id(vm, h, obj)?; let req = internal(vm, obj, 0); let tx = tx_id(vm, h, internal(vm, obj, 2))?;
        check_active(h, tx, false).map_err(|e| error(vm, h, e))?;
        let live = &host(h).cursors[&id];
        let row = live.cursor.current.as_ref().filter(|_| !live.pending).ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
        let reverse = matches!(live.direction, CursorDirection::Prev | CursorDirection::PrevUnique);
        let ord = match &how {
            Motion::Primary(k, p) => {
                if !live.indexed || matches!(live.direction, CursorDirection::NextUnique | CursorDirection::PrevUnique) {
                    return Err(error(vm, h, IdbError::InvalidAccessError));
                }
                Some((k, p).cmp(&(&row.key, &row.primary_key)))
            }
            Motion::Continue(Some(k)) => Some(k.cmp(&row.key)), _ => None,
        };
        if ord.is_some_and(|o| if reverse { !o.is_lt() } else { !o.is_gt() }) { return Err(error(vm, h, IdbError::DataError)); }
        state(h).cursors.get_mut(&id).unwrap().pending = true; slots(vm, req)[4] = JsValue::FALSE;
        state(h).txs.get_mut(&tx).unwrap().queue.push_back((req, Op::Cursor(CursorOp::Move(id, how)))); Ok(JsValue::UNDEFINED)
    })
}
fn write_cursor(cx: &mut JsContext, obj: JsValue, value: Option<JsValue>) -> JsResult<JsValue> {
    let (id, tx) = with_host(cx, |vm, h| {
        let id = idb_js::cursor_id(vm, h, obj)?; let tx = internal(vm, obj, 2);
        check_active(h, tx_id(vm, h, tx)?, true).map_err(|e| error(vm, h, e))?;
        let live = &host(h).cursors[&id];
        if live.pending || live.keys_only || live.cursor.current.is_none() { return Err(error(vm, h, IdbError::InvalidStateError)); }
        Ok((id, tx))
    })?;
    let tx_num = with_host(cx, |vm, h| tx_id(vm, h, tx))?;
    let value = value.map(|v| idb_js::clone_for_tx(cx, v, tx_num)).transpose()?;
    if let Some(record) = &value { with_host(cx, |vm, h| {
        let live = &host(h).cursors[&id];
        let meta = tx_schema(h, tx_num).map_err(|e| error(vm, h, e))? .stores.get(&live.store)
            .ok_or_else(|| error(vm, h, IdbError::InvalidStateError))?;
        if let Some(path) = &meta.key_path {
            let k = record.extract_key(path).map_err(|e| error(vm, h, e))?;
            if k.as_ref() != live.cursor.current.as_ref().map(|r| &r.primary_key) { return Err(error(vm, h, IdbError::DataError)); }
        }
        Ok(())
    })?; }
    enqueue(cx, obj, tx, Op::Cursor(CursorOp::Write(id, value)))
}
fn install_cursor(vm: &mut Vm, h: &WebHost) {
    let p = h.protos["IDBCursor"];
    macro_rules! read { ($p:expr,$name:literal,$i:literal) => { accessor(vm, $p, $name, Some(|c, t, _| with_host(c, |vm, h| {
        idb_js::cursor_id(vm, h, t)?; Ok(internal(vm, t, $i))
    })), None) }}
    read!(p, "request", 0); read!(p, "source", 1); read!(p, "key", 3); read!(p, "primaryKey", 4); read!(p, "direction", 6);
    read!(h.protos["IDBCursorWithValue"], "value", 5);
    method(vm, p, "advance", 1, |c, t, a| { let n = c.to_number(arg(a, 0))?.trunc();
        if !(1.0..=u32::MAX as f64).contains(&n) { return Err(c.vm.type_error("Invalid cursor advance")); }
        move_cursor(c, t, Motion::Advance(n as u32)) });
    method(vm, p, "continue", 0, |c, t, a| { let v = arg(a, 0);
        let k = if v.is_undefined() { None } else { Some(idb_js::key_from_js(c, v)?) }; move_cursor(c, t, Motion::Continue(k)) });
    method(vm, p, "continuePrimaryKey", 2, |c, t, a| {
        let k = idb_js::key_from_js(c, arg(a, 0))?; let pk = idb_js::key_from_js(c, arg(a, 1))?; move_cursor(c, t, Motion::Primary(k, pk)) });
    method(vm, p, "delete", 0, |c, t, _| write_cursor(c, t, None)); method(vm, p, "update", 1, |c, t, a| {
        if a.is_empty() { return Err(c.vm.type_error("Missing cursor value")); } write_cursor(c, t, Some(a[0])) });
}
