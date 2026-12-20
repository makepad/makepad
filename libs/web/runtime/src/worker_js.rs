//! Dedicated and shared workers, the document's side (HTML §10.2): the `Worker` interface, the per-document
//! registry, the per-origin quota shared by a profile, and the per-turn delivery of what the
//! workers send back.
//!
//! A `Worker` is an `EventTarget` host object. While its worker runs, the registry keeps the
//! wrapper alive (the worker may still send messages); `terminate()` stops the thread at its next
//! abort check (`JsRuntime::set_abort_flag`) and drops what it had queued for the document.
//!
//! Cost: `postMessage` is one serialization and one locked push. Each turn delivers up to
//! [`MAX_WORKER_TASKS_PER_TURN`] replies, each with a microtask checkpoint; finding them is one
//! locked look per live worker.
use crate::events_js::LiveEvent;
use crate::js_host::{arg, field, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, new_proto, take_ports, transfer_arg};
use crate::session::{page_event, Events, PageSession};
use crate::worker_wire::{deserialize, serialize, wake, Mailbox, MainToWorker, WorkerPayload, WorkerToMain};
use crate::{BroadcastHub, PortHub, RuntimeConfig, WakeFn};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_net::{CredentialsMode, Url};
use makepad_web_types::PageEvent;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

pub const DEFAULT_MAX_WORKERS_PER_DOC: usize = 16;
pub const DEFAULT_MAX_WORKERS_PER_ORIGIN: usize = 32;
pub const DEFAULT_MAX_WORKER_NESTING: u8 = 4;
/// Replies a worker queues before it waits for the document to take them (it never drops one).
pub const MAX_WORKER_CHANNEL_DEPTH: usize = 4_096;
pub const MAX_WORKER_TASKS_PER_TURN: usize = 64;

/// Live workers per origin, shared by the tabs of a profile (`RuntimeConfig::worker_quota`).
pub struct OriginWorkerQuota {
    counts: Mutex<HashMap<String, usize>>,
    max_per_origin: usize,
    shared: Mutex<HashMap<SharedKey, Weak<SharedAgent>>>,
}

impl Default for OriginWorkerQuota {
    fn default() -> Self { Self { counts: Mutex::default(), shared: Mutex::default(), max_per_origin: DEFAULT_MAX_WORKERS_PER_ORIGIN } }
}

impl OriginWorkerQuota {
    pub fn new(max_per_origin: usize) -> Arc<Self> { Arc::new(Self { counts: Mutex::default(), shared: Mutex::default(), max_per_origin }) }

    fn counts(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> { self.counts.lock().unwrap_or_else(|e| e.into_inner()) }

    /// A lease on one worker of `origin_key`, or `None` at the limit.
    pub fn try_acquire(self: &Arc<Self>, origin_key: &str) -> Option<WorkerQuotaLease> {
        let mut counts = self.counts();
        let n = counts.entry(origin_key.to_string()).or_default();
        if *n >= self.max_per_origin { return None; }
        *n += 1;
        Some(WorkerQuotaLease { quota: Arc::clone(self), key: origin_key.to_string() })
    }

    /// The workers of `origin_key` whose threads still run.
    pub fn active(&self, origin_key: &str) -> usize { self.counts().get(origin_key).copied().unwrap_or(0) }
}

/// One worker's place in its origin's quota; given back when its thread ends.
pub struct WorkerQuotaLease {
    quota: Arc<OriginWorkerQuota>,
    key: String,
}

impl Drop for WorkerQuotaLease {
    fn drop(&mut self) {
        let mut counts = self.quota.counts();
        if let Some(n) = counts.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 { counts.remove(&self.key); }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerType { Classic, Module }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerKind { Dedicated, Shared, Service }

/// Shared workers belong to a storage partition. The weak directory never owns
/// their lifetime. The last connected client drops the agent and stops its VM.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SharedKey {
    namespace: crate::StorageNamespace,
    partition: makepad_web_net::origin::StorageKey,
    url: String,
    name: String,
}

struct SharedAgent {
    link: Arc<WorkerLink>,
    kind: WorkerType,
    credentials: CredentialsMode,
    isolated: bool,
}

impl Drop for SharedAgent {
    fn drop(&mut self) { self.link.terminate(); }
}

/// The two directions between a worker and its document, and the terminate flag.
pub(crate) struct WorkerLink {
    pub to_worker: Mailbox<MainToWorker>,
    pub to_main: Mailbox<WorkerToMain>,
    pub terminate: Arc<AtomicBool>,
    pub wake_main: Option<WakeFn>,
    /// Data travels directly over MessagePorts. Only startup errors, console
    /// output and the shutdown notification need a back-channel per client.
    clients: Option<Mutex<Vec<Weak<WorkerLink>>>>,
}

impl WorkerLink {
    fn new(wake_main: Option<WakeFn>, shared: bool) -> Arc<Self> {
        Arc::new(Self {
            to_worker: Mailbox::default(), to_main: Mailbox::default(),
            terminate: Arc::default(), wake_main, clients: shared.then(Mutex::default),
        })
    }

