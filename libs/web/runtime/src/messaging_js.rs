//! `MessageChannel` and `MessagePort` (HTML §9.4), and the per-document state of the Wiz/Closure
//! core runtime lane (`h.sub.wiz`): ports, `BroadcastChannel`, `PerformanceObserver` and
//! Trusted Types, with their GC hooks and per-turn delivery.
//!
//! A wrapper owns its endpoint until it closes or transfers it. Peers hold weak links, so
//! dropping the last owner retires the inbox, including any undelivered transfers. A started
//! port is a GC root while a message waits or its peer lives outside this document.
//!
//! Post is a weak upgrade, an MPSC send and a wake. GC and the per-task oldest-first scan
//! only visit this realm's wrappers. Each task ends with a microtask checkpoint.
use crate::events_js::LiveEvent;
use crate::frames::FrameTask;
use crate::js_host::{accessor, arg, field, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::structured_wire::{deserialize_message, serialize_transfers, PortId, WirePayload};
use crate::js_host::NO_CLASS;
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_lock_free::Slot;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, RwLock, Weak};
use std::time::{Duration, Instant};

const PORT_QUEUE_WARNING: usize = 4096;
pub const MAX_PORT_TASKS_PER_TURN: usize = 64;
static NEXT_PORT_MESSAGE: AtomicU64 = AtomicU64::new(0);

/// One message in flight between two entangled ports.
pub struct PortEnvelope {
    pub payload: WirePayload,
    pub origin: String,
    seq: u64,
}

impl PortEnvelope {
    pub fn new(payload: WirePayload, origin: String) -> Self { Self { payload, origin, seq: 0 } }
}

/// The one consumer may move between threads. Only it borrows the receiver and its
/// lookahead slot. Concurrent senders never touch either, including while rebinding.
pub(crate) struct Inbox<T> {
    tx: mpsc::Sender<T>,
    rx: Slot<(mpsc::Receiver<T>, Option<T>)>,
    pending: AtomicUsize,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx: Slot::new(Some((rx, None))), pending: AtomicUsize::new(0) }
    }
}

impl<T> Inbox<T> {
    pub(crate) fn push(&self, item: T) -> usize {
        // Reserve before publication so a racing consumer cannot underflow the count.
        let depth = self.pending.fetch_add(1, Ordering::SeqCst) + 1;
        self.tx.send(item).expect("inbox owns its receiver");
        depth
    }

    pub(crate) fn pending(&self) -> bool { self.pending.load(Ordering::Acquire) != 0 }

    pub(crate) fn peek(&self, order: impl FnOnce(&T) -> u64) -> Option<u64> {
        if !self.pending() { return None; }
        self.rx.with(|(rx, head)| {
            if head.is_none() { *head = rx.try_recv().ok(); }
            head.as_ref().map(order)
        }).flatten()
    }

    pub(crate) fn pop(&self) -> Option<T> {
        let item = self.rx.with(|(rx, head)| head.take().or_else(|| rx.try_recv().ok()))??;
        self.pending.fetch_sub(1, Ordering::SeqCst);
        Some(item)
    }
}

/// The id is stable even when a transfer crosses two independently configured hubs.
pub(crate) struct PortEndpoint {
    pub(crate) id: PortId,
    peer: Weak<PortEndpoint>,
    // While this endpoint is travelling in another port's queue, follow this
    // weak back edge to detect otherwise unreachable cycles of queued ports.
    queued_on: Slot<Weak<PortEndpoint>>,
    messages: Inbox<PortEnvelope>,
    enabled: AtomicBool,
    wake: Slot<WakeFn>,
}

