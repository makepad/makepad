//! `MessageChannel` and `MessagePort` (HTML §9.4), and the per-document state of the Wiz/Closure
//! core runtime lane (`h.sub.wiz`): ports, `BroadcastChannel`, `PerformanceObserver` and
//! Trusted Types, with their GC hooks and per-turn delivery.
//!
//! A port's queue lives in the thread-safe [`PortHub`], so a port can move between documents,
//! frames and (later) workers with its pending messages. A port wrapper is an `EventTarget`
//! host object (so `addEventListener` and `on*` work unchanged) that holds a small token object
//! of a lane class; the token's finalizer tells us the wrapper was collected. A started,
//! entangled port is a GC root, as HTML keeps it alive while messages can still arrive.
//!
//! Cost: posting is one serialization and one locked queue push. Each turn delivers up to
//! [`MAX_PORT_TASKS_PER_TURN`] messages, oldest first across the document's started ports,
//! with a microtask checkpoint after each; finding the oldest is one locked scan of those ports.
use crate::events_js::LiveEvent;
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::structured_wire::{deserialize_wire, serialize_with_transfer, PortId, WirePayload};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const MAX_PORT_QUEUE: usize = 4096;
pub const MAX_PORT_TASKS_PER_TURN: usize = 64;
/// The class id of a lane state that was never installed (no realm): owns nothing.
pub(crate) const NO_CLASS: HostClassId = HostClassId(u32::MAX);

/// One message in flight between two entangled ports.
pub struct PortEnvelope {
    pub payload: WirePayload,
    pub origin: String,
    seq: u64,
}

impl PortEnvelope {
    pub fn new(payload: WirePayload, origin: String) -> Self { Self { payload, origin, seq: 0 } }
}

struct PortSlot {
    peer: Option<PortId>,
    queue: VecDeque<PortEnvelope>,
    enabled: bool,
    wake: Option<WakeFn>,
}

#[derive(Default)]
struct PortHubInner {
    slots: HashMap<PortId, PortSlot>,
    seq: u64,
}

/// The message queues of every port of a profile, shared by its documents and threads.
#[derive(Default)]
pub struct PortHub {
    inner: Mutex<PortHubInner>,
    next_id: AtomicU64,
}

impl PortHub {
    pub fn new() -> Arc<Self> { Arc::default() }

    fn lock(&self) -> MutexGuard<'_, PortHubInner> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    pub fn create_entangled_pair(&self, wake_a: Option<WakeFn>, wake_b: Option<WakeFn>) -> (PortId, PortId) {
        let a = PortId(self.next_id.fetch_add(2, Ordering::Relaxed) + 1);
        let b = PortId(a.0 + 1);
        let mut g = self.lock();
        g.slots.insert(a, PortSlot { peer: Some(b), queue: VecDeque::new(), enabled: false, wake: wake_a });
        g.slots.insert(b, PortSlot { peer: Some(a), queue: VecDeque::new(), enabled: false, wake: wake_b });
        (a, b)
    }

    /// Queues `envelope` at the peer of `from`; false when there is no peer or its queue is full.
    pub fn post(&self, from: PortId, mut envelope: PortEnvelope) -> bool {
        let wake = {
            let mut g = self.lock();
            let Some(peer) = g.slots.get(&from).and_then(|s| s.peer) else { return false };
            g.seq += 1;
            envelope.seq = g.seq;
            let Some(slot) = g.slots.get_mut(&peer) else { return false };
            if slot.queue.len() >= MAX_PORT_QUEUE { return false; }
            slot.queue.push_back(envelope);
            if slot.enabled { slot.wake.clone() } else { None }
        };
        if let Some(wake) = wake { wake(); }
        true
    }

    pub fn set_enabled(&self, id: PortId, enabled: bool) {
        let wake = {
            let mut g = self.lock();
            let Some(slot) = g.slots.get_mut(&id) else { return };
            slot.enabled = enabled;
            if enabled && !slot.queue.is_empty() { slot.wake.clone() } else { None }
        };
        if let Some(wake) = wake { wake(); }
    }

    pub fn rebind_wake(&self, id: PortId, wake: Option<WakeFn>) {
        if let Some(slot) = self.lock().slots.get_mut(&id) { slot.wake = wake; }
    }

    pub fn pop_ready(&self, id: PortId) -> Option<PortEnvelope> {
        self.lock().slots.get_mut(&id).filter(|s| s.enabled).and_then(|s| s.queue.pop_front())
    }

    pub fn has_ready(&self, id: PortId) -> bool {
        self.lock().slots.get(&id).is_some_and(|s| s.enabled && !s.queue.is_empty())
    }

    /// Disentangles `id` and drops what was queued at it.
    pub fn close(&self, id: PortId) {
        let mut g = self.lock();
        if let Some(peer) = g.slots.remove(&id).and_then(|s| s.peer) {
            if let Some(p) = g.slots.get_mut(&peer) { p.peer = None; }
        }
    }

    pub fn is_entangled(&self, id: PortId) -> bool {
        self.lock().slots.get(&id).is_some_and(|s| s.peer.is_some())
    }

    fn peer(&self, id: PortId) -> Option<PortId> { self.lock().slots.get(&id).and_then(|s| s.peer) }

    /// The oldest ready message among `ids`, taken off its queue.
    fn pop_earliest(&self, ids: &[PortId]) -> Option<(PortId, PortEnvelope)> {
        let mut g = self.lock();
        let id = ids.iter().copied()
            .filter_map(|id| g.slots.get(&id).filter(|s| s.enabled).and_then(|s| s.queue.front()).map(|e| (e.seq, id)))
            .min_by_key(|&(seq, _)| seq)?.1;
        g.slots.get_mut(&id)?.queue.pop_front().map(|e| (id, e))
    }
}

