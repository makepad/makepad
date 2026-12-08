//! Dedicated workers, the document's side (HTML §10.2): the `Worker` interface, the per-document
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
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_MAX_WORKERS_PER_DOC: usize = 16;
pub const DEFAULT_MAX_WORKERS_PER_ORIGIN: usize = 32;
pub const DEFAULT_MAX_WORKER_NESTING: u8 = 4;
pub const DEFAULT_WORKER_HEAP_BYTES: usize = 64 * 1024 * 1024;
/// Replies a worker queues before it waits for the document to take them (it never drops one).
pub const MAX_WORKER_CHANNEL_DEPTH: usize = 4_096;
pub const MAX_WORKER_TASKS_PER_TURN: usize = 64;

/// Live workers per origin, shared by the tabs of a profile (`RuntimeConfig::worker_quota`).
pub struct OriginWorkerQuota {
    counts: Mutex<HashMap<String, usize>>,
    max_per_origin: usize,
}

impl Default for OriginWorkerQuota {
    fn default() -> Self { Self { counts: Mutex::default(), max_per_origin: DEFAULT_MAX_WORKERS_PER_ORIGIN } }
}

impl OriginWorkerQuota {
    pub fn new(max_per_origin: usize) -> Arc<Self> { Arc::new(Self { counts: Mutex::default(), max_per_origin }) }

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

/// The two directions between a worker and its document, and the terminate flag.
pub(crate) struct WorkerLink {
    pub to_worker: Mailbox<MainToWorker>,
    pub to_main: Mailbox<WorkerToMain>,
    pub terminate: Arc<AtomicBool>,
    pub wake_main: Option<WakeFn>,
}

impl WorkerLink {
    /// From the worker thread: queues `msg` for the document, waiting while its queue is full.
    pub fn send_to_main(&self, msg: WorkerToMain) {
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
    pub(crate) worker_type: WorkerType,
    pub(crate) script_url: Url,
    pub(crate) credentials: CredentialsMode,
    pub(crate) nesting: u8,
    /// `SharedArrayBuffer`s may cross to the document (same origin, one agent cluster).
    pub(crate) allow_shared: bool,
    /// `self.close()` was called: the event loop ends after this task.
    pub(crate) closing: AtomicBool,
}

/// Everything a worker thread starts from.
pub(crate) struct WorkerSpawnSpec {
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
}

/// The lane's state: one field of `PlatformSubsystems`.
#[derive(Default)]
pub(crate) struct WorkersState {
    entries: BTreeMap<u64, WorkerEntry>,
    quota: Option<Arc<OriginWorkerQuota>>,
    wake: Option<WakeFn>,
    next_id: u64,
    last_served: u64,
}

impl WorkersState {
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
        for e in std::mem::take(&mut self.entries).into_values() { e.link.terminate(); }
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
    w.quota = Some(h.config.worker_quota.clone().unwrap_or_default());
    w.wake = h.config.wake.clone();
    let proto = define_interface(vm, h, "Worker", "EventTarget", worker_ctor);
    method(vm, proto, "postMessage", 1, worker_post);
    method(vm, proto, "terminate", 0, |cx, t, _| with_host(cx, |vm, h| {
        if let Some(e) = worker_tid(vm, h, t).and_then(|tid| h.sub.workers.entries.remove(&tid)) { e.link.terminate(); }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, proto, "onmessage", Some(|cx, t, _| crate::events_js::idl(cx, t, "message", None)),
        Some(|cx, t, a| crate::events_js::idl(cx, t, "message", Some(arg(a, 0)))));
    accessor(vm, proto, "onmessageerror", Some(|cx, t, _| crate::events_js::idl(cx, t, "messageerror", None)),
        Some(|cx, t, a| crate::events_js::idl(cx, t, "messageerror", Some(arg(a, 0)))));
    accessor(vm, proto, "onerror", Some(|cx, t, _| crate::events_js::idl(cx, t, "error", None)),
        Some(|cx, t, a| crate::events_js::idl(cx, t, "error", Some(arg(a, 0)))));
    if let Some(scope) = h.config.worker_scope.clone() { crate::worker_scope::install(vm, h, &scope); }
}

fn worker_tid(vm: &Vm, h: &WebHost, t: JsValue) -> Option<u64> {
    h.try_id(vm, t, HostClass::EventTargetObj).filter(|tid| h.sub.workers.entries.contains_key(tid))
}

fn security_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "SecurityError", message)))
}