impl PortEndpoint {
    fn pair(a: Option<WakeFn>, b: Option<WakeFn>) -> (Arc<Self>, Arc<Self>) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(2, Ordering::Relaxed);
        let endpoint = |id, wake, peer| Self {
            id: PortId(id), peer, queued_on: Slot::new(Some(Weak::new())),
            messages: Inbox::default(), enabled: AtomicBool::new(false), wake: Slot::new(wake),
        };
        let mut first = None;
        let second = Arc::new_cyclic(|peer| {
            let port = Arc::new(endpoint(id, a, peer.clone()));
            let other = endpoint(id + 1, b, Arc::downgrade(&port));
            first = Some(port);
            other
        });
        (first.unwrap(), second)
    }

    fn notify(&self) {
        if self.enabled.load(Ordering::SeqCst) {
            // Call outside the slot. A concurrent reader already owes a wake, and a
            // concurrent replacement rechecks pending messages after installing it.
            if let Some(wake) = self.wake.with(|w| w.clone()) { wake(); }
        }
    }

    pub(crate) fn leave_queue(&self) {
        self.queued_on.replace(Some(Weak::new()));
    }

    /// Publish parent links before checking the chain. For simultaneous
    /// transfers the last publication sees the cycle. No callback, queue access
    /// or second slot borrow happens while copying a parent link.
    pub(crate) fn link_transfers(self: &Arc<Self>, ports: &[Arc<Self>]) -> bool {
        for port in ports {
            port.queued_on.replace(Some(Arc::downgrade(self)));
        }
        let mut current = self.clone();
        let mut seen = HashSet::new();
        loop {
            let parent = loop {
                if let Some(parent) = current.queued_on.with(|p| p.upgrade()) { break parent; }
                std::hint::spin_loop();
            };
            let Some(parent) = parent else { return true };
            if parent.id == self.id || !seen.insert(parent.id) { return false; }
            current = parent;
        }
    }

    fn post(&self, mut envelope: PortEnvelope) -> bool {
        let Some(peer) = self.peer.upgrade() else { return false };
        if !envelope.payload.ports.is_empty() && !envelope.payload.link_transfers(&peer) { return false; }
        envelope.seq = NEXT_PORT_MESSAGE.fetch_add(1, Ordering::Relaxed);
        let depth = peer.messages.push(envelope);
        if depth == PORT_QUEUE_WARNING {
            eprintln!("MessagePort has {depth} undelivered messages, continuing to queue");
        }
        peer.notify();
        true
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        if enabled && self.messages.pending.load(Ordering::SeqCst) != 0 { self.notify(); }
    }

    fn rebind(&self, wake: Option<WakeFn>) {
        self.wake.replace(wake);
        if self.messages.pending() { self.notify(); }
    }

    fn ready(&self) -> bool { self.enabled.load(Ordering::Acquire) && self.messages.pending() }

    fn pop(&self) -> Option<PortEnvelope> {
        if !self.ready() { return None; }
        self.messages.pop()
    }

    fn drain_children(&self, pending: &mut Vec<Arc<Self>>) {
        while let Some(mut message) = self.messages.pop() {
            message.payload.discard_transfers(pending);
        }
    }
}

impl Drop for PortEndpoint {
    fn drop(&mut self) {
        if !self.messages.pending() { return; }
        // A queue can own a port whose queue owns another port, and so on.
        // Retire that tree iteratively, regardless of its depth.
        let mut pending = Vec::new();
        self.drain_children(&mut pending);
        while let Some(port) = pending.pop() {
            if let Some(port) = Arc::into_inner(port) { port.drain_children(&mut pending); }
        }
    }
}

/// Numeric handles used by the native audio, codec and transport interfaces. The
/// directory owns only handles held by native callers. JS wrappers and messages
/// carry endpoints directly and never visit this directory to post, mark or poll.
type Handles = RwLock<HashMap<PortId, Arc<PortEndpoint>>>;

#[derive(Default)]
pub struct PortHub {
    handles: [Handles; 32],
}

impl PortHub {
    pub fn new() -> Arc<Self> { Arc::default() }

    fn shard(&self, id: PortId) -> &Handles { &self.handles[id.0 as usize % self.handles.len()] }

    fn endpoint(&self, id: PortId) -> Option<Arc<PortEndpoint>> {
        self.shard(id).read().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
    }

    fn take(&self, id: PortId) -> Option<Arc<PortEndpoint>> {
        self.shard(id).write().unwrap_or_else(|e| e.into_inner()).remove(&id)
    }

    fn register(&self, port: Arc<PortEndpoint>) -> PortId {
        let id = port.id;
        self.shard(id).write().unwrap_or_else(|e| e.into_inner()).insert(id, port);
        id
    }

    pub fn create_entangled_pair(&self, wake_a: Option<WakeFn>, wake_b: Option<WakeFn>) -> (PortId, PortId) {
        let (a, b) = PortEndpoint::pair(wake_a, wake_b);
        (self.register(a), self.register(b))
    }