    fn attach(&self, client: &Arc<WorkerLink>) -> bool {
        let Some(clients) = &self.clients else { return false };
        let mut clients = clients.lock().unwrap_or_else(|e| e.into_inner());
        if self.terminate.load(Ordering::Acquire) { return false; }
        clients.retain(|c| c.strong_count() > 0);
        clients.push(Arc::downgrade(client));
        true
    }

    /// From the worker thread: queues `msg` for the document, waiting while its queue is full.
    pub fn send_to_main(&self, msg: WorkerToMain) {
        if let Some(clients) = &self.clients {
            if matches!(msg, WorkerToMain::Closed) { self.terminate.store(true, Ordering::Release); }
            let recipients: Vec<_> = clients.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).collect();
            for client in recipients {
                match &msg {
                    WorkerToMain::Error { message, filename, lineno, colno } => client.send_to_main(WorkerToMain::Error {
                        message: message.clone(), filename: filename.clone(), lineno: *lineno, colno: *colno,
                    }),
                    WorkerToMain::Closed => client.send_to_main(WorkerToMain::Closed),
                    WorkerToMain::Console { .. } => { client.send_to_main(msg); break; }
                    WorkerToMain::Message(_) => unreachable!("a shared worker uses a port"),
                }
            }
            return;
        }
        self.to_main.wait_room(MAX_WORKER_CHANNEL_DEPTH, &self.terminate);
        if self.terminate.load(Ordering::Acquire) { return; }
        self.to_main.push(msg);
        wake(&self.wake_main);
    }

    /// `worker.terminate()`: the thread stops at its next abort check or wait.
    pub fn terminate(&self) {
        self.terminate.store(true, Ordering::Release);
        self.to_main.clear();
        self.to_worker.push(MainToWorker::Terminate);
    }
}

/// What a worker's realm knows about itself (`RuntimeConfig::worker_scope`); `None` in a document.
pub struct WorkerScope {
    pub(crate) link: Arc<WorkerLink>,
    pub(crate) name: String,
    pub(crate) kind: WorkerKind,
    pub(crate) worker_type: WorkerType,
    pub(crate) script_url: Url,
    pub(crate) credentials: CredentialsMode,
    pub(crate) nesting: u8,
    /// True when this worker's agent cluster is cross-origin isolated (governs `SharedArrayBuffer`).
    pub(crate) cross_origin_isolated: bool,
    /// The creating realm's `isSecureContext`, which the worker inherits: a `blob:` script URL
    /// says nothing of its own.
    pub(crate) secure_context: bool,
    /// `self.close()` was called: the event loop ends after this task.
    pub(crate) closing: AtomicBool,
}

impl WorkerScope {
    /// Install worker-only bindings during bootstrap, including the worker
    /// navigator, storage and script cancellation hooks, before evaluating a SW.
    pub(crate) fn service(script_url: Url, terminate: Arc<AtomicBool>) -> Arc<Self> {
        let link = Arc::new(WorkerLink {
            to_worker: Mailbox::default(), to_main: Mailbox::default(), terminate, wake_main: None, clients: None,
        });
        Arc::new(Self {
            link, name: String::new(), kind: WorkerKind::Service, worker_type: WorkerType::Classic,
            script_url, credentials: CredentialsMode::SameOrigin, nesting: 0, cross_origin_isolated: false,
            secure_context: true, closing: AtomicBool::new(false),
        })
    }
}

/// Everything a worker thread starts from.
pub(crate) struct WorkerSpawnSpec {
    /// The creator's time when it made the worker.
    pub created_ms: f64,
    pub timezone: Option<String>,
    pub id: u64,
    pub scope: Arc<WorkerScope>,
    pub fetch_client: crate::fetch_worker::WorkerFetchClient,
    pub config: RuntimeConfig,
    pub quota_lease: WorkerQuotaLease,
}

struct WorkerEntry {
    obj: ObjId,
    link: Arc<WorkerLink>,
    allow_shared: bool,
    shared: Option<Arc<SharedAgent>>,
}

impl Drop for WorkerEntry {
    fn drop(&mut self) { self.link.terminate(); }
}

pub(crate) enum Connection {
    Local(u64),
    Remote(Weak<WorkerLink>),
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct WorkersState {
    entries: BTreeMap<u64, WorkerEntry>,
    quota: Option<Arc<OriginWorkerQuota>>,
    connections: HashMap<u64, Connection>,
    wake: Option<WakeFn>,
    next_id: u64,
    last_served: u64,
}

impl WorkersState {
    pub(crate) fn has_open(&self) -> bool { !self.entries.is_empty() }

