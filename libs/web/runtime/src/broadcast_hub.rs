//! `BroadcastChannel` (HTML §9.5): same-origin fan-out between documents, frames and tabs.
//!
//! The [`BroadcastHub`] is shared by every tab of a profile (`RuntimeConfig::broadcast_hub`).
//! Subscribers are keyed by (origin, channel name); an opaque origin is keyed by its own unique
//! id, so a sandboxed frame or a `data:` page can neither hear nor reach any other document.
//! Each subscriber has its own bounded queue; a sender never hears itself.
//!
//! Cost: a broadcast clones the payload once per listening subscriber under one lock; a turn
//! drains at most `MAX_PORT_TASKS_PER_TURN` messages for the document, in channel creation order.
use crate::js_host::{accessor, arg, method, with_host, WebHost};
use crate::messaging_js::{define_interface, new_proto, new_target, Owner, MAX_PORT_TASKS_PER_TURN};
use crate::session::{Events, PageSession};
use crate::structured_wire::{serialize_with_transfer, WirePayload};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_net::Origin;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const MAX_BC_SUBSCRIBERS_PER_ORIGIN: usize = 256;
pub const MAX_BC_QUEUE: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum BroadcastOriginKey {
    Tuple { scheme: String, host: String, port: u16 },
    Opaque(u64),
}

impl BroadcastOriginKey {
    fn of(origin: &Origin) -> Self {
        match origin {
            Origin::Tuple { scheme, host, port } => Self::Tuple { scheme: scheme.clone(), host: host.clone(), port: *port },
            Origin::Opaque(id) => Self::Opaque(*id),
        }
    }
}

struct Subscriber {
    key: (BroadcastOriginKey, String),
    queue: VecDeque<(String, WirePayload)>,
    dropped: usize,
    wake: Option<WakeFn>,
}

#[derive(Default)]
struct BroadcastHubInner {
    subs: HashMap<u64, Subscriber>,
    per_origin: HashMap<BroadcastOriginKey, usize>,
}

#[derive(Default)]
pub struct BroadcastHub {
    inner: Mutex<BroadcastHubInner>,
    next_sub: AtomicU64,
}

impl BroadcastHub {
    pub fn new() -> Arc<Self> { Arc::default() }

    fn lock(&self) -> MutexGuard<'_, BroadcastHubInner> { self.inner.lock().unwrap_or_else(|e| e.into_inner()) }

    pub fn subscribe(&self, origin: &Origin, name: &str, wake: Option<WakeFn>) -> Result<u64, &'static str> {
        let key = BroadcastOriginKey::of(origin);
        let mut g = self.lock();
        let count = g.per_origin.entry(key.clone()).or_default();
        if *count >= MAX_BC_SUBSCRIBERS_PER_ORIGIN { return Err("Too many BroadcastChannels for this origin"); }
        *count += 1;
        let id = self.next_sub.fetch_add(1, Ordering::Relaxed) + 1;
        g.subs.insert(id, Subscriber { key: (key, name.to_string()), queue: VecDeque::new(), dropped: 0, wake });
        Ok(id)
    }

    pub fn unsubscribe(&self, sub_id: u64) {
        let mut g = self.lock();
        let Some(sub) = g.subs.remove(&sub_id) else { return };
        if let Some(count) = g.per_origin.get_mut(&sub.key.0) {
            *count = count.saturating_sub(1);
            if *count == 0 { g.per_origin.remove(&sub.key.0); }
        }
    }

    /// Queues `payload` for every other subscriber of the sender's origin and name.
    pub fn broadcast(&self, sender_sub: u64, origin_str: &str, payload: &WirePayload) {
        let wakes: Vec<WakeFn> = {
            let mut g = self.lock();
            let Some(key) = g.subs.get(&sender_sub).map(|s| s.key.clone()) else { return };
            g.subs.iter_mut().filter(|(id, s)| **id != sender_sub && s.key == key).filter_map(|(_, s)| {
                if s.queue.len() >= MAX_BC_QUEUE {
                    s.queue.pop_front();
                    s.dropped += 1;
                }
                s.queue.push_back((origin_str.to_string(), payload.clone()));
                s.wake.clone()
            }).collect()
        };
        for wake in wakes { wake(); }
    }

    pub fn drain(&self, sub_id: u64, limit: usize) -> Vec<(String, WirePayload)> {
        let mut g = self.lock();
        let Some(sub) = g.subs.get_mut(&sub_id) else { return Vec::new() };
        let n = limit.min(sub.queue.len());
        sub.queue.drain(..n).collect()
    }

    pub fn has_pending(&self, sub_id: u64) -> bool {
        self.lock().subs.get(&sub_id).is_some_and(|s| !s.queue.is_empty())
    }

    /// Messages dropped at `sub_id` because its queue was full, since the last call.
    pub fn take_dropped(&self, sub_id: u64) -> usize {
        self.lock().subs.get_mut(&sub_id).map_or(0, |s| std::mem::take(&mut s.dropped))
    }
}

struct LocalChannel {
    obj: ObjId,
    /// `None` once closed.
    sub: Option<u64>,
    name: String,
}