    pub fn post(&self, from: PortId, mut envelope: PortEnvelope) -> bool {
        let sender = self.endpoint(from);
        if !envelope.payload.ports.is_empty() && !envelope.payload.has_transfers() {
            let endpoints: Vec<_> = envelope.payload.ports.iter().filter_map(|&id| self.take(id)).collect();
            if endpoints.len() != envelope.payload.ports.len() { return false; }
            envelope.payload.attach_transfers(endpoints);
        }
        sender.is_some_and(|p| p.post(envelope))
    }

    pub fn set_enabled(&self, id: PortId, enabled: bool) {
        if let Some(p) = self.endpoint(id) { p.set_enabled(enabled); }
    }

    pub fn rebind_wake(&self, id: PortId, wake: Option<WakeFn>) {
        if let Some(p) = self.endpoint(id) { p.rebind(wake); }
    }

    pub fn pop_ready(&self, id: PortId) -> Option<PortEnvelope> {
        let mut envelope = self.endpoint(id)?.pop()?;
        // A native receiver (AudioWorklet) takes ownership as numeric handles.
        for port in envelope.payload.take_transfers()? { self.register(port); }
        Some(envelope)
    }

    pub fn has_ready(&self, id: PortId) -> bool { self.endpoint(id).is_some_and(|p| p.ready()) }

    pub fn close(&self, id: PortId) { self.take(id); }

    pub fn is_entangled(&self, id: PortId) -> bool {
        self.endpoint(id).is_some_and(|p| p.peer.strong_count() != 0)
    }
}

/// A port of this document, by its wrapper's `EventTarget` id.
pub(crate) struct LocalPort {
    obj: ObjId,
    owner: FrameTask,
    /// `None` once transferred away or closed.
    endpoint: Option<Arc<PortEndpoint>>,
    /// Kept alive until the message that brought it hands it to script.
    pinned: bool,
    /// Carries a transferred stream: no `event.ports` lists it.
    hidden: bool,
}

/// What a lane token object stands for.
#[derive(Clone, Copy)]
pub(crate) enum Owner { Port(u64), Channel(u64) }

pub(crate) struct MessagingState {
    hub: Option<Arc<PortHub>>,
    pub(crate) wake: Option<WakeFn>,
    pub(crate) class_token: HostClassId,
    channel_class: HostClassId,
    ports: HashMap<u64, LocalPort>,
    by_port: HashMap<PortId, u64>,
    tokens: HashMap<u64, Owner>,
}

impl Default for MessagingState {
    fn default() -> Self {
        Self { hub: None, wake: None, class_token: NO_CLASS, channel_class: NO_CLASS, ports: HashMap::new(), by_port: HashMap::new(), tokens: HashMap::new() }
    }
}

impl MessagingState {
    fn has_ready(&self) -> bool {
        self.ports.values().any(|p| p.endpoint.as_ref().is_some_and(|e| e.ready()))
    }

    fn pop_earliest(&self, before: u64) -> Option<(ObjId, FrameTask, PortEnvelope)> {
        let (seq, port, endpoint) = self.ports.values().filter_map(|port| {
            let endpoint = port.endpoint.as_ref()?;
            if !endpoint.ready() { return None; }
            Some((endpoint.messages.peek(|e| e.seq)?, port, endpoint))
        }).min_by_key(|e| e.0)?;
        if seq >= before { return None; }
        Some((port.obj, port.owner, endpoint.pop()?))
    }

    fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for p in self.ports.values() {
            let live = p.endpoint.as_ref().is_some_and(|e| e.enabled.load(Ordering::Acquire)
                && (e.messages.pending() || e.peer.upgrade().is_some_and(|peer| !self.by_port.contains_key(&peer.id))));
            if p.pinned || live { tr.mark_obj(p.obj); }
        }
    }

    fn trace_peer(&self, tid: u64, tr: &mut GcTracer<'_>) {
        let peer = self.ports.get(&tid).and_then(|p| p.endpoint.as_ref()?.peer.upgrade());
        if let Some(port) = peer.and_then(|p| self.ports.get(self.by_port.get(&p.id)?)) { tr.mark_obj(port.obj); }
    }

    fn forget_port(&mut self, tid: u64) {
        if let Some(endpoint) = self.ports.remove(&tid).and_then(|p| p.endpoint) {
            self.by_port.remove(&endpoint.id);
        }
    }

    fn shutdown(&mut self) {
        self.ports.clear();
        self.by_port.clear();
        self.tokens.clear();
    }
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct WizState {
    pub msg: MessagingState,
    pub(crate) origins: crate::frame_proxy::OriginState,
    pub bc: crate::broadcast_hub::BroadcastState,
    pub perf: crate::perf_observer_js::PerfObserverState,
    pub tt: crate::trusted_types_js::TrustedTypesState,
}

