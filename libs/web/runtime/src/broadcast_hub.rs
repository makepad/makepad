//! `BroadcastChannel` (HTML §9.5): same-origin fan-out between documents, frames and tabs.
//!
//! Each channel caches its own topic and inbox. A post takes a snapshot of just
//! that topic, then shares one graph between listeners. Only opening and closing
//! subscriptions change the directory and copy the topic's subscriber list.
use crate::frames::FrameTask;
use crate::js_host::{accessor, method, host_parts, with_host, WebHost};
use crate::messaging_js::{new_proto, new_target, Inbox, Owner, MAX_PORT_TASKS_PER_TURN};
use crate::session::{Events, PageSession};
use crate::structured_wire::{serialize_with_transfer, WirePayload};
use crate::WakeFn;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_net::{origin::StorageKey, Origin};
pub use makepad_web_net::Origin as BroadcastOriginKey;
use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

const BC_QUEUE_WARNING: usize = 1024;

struct Broadcast {
    seq: u64,
    origin: Arc<str>,
    payload: Arc<WirePayload>,
}

struct BcSubscriber {
    id: u64,
    messages: Inbox<Arc<Broadcast>>,
    wake: Option<WakeFn>,
}

type Topic = RwLock<Arc<[Arc<BcSubscriber>]>>;

struct Subscription {
    key: (StorageKey, String),
    topic: Arc<Topic>,
    receiver: Arc<BcSubscriber>,
    origin: Arc<str>,
}

#[derive(Default)]
struct Directory {
    topics: HashMap<(StorageKey, String), Arc<Topic>>,
    subscriptions: HashMap<u64, Arc<Subscription>>,
}

const SHARDS: usize = 32;

#[derive(Default)]
pub struct BroadcastHub {
    shards: [RwLock<Directory>; SHARDS],
    next_sub: AtomicU64,
    next_message: AtomicU64,
}

impl BroadcastHub {
    pub fn new() -> Arc<Self> { Arc::default() }

    pub fn subscribe(&self, origin: &Origin, name: &str, wake: Option<WakeFn>) -> Result<u64, &'static str> {
        Ok(self.join(origin.into(), name, wake)?.receiver.id)
    }

    fn join(&self, key: StorageKey, name: &str, wake: Option<WakeFn>) -> Result<Arc<Subscription>, &'static str> {
        let origin = key.origin().to_string().into();
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        let index = hash.finish() as usize % SHARDS;
        let mut directory = self.shards[index].write().unwrap_or_else(|e| e.into_inner());
        let id = (self.next_sub.fetch_add(1, Ordering::Relaxed) + 1) * SHARDS as u64 + index as u64;
        let key = (key, name.to_owned());
        let topic = directory.topics.entry(key.clone()).or_default().clone();
        let receiver = Arc::new(BcSubscriber { id, messages: Inbox::default(), wake });
        {
            let mut list = topic.write().unwrap_or_else(|e| e.into_inner());
            *list = list.iter().cloned().chain([receiver.clone()]).collect();
        }
        let sub = Arc::new(Subscription { key, topic, receiver, origin });
        directory.subscriptions.insert(id, sub.clone());
        Ok(sub)
    }

    fn lookup(&self, id: u64) -> Option<Arc<Subscription>> {
        self.shards[id as usize % SHARDS].read().unwrap_or_else(|e| e.into_inner()).subscriptions.get(&id).cloned()
    }

    pub fn unsubscribe(&self, id: u64) {
        let mut directory = self.shards[id as usize % SHARDS].write().unwrap_or_else(|e| e.into_inner());
        let Some(sub) = directory.subscriptions.remove(&id) else { return };
        let mut list = sub.topic.write().unwrap_or_else(|e| e.into_inner());
        *list = list.iter().filter(|s| s.id != id).cloned().collect();
        if list.is_empty() { directory.topics.remove(&sub.key); }
        drop(list);
        drop(directory);
    }

    /// The borrowed native API copies once to acquire ownership. JS posts move the graph.
    pub fn broadcast(&self, sender_sub: u64, origin_str: &str, payload: &WirePayload) {
        if let Some(sender) = self.lookup(sender_sub) {
            self.publish(&sender, origin_str.into(), Arc::new(payload.clone()));
        }
    }

    fn publish(&self, sender: &Subscription, origin: Arc<str>, payload: Arc<WirePayload>) {
        let subscribers = sender.topic.read().unwrap_or_else(|e| e.into_inner()).clone();
        let seq = self.next_message.fetch_add(1, Ordering::Relaxed);
        let message = Arc::new(Broadcast { seq, origin, payload });
        for sub in subscribers.iter().filter(|s| s.id != sender.receiver.id) {
            if sub.messages.push(message.clone()) == BC_QUEUE_WARNING {
                eprintln!("BroadcastChannel has {BC_QUEUE_WARNING} undelivered messages, continuing to queue");
            }
        }
        for sub in subscribers.iter().filter(|s| s.id != sender.receiver.id) {
            if let Some(wake) = &sub.wake { wake(); }
        }
    }

    pub fn drain(&self, sub_id: u64, limit: usize) -> Vec<(String, WirePayload)> {
        let Some(sub) = self.lookup(sub_id) else { return Vec::new() };
        std::iter::from_fn(|| sub.receiver.messages.pop()).take(limit)
            .map(|m| (m.origin.to_string(), (*m.payload).clone())).collect()
    }

    pub fn has_pending(&self, id: u64) -> bool {
        self.lookup(id).is_some_and(|s| s.receiver.messages.pending())
    }

    /// Kept for native clients. Inbox growth no longer discards old messages.
    pub fn take_dropped(&self, _sub_id: u64) -> usize { 0 }
}