#[derive(Default)]
pub(crate) struct BroadcastState {
    hub: Option<Arc<BroadcastHub>>,
    origin: Option<Origin>,
    origin_str: String,
    wake: Option<WakeFn>,
    /// By wrapper id, which grows with creation order.
    channels: BTreeMap<u64, LocalChannel>,
}

impl BroadcastState {
    pub(crate) fn has_pending(&self) -> bool {
        let Some(hub) = &self.hub else { return false };
        self.channels.values().filter_map(|c| c.sub).any(|s| hub.has_pending(s))
    }

    /// An open channel stays alive: a message may arrive for it at any time.
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for c in self.channels.values().filter(|c| c.sub.is_some()) { tr.mark_obj(c.obj); }
    }

    pub(crate) fn forget(&mut self, tid: u64) {
        if let Some(sub) = self.channels.remove(&tid).and_then(|c| c.sub) {
            if let Some(hub) = &self.hub { hub.unsubscribe(sub); }
        }
    }

    pub(crate) fn shutdown(&mut self) {
        for tid in self.channels.keys().copied().collect::<Vec<_>>() { self.forget(tid); }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let s = &mut h.sub.wiz.bc;
    s.hub = Some(h.config.broadcast_hub.clone().unwrap_or_else(BroadcastHub::new));
    s.origin_str = h.page.origin.to_string();
    s.origin = Some(h.page.origin.clone());
    s.wake = h.config.wake.clone();
    let proto = define_interface(vm, h, "BroadcastChannel", "EventTarget", construct);
    accessor(vm, proto, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        Ok(vm.new_string(&h.sub.wiz.bc.channels[&tid].name))
    })), None);
    method(vm, proto, "postMessage", 1, post_message);
    method(vm, proto, "close", 0, |cx, t, _| with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        let s = &mut h.sub.wiz.bc;
        if let (Some(sub), Some(hub)) = (s.channels.get_mut(&tid).and_then(|c| c.sub.take()), &s.hub) { hub.unsubscribe(sub); }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, proto, "onmessageerror", Some(|cx, t, _| crate::events_js::idl(cx, t, "messageerror", None)),
        Some(|cx, t, a| crate::events_js::idl(cx, t, "messageerror", Some(arg(a, 0)))));
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "BroadcastChannel")?;
    if a.is_empty() { return Err(cx.vm.type_error("BroadcastChannel requires a name")); }
    let name = cx.to_string(a[0])?.to_string();
    with_host(cx, |vm, h| {
        let s = &h.sub.wiz.bc;
        let (Some(hub), Some(origin)) = (s.hub.clone(), s.origin.clone()) else { return Err(vm.type_error("BroadcastChannel is unavailable")) };
        let sub = match hub.subscribe(&origin, &name, s.wake.clone()) {
            Ok(sub) => sub,
            Err(e) => return Err(h.dom_exception(vm, "QuotaExceededError", e)),
        };
        let (tid, obj) = new_target(vm, h, proto, Owner::Channel);
        h.sub.wiz.bc.channels.insert(tid, LocalChannel { obj: obj.as_obj().unwrap(), sub: Some(sub), name });
        Ok(obj)
    })
}

fn channel_tid(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, crate::js_host::HostClass::EventTargetObj).filter(|tid| h.sub.wiz.bc.channels.contains_key(tid))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn post_message(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("postMessage requires a message")); }
    let sub = with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        h.sub.wiz.bc.channels[&tid].sub.ok_or_else(|| h.dom_exception(vm, "InvalidStateError", "BroadcastChannel is closed"))
    })?;
    let payload = serialize_with_transfer(cx, a[0], JsValue::UNDEFINED, None)?;
    with_host(cx, |_, h| {
        let s = &h.sub.wiz.bc;
        if let Some(hub) = &s.hub { hub.broadcast(sub, &s.origin_str, &payload); }
        Ok(JsValue::UNDEFINED)
    })
}

impl PageSession {
    /// Broadcast `message` tasks, in channel creation order; a channel closed meanwhile gets no more.
    pub(crate) fn step_broadcast(&mut self, events: &mut Events) {
        let Some(hub) = self.host.sub.wiz.bc.hub.clone() else { return };
        let doc = self.document;
        let mut budget = MAX_PORT_TASKS_PER_TURN;
        let open: Vec<(u64, ObjId, u64)> = self.host.sub.wiz.bc.channels.iter()
            .filter_map(|(&tid, c)| c.sub.map(|sub| (tid, c.obj, sub))).collect();
        for (tid, obj, sub) in open {
            if budget == 0 { break; }
            let dropped = hub.take_dropped(sub);
            if dropped > 0 {
                self.host.console(2, format!("BroadcastChannel queue was full ({MAX_BC_QUEUE}); {dropped} old message(s) dropped"));
            }
            let messages = hub.drain(sub, budget);
            budget -= messages.len();
            for (origin, payload) in messages {
                if self.host.sub.wiz.bc.channels.get(&tid).is_none_or(|c| c.sub.is_none()) { break; }
                self.deliver_message(obj, payload, &origin, events);
                if self.document != doc { return; }
            }
        }
    }
}
