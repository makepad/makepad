#![forbid(unsafe_code)]
//! The Web Locks API (`navigator.locks`): a `LockRegistry` shared by every tab and worker of a
//! profile, partitioned by origin, and the per-realm `LockManager` binding.
//!
//! Each realm registers as one client of the registry. A grant is never run inline: the registry
//! queues a `Granted` event for the client and calls its wake, and the client's next turn
//! (`PageSession::step_locks`) calls the request's callback. The lock is held until the promise
//! the callback returns settles; then the registry grants the waiting requests in FIFO order
//! (consecutive `shared` requests together). A realm that navigates or drops unregisters, which
//! releases every lock it held and drops what it was waiting for, so no other client deadlocks.
//!
//! Cost: a request, a release and a grant are one registry lock and a walk of that origin's
//! queue; a turn with nothing granted costs one locked look.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::session::{Events, PageSession};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId};
use makepad_web_net::Origin;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockMode { Exclusive, Shared }

impl LockMode {
    pub(crate) fn as_str(self) -> &'static str { match self { Self::Exclusive => "exclusive", Self::Shared => "shared" } }
}

/// What the registry tells a client about one of its requests.
pub(crate) enum LockEvent { Granted(u64), Stolen(u64) }

struct Entry { req: u64, client: u64, name: String, mode: LockMode }

#[derive(Default)]
struct OriginQueue { held: Vec<Entry>, pending: Vec<Entry> }

#[derive(Default)]
struct Client { wake: Option<WakeFn>, events: Vec<LockEvent> }

#[derive(Default)]
struct Registry {
    next_client: u64,
    next_req: u64,
    clients: HashMap<u64, Client>,
    origins: HashMap<String, OriginQueue>,
}

/// One lock or request as `navigator.locks.query()` reports it.
pub(crate) struct LockInfo { pub name: String, pub mode: LockMode, pub client: u64 }

/// The locks of a profile, by origin; shared by its tabs and workers (`Arc`).
#[derive(Default)]
pub struct LockRegistry { inner: Mutex<Registry> }

fn compatible(held: &[Entry], name: &str, mode: LockMode) -> bool {
    match mode {
        LockMode::Exclusive => !held.iter().any(|e| e.name == name),
        LockMode::Shared => !held.iter().any(|e| e.name == name && e.mode == LockMode::Exclusive),
    }
}

impl Registry {
    fn notify(&mut self, client: u64, event: LockEvent, wakes: &mut Vec<WakeFn>) {
        let Some(c) = self.clients.get_mut(&client) else { return };
        c.events.push(event);
        if let Some(w) = &c.wake { wakes.push(w.clone()); }
    }

    /// Grants every pending request of `origin` that can be granted now, in queue order: a
    /// request waits while an earlier one for the same name waits.
    fn process(&mut self, origin: &str, wakes: &mut Vec<WakeFn>) {
        let Some(mut q) = self.origins.remove(origin) else { return };
        let mut blocked = HashSet::new();
        let mut i = 0;
        while i < q.pending.len() {
            let e = &q.pending[i];
            if !blocked.contains(&e.name) && compatible(&q.held, &e.name, e.mode) {
                let e = q.pending.remove(i);
                self.notify(e.client, LockEvent::Granted(e.req), wakes);
                q.held.push(e);
            } else {
                blocked.insert(e.name.clone());
                i += 1;
            }
        }
        if !q.held.is_empty() || !q.pending.is_empty() { self.origins.insert(origin.to_string(), q); }
    }
}

impl LockRegistry {
    fn lock(&self) -> MutexGuard<'_, Registry> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Runs `f` on the registry, then the wakes of the clients it gave events to (unlocked).
    fn edit<R>(&self, f: impl FnOnce(&mut Registry, &mut Vec<WakeFn>) -> R) -> R {
        let mut wakes = Vec::new();
        let r = f(&mut self.lock(), &mut wakes);
        for w in wakes { w(); }
        r
    }