struct LocalChannel {
    obj: ObjId,
    /// `None` once closed.
    sub: Option<Arc<Subscription>>,
    owner: FrameTask,
    name: String,
}

#[derive(Default)]
pub(crate) struct BroadcastState {
    hub: Option<Arc<BroadcastHub>>,
    wake: Option<WakeFn>,
    /// By wrapper id, which grows with creation order.
    channels: BTreeMap<u64, LocalChannel>,
}

impl BroadcastState {
    pub(crate) fn has_open(&self) -> bool { self.channels.values().any(|c| c.sub.is_some()) }

    pub(crate) fn has_pending(&self) -> bool {
        self.channels.values().filter_map(|c| c.sub.as_ref()).any(|s| s.receiver.messages.pending())
    }

    /// An open channel stays alive: a message may arrive for it at any time.
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for c in self.channels.values().filter(|c| c.sub.is_some()) { tr.mark_obj(c.obj); }
    }

    pub(crate) fn forget(&mut self, tid: u64) {
        if let Some(sub) = self.channels.remove(&tid).and_then(|c| c.sub) {
            if let Some(hub) = &self.hub { hub.unsubscribe(sub.receiver.id); }
        }
    }

    pub(crate) fn shutdown(&mut self) {
        for tid in self.channels.keys().copied().collect::<Vec<_>>() { self.forget(tid); }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let s = &mut h.sub.wiz.bc;
    s.hub = Some(h.config.broadcast_hub.clone().unwrap_or_else(BroadcastHub::new));
    s.wake = h.config.wake.clone();
    let proto = crate::messaging_js::define_constructor(vm, h, "BroadcastChannel", "EventTarget", 1, construct);
    accessor(vm, proto, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        Ok(vm.new_string(&h.sub.wiz.bc.channels[&tid].name))
    })), None);
    method(vm, proto, "postMessage", 1, post_message);
    method(vm, proto, "close", 0, |cx, t, _| with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        let s = &mut h.sub.wiz.bc;
        if let (Some(sub), Some(hub)) = (s.channels.get_mut(&tid).and_then(|c| c.sub.take()), &s.hub) { hub.unsubscribe(sub.receiver.id); }
        Ok(JsValue::UNDEFINED)
    }));
    crate::events_js::event_handlers!(vm, proto; "message", "messageerror");
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "BroadcastChannel")?;
    if a.is_empty() { return Err(cx.vm.type_error("BroadcastChannel requires a name")); }
    let name = cx.to_string(a[0])?.to_string();
    let (vm, h) = host_parts(cx)?;
    let s = &h.sub.wiz.bc;
    let Some(hub) = &s.hub else { return Err(vm.type_error("BroadcastChannel is unavailable")) };
    let owner = crate::messaging_js::message_owner(vm, h);
    let origin = match owner.doc {
        Some(doc) if owner.frame != crate::frame_proxy::caller_context(vm, h) => h.document_origin(doc),
        _ => crate::idb_js::caller_origin(vm, h),
    };
    let key = match &origin {
        Origin::Opaque(_) => StorageKey::from(&origin),
        _ => h.storage_key(&origin)
            .ok_or_else(|| h.dom_exception(vm, "SecurityError", "BroadcastChannel storage access denied"))?,
    };
    let sub = match hub.join(key, &name, s.wake.clone()) {
        Ok(sub) => sub,
        Err(e) => return Err(h.dom_exception(vm, "QuotaExceededError", e)),
    };
    let (tid, obj) = new_target(vm, h, proto, Owner::Channel);
    h.sub.wiz.bc.channels.insert(tid, LocalChannel { obj: obj.as_obj().unwrap(), sub: Some(sub), owner, name });
    Ok(obj)
}