/// A port of this document, by its wrapper's `EventTarget` id.
pub(crate) struct LocalPort {
    obj: ObjId,
    /// `None` once transferred away or closed.
    id: Option<PortId>,
    enabled: bool,
    /// Kept alive until the message that brought it hands it to script.
    pinned: bool,
}

/// What a lane token object stands for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Port(u64), Channel(u64) }

pub(crate) struct MessagingState {
    hub: Option<Arc<PortHub>>,
    pub(crate) wake: Option<WakeFn>,
    pub(crate) class_token: HostClassId,
    ports: HashMap<u64, LocalPort>,
    by_port: HashMap<PortId, u64>,
    tokens: HashMap<u64, Owner>,
}

impl Default for MessagingState {
    fn default() -> Self {
        Self { hub: None, wake: None, class_token: NO_CLASS, ports: HashMap::new(), by_port: HashMap::new(), tokens: HashMap::new() }
    }
}

impl MessagingState {
    fn hub(&self) -> Option<&Arc<PortHub>> { self.hub.as_ref() }

    fn has_ready(&self) -> bool {
        let Some(hub) = self.hub() else { return false };
        self.ports.values().any(|p| p.enabled && p.id.is_some_and(|id| hub.has_ready(id)))
    }

    fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        let hub = self.hub();
        for p in self.ports.values() {
            let live = p.enabled && p.id.zip(hub).is_some_and(|(id, hub)| hub.is_entangled(id) || hub.has_ready(id));
            if p.pinned || live { tr.mark_obj(p.obj); }
        }
    }

    fn forget_port(&mut self, tid: u64) {
        let Some(port) = self.ports.remove(&tid) else { return };
        if let Some(id) = port.id {
            self.by_port.remove(&id);
            if let Some(hub) = self.hub() { hub.close(id); }
        }
    }

    fn shutdown(&mut self) {
        if let Some(hub) = self.hub.clone() {
            for id in self.ports.values().filter_map(|p| p.id) { hub.close(id); }
        }
        self.ports.clear();
        self.by_port.clear();
        self.tokens.clear();
    }
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct WizState {
    pub msg: MessagingState,
    pub bc: crate::broadcast_hub::BroadcastState,
    pub perf: crate::perf_observer_js::PerfObserverState,
    pub tt: crate::trusted_types_js::TrustedTypesState,
}