    /// A new client (a document or worker realm); `wake` is called when it has events.
    pub(crate) fn register(&self, wake: Option<WakeFn>) -> u64 {
        let mut r = self.lock();
        r.next_client += 1;
        let id = r.next_client;
        r.clients.insert(id, Client { wake, events: Vec::new() });
        id
    }

    /// The client is gone: its locks are released and its requests dropped, waking the waiters.
    pub(crate) fn unregister(&self, client: u64) {
        self.edit(|r, wakes| {
            r.clients.remove(&client);
            let mut touched = Vec::new();
            for (origin, q) in &mut r.origins {
                let before = q.held.len() + q.pending.len();
                q.held.retain(|e| e.client != client);
                q.pending.retain(|e| e.client != client);
                if q.held.len() + q.pending.len() != before { touched.push(origin.clone()); }
            }
            for origin in touched { r.process(&origin, wakes); }
        })
    }

    /// Queues a request. `None` when `if_available` and it cannot be granted at once; otherwise
    /// its id, and a `Granted` event comes (possibly already queued) when it is granted.
    pub(crate) fn request(&self, client: u64, origin: &str, name: &str, mode: LockMode, if_available: bool, steal: bool) -> Option<u64> {
        self.edit(|r, wakes| {
            r.next_req += 1;
            let req = r.next_req;
            let mut q = r.origins.remove(origin).unwrap_or_default();
            let entry = Entry { req, client, name: name.to_string(), mode };
            let granted = if steal {
                let (stolen, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut q.held).into_iter().partition(|e| e.name == name);
                q.held = kept;
                for e in stolen { r.notify(e.client, LockEvent::Stolen(e.req), wakes); }
                true
            } else {
                !q.pending.iter().any(|e| e.name == name) && compatible(&q.held, name, mode)
            };
            let out = if granted {
                q.held.push(entry);
                r.notify(client, LockEvent::Granted(req), wakes);
                Some(req)
            } else if if_available {
                None
            } else {
                q.pending.push(entry);
                Some(req)
            };
            if !q.held.is_empty() || !q.pending.is_empty() { r.origins.insert(origin.to_string(), q); }
            out
        })
    }

    /// Releases a held lock and grants what waited for it.
    pub(crate) fn release(&self, origin: &str, req: u64) {
        self.edit(|r, wakes| {
            if let Some(q) = r.origins.get_mut(origin) { q.held.retain(|e| e.req != req); }
            r.process(origin, wakes);
        })
    }

    /// Drops a request that has not been granted; false when it already was (or is gone).
    pub(crate) fn abort(&self, origin: &str, req: u64) -> bool {
        self.edit(|r, wakes| {
            let Some(q) = r.origins.get_mut(origin) else { return false };
            let before = q.pending.len();
            q.pending.retain(|e| e.req != req);
            let removed = q.pending.len() != before;
            if removed { r.process(origin, wakes); }
            removed
        })
    }

    pub(crate) fn take_events(&self, client: u64) -> Vec<LockEvent> {
        self.lock().clients.get_mut(&client).map(|c| std::mem::take(&mut c.events)).unwrap_or_default()
    }

    pub(crate) fn has_events(&self, client: u64) -> bool {
        self.lock().clients.get(&client).is_some_and(|c| !c.events.is_empty())
    }

    /// The held locks and the pending requests of `origin`, in grant and queue order.
    pub(crate) fn query(&self, origin: &str) -> (Vec<LockInfo>, Vec<LockInfo>) {
        let r = self.lock();
        let info = |l: &[Entry]| l.iter().map(|e| LockInfo { name: e.name.clone(), mode: e.mode, client: e.client }).collect();
        r.origins.get(origin).map(|q| (info(&q.held), info(&q.pending))).unwrap_or_default()
    }
}

// ----- shared JS helpers of the long-tail platform lanes -----

/// Whether the realm is a secure context: a potentially trustworthy origin or URL, a file page,
/// or an opaque origin (whose storage APIs exist but throw `SecurityError`).
pub(crate) fn secure_context(h: &WebHost) -> bool {
    if h.page.is_file || makepad_web_net::is_potentially_trustworthy(&h.page.url) { return true; }
    match &h.page.origin {
        Origin::Opaque(_) => true,
        o => makepad_web_net::Url::parse(&o.to_string()).is_ok_and(|u| makepad_web_net::is_potentially_trustworthy(&u)),
    }
}