impl WizState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool {
        class != NO_CLASS && (class == self.msg.class_token || class == self.origins.class || self.perf.owns_class(class) || self.tt.owns_class(class))
    }

    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        self.msg.mark_roots(tr);
        self.bc.mark_roots(tr);
        self.perf.mark_roots(tr);
        self.tt.mark_roots(tr);
    }

    pub(crate) fn trace_object(&mut self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if class == self.msg.class_token {
            if let Some(&Owner::Port(tid)) = self.msg.tokens.get(&id) { self.msg.trace_peer(tid, tr); }
        }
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
        if class == self.origins.class { self.origins.values.remove(&id); }
        if self.perf.owns_class(class) { self.perf.finalize_object(id); }
        if self.tt.owns_class(class) { self.tt.finalize_object(class, id); }
    }

    pub(crate) fn shutdown(&mut self) {
        self.msg.shutdown();
        self.origins.values.clear();
        self.bc.shutdown();
    }
}

pub(crate) use crate::js_host::illegal;

/// A global interface `name` whose prototype inherits `parent`'s, set up as the built-in ones
/// are, and copied into the windows of frames made later.
pub(crate) fn define_interface(vm: &mut Vm, h: &mut WebHost, name: &'static str, parent: &str, ctor: NativeCallback) -> ObjId {
    let (proto, key) = crate::js_host::install_interface(vm, h, name, parent, 0, ctor);
    h.frames.intrinsic_keys.push(key);
    proto
}

/// The `data_id` of `v` when it is a host object of the lane class `class`.
pub(crate) fn dyn_id(vm: &Vm, v: JsValue, class: HostClassId) -> Option<u64> {
    let (class_id, data_id) = vm.host_data(v.as_obj()?)?;
    (class_id == class && class != NO_CLASS).then_some(data_id)
}

/// `new` was used: the prototype for the object, honouring subclassing.
pub(crate) fn new_proto(cx: &mut JsContext, name: &'static str) -> JsResult<ObjId> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error(&format!("Constructor {name} requires 'new'")));
    }
    let fallback = with_host(cx, |vm, h| h.try_proto_for_realm(vm.current_realm(), name)
        .ok_or_else(|| vm.type_error("Missing constructor realm prototype")))?;
    cx.prototype_for_new(cx.vm.native_new_target, fallback)
}