impl WizState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        class != NO_CLASS && (class == self.msg.class_token || self.perf.owns_class(class) || self.tt.owns_class(class))
    }

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.msg.mark_roots(tr);
        self.bc.mark_roots(tr);
        self.perf.mark_roots(tr);
        self.tt.mark_roots(tr);
    }

    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if self.perf.owns_class(class) { self.perf.trace_object(id, tr); }
        if self.tt.owns_class(class) { self.tt.trace_object(class, id, tr); }
    }

    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if class == self.msg.class_token {
            match self.msg.tokens.remove(&id) {
                Some(Owner::Port(tid)) => self.msg.forget_port(tid),
                Some(Owner::Channel(tid)) => self.bc.forget(tid),
                None => {}
            }
        }
        if self.perf.owns_class(class) { self.perf.finalize_object(id); }
        if self.tt.owns_class(class) { self.tt.finalize_object(class, id); }
    }

    pub(crate) fn shutdown(&mut self) {
        self.msg.shutdown();
        self.bc.shutdown();
    }
}

pub(crate) fn illegal(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    Err(cx.vm.type_error("Illegal constructor"))
}

/// A global interface `name` whose prototype inherits `parent`'s, set up as the built-in ones
/// are, and copied into the windows of frames made later.
pub(crate) fn define_interface(vm: &mut Vm, h: &mut WebHost, name: &'static str, parent: &str, ctor: NativeCallback) -> ObjId {
    let base = h.protos.get(parent).copied().unwrap_or(vm.realm.object_proto);
    let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
    h.protos.insert(name, proto);
    let ctor_fn = vm.new_native_fn(name, 0, ctor, true);
    vm.define_value(ctor_fn, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    if let Some(&parent_proto) = h.protos.get(parent) {
        let parent_ctor = own(vm, parent_proto, "constructor").as_obj();
        vm.set_object_proto(ctor_fn, parent_ctor);
    }
    let tag = vm.new_string(name);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor_fn), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    vm.define_value(vm.global, key, JsValue::from_obj(ctor_fn), PropFlags::HIDDEN);
    h.frames.intrinsic_keys.push(key);
    proto
}

/// The `data_id` of `v` when it is a host object of the lane class `class`.
pub(crate) fn dyn_id(vm: &Vm, v: JsValue, class: HostClassId) -> Option<u64> {
    match v.as_obj().map(|o| &vm.heap.obj(o).kind) {
        Some(ObjectKind::Host { class_id, data_id, .. }) if *class_id == class && class != NO_CLASS => Some(*data_id),
        _ => None,
    }
}

/// `new` was used: the prototype for the object, honouring subclassing.
pub(crate) fn new_proto(cx: &mut JsContext, name: &'static str) -> JsResult<ObjId> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error(&format!("Constructor {name} requires 'new'")));
    }
    let fallback = with_host(cx, |_, h| Ok(h.protos[name]))?;
    cx.prototype_for_new(cx.vm.native_new_target, fallback)
}

/// The token object whose collection tells the lane that `owner`'s wrapper is gone.
pub(crate) fn new_token(vm: &mut Vm, h: &mut WebHost, owner: Owner) -> JsValue {
    let id = h.fresh_id();
    h.sub.wiz.msg.tokens.insert(id, owner);
    let class_id = h.sub.wiz.msg.class_token;
    JsValue::from_obj(vm.alloc_object(None, ObjectKind::Host { class_id, data_id: id, internal: vec![] }))
}

/// An `EventTarget` wrapper with prototype `proto` that keeps `token` alive.
pub(crate) fn new_target(vm: &mut Vm, h: &mut WebHost, proto: ObjId, owner: impl FnOnce(u64) -> Owner) -> (u64, JsValue) {
    let tid = h.fresh_id();
    let token = new_token(vm, h, owner(tid));
    vm.temp_roots.push(token);
    h.host_event_targets.insert(tid, Vec::new());
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![token]);
    vm.temp_roots.pop();
    (tid, obj)
}

fn new_port(vm: &mut Vm, h: &mut WebHost, id: PortId, pinned: bool) -> JsValue {
    let proto = h.protos["MessagePort"];
    let (tid, obj) = new_target(vm, h, proto, Owner::Port);
    let m = &mut h.sub.wiz.msg;
    m.ports.insert(tid, LocalPort { obj: obj.as_obj().unwrap(), id: Some(id), enabled: false, pinned });
    m.by_port.insert(id, tid);
    if let Some(hub) = &m.hub { hub.rebind_wake(id, m.wake.clone()); }
    obj
}