/// Whether the document of the current realm has an opaque origin.
pub(crate) fn is_opaque(vm: &Vm, h: &WebHost) -> bool { matches!(crate::frames_nav::realm_origin(vm, h), Origin::Opaque(_)) }

/// `target` with `args` bound in front of the call's own (`Function.prototype.bind`).
pub(crate) fn bound(vm: &mut Vm, target: ObjId, args: Vec<JsValue>) -> JsValue {
    let proto = vm.realm.function_proto;
    JsValue::from_obj(vm.alloc_bound_fn(Some(proto), target, JsValue::UNDEFINED, args))
}

/// `Promise.resolve(value).then(ok, err)` with the realm's own intrinsics.
pub(crate) fn when_settled(cx: &mut JsContext, value: JsValue, ok: JsValue, err: JsValue) -> JsResult<()> {
    cx.with_temp_roots(|cx| {
        cx.root(ok);
        cx.root(err);
        let promise = Capability::from_result(cx, Ok(value))?;
        let then = own(cx.vm, cx.vm.realm.promise_proto, "then");
        cx.call(then, promise, &[ok, err]).map(|_| ())
    })
}

pub(crate) fn dom_error(cx: &mut JsContext, name: &str, message: &str) -> JsException {
    match with_host(cx, |vm, h| Ok(h.dom_exception(vm, name, message))) { Ok(e) | Err(e) => e }
}

/// A native function made once per realm and kept alive by the lane (`bound` targets).
pub(crate) fn native(vm: &mut Vm, name: &str, len: u16, f: makepad_js::NativeCallback) -> ObjId {
    vm.new_native_fn(name, len, f, false)
}

// ----- the per-realm binding -----

struct LockReq {
    origin: String,
    name: String,
    mode: LockMode,
    callback: ObjId,
    cap: Capability,
    signal: JsValue,
    lock: Option<ObjId>,
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct LocksState {
    registry: Option<Arc<LockRegistry>>,
    client: u64,
    class: Option<HostClassId>,
    /// `settled(req, ok, value)` and `aborted(req)`, the targets of the bound continuations.
    settled_fn: Option<ObjId>,
    aborted_fn: Option<ObjId>,
    reqs: HashMap<u64, LockReq>,
    /// `ifAvailable` requests that could not be granted: their callbacks run with `null`.
    unavailable: Vec<(ObjId, Capability)>,
}

impl LocksState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool { self.class == Some(c) }
    pub(crate) fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, _: HostClassId, _: u64) {}

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for o in [self.settled_fn, self.aborted_fn].into_iter().flatten() { tr.mark_obj(o); }
        for r in self.reqs.values() {
            tr.mark_obj(r.callback);
            r.cap.trace(tr);
            if let Some(o) = r.signal.as_obj() { tr.mark_obj(o); }
            if let Some(o) = r.lock { tr.mark_obj(o); }
        }
        for (cb, cap) in &self.unavailable { tr.mark_obj(*cb); cap.trace(tr); }
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        !self.unavailable.is_empty() || self.registry.as_ref().is_some_and(|r| r.has_events(self.client))
    }

    /// Releases every lock of this realm and drops its requests; idempotent.
    pub(crate) fn shutdown(&mut self) {
        if let Some(r) = self.registry.take() { r.unregister(self.client); }
        self.reqs.clear();
        self.unavailable.clear();
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost, registry: Arc<LockRegistry>) {
    if !secure_context(h) { return; }
    let st = &mut h.sub.locks;
    st.client = registry.register(h.config.wake.clone());
    st.registry = Some(registry);
    st.class = Some(vm.register_host_class("Lock"));
    st.settled_fn = Some(native(vm, "", 3, lock_settled));
    st.aborted_fn = Some(native(vm, "", 1, lock_aborted));
    let lock = define_interface(vm, h, "Lock", "", illegal);
    accessor(vm, lock, "name", Some(|cx, t, _| lock_field(cx, t, 0)), None);
    accessor(vm, lock, "mode", Some(|cx, t, _| lock_field(cx, t, 1)), None);
    let mgr = define_interface(vm, h, "LockManager", "", illegal);
    method(vm, mgr, "request", 2, request);
    method(vm, mgr, "query", 0, query);
    let obj = vm.alloc_ordinary(Some(mgr));
    crate::navigator_js::navigator_getter(vm, h, "locks", JsValue::from_obj(obj));
}