/// `new Worker(scriptURL, { type, name, credentials })`.
fn worker_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "Worker")?;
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
    let url = with_host(cx, |_, h| Ok(Url::parse_with_base(&raw, &h.page.base).ok()))?;
    let Some(url) = url else {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", &format!("Invalid worker URL '{raw}'"))));
    };
    // Scheme policy: same origin, a blob of this origin, data: in an opaque origin, file: for file pages.
    let (same, file_ok) = with_host(cx, |_, h| Ok((url.origin().same_origin(&h.page.origin), h.config.allow_file_urls && h.page.is_file)))?;
    let allow_shared = match url.scheme() {
        "http" | "https" | "blob" if same => true,
        "data" => false,
        "file" if file_ok => true,
        _ => return security_error(cx, &format!("A worker of this document cannot be loaded from '{url}'")),
    };
    with_host(cx, |vm, h| {
        let nesting = h.config.worker_scope.as_ref().map_or(0, |s| s.nesting) + 1;
        if nesting > DEFAULT_MAX_WORKER_NESTING || h.sub.workers.entries.len() >= h.config.max_workers_per_document {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers in this document"));
        }
        let quota = h.sub.workers.quota.get_or_insert_with(Default::default).clone();
        let Some(quota_lease) = quota.try_acquire(&h.page.origin.to_string()) else {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Too many workers for this origin"));
        };
        let w = &mut h.sub.workers;
        w.next_id += 1;
        let link = Arc::new(WorkerLink { to_worker: Mailbox::default(), to_main: Mailbox::default(),
            terminate: Arc::new(AtomicBool::new(false)), wake_main: w.wake.clone() });
        let scope = Arc::new(WorkerScope { link: link.clone(), name, worker_type, script_url: url, credentials, nesting,
            allow_shared, closing: AtomicBool::new(false) });
        let budget = h.config.script_ops_budget.max(u64::MAX / 4);
        let config = RuntimeConfig {
            worker_scope: Some(scope.clone()), worker_quota: Some(quota), wake: None,
            script_ops_budget: budget, turn_ops_budget: budget,
            max_js_heap_bytes: h.config.max_js_heap_bytes.min(DEFAULT_WORKER_HEAP_BYTES), ..h.config.clone()
        };
        let spec = WorkerSpawnSpec { timezone: h.timezone.clone(), id: w.next_id, scope, fetch_client: h.worker.worker_client(), config, quota_lease };
        crate::worker_thread::spawn(spec).map_err(|e| vm.type_error(&format!("Could not start the worker: {e}")))?;
        let tid = h.fresh_id();
        h.host_event_targets.insert(tid, Vec::new());
        let obj = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, tid, vec![]);
        h.sub.workers.entries.insert(tid, WorkerEntry { obj: obj.as_obj().unwrap(), link, allow_shared });
        Ok(obj)
    })
}

/// `worker.postMessage(message, transfer)` / `(message, { transfer })`.
fn worker_post(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let target = with_host(cx, |vm, h| Ok(worker_tid(vm, h, t).map(|tid| (tid, h.sub.workers.entries[&tid].allow_shared))))?;
    let is_worker = with_host(cx, |vm, h| Ok(h.try_id(vm, t, HostClass::EventTargetObj).is_some()))?;
    if target.is_none() && !is_worker { return Err(cx.vm.type_error("Illegal invocation")); }
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, target.is_some_and(|t| t.1))?;
    with_host(cx, |_, h| {
        // A terminated worker takes nothing; the transfer still happened (HTML).
        let Some(e) = target.and_then(|(tid, _)| h.sub.workers.entries.get(&tid)) else { return Ok(JsValue::UNDEFINED) };
        if e.link.to_worker.push(MainToWorker::Message(payload)) == MAX_WORKER_CHANNEL_DEPTH {
            h.console(2, format!("A worker has {MAX_WORKER_CHANNEL_DEPTH} messages waiting; it is not keeping up"));
        }
        Ok(JsValue::UNDEFINED)
    })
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
                WorkerToMain::Closed => { w.entries.remove(&tid); }
            }
            if self.document != doc { return; }
        }
    }

    /// One `message` task at `target` (a `Worker`, or a worker's global): the payload
    /// deserialized into this realm, a `MessageEvent` dispatched, then a microtask checkpoint.
    pub(crate) fn deliver_worker_message(&mut self, target: ObjId, payload: WorkerPayload, events: &mut Events) {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let ids = payload.wire.ports.clone();
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let r = deserialize(cx, payload).and_then(|(data, _)| {
                cx.root(data);
                let ev = with_host(cx, |vm, h| {
                    let ports = take_ports(h, &ids);
                    let (_, ev) = h.new_event(vm, "MessageEvent", LiveEvent::new("message", false, false, JsValue::NULL));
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
            });
            cx.root_reset(mark);
            r
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }

    /// An uncaught worker error: `error` at the `Worker`, then the console unless it was cancelled.
    fn worker_error(&mut self, target: ObjId, message: String, filename: String, lineno: u32, colno: u32, events: &mut Events) {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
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
            let mark = cx.root_mark();
            cx.root(ev);
            let r = crate::events_js::dispatch(cx, JsValue::from_obj(target), ev);
            cx.root_reset(mark);
            r
        });
        self.record_ops();
        match result {
            Ok(true) => page_event(events, PageEvent::Console { level: 3, message: format!("Uncaught (in worker) {message}") }),
            Ok(false) => {}
            Err(e) => self.report_error(e),
        }
        self.microtasks(events);
    }
}