/// Whether `v` is a port of this document: `Some(None)` when it was transferred away or closed.
pub(crate) fn port_of(cx: &mut JsContext, v: JsValue) -> JsResult<Option<Option<PortId>>> {
    with_host(cx, |vm, h| {
        Ok(h.try_id(vm, v, HostClass::EventTargetObj).and_then(|tid| h.sub.wiz.msg.ports.get(&tid)).map(|p| p.id))
    })
}

/// The transfer commit: the wrapper of `id` no longer owns it.
pub(crate) fn neuter(h: &mut WebHost, id: PortId) {
    let m = &mut h.sub.wiz.msg;
    if let Some(port) = m.by_port.remove(&id).and_then(|tid| m.ports.get_mut(&tid)) {
        port.id = None;
        port.enabled = false;
    }
}

/// A fresh wrapper in this document for a port that arrived, pinned until `take_ports`.
pub(crate) fn adopt_port(vm: &mut Vm, h: &mut WebHost, id: PortId) -> JsValue { new_port(vm, h, id, true) }

/// The wrappers of `ids` for `event.ports`, no longer pinned.
pub(crate) fn take_ports(h: &mut WebHost, ids: &[PortId]) -> Vec<JsValue> {
    let m = &mut h.sub.wiz.msg;
    let mut out = Vec::with_capacity(ids.len());
    for p in ids.iter().filter_map(|id| m.by_port.get(id).copied()).collect::<Vec<_>>() {
        if let Some(p) = m.ports.get_mut(&p) {
            p.pinned = false;
            out.push(JsValue::from_obj(p.obj));
        }
    }
    out
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let m = &mut h.sub.wiz.msg;
    m.class_token = WebHost::register_dynamic_class(vm, "WizHandle");
    m.hub = Some(h.config.port_hub.clone().unwrap_or_else(PortHub::new));
    m.wake = h.config.wake.clone();
    define_interface(vm, h, "MessageChannel", "", message_channel);
    let port = define_interface(vm, h, "MessagePort", "EventTarget", illegal);
    method(vm, port, "postMessage", 1, port_post);
    method(vm, port, "start", 0, |cx, t, _| set_port(cx, t, true));
    method(vm, port, "close", 0, |cx, t, _| set_port(cx, t, false));
    accessor(vm, port, "onmessage", Some(|cx, t, _| crate::events_js::idl(cx, t, "message", None)), Some(|cx, t, a| {
        crate::events_js::idl(cx, t, "message", Some(arg(a, 0)))?;
        if cx.vm.is_callable(arg(a, 0)) { set_port(cx, t, true)?; }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, port, "onmessageerror", Some(|cx, t, _| crate::events_js::idl(cx, t, "messageerror", None)),
        Some(|cx, t, a| crate::events_js::idl(cx, t, "messageerror", Some(arg(a, 0)))));
    crate::broadcast_hub::install(vm, h);
    crate::perf_observer_js::install(vm, h);
    if h.config.wire_profile != crate::WireProfile::SafariMacOs { crate::trusted_types_js::install(vm, h); }
}

fn message_channel(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "MessageChannel")?;
    with_host(cx, |vm, h| {
        let Some(hub) = h.sub.wiz.msg.hub.clone() else { return Err(vm.type_error("MessageChannel is unavailable")) };
        let wake = h.sub.wiz.msg.wake.clone();
        let (a, b) = hub.create_entangled_pair(wake.clone(), wake);
        let obj = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
        vm.temp_roots.push(JsValue::from_obj(obj));
        for (key, id) in [("port1", a), ("port2", b)] {
            let port = new_port(vm, h, id, false);
            let key = vm.atoms.intern(key);
            vm.define_value(obj, key, port, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
        }
        vm.temp_roots.pop();
        Ok(JsValue::from_obj(obj))
    })
}

fn port_tid(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|tid| h.sub.wiz.msg.ports.contains_key(tid))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// `start()` (and `onmessage =`) when `on`, `close()` otherwise.
fn set_port(cx: &mut JsContext, t: JsValue, on: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let tid = port_tid(vm, h, t)?;
        let m = &mut h.sub.wiz.msg;
        let port = m.ports.get_mut(&tid).unwrap();
        let Some(id) = port.id else { return Ok(JsValue::UNDEFINED) };
        if on {
            port.enabled = true;
            if let Some(hub) = &m.hub { hub.set_enabled(id, true); }
        } else {
            port.id = None;
            port.enabled = false;
            m.by_port.remove(&id);
            if let Some(hub) = &m.hub { hub.close(id); }
        }
        Ok(JsValue::UNDEFINED)
    })
}