fn lock_field(cx: &mut JsContext, t: JsValue, slot: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let class = h.sub.locks.class.unwrap_or(crate::js_host::NO_CLASS);
    dyn_id(vm, t, class).ok_or_else(|| vm.type_error("Illegal invocation"))?;
    Ok(internal(vm, t, slot))
}

pub(crate) fn bool_opt(cx: &mut JsContext, opts: JsValue, key: &str) -> JsResult<bool> {
    if !opts.is_object() { return Ok(false); }
    let v = prop(cx, opts, key)?;
    Ok(cx.vm.truthy(v))
}

/// `navigator.locks.request(name, [options], callback)`.
fn request(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| request_inner(cx, a, cap))
}

fn request_inner(cx: &mut JsContext, a: &[JsValue], cap: Capability) -> JsResult<()> {
    let (opts, callback) = if a.len() >= 3 { (arg(a, 1), arg(a, 2)) } else { (JsValue::UNDEFINED, arg(a, 1)) };
    let name = cx.to_string(arg(a, 0))?.to_string();
    if !cx.vm.is_callable(callback) { return Err(cx.vm.type_error("LockManager.request: the callback is not a function")); }
    let mut mode = LockMode::Exclusive;
    let mut signal = JsValue::UNDEFINED;
    if opts.is_object() {
        let m = prop(cx, opts, "mode")?;
        if !m.is_undefined() {
            mode = match &*cx.to_string(m)?.to_string() {
                "exclusive" => LockMode::Exclusive, "shared" => LockMode::Shared,
                other => return Err(cx.vm.type_error(&format!("'{other}' is not a valid lock mode"))),
            };
        }
        signal = prop(cx, opts, "signal")?;
    }
    let (if_available, steal) = (bool_opt(cx, opts, "ifAvailable")?, bool_opt(cx, opts, "steal")?);
    if !signal.is_undefined() && !with_host(cx, |vm, h| Ok(h.try_id(vm, signal, HostClass::AbortSignal).is_some()))? {
        return Err(cx.vm.type_error("LockManager.request: 'signal' is not an AbortSignal"));
    }
    if with_host(cx, |vm, h| Ok(is_opaque(vm, h)))? {
        return Err(dom_error(cx, "SecurityError", "Web Locks are not available in an opaque origin"));
    }
    let bad = if name.starts_with('-') { Some("Lock names starting with '-' are reserved") }
        else if steal && if_available { Some("'steal' and 'ifAvailable' cannot be used together") }
        else if steal && mode != LockMode::Exclusive { Some("'steal' is only supported for exclusive locks") }
        else if !signal.is_undefined() && (steal || if_available) { Some("'signal' cannot be used with 'steal' or 'ifAvailable'") }
        else { None };
    if let Some(message) = bad { return Err(dom_error(cx, "NotSupportedError", message)); }
    let aborted = if signal.is_undefined() { JsValue::FALSE } else { prop(cx, signal, "aborted")? };
    if cx.vm.truthy(aborted) {
        let reason = prop(cx, signal, "reason")?;
        return Err(JsException::Thrown(reason));
    }
    let callback_obj = callback.as_obj().expect("callable");
    let req = with_host(cx, |vm, h| {
        let origin = crate::frames_nav::realm_origin(vm, h).to_string();
        let st = &mut h.sub.locks;
        let Some(registry) = st.registry.clone() else { return Err(h.dom_exception(vm, "InvalidStateError", "The document is not active")) };
        let req = registry.request(st.client, &origin, &name, mode, if_available, steal);
        match req {
            Some(req) => { st.reqs.insert(req, LockReq { origin, name, mode, callback: callback_obj, cap, signal, lock: None }); }
            None => st.unavailable.push((callback_obj, cap)),
        }
        Ok(req.map(|req| (req, st.aborted_fn)))
    })?;
    if let (Some((req, Some(aborted))), true) = (req, signal.is_object()) {
        let listener = bound(cx.vm, aborted, vec![JsValue::number(req as f64)]);
        cx.root(listener);
        let add = prop(cx, signal, "addEventListener")?;
        let ty = cx.vm.new_string("abort");
        cx.call(add, signal, &[ty, listener])?;
    }
    Ok(())
}