    /// The wrappers are `EventTargetObj`s; the lane registers no class of its own.
    pub(crate) fn owns_class(&self, _: HostClassId) -> bool { false }
    pub(crate) fn trace_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, _: HostClassId, _: u64) {}

    /// A running worker keeps its `Worker` object alive.
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for e in self.entries.values() { tr.mark_obj(e.obj); }
    }

    pub(crate) fn has_pending_work(&self) -> bool { self.entries.values().any(|e| !e.link.to_main.is_empty()) }

    pub(crate) fn next_wakeup(&self) -> Option<Duration> { self.has_pending_work().then_some(Duration::ZERO) }

    /// Terminates every worker of the document; idempotent.
    pub(crate) fn shutdown(&mut self) {
        self.connections.clear();
        self.entries.clear();
    }

    /// Sends the live JIT toggle to every running dedicated worker of the document.
    pub(crate) fn set_jit_enabled(&self, enabled: bool) {
        for e in self.entries.values() {
            let link = e.shared.as_ref().map_or(&e.link, |a| &a.link);
            link.to_worker.push(MainToWorker::SetJitEnabled(enabled));
        }
    }
}

/// Before the Wiz lane installs: a document with workers needs its port and broadcast hubs in
/// its configuration, so the workers it starts share them.
pub(crate) fn prepare(h: &mut WebHost) {
    h.config.port_hub.get_or_insert_with(PortHub::new);
    h.config.broadcast_hub.get_or_insert_with(BroadcastHub::new);
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let w = &mut h.sub.workers;
    w.quota = Some(h.config.worker_quota.clone().unwrap_or_else(|| h.config.shared_sw_registry.shared.worker_quota.clone()));
    w.wake = h.config.wake.clone();
    let proto = define_interface(vm, h, "SharedWorker", "EventTarget", |cx, _, a| construct(cx, a, true));
    crate::events_js::event_handlers!(vm, proto; "error");
    let proto = define_interface(vm, h, "Worker", "EventTarget", |cx, _, a| construct(cx, a, false));
    method(vm, proto, "postMessage", 1, worker_post);
    method(vm, proto, "terminate", 0, |cx, t, _| with_host(cx, |vm, h| {
        if let Some(tid) = worker_tid(vm, h, t) { h.sub.workers.entries.remove(&tid); }
        Ok(JsValue::UNDEFINED)
    }));
    crate::events_js::event_handlers!(vm, proto; "message", "messageerror", "error");
    if let Some(scope) = h.config.worker_scope.clone() { crate::worker_scope::install(vm, h, &scope); }
}

fn worker_tid(vm: &Vm, h: &WebHost, t: JsValue) -> Option<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|tid| h.sub.workers.entries.get(tid).is_some_and(|e| e.shared.is_none()))
}

fn security_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "SecurityError", message)))
}