/// The token object whose collection tells the lane that `owner`'s wrapper is gone.
pub(crate) fn new_token(vm: &mut Vm, h: &mut WebHost, owner: Owner) -> JsValue {
    let id = h.fresh_id();
    h.sub.wiz.msg.tokens.insert(id, owner);
    let class_id = h.sub.wiz.msg.class_token;
    JsValue::from_obj(vm.alloc_host_object(None, class_id, id, vec![]))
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

/// A constructor borrowed from another frame still belongs to that frame's
/// document, even after navigation has replaced the document at the same slot.
pub(crate) fn message_owner(vm: &Vm, h: &WebHost) -> FrameTask {
    if let Some(realm) = crate::frame_proxy::current_frame_realm(vm, h) {
        return FrameTask::in_realm(h, realm);
    }
    FrameTask::of(h, crate::frame_proxy::caller_context(vm, h))
}

fn new_port(vm: &mut Vm, h: &mut WebHost, endpoint: Arc<PortEndpoint>, pinned: bool, owner: FrameTask) -> JsValue {
    let proto = h.proto(vm, "MessagePort");
    let (tid, obj) = new_target(vm, h, proto, Owner::Port);
    let m = &mut h.sub.wiz.msg;
    endpoint.set_enabled(false);
    endpoint.rebind(m.wake.clone());
    m.by_port.insert(endpoint.id, tid);
    m.ports.insert(tid, LocalPort { obj: obj.as_obj().unwrap(), owner, endpoint: Some(endpoint), pinned, hidden: false });
    obj
}

/// Whether `v` is a port of this document: `Some(None)` when it was transferred away or closed.
pub(crate) fn port_of(cx: &mut JsContext, v: JsValue) -> JsResult<Option<Option<PortId>>> {
    let (vm, h) = host_parts(cx)?;
    Ok(h.try_id(vm, v, HostClass::EventTargetObj).and_then(|tid| h.sub.wiz.msg.ports.get(&tid)).map(|p| p.endpoint.as_ref().map(|e| e.id)))
}

/// The transfer commit: the wrapper of `id` no longer owns it.
pub(crate) fn neuter(h: &mut WebHost, id: PortId) -> Arc<PortEndpoint> {
    let m = &mut h.sub.wiz.msg;
    let port = m.by_port.remove(&id).and_then(|tid| m.ports.get_mut(&tid))
        .and_then(|p| p.endpoint.take()).expect("validated transfer list");
    port.set_enabled(false);
    port.rebind(None);
    port
}

/// A fresh wrapper for a port held by a native subsystem.
pub(crate) fn adopt_port(vm: &mut Vm, h: &mut WebHost, id: PortId) -> JsValue {
    let owner = message_owner(vm, h);
    adopt_owned(vm, h, id, owner)
}

/// A fresh wrapper for the port of a page-wide native subsystem: the top-level document owns
/// it, so the subsystem outlives any frame that first used it.
pub(crate) fn adopt_host_port(vm: &mut Vm, h: &mut WebHost, id: PortId) -> JsValue {
    let owner = FrameTask::root(h);
    adopt_owned(vm, h, id, owner)
}

fn adopt_owned(vm: &mut Vm, h: &mut WebHost, id: PortId, owner: FrameTask) -> JsValue {
    let endpoint = h.sub.wiz.msg.hub.as_ref().and_then(|hub| hub.take(id)).expect("native port");
    new_port(vm, h, endpoint, true, owner)
}

pub(crate) fn adopt_transfer(vm: &mut Vm, h: &mut WebHost, endpoint: Arc<PortEndpoint>) -> JsValue {
    let owner = message_owner(vm, h);
    new_port(vm, h, endpoint, true, owner)
}

/// Release wrappers already allocated when a later node fails to deserialize.
pub(crate) fn abort_transfers(h: &mut WebHost, ids: &[PortId]) {
    let m = &mut h.sub.wiz.msg;
    for id in ids {
        if let Some(tid) = m.by_port.get(id).copied() {
            if m.ports[&tid].pinned { m.forget_port(tid); }
        }
    }
}

pub(crate) fn hide_port(h: &mut WebHost, id: PortId) {
    let m = &mut h.sub.wiz.msg;
    if let Some(port) = m.by_port.get(&id).and_then(|tid| m.ports.get_mut(tid)) { port.hidden = true; }
}

/// The wrappers of `ids` for `event.ports`, no longer pinned.
pub(crate) fn take_ports(h: &mut WebHost, ids: &[PortId]) -> Vec<JsValue> {
    let m = &mut h.sub.wiz.msg;
    let mut out = Vec::with_capacity(ids.len());
    for p in ids.iter().filter_map(|id| m.by_port.get(id).copied()) {
        if let Some(p) = m.ports.get_mut(&p).filter(|p| p.pinned) {
            p.pinned = false;
            if !p.hidden { out.push(JsValue::from_obj(p.obj)); }
        }
    }
    out
}

pub(crate) fn frozen_ports(vm: &mut Vm, ports: &[JsValue]) -> JsValue {
    let list = vm.new_array(Vec::new());
    for (i, &port) in ports.iter().enumerate() {
        vm.define_value(list, Atom::from_index(i as u32).unwrap(), port, PropFlags(PropFlags::ENUMERABLE));
    }
    vm.set_array_length_writable(list, false);
    vm.set_object_extensible(list, false);
    JsValue::from_obj(list)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let m = &mut h.sub.wiz.msg;
    m.class_token = vm.register_host_class("WizHandle");
    m.channel_class = vm.register_host_class("MessageChannel");
    m.hub = Some(h.config.port_hub.clone().unwrap_or_else(PortHub::new));
    m.wake = h.config.wake.clone();
    let channel = define_interface(vm, h, "MessageChannel", "", message_channel);
    accessor(vm, channel, "port1", Some(|cx, t, _| channel_port(cx, t, 0)), None);
    accessor(vm, channel, "port2", Some(|cx, t, _| channel_port(cx, t, 1)), None);
    let port = define_interface(vm, h, "MessagePort", "EventTarget", illegal);
    method(vm, port, "postMessage", 1, port_post);
    method(vm, port, "start", 0, |cx, t, _| set_port(cx, t, true));
    method(vm, port, "close", 0, |cx, t, _| set_port(cx, t, false));
    crate::events_js::event_handlers!(vm, port, port_handler; "message", "messageerror");
    crate::frame_proxy::install_origin(vm, h);
    crate::broadcast_hub::install(vm, h);
    crate::perf_observer_js::install(vm, h);
    if h.config.wire_profile != crate::WireProfile::SafariMacOs { crate::trusted_types_js::install(vm, h); }
}

fn message_channel(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "MessageChannel")?;
    let (vm, h) = host_parts(cx)?;
    let (a, b) = PortEndpoint::pair(None, None);
    let owner = message_owner(vm, h);
    let first = new_port(vm, h, a, false, owner);
    vm.temp_roots.push(first);
    let second = new_port(vm, h, b, false, owner);
    let obj = vm.alloc_host_object(Some(proto), h.sub.wiz.msg.channel_class, 0, vec![first, second]);
    vm.temp_roots.pop();
    Ok(JsValue::from_obj(obj))
}