/// The request's signal fired `abort`: a request still waiting is dropped and rejects.
fn lock_aborted(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let req = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let dropped = with_host(cx, |_, h| {
        let st = &mut h.sub.locks;
        let waiting = st.reqs.get(&req).filter(|r| r.lock.is_none());
        let removed = waiting.zip(st.registry.as_ref()).is_some_and(|(r, reg)| reg.abort(&r.origin, req));
        Ok(if removed { st.reqs.remove(&req).map(|r| (r.cap, r.signal)) } else { None })
    })?;
    if let Some((cap, signal)) = dropped {
        let reason = prop(cx, signal, "reason")?;
        cap.settle(cx, Err(JsException::Thrown(reason)))?;
    }
    Ok(JsValue::UNDEFINED)
}

/// The callback's promise settled `(req, fulfilled, value)`: the lock is released and the
/// request's promise takes the callback's result.
fn lock_settled(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let req = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let (ok, value) = (cx.vm.truthy(arg(a, 1)), arg(a, 2));
    let cap = with_host(cx, |_, h| {
        let st = &mut h.sub.locks;
        let r = st.reqs.remove(&req);
        if let Some((r, reg)) = r.as_ref().zip(st.registry.as_ref()) { reg.release(&r.origin, req); }
        Ok(r.map(|r| r.cap))
    })?;
    if let Some(cap) = cap { cap.settle(cx, if ok { Ok(value) } else { Err(JsException::Thrown(value)) })?; }
    Ok(JsValue::UNDEFINED)
}

/// `navigator.locks.query()`.
fn query(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Capability::run(cx, |cx| {
        let (vm, h) = host_parts(cx)?;
        if is_opaque(vm, h) { return Err(h.dom_exception(vm, "SecurityError", "Web Locks are not available in an opaque origin")); }
        let origin = crate::frames_nav::realm_origin(vm, h).to_string();
        let (held, pending) = h.sub.locks.registry.as_ref().map(|r| r.query(&origin)).unwrap_or_default();
        let out = vm.new_object();
        vm.temp_roots.push(JsValue::from_obj(out));
        for (key, list) in [("held", held), ("pending", pending)] {
            let start = vm.temp_roots.len();
            for info in list {
                let o = vm.new_object();
                vm.temp_roots.push(JsValue::from_obj(o));
                let (n, m, c) = (vm.new_string(&info.name), vm.new_string(info.mode.as_str()), vm.new_string(&info.client.to_string()));
                crate::js_host::field(vm, o, "name", n);
                crate::js_host::field(vm, o, "mode", m);
                crate::js_host::field(vm, o, "clientId", c);
            }
            let items = vm.temp_roots[start..].to_vec();
            let arr = vm.new_array(items);
            crate::js_host::field(vm, out, key, JsValue::from_obj(arr));
            vm.temp_roots.truncate(start);
        }
        vm.temp_roots.pop();
        Ok(JsValue::from_obj(out))
    })
}

enum Task { Granted(u64), Stolen(u64), Null(ObjId, Capability) }

