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
use crate::events_js::MessageFields;
use crate::js_host::{arg, method, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_constructor, new_proto, take_ports, transfer_arg};
use crate::session::{page_event, Events, PageSession};
use crate::worker_wire::{deserialize, serialize, wake, Mailbox, MainToWorker, WorkerPayload, WorkerToMain};
use crate::{BroadcastHub, PortHub, RuntimeConfig, WakeFn};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_net::{CredentialsMode, FetchMetadata, Origin, RequestDestination, Url};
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
    extended_lifetime: bool,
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
            // Stop accepting clients before taking the snapshot for a terminal notification.
            if matches!(msg, WorkerToMain::Closed | WorkerToMain::ConnectionFailed) { self.terminate.store(true, Ordering::Release); }
            let recipients: Vec<_> = clients.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).collect();
            for client in recipients {
                match &msg {
                    WorkerToMain::ConnectionFailed => {
                        client.send_to_main(WorkerToMain::ConnectionFailed);
                        client.send_to_main(WorkerToMain::Closed);
                    }
                    WorkerToMain::Closed => client.send_to_main(WorkerToMain::Closed),
                    WorkerToMain::Console { .. } => { client.send_to_main(msg); break; }
                    WorkerToMain::Error { .. } | WorkerToMain::PolicyViolation { .. } | WorkerToMain::Message(_) =>
                        unreachable!("a shared worker uses a port"),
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

/// The outside settings used by the initial worker fetch and its static module graph.
pub(crate) struct WorkerCreator {
    pub origin: Origin,
    pub partition: Option<makepad_web_net::origin::StorageKey>,
    pub meta: FetchMetadata,
    pub csp: Arc<crate::csp::Csp>,
    owner: Weak<WorkerLink>,
}

impl WorkerCreator {
    /// Only the settings object that started the fetch receives its policy reports.
    pub(crate) fn allows_script(&self, url: &Url, redirected_to: Option<&Url>) -> bool {
        use crate::csp::{Destination, Request};
        self.csp.check_request(&Request { redirected_to, ..Request::new(url, Destination::Worker) }, |policy| {
            if let Some(owner) = self.owner.upgrade() {
                owner.send_to_main(WorkerToMain::PolicyViolation {
                    policy: policy.clone(), url: Box::new(url.clone()), redirected_to: redirected_to.cloned().map(Box::new),
                });
            }
        })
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
    pub(crate) creator: Option<WorkerCreator>,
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
    pub(crate) fn fail_startup(&self) {
        self.link.send_to_main(WorkerToMain::ConnectionFailed);
        self.closing.store(true, Ordering::Release);
    }

    /// Install worker-only bindings during bootstrap, including the worker
    /// navigator, storage and script cancellation hooks, before evaluating a SW.
    pub(crate) fn service(script_url: Url, terminate: Arc<AtomicBool>) -> Arc<Self> {
        let link = Arc::new(WorkerLink {
            to_worker: Mailbox::default(), to_main: Mailbox::default(), terminate, wake_main: None, clients: None,
        });
        Arc::new(Self {
            link, name: String::new(), kind: WorkerKind::Service, worker_type: WorkerType::Classic,
            script_url, credentials: CredentialsMode::SameOrigin, creator: None, nesting: 0, cross_origin_isolated: false,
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
    pub blob: Option<crate::blob_js::BlobUrl>,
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
    if h.config.worker_scope.is_none() {
        let proto = define_constructor(vm, h, "SharedWorker", "EventTarget", 1, |cx, _, a| construct(cx, a, true));
        crate::js_host::accessor(vm, proto, "port", Some(|cx, t, _| with_host(cx, |vm, h| {
            worker_tid(vm, h, t, "SharedWorker")?;
            Ok(crate::js_host::internal(vm, t, 1))
        })), None);
        crate::events_js::event_handlers!(vm, proto; "error");
    }
    if !h.config.worker_scope.as_ref().is_some_and(|s| s.kind == WorkerKind::Service) {
        let proto = define_constructor(vm, h, "Worker", "EventTarget", 1, |cx, _, a| construct(cx, a, false));
        method(vm, proto, "postMessage", 1, worker_post);
        method(vm, proto, "terminate", 0, |cx, t, _| with_host(cx, |vm, h| {
            let tid = worker_tid(vm, h, t, "Worker")?;
            h.sub.workers.entries.remove(&tid);
            Ok(JsValue::UNDEFINED)
        }));
        crate::events_js::event_handlers!(vm, proto; "message", "messageerror", "error");
    }
    if let Some(scope) = h.config.worker_scope.clone() { crate::worker_scope::install(vm, h, &scope); }
}

// The wrapper retains its brand after termination, even if its JS prototype changes.
fn worker_tid(vm: &mut Vm, h: &WebHost, t: JsValue, class: &str) -> JsResult<u64> {
    let tid = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    if !crate::js_host::internal(vm, t, 0).as_obj().is_some_and(|p| h.is_proto_any_realm(class, p)) {
        return Err(vm.type_error("Illegal invocation"));
    }
    Ok(tid)
}

/// `new Worker(scriptURL, { type, name, credentials })`.
fn construct(cx: &mut JsContext, a: &[JsValue], shared: bool) -> JsResult<JsValue> {
    let proto = new_proto(cx, if shared { "SharedWorker" } else { "Worker" })?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let sink = if shared { "SharedWorker constructor" } else { "Worker constructor" };
    let raw = crate::trusted_types_js::verify_trusted_sink(cx, crate::trusted_types_js::TrustedKind::ScriptUrl, arg(a, 0), sink)?;
    let opts = arg(a, 1);
    let (mut worker_type, mut name, mut credentials) = (WorkerType::Classic, String::new(), CredentialsMode::SameOrigin);
    let mut extended_lifetime = false;
    if opts.is_object() {
        // Web IDL reads and converts dictionary members in lexicographic order.
        let c = prop(cx, opts, "credentials")?;
        if !c.is_undefined() {
            credentials = match &*cx.to_string(c)? {
                "omit" => CredentialsMode::Omit, "same-origin" => CredentialsMode::SameOrigin, "include" => CredentialsMode::Include,
                other => return Err(cx.vm.type_error(&format!("Unknown credentials mode '{other}'"))),
            };
        }
        if shared {
            let extended = prop(cx, opts, "extendedLifetime")?;
            extended_lifetime = cx.vm.truthy(extended);
        }
        let n = prop(cx, opts, "name")?;
        if !n.is_undefined() { name = cx.to_string(n)?.to_string(); }
        let t = prop(cx, opts, "type")?;
        if !t.is_undefined() {
            worker_type = match &*cx.to_string(t)? {
                "classic" => WorkerType::Classic, "module" => WorkerType::Module,
                other => return Err(cx.vm.type_error(&format!("Unknown worker type '{other}'"))),
            };
        }
    } else if !opts.is_nullish() {
        if !shared { return Err(cx.vm.type_error("WorkerOptions must be a dictionary")); }
        name = cx.to_string(opts)?.to_string();
    }
    // URL parsing uses the constructor's realm, even when called by a different frame.
    let (vm, h) = host_parts(cx)?;
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    let base = if doc == h.page.doc { h.page.base.clone() } else { h.document_base(doc) };
    let mut url = Url::parse_with_base(&raw, &base)
        .map_err(|_| h.dom_exception(vm, "SyntaxError", &format!("Invalid worker URL '{raw}'")))?;
    // A local document learns at once that no local file, itself included, can be its worker.
    // Any other document gets the asynchronous error of a failed load, as for every refused URL.
    if url.scheme() == "file" && h.document_url_ref(doc).is_some_and(|u| u.scheme() == "file") {
        return Err(h.dom_exception(vm, "SecurityError", &format!("A worker of this document cannot be loaded from '{url}'")));
    }
    crate::charset::encode_url_query(&mut url, &raw, h.document_charset(doc));
    h.settle_meta_policies(doc);
    h.upgrade_insecure(doc, &mut url);
    // Pin the script before the URL can be revoked, retaining even an opaque creator origin.
    let blob = if url.scheme() == "blob" { h.blob_url(&url).cloned() } else { None };
    if let Some(entry) = &blob {
        let mut registered = entry.url.clone();
        if let Some(f) = url.fragment() { registered.set_hash(&format!("#{f}")); }
        url = registered;
    }
    // A parse error throws. A failed same-origin fetch reports an asynchronous error.
    let origin = h.document_origin(doc);
    let same = matches!(url.scheme(), "http" | "https" | "blob") && url.origin().same_origin(&origin);
    let nesting = h.config.worker_scope.as_ref().map_or(0, |s| s.nesting) + 1;
    if nesting > DEFAULT_MAX_WORKER_NESTING || h.sub.workers.entries.len() >= h.config.max_workers_per_document {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers in this document"));
    }
    let quota = h.sub.workers.quota.get_or_insert_with(Default::default).clone();
    let secure_context = crate::window_attributes::value(vm, h, vm.global, "isSecureContext")
        .is_some_and(|v| vm.truthy(v));
    let allowed = h.csp_allows_request(doc, &crate::csp::Request::new(&url, crate::csp::Destination::Worker), Some(vm))
        && (same || url.scheme() == "data");
    let parent_isolated = h.config.worker_scope.as_ref()
        .map_or_else(|| h.page.cross_origin_isolated(), |s| s.cross_origin_isolated);
    let cross_origin_isolated = same && parent_isolated;
    let allow_shared = cross_origin_isolated;
    let client = WorkerLink::new(h.sub.workers.wake.clone(), false);
    let mut agent = None;
    if allowed {
        let partition = h.context_storage_key(h.frames.frame_of_doc(doc), &origin);
        let start = |vm: &mut Vm, h: &mut WebHost, link: Arc<WorkerLink>| -> JsResult<()> {
            let Some(quota_lease) = quota.try_acquire(&origin.to_string()) else {
                return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers for this origin"));
            };
            h.sub.workers.next_id += 1;
            let kind = if shared { WorkerKind::Shared } else { WorkerKind::Dedicated };
            let meta = FetchMetadata {
                destination: if shared { RequestDestination::SharedWorker } else { RequestDestination::Worker },
                referrer: h.document_referrer_url(doc), referrer_policy: h.document_referrer_policy(doc),
                top_level: h.fetch_top_level(doc),
                embedder_policy: h.document_coep(doc), ..Default::default()
            };
            let creator = WorkerCreator { origin: origin.clone(), partition: partition.clone(), meta,
                csp: h.doc_policy(doc).csp, owner: Arc::downgrade(&client) };
            let scope = Arc::new(WorkerScope { link, name: name.clone(), kind, worker_type, script_url: url.clone(),
                credentials, creator: Some(creator), nesting, cross_origin_isolated, secure_context, closing: AtomicBool::new(false) });
            let budget = h.config.script_ops_budget.max(u64::MAX / 4);
            let config = RuntimeConfig {
                worker_scope: Some(scope.clone()), worker_quota: Some(quota.clone()), wake: None,
                script_ops_budget: budget, turn_ops_budget: budget, turn_time_budget: None, ..h.config.clone()
            };
            crate::worker_thread::spawn(WorkerSpawnSpec { created_ms: h.clock.date_now(), timezone: h.timezone.clone(),
                id: h.sub.workers.next_id, scope, blob, fetch_client: h.worker.worker_client(), config, quota_lease })
                .map_err(|e| vm.type_error(&format!("Could not start the worker: {e}")))
        };
        if shared {
            let Some(partition) = partition.clone() else {
                return Err(h.dom_exception(vm, "SecurityError", "SharedWorker storage access denied"));
            };
            let key = SharedKey { namespace: h.config.profile_id.0, partition, url: url.to_string(), name: name.clone() };
            let mut directory = quota.shared.lock().unwrap_or_else(|e| e.into_inner());
            let existing = directory.get(&key).and_then(Weak::upgrade).filter(|agent| !agent.link.terminate.load(Ordering::Acquire));
            agent = match existing {
                Some(agent) if agent.kind != worker_type || agent.credentials != credentials
                    || agent.extended_lifetime != extended_lifetime || agent.isolated != cross_origin_isolated => {
                    // The client gets a port but never connects to the incompatible worker.
                    drop(directory);
                    client.send_to_main(WorkerToMain::ConnectionFailed);
                    client.send_to_main(WorkerToMain::Closed);
                    None
                }
                Some(agent) if agent.link.attach(&client) => Some(agent),
                _ => {
                    let link = WorkerLink::new(None, true);
                    link.attach(&client);
                    start(vm, h, link.clone())?;
                    let agent = Arc::new(SharedAgent { link, kind: worker_type, credentials, extended_lifetime, isolated: cross_origin_isolated });
                    directory.retain(|_, a| a.strong_count() > 0);
                    directory.insert(key, Arc::downgrade(&agent));
                    Some(agent)
                }
            };
        } else {
            start(vm, h, client.clone())?;
        }
    } else {
        client.send_to_main(WorkerToMain::ConnectionFailed);
        client.send_to_main(WorkerToMain::Closed);
    }
    let tid = h.fresh_id();
    h.host_event_targets.insert(tid, Vec::new());
    if doc != h.page.doc { h.events.target_owner_frame.insert(tid, doc); }
    let brand = h.proto(vm, if shared { "SharedWorker" } else { "Worker" });
    let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![JsValue::from_obj(brand)]);
    if shared {
        vm.temp_roots.push(obj);
        let hub = h.config.port_hub.as_ref().expect("workers share the messaging hub");
        let (local, remote) = hub.create_entangled_pair(None, None);
        let port = crate::messaging_js::adopt_port(vm, h, local);
        crate::messaging_js::take_ports(h, &[local]);
        vm.temp_roots.push(port);
        track_connection(vm, h, port, Connection::Local(tid));
        vm.host_internal_mut(obj.as_obj().unwrap()).unwrap().push(port);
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
    let tid = with_host(cx, |vm, h| worker_tid(vm, h, t, "Worker"))?;
    let shared = with_host(cx, |_, h| Ok(h.sub.workers.entries.get(&tid).is_some_and(|e| e.allow_shared)))?;
    crate::dom_bindings::require_args(cx, a, 1)?;
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, shared)?;
    let (_, h) = host_parts(cx)?;
    // A terminated worker takes nothing; the transfer still happened (HTML).
    let Some(e) = h.sub.workers.entries.get(&tid) else { return Ok(JsValue::UNDEFINED) };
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
            let owner = self.host.events.target_owner_frame.get(&tid).copied().unwrap_or(self.host.page.doc);
            match msg {
                WorkerToMain::Console { level, message } => page_event(events, PageEvent::Console { level, message }),
                WorkerToMain::Closed => {
                    w.connections.retain(|_, entry| !matches!(entry, Connection::Local(id) if *id == tid));
                    w.entries.remove(&tid);
                }
                _ if !self.host.is_active_doc(owner) => continue,
                WorkerToMain::PolicyViolation { policy, url, redirected_to } => {
                    use crate::csp::{Destination, Request};
                    let request = Request { redirected_to: redirected_to.as_deref(), ..Request::new(&url, Destination::Worker) };
                    self.host.note_request_violation(None, owner, &request, &policy);
                }
                WorkerToMain::Message(payload) => self.deliver_worker_message(owner, obj, payload, events),
                WorkerToMain::Error { message, filename, lineno, colno } => {
                    self.run_task_in(owner, events, |cx| worker_error(cx, obj, message, filename, lineno, colno));
                }
                WorkerToMain::ConnectionFailed => {
                    self.run_task_in(owner, events, |cx| crate::events_js::fire_simple(cx, obj, "error"));
                }
            }
            if self.document != doc { return; }
        }
    }

    /// One `message` task at `target` (a `Worker`, or a worker's global): the payload
    /// deserialized into this realm, a `MessageEvent` dispatched (`messageerror` when it cannot
    /// be), then a microtask checkpoint.
    pub(crate) fn deliver_worker_message(&mut self, owner: NodeId, target: ObjId, payload: WorkerPayload, events: &mut Events) {
        self.run_task_in(owner, events, |cx| {
            let ids = payload.wire.ports.clone();
            crate::structured_wire::message_event(deserialize(cx, payload)).and_then(|(kind, data)| {
                cx.root(data);
                let ev = with_host(cx, |vm, h| {
                    let ports = take_ports(h, &ids);
                    let fields = MessageFields::received(vm, data, "", JsValue::NULL, &ports);
                    Ok(h.new_message_event(vm, kind, fields).1)
                })?;
                cx.root(ev);
                crate::events_js::dispatch(cx, JsValue::from_obj(target), ev).map(|_| ())
            })
        });
    }
}

/// Propagate an uncanceled dedicated worker error to its owning global.
fn worker_error(cx: &mut JsContext, target: ObjId, message: String, filename: String, lineno: u32, colno: u32) -> JsResult<()> {
    use crate::events_extra::dispatch_error;
    if dispatch_error(cx, Some(target), &message, JsValue::NULL, &filename, lineno, colno)?
        && dispatch_error(cx, None, &message, JsValue::NULL, &filename, lineno, colno)? {
        with_host(cx, |_, h| {
            if let Some(scope) = h.config.worker_scope.as_ref().filter(|s| s.kind == WorkerKind::Dedicated) {
                scope.link.send_to_main(WorkerToMain::Error { message, filename, lineno, colno });
            } else {
                h.console(3, format!("Uncaught (in worker) {message}"));
            }
            Ok(())
        })?;
    }
    Ok(())
}