/// `new Worker(scriptURL, { type, name, credentials })`.
fn construct(cx: &mut JsContext, a: &[JsValue], shared: bool) -> JsResult<JsValue> {
    let proto = new_proto(cx, if shared { "SharedWorker" } else { "Worker" })?;
    let raw = crate::trusted_types_js::verify_trusted_sink(cx, crate::trusted_types_js::TrustedKind::ScriptUrl, arg(a, 0), "Worker constructor")?;
    let opts = arg(a, 1);
    let (mut worker_type, mut name, mut credentials) = (WorkerType::Classic, String::new(), CredentialsMode::SameOrigin);
    if opts.is_object() {
        let (t, n, c) = (prop(cx, opts, "type")?, prop(cx, opts, "name")?, prop(cx, opts, "credentials")?);
        if !t.is_undefined() {
            worker_type = match &*cx.to_string(t)?.to_string() {
                "classic" => WorkerType::Classic, "module" => WorkerType::Module,
                other => return Err(cx.vm.type_error(&format!("Unknown worker type '{other}'"))),
            };
        }
        if !n.is_undefined() { name = cx.to_string(n)?.to_string(); }
        if !c.is_undefined() {
            credentials = match &*cx.to_string(c)?.to_string() {
                "omit" => CredentialsMode::Omit, "same-origin" => CredentialsMode::SameOrigin, "include" => CredentialsMode::Include,
                other => return Err(cx.vm.type_error(&format!("Unknown credentials mode '{other}'"))),
            };
        }
    }
    if shared && !opts.is_object() && !opts.is_undefined() { name = cx.to_string(opts)?.to_string(); }
    // The script URL resolves against the calling document's base: a frame's own, not the page's.
    let url = with_host(cx, |vm, h| {
        let base = match crate::frames_nav::caller_doc(vm, h).filter(|&doc| doc != h.page.doc) {
            Some(doc) => h.document_base(doc),
            None => h.page.base.clone(),
        };
        Ok(Url::parse_with_base(&raw, &base).ok())
    })?;
    let Some(url) = url else {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", &format!("Invalid worker URL '{raw}'"))));
    };
    // Scheme policy: same origin as the document that asks, a blob of that origin, data: in an
    // opaque origin. Local files are of no origin, so no document has workers from them.
    let origin = with_host(cx, |vm, h| Ok(crate::frames_nav::realm_origin(vm, h)))?;
    let same = url.origin().same_origin(&origin);
    let allow_shared = match url.scheme() {
        "http" | "https" | "blob" if same => true,
        "data" if !shared => false,
        _ => return security_error(cx, &format!("A worker of this document cannot be loaded from '{url}'")),
    };
    let (vm, h) = host_parts(cx)?;
    let nesting = h.config.worker_scope.as_ref().map_or(0, |s| s.nesting) + 1;
    if nesting > DEFAULT_MAX_WORKER_NESTING || h.sub.workers.entries.len() >= h.config.max_workers_per_document {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers in this document"));
    }
    let quota = h.sub.workers.quota.get_or_insert_with(Default::default).clone();
    let secure_context = crate::window_attributes::value(vm, h, vm.global, "isSecureContext")
        .is_some_and(|v| vm.truthy(v));
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    h.settle_meta_policies(doc);
    let allowed = h.csp_allows_request(doc, &crate::csp::Request::new(&url, crate::csp::Destination::Worker), Some(vm));
    let parent_isolated = h.config.worker_scope.as_ref()
        .map_or_else(|| h.page.cross_origin_isolated(), |s| s.cross_origin_isolated);
    let cross_origin_isolated = allow_shared && parent_isolated;
    let allow_shared = cross_origin_isolated;
    let client = WorkerLink::new(h.sub.workers.wake.clone(), false);
    let mut agent = None;
    if allowed {
        let start = |vm: &mut Vm, h: &mut WebHost, link: Arc<WorkerLink>| -> JsResult<()> {
            let Some(quota_lease) = quota.try_acquire(&origin.to_string()) else {
                return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers for this origin"));
            };
            h.sub.workers.next_id += 1;
            let kind = if shared { WorkerKind::Shared } else { WorkerKind::Dedicated };
            let scope = Arc::new(WorkerScope { link, name: name.clone(), kind, worker_type, script_url: url.clone(),
                credentials, nesting, cross_origin_isolated, secure_context, closing: AtomicBool::new(false) });
            let budget = h.config.script_ops_budget.max(u64::MAX / 4);
            let config = RuntimeConfig {
                worker_scope: Some(scope.clone()), worker_quota: Some(quota.clone()), wake: None,
                script_ops_budget: budget, turn_ops_budget: budget, turn_time_budget: None, ..h.config.clone()
            };
            crate::worker_thread::spawn(WorkerSpawnSpec { created_ms: h.clock.date_now(), timezone: h.timezone.clone(),
                id: h.sub.workers.next_id, scope, fetch_client: h.worker.worker_client(), config, quota_lease })
                .map_err(|e| vm.type_error(&format!("Could not start the worker: {e}")))
        };
        if shared {
            let Some(partition) = h.storage_key(&origin) else {
                return Err(h.dom_exception(vm, "SecurityError", "SharedWorker storage access denied"));
            };
            let key = SharedKey { namespace: h.config.profile_id.0, partition, url: url.to_string(), name: name.clone() };
            let mut directory = quota.shared.lock().unwrap_or_else(|e| e.into_inner());
            let existing = directory.get(&key).and_then(Weak::upgrade);
            agent = Some(match existing {
                Some(agent) if agent.kind != worker_type || agent.credentials != credentials || agent.isolated != cross_origin_isolated =>
                    return Err(h.dom_exception(vm, "SecurityError", "Incompatible shared worker options")),
                Some(agent) if agent.link.attach(&client) => agent,
                _ => {
                    let link = WorkerLink::new(None, true);
                    link.attach(&client);
                    start(vm, h, link.clone())?;
                    let agent = Arc::new(SharedAgent { link, kind: worker_type, credentials, isolated: cross_origin_isolated });
                    directory.retain(|_, a| a.strong_count() > 0);
                    directory.insert(key, Arc::downgrade(&agent));
                    agent
                }
            });
        } else {
            start(vm, h, client.clone())?;
        }
    } else {
        let message = "Content-Security-Policy refused the worker".to_owned();
        client.send_to_main(WorkerToMain::Error { message, filename: String::new(), lineno: 0, colno: 0 });
        client.send_to_main(WorkerToMain::Closed);
    }
    let tid = h.fresh_id();
    h.host_event_targets.insert(tid, Vec::new());
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![]);
    if shared {
        vm.temp_roots.push(obj);
        let hub = h.config.port_hub.as_ref().expect("workers share the messaging hub");
        let (local, remote) = hub.create_entangled_pair(None, None);
        let port = crate::messaging_js::adopt_port(vm, h, local);
        crate::messaging_js::take_ports(h, &[local]);
        vm.temp_roots.push(port);
        track_connection(vm, h, port, Connection::Local(tid));
        let key = vm.atoms.intern("port");
        vm.define_value(obj.as_obj().unwrap(), key, port, makepad_js::PropFlags(makepad_js::PropFlags::ENUMERABLE));
        crate::messaging_js::adopt_port(vm, h, remote);
        crate::messaging_js::take_ports(h, &[remote]);
        let endpoint = crate::messaging_js::neuter(h, remote);
        if let Some(agent) = &agent {
            agent.link.to_worker.push(MainToWorker::Connect { port: endpoint, client: Arc::downgrade(&client) });
        }
        vm.temp_roots.pop();
        vm.temp_roots.pop();
    }
    h.sub.workers.entries.insert(tid, WorkerEntry { obj: obj.as_obj().unwrap(), link: client, allow_shared, shared: agent });
    Ok(obj)
}