impl PageSession {
    /// The lane's turn: run the callbacks of granted requests, reject stolen ones, and answer
    /// `ifAvailable` requests that could not be granted.
    pub(crate) fn step_locks(&mut self, events: &mut Events) {
        let Some(registry) = self.host.sub.locks.registry.clone() else { return };
        // A frame's document that is gone holds no lock and waits for none.
        let gone: Vec<u64> = self.host.sub.locks.reqs.iter()
            .filter(|(_, r)| !self.host.frame_task_live(r.cap.owner())).map(|(&id, _)| id).collect();
        let st = &mut self.host.sub.locks;
        for id in gone {
            let Some(r) = st.reqs.remove(&id) else { continue };
            if !registry.abort(&r.origin, id) { registry.release(&r.origin, id); }
        }
        let mut tasks: Vec<Task> = st.unavailable.drain(..).map(|(cb, cap)| Task::Null(cb, cap)).collect();
        for ev in registry.take_events(st.client) {
            tasks.push(match ev { LockEvent::Granted(r) => Task::Granted(r), LockEvent::Stolen(r) => Task::Stolen(r) });
        }
        if tasks.is_empty() { return; }
        for task in tasks {
            if !self.run_js_task(events, |cx| run_task(cx, task)) { return; }
        }
    }
}

/// Runs `task` in the window whose request it is about. The locks of a document that is gone are
/// released, and its callbacks never run.
fn run_task(cx: &mut JsContext, task: Task) -> JsResult<()> {
    let owner = with_host(cx, |_, h| {
        let st = &mut h.sub.locks;
        let cap = match &task { Task::Null(_, cap) => Some(*cap), Task::Granted(r) | Task::Stolen(r) => st.reqs.get(r).map(|r| r.cap) };
        // A request that was dropped meanwhile gave its lock back then.
        let Some(owner) = cap.map(Capability::owner) else { return Ok(None) };
        if h.frame_task_live(owner) { return Ok(Some(owner)); }
        let st = &mut h.sub.locks;
        if let Task::Granted(req) = task {
            if let Some((r, reg)) = st.reqs.remove(&req).zip(st.registry.as_ref()) { reg.release(&r.origin, req); }
        }
        Ok(None)
    })?;
    let Some(owner) = owner else { return Ok(()) };
    let mark = cx.root_mark();
    let r = crate::frames::with_frame(cx, Some(owner.frame), |cx| run_task_inner(cx, task));
    cx.root_reset(mark);
    r
}

fn run_task_inner(cx: &mut JsContext, task: Task) -> JsResult<()> {
    match task {
        Task::Null(cb, cap) => {
            cap.root(cx);
            let result = cx.call(JsValue::from_obj(cb), JsValue::UNDEFINED, &[JsValue::NULL]);
            if matches!(result, Ok(_) | Err(JsException::Thrown(_))) { cap.settle(cx, result)?; } else { result?; }
        }
        Task::Stolen(req) => {
            let cap = with_host(cx, |_, h| Ok(h.sub.locks.reqs.remove(&req).map(|r| r.cap)))?;
            if let Some(cap) = cap {
                cap.root(cx);
                let e = dom_error(cx, "AbortError", "The lock was stolen by another request");
                cap.settle(cx, Err(e))?;
            }
        }
        Task::Granted(req) => {
            let granted = with_host(cx, |vm, h| {
                let proto = h.proto(vm, "Lock");
                let st = &mut h.sub.locks;
                let Some((class, r)) = st.class.zip(st.reqs.get_mut(&req)) else { return Ok(None) };
                let (n, m) = (vm.new_string(&r.name), vm.new_string(r.mode.as_str()));
                let lock = vm.alloc_host_object(Some(proto), class, req, vec![n, m]);
                r.lock = Some(lock);
                Ok(Some((r.callback, lock, st.settled_fn)))
            })?;
            let Some((callback, lock, Some(settled))) = granted else { return Ok(()) };
            cx.root(JsValue::from_obj(lock));
            match cx.call(JsValue::from_obj(callback), JsValue::UNDEFINED, &[JsValue::from_obj(lock)]) {
                Ok(v) => {
                    cx.root(v);
                    let id = JsValue::number(req as f64);
                    let ok = bound(cx.vm, settled, vec![id, JsValue::TRUE]);
                    cx.root(ok);
                    let err = bound(cx.vm, settled, vec![id, JsValue::FALSE]);
                    when_settled(cx, v, ok, err)?;
                }
                Err(JsException::Thrown(e)) => { lock_settled(cx, JsValue::UNDEFINED, &[JsValue::number(req as f64), JsValue::FALSE, e])?; }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}