fn channel_tid(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<u64> {
    h.try_id(vm, t, crate::js_host::HostClass::EventTargetObj).filter(|tid| h.sub.wiz.bc.channels.contains_key(tid))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

fn post_message(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("postMessage requires a message")); }
    let tid = with_host(cx, |vm, h| {
        let tid = channel_tid(vm, h, t)?;
        let channel = &h.sub.wiz.bc.channels[&tid];
        if !h.frame_task_live(channel.owner) { return Ok(None); }
        if channel.sub.is_none() { return Err(h.dom_exception(vm, "InvalidStateError", "BroadcastChannel is closed")); }
        Ok(Some(tid))
    })?;
    let Some(tid) = tid else { return Ok(JsValue::UNDEFINED) };
    let payload = serialize_with_transfer(cx, a[0], JsValue::UNDEFINED, None)?;
    let (_, h) = host_parts(cx)?;
    let s = &h.sub.wiz.bc;
    if let Some(channel) = s.channels.get(&tid).filter(|c| h.frame_task_live(c.owner)) {
        if let (Some(hub), Some(sub)) = (&s.hub, &channel.sub) {
            hub.publish(sub, sub.origin.clone(), Arc::new(payload));
        }
    }
    Ok(JsValue::UNDEFINED)
}

impl PageSession {
    /// Oldest first, breaking ties by creation order. Recheck after each callback
    /// because it may close another channel or navigate a frame.
    pub(crate) fn step_broadcast(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..MAX_PORT_TASKS_PER_TURN {
            let next = self.host.sub.wiz.bc.channels.values().filter_map(|c| {
                let queue = &c.sub.as_ref()?.receiver.messages;
                Some((queue.peek(|m| m.seq)?, c, queue))
            }).min_by_key(|e| e.0);
            let Some((_, channel, queue)) = next else { break };
            let Some(message) = queue.pop() else { break };
            if !self.host.frame_task_live(channel.owner) { continue; }
            self.deliver_in_realm(channel.obj, channel.owner, &message.origin, events,
                |cx| crate::structured_wire::deserialize_broadcast(cx, &message.payload));
            if self.document != doc || self.task_slice_spent() { return; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structured_wire::{WireNode, WireValue};

    #[test]
    fn subscriptions_do_not_fail_at_a_fixed_origin_count() {
        let hub = BroadcastHub::new();
        let origin = makepad_web_net::Url::parse("https://channel.example/").unwrap().origin();
        let ids: Vec<_> = (0..300).map(|i| hub.subscribe(&origin, &i.to_string(), None).unwrap()).collect();
        for id in ids { hub.unsubscribe(id); }
        assert!(hub.shards.iter().all(|d| d.read().unwrap().topics.is_empty()));
    }

    #[test]
    fn one_graph_per_broadcast_and_no_cross_partition_delivery() {
        let hub = BroadcastHub::new();
        let origin = makepad_web_net::Url::parse("https://channel.example/").unwrap().origin();
        let sender = hub.subscribe(&origin, "test", None).unwrap();
        let a = hub.subscribe(&origin, "test", None).unwrap();
        let b = hub.subscribe(&origin, "test", None).unwrap();
        let top = makepad_web_net::Url::parse("https://other.example/").unwrap().origin();
        let key = StorageKey::from_origins(&top, &origin).unwrap();
        let other = hub.join(key.clone(), "test", None).unwrap();
        let sibling = hub.join(StorageKey::parse(&key.to_string()).unwrap(), "test", None).unwrap();
        let unrelated = hub.subscribe(&Origin::opaque(), "test", None).unwrap();
        let sender = hub.lookup(sender).unwrap();
        let graph = Arc::new(WirePayload { root: WireValue::NodeRef(0), nodes: vec![WireNode::ArrayBuffer(vec![3; 1024])],
            ports: Vec::new(), stream_ports: 0 });
        hub.publish(&sender, sender.origin.clone(), graph.clone());
        for sub in [a, b] {
            let message = hub.lookup(sub).unwrap().receiver.messages.pop().unwrap();
            assert!(Arc::ptr_eq(&message.payload, &graph));
        }
        assert!(!other.receiver.messages.pending());
        assert!(!sibling.receiver.messages.pending());
        hub.publish(&other, other.origin.clone(), graph);
        assert!(sibling.receiver.messages.pending());
        assert!(!hub.has_pending(a) && !hub.has_pending(b));
        assert!(!hub.has_pending(unrelated));
        assert!(!sender.receiver.messages.pending());
    }
}