/// The transfer list of `postMessage(message, transfer)` or `postMessage(message, { transfer })`.
pub(crate) fn transfer_arg(cx: &mut JsContext, second: JsValue) -> JsResult<JsValue> {
    if !second.is_object() || !cx.get_v(second, Atom::SYM_ITERATOR)?.is_undefined() { return Ok(second); }
    prop(cx, second, "transfer")
}

fn port_post(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| { let tid = port_tid(vm, h, t)?; Ok(h.sub.wiz.msg.ports[&tid].id) })?;
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize_with_transfer(cx, arg(a, 0), transfer, id)?;
    let Some(id) = id else { return Ok(JsValue::UNDEFINED) };
    with_host(cx, |_, h| {
        let Some(hub) = h.sub.wiz.msg.hub.clone() else { return Ok(JsValue::UNDEFINED) };
        // A message that carries the receiving port itself is doomed (HTML "message port post message steps").
        if hub.peer(id).is_some_and(|peer| payload.ports.contains(&peer)) { return Ok(JsValue::UNDEFINED); }
        if !hub.post(id, PortEnvelope::new(payload, String::new())) && hub.is_entangled(id) {
            h.console(2, format!("MessagePort queue is full ({MAX_PORT_QUEUE} messages); a message was dropped"));
        }
        Ok(JsValue::UNDEFINED)
    })
}

impl PageSession {
    /// The lane's turn: port messages, then broadcasts, then performance observer callbacks.
    pub(crate) fn step_wiz(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..MAX_PORT_TASKS_PER_TURN {
            let m = &self.host.sub.wiz.msg;
            let ids: Vec<PortId> = m.ports.values().filter(|p| p.enabled).filter_map(|p| p.id).collect();
            let Some((id, env)) = m.hub().filter(|_| !ids.is_empty()).and_then(|hub| hub.pop_earliest(&ids)) else { break };
            let Some(obj) = m.by_port.get(&id).and_then(|tid| m.ports.get(tid)).map(|p| p.obj) else { continue };
            self.deliver_message(obj, env.payload, &env.origin, events);
            if self.document != doc { return; }
        }
        self.step_broadcast(events);
        if self.document != doc { return; }
        self.step_perf(events);
    }

    pub(crate) fn wiz_has_pending_work(&self) -> bool {
        let w = &self.host.sub.wiz;
        w.msg.has_ready() || w.bc.has_pending() || crate::perf_observer_js::has_pending(&self.host)
    }

    pub(crate) fn wiz_next_wakeup(&self) -> Option<Duration> {
        self.wiz_has_pending_work().then_some(Duration::ZERO)
    }

    /// One `message` task at `target`: the payload deserialized into this realm, a
    /// `MessageEvent` dispatched, then a microtask checkpoint.
    pub(crate) fn deliver_message(&mut self, target: ObjId, payload: WirePayload, origin: &str, events: &mut Events) {
        let started = Instant::now();
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let ids = payload.ports.clone();
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let data = deserialize_wire(cx, payload);
            let ports = with_host(cx, |_, h| Ok(take_ports(h, &ids)));
            let r = data.and_then(|(data, _)| {
                cx.root(data);
                let ports = ports?;
                for &p in &ports { cx.root(p); }
                let ev = with_host(cx, |vm, h| {
                    let (_, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new("message", false, false, JsValue::NULL));
                    let o = ev.as_obj().unwrap();
                    field(vm, o, "data", data);
                    let origin = vm.new_string(origin);
                    field(vm, o, "origin", origin);
                    let empty = vm.new_string("");
                    field(vm, o, "lastEventId", empty);
                    field(vm, o, "source", JsValue::NULL);
                    let ports = vm.new_array(ports);
                    field(vm, o, "ports", JsValue::from_obj(ports));
                    Ok(ev)
                })?;
                cx.root(ev);
                crate::events_js::dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
            });
            cx.root_reset(mark);
            r
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
        crate::perf_observer_js::note_task(&mut self.host, started);
    }
}