fn channel_port(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if dyn_id(vm, t, h.sub.wiz.msg.channel_class).is_none() {
        return Err(vm.type_error("Illegal invocation"));
    }
    Ok(crate::js_host::internal(vm, t, index))
}

fn port_handler(cx: &mut JsContext, t: JsValue, kind: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| port_tid(vm, h, t))?;
    let result = crate::events_js::idl(cx, t, kind, set)?;
    if kind == "message" && set.is_some_and(|handler| cx.vm.is_callable(handler)) {
        set_port(cx, t, true)?;
    }
    Ok(result)
}

fn port_tid(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|tid| h.sub.wiz.msg.ports.contains_key(tid))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// `start()` (and `onmessage =`) when `on`, `close()` otherwise.
fn set_port(cx: &mut JsContext, t: JsValue, on: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let tid = port_tid(vm, h, t)?;
    let m = &mut h.sub.wiz.msg;
    let port = m.ports.get_mut(&tid).unwrap();
    if on {
        if let Some(endpoint) = &port.endpoint { endpoint.set_enabled(true); }
    } else if let Some(endpoint) = port.endpoint.take() {
        m.by_port.remove(&endpoint.id);
    }
    Ok(JsValue::UNDEFINED)
}

fn transfer_member(cx: &mut JsContext, item: JsValue) -> JsResult<()> {
    if item.is_object() { Ok(()) } else { Err(cx.vm.type_error("Expected a transferable object")) }
}

/// WebIDL sequence<object>. Each member stays rooted until the native call returns,
/// even when an iterator yielded a fresh object and the message runs getters.
pub(crate) fn transfer_sequence(cx: &mut JsContext, list: JsValue) -> JsResult<Vec<JsValue>> {
    if list.is_undefined() { return Ok(Vec::new()); }
    cx.root(list);
    cx.iterable_to_list_checked(list, transfer_member)?.ok_or_else(|| cx.vm.type_error("Expected a transfer list"))
}

/// Resolve the sequence / dictionary overload without looking up @@iterator twice.
pub(crate) fn transfer_arg(cx: &mut JsContext, second: JsValue) -> JsResult<Vec<JsValue>> {
    if second.is_nullish() { return Ok(Vec::new()); }
    if !second.is_object() { return Err(cx.vm.type_error("Expected a transfer list or options")); }
    if let Some(items) = cx.iterable_to_list_checked(second, transfer_member)? { return Ok(items); }
    let list = prop(cx, second, "transfer")?;
    transfer_sequence(cx, list)
}