pub(crate) fn track_connection(vm: &mut Vm, h: &mut WebHost, port: JsValue, connection: Connection) {
    let tid = h.try_id(vm, port, HostClass::EventTargetObj).unwrap();
    if matches!(connection, Connection::Remote(_)) {
        h.sub.workers.connections.retain(|_, entry| !matches!(entry, Connection::Remote(peer) if peer.strong_count() == 0));
    }
    h.sub.workers.connections.insert(tid, connection);
    method(vm, port.as_obj().unwrap(), "close", 0, close_connection);
}

/// Either endpoint may close. Only the client owns the shared agent lease.
fn close_connection(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let Some(port) = crate::messaging_js::port_of(cx, t)? else { return Err(cx.vm.type_error("Illegal invocation")); };
    let Some(id) = port else { return Ok(JsValue::UNDEFINED) };
    let (vm, h) = host_parts(cx)?;
    crate::messaging_js::neuter(h, id);
    if let Some(port) = h.try_id(vm, t, HostClass::EventTargetObj) {
        match h.sub.workers.connections.remove(&port) {
            Some(Connection::Local(tid)) => { h.sub.workers.entries.remove(&tid); }
            Some(Connection::Remote(client)) => if let Some(client) = client.upgrade() {
                client.send_to_main(WorkerToMain::Closed);
            },
            None => {}
        }
    }
    Ok(JsValue::UNDEFINED)
}