fn port_post(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (tid, id) = with_host(cx, |vm, h| {
        let tid = port_tid(vm, h, t)?;
        Ok((tid, h.sub.wiz.msg.ports[&tid].endpoint.as_ref().map(|p| p.id)))
    })?;
    if a.is_empty() { return Err(cx.vm.type_error("postMessage requires at least 1 argument")); }
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize_transfers(cx, a[0], &transfer, id)?;
    let (_, h) = host_parts(cx)?;
    // A getter in the message may have closed or transferred the sender.
    if let Some(endpoint) = h.sub.wiz.msg.ports.get(&tid).filter(|p| h.frame_task_live(p.owner)).and_then(|p| p.endpoint.as_ref()) {
        endpoint.post(PortEnvelope::new(payload, String::new()));
    }
    Ok(JsValue::UNDEFINED)
}

impl PageSession {
    /// The lane's turn: port messages, then broadcasts, then performance observer callbacks.
    pub(crate) fn step_wiz(&mut self, events: &mut Events) {
        let doc = self.document;
        // A task can post its continuation to the same port to yield. Leave
        // new posts for the next turn so timers and input get a chance to run.
        let before = NEXT_PORT_MESSAGE.load(Ordering::Relaxed);
        for _ in 0..MAX_PORT_TASKS_PER_TURN {
            let Some((obj, owner, env)) = self.host.sub.wiz.msg.pop_earliest(before) else { break };
            if !self.host.frame_task_live(owner) { continue; }
            self.deliver_in_realm(obj, owner, &env.origin, events, |cx| deserialize_message(cx, env.payload));
            if self.document != doc { return; }
            // Return to the event loop between tasks when a frame is requested.
            // A ready port keeps the next wake immediate, even between display ticks.
            if !self.host.raf_queue.is_empty() && !self.host.is_hidden(self.host.page.doc)
                && !self.host.sub.view_transitions.holds_frames()
            {
                break;
            }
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
    /// `MessageEvent` dispatched (`messageerror` when it cannot be), then a microtask checkpoint.
    pub(crate) fn deliver_message(&mut self, target: ObjId, payload: WirePayload, origin: &str, events: &mut Events) {
        self.deliver_in_realm(target, FrameTask::root(&self.host), origin, events, |cx| deserialize_message(cx, payload));
    }

    pub(crate) fn deliver_in_realm(&mut self, target: ObjId, owner: FrameTask, origin: &str, events: &mut Events,
        decode: impl FnOnce(&mut JsContext) -> JsResult<(&'static str, JsValue, Vec<JsValue>)>) {
        let started = Instant::now();
        if !self.invoke_callback(|cx| {
            cx.root(JsValue::from_obj(target));
            crate::frames::with_frame(cx, Some(owner.frame), |cx| {
                let (kind, data, ports) = decode(cx)?;
                let ev = with_host(cx, |vm, h| {
                    let (_, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new(kind, false, false, JsValue::NULL));
                    let o = ev.as_obj().unwrap();
                    field(vm, o, "data", data);
                    let origin = vm.new_string(origin);
                    field(vm, o, "origin", origin);
                    let empty = vm.new_string("");
                    field(vm, o, "lastEventId", empty);
                    field(vm, o, "source", JsValue::NULL);
                    let ports = frozen_ports(vm, &ports);
                    field(vm, o, "ports", ports);
                    Ok(ev)
                })?;
                cx.root(ev);
                crate::events_js::dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
            })
        }) { return; }
        self.microtasks_in(owner.frame, events);
        crate::perf_observer_js::note_task(&mut self.host, started);
    }
}

#[test]
fn script_post_mark_and_discard_use_the_owned_endpoints() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let hub = PortHub::new();
    let config = crate::RuntimeConfig { port_hub: Some(hub.clone()), ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(1., 1.), config, makepad_web_net::MockTransport::default());
    let url = "https://messages.example/";
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: String::new() }, &mut FixedTextMeasurer);
    let source = r#"
        const link = new MessageChannel();
        const moved = new MessageChannel();
        moved.port1.start();
        link.port1.postMessage(0, [moved.port2]);
        link.port2.close();
    "#;
    page.js.as_mut().unwrap().eval_with_host(source, url, &mut page.host).unwrap();
    page.collect_garbage();
    let ports = &page.host.sub.wiz.msg.ports;
    assert_eq!(ports.values().filter(|p| p.endpoint.is_some()).count(), 2);
    assert!(ports.values().filter_map(|p| p.endpoint.as_ref()).all(|e| e.peer.upgrade().is_none()));
    assert!(hub.handles.iter().all(|shard| shard.read().unwrap().is_empty()));
}