/// `worker.postMessage(message, transfer)` / `(message, { transfer })`.
fn worker_post(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = with_host(cx, |vm, h| Ok(worker_tid(vm, h, t).map(|tid| (tid, h.sub.workers.entries[&tid].allow_shared))))?;
    let is_worker = with_host(cx, |vm, h| Ok(h.try_id(vm, t, HostClass::EventTargetObj).is_some()))?;
    if target.is_none() && !is_worker { return Err(cx.vm.type_error("Illegal invocation")); }
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, target.is_some_and(|t| t.1))?;
    let (_, h) = host_parts(cx)?;
    // A terminated worker takes nothing; the transfer still happened (HTML).
    let Some(e) = target.and_then(|(tid, _)| h.sub.workers.entries.get(&tid)) else { return Ok(JsValue::UNDEFINED) };
    if e.link.to_worker.push(MainToWorker::Message(payload)) == MAX_WORKER_CHANNEL_DEPTH {
        h.console(2, format!("A worker has {MAX_WORKER_CHANNEL_DEPTH} messages waiting; it is not keeping up"));
    }
    Ok(JsValue::UNDEFINED)
}

impl PageSession {
    /// The lane's turn: what the document's workers sent, oldest worker first.
    pub(crate) fn step_workers(&mut self, events: &mut Events) {
        let doc = self.document;
        for _ in 0..MAX_WORKER_TASKS_PER_TURN {
            let w = &mut self.host.sub.workers;
            // Round robin from the worker after the last one served, so none starves the others.
            let next = w.entries.range(w.last_served + 1..).chain(w.entries.range(..=w.last_served))
                .find_map(|(&tid, e)| e.link.to_main.pop().map(|m| (tid, e.obj, m)));
            let Some((tid, obj, msg)) = next else { break };
            w.last_served = tid;
            match msg {
                WorkerToMain::Message(payload) => self.deliver_worker_message(obj, payload, events),
                WorkerToMain::Error { message, filename, lineno, colno } => self.worker_error(obj, message, filename, lineno, colno, events),
                WorkerToMain::Console { level, message } => page_event(events, PageEvent::Console { level, message }),
                WorkerToMain::Closed => {
                    w.connections.retain(|_, entry| !matches!(entry, Connection::Local(id) if *id == tid));
                    w.entries.remove(&tid);
                }
            }
            if self.document != doc { return; }
        }
    }

    /// One `message` task at `target` (a `Worker`, or a worker's global): the payload
    /// deserialized into this realm, a `MessageEvent` dispatched (`messageerror` when it cannot
    /// be), then a microtask checkpoint.
    pub(crate) fn deliver_worker_message(&mut self, target: ObjId, payload: WorkerPayload, events: &mut Events) {
        self.run_js_task(events, |cx| {
            let ids = payload.wire.ports.clone();
            crate::structured_wire::message_event(deserialize(cx, payload)).and_then(|(kind, data)| {
                cx.root(data);
                let ev = with_host(cx, |vm, h| {
                    let ports = take_ports(h, &ids);
                    let (_, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new(kind, false, false, JsValue::NULL));
                    let o = ev.as_obj().unwrap();
                    vm.temp_roots.push(ev);
                    field(vm, o, "data", data);
                    for key in ["origin", "lastEventId"] { let empty = vm.new_string(""); field(vm, o, key, empty); }
                    field(vm, o, "source", JsValue::NULL);
                    let ports = vm.new_array(ports);
                    field(vm, o, "ports", JsValue::from_obj(ports));
                    vm.temp_roots.pop();
                    Ok(ev)
                })?;
                cx.root(ev);
                crate::events_js::dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
            })
        });
    }

    /// An uncaught worker error: `error` at the `Worker`, then the console unless it was cancelled.
    fn worker_error(&mut self, target: ObjId, message: String, filename: String, lineno: u32, colno: u32, events: &mut Events) {
        let Some(result) = self.script_entry(|cx| {
            let ev = with_host(cx, |vm, h| {
                let mut live = LiveEvent::new("error", false, true, JsValue::NULL);
                live.trusted = true;
                let (_, ev) = h.new_event(vm, "ErrorEvent", live);
                let o = ev.as_obj().unwrap();
                vm.temp_roots.push(ev);
                let (m, f) = (vm.new_string(&message), vm.new_string(&filename));
                field(vm, o, "message", m);
                field(vm, o, "filename", f);
                field(vm, o, "lineno", JsValue::number(f64::from(lineno)));
                field(vm, o, "colno", JsValue::number(f64::from(colno)));
                field(vm, o, "error", JsValue::NULL);
                vm.temp_roots.pop();
                Ok(ev)
            })?;
            crate::events_js::dispatch(cx, JsValue::from_obj(target), ev)
        }) else { return };
        match result {
            Ok(true) => page_event(events, PageEvent::Console { level: 3, message: format!("Uncaught (in worker) {message}") }),
            Ok(false) => {}
            Err(e) => self.report_error(e),
        }
        self.microtasks(events);
    }
}
