#![forbid(unsafe_code)]
//! A service worker version's thread (Service Workers §4, "Run Service Worker") runs a
//! worker realm at the script URL, with the same task sources as dedicated workers, so
//! the worker has `fetch`, `Request`/`Response`, `caches`, `crypto.subtle`, `indexedDB` and timers.
//! Its fetch pool skips every service worker (`spawn_pool_no_sw`): a worker never intercepts its
//! own fetches, and never waits on the page's pool.
//!
//! The thread fetches and checks the script when a `register()`/`update()` job started it (MIME
//! type, no redirect, scope under the script's directory or `Service-Worker-Allowed`), or runs the
//! source the registry kept when an event wakes a sleeping version. It then serves its mailbox:
//! `install`/`activate` (`ExtendableEvent.waitUntil`), `fetch` (`FetchEvent.respondWith`) and
//! `message`. Events run concurrently; each answers when its promises settle. After 30 s with no
//! event in flight the thread ends (the version sleeps) unless the registry queued work meanwhile.
use crate::fetch_js::Capability;
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, NavId, ResourceKind, WorkerFetchClient};
use crate::events_js::LiveEvent;
use crate::js_host::{arg, field, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal, transfer_arg};
use crate::session::{Events, PageSession};
use crate::structured_wire::{deserialize_message, serialize_transfers, WirePayload};
use crate::sw_registry::{RegShared, SwFetchInterceptRequest, SwFetchInterceptResult};
use crate::worker_thread::{on_worker_stack, WorkerRuntime, WORKER_STACK_BYTES};
use crate::worker_wire::Mailbox;
use crate::{RuntimeConfig, RuntimeEvent, WakeFn};
use makepad_js::error::JsResult;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_net::{CredentialsMode, Headers, RedirectMode, RequestDestination, RequestMode, Url};
use makepad_web_types::PageEvent;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// A version with no event in flight for this long goes to sleep.
pub(crate) const SW_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a fetch event may stay unsettled. Its request stopped waiting well before (the
/// registry's `SW_FETCH_DEADLINE`); an answer until then still tells that the worker lives.
pub(crate) const FETCH_EVENT_LIFETIME: Duration = Duration::from_secs(30);

/// What a fetch event tells the request waiting for it.
pub(crate) enum SwReply {
    /// `respondWith()` got a response whose body still streams: only the worker answers now.
    Accepted,
    Settled(SwFetchInterceptResult),
}

/// The request that waits for a fetch event.
pub(crate) struct SwCaller {
    pub reply: Sender<SwReply>,
    /// Dead once the request stopped waiting.
    pub waits: Weak<()>,
}

pub(crate) enum SwTask {
    Activate,
    Fetch(SwFetchInterceptRequest, SwCaller),
    Message { payload: WirePayload, client_id: String, client_url: String },
    SetJitEnabled(bool),
    Terminate,
}

impl SwTask {
    /// Whether anything still wants this done: not a fetch whose request stopped waiting.
    pub(crate) fn wanted(&self) -> bool { !matches!(self, Self::Fetch(_, caller) if caller.waits.strong_count() == 0) }
}

#[derive(Default)]
pub(crate) struct SwMailbox {
    pub tasks: Mailbox<SwTask>,
    pub halt: Arc<AtomicBool>,
    idle: AtomicBool,
}

impl SwMailbox {
    pub(crate) fn can_sleep(&self) -> bool {
        self.tasks.is_empty() && self.idle.load(Ordering::Acquire)
    }

    /// Ends the thread: queued events are dropped (a waiting fetch goes to the network).
    pub(crate) fn stop(&self) {
        self.halt.store(true, Ordering::Release);
        self.tasks.clear();
        self.tasks.push(SwTask::Terminate);
    }
}

pub(crate) struct SwSpawn {
    pub timezone: Option<String>,
    pub shared: Weak<RegShared>,
    pub ver_id: u64,
    pub script_url: Url,
    pub scope: Url,
    /// The kept source of a sleeping version; `None` fetches the script for `job`.
    pub source: Option<Arc<str>>,
    /// The `register()`/`update()` job and its client.
    pub job: Option<(u64, String)>,
    pub client: WorkerFetchClient,
    pub mailbox: Arc<SwMailbox>,
}

enum Respond {
    NotCalled,
    Waiting,
    Reading { status: u16, headers: Headers, final_url: Url },
    Done,
}

/// An `ExtendableEvent` in flight: its `waitUntil` promises, and a fetch's `respondWith`.
struct ExtRecord {
    pending: usize,
    failed: bool,
    respond: Respond,
    url: Option<Url>,
    /// A fetch's request, until it has its answer.
    caller: Option<SwCaller>,
    roots: Vec<JsValue>,
}

/// The service worker side of a realm (`h.sub.sw_cache.scope`).
pub(crate) struct SwScope {
    shared: Weak<RegShared>,
    ver_id: u64,
    scope: Url,
    records: HashMap<u64, ExtRecord>,
    settle_fn: ObjId,
    client_class: HostClassId,
}

impl SwScope {
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer<'_>) {
        for r in self.records.values() { r.roots.iter().for_each(|v| tr.mark_value(*v)); }
        tr.mark_obj(self.settle_fn);
    }
    pub(crate) fn shutdown(&mut self) { self.records.clear(); }

    /// Tells the request of fetch event `eid` at once: neither the worker's other events nor a
    /// slow body may hold a decision back.
    fn reply(&mut self, eid: u64, reply: SwReply) {
        let Some(rec) = self.records.get_mut(&eid) else { return };
        if matches!(reply, SwReply::Settled(_)) { rec.respond = Respond::Done; }
        let Some(caller) = rec.caller.take() else { return };
        // First the registry: the page's next request must find a worker that answers.
        if let Some(r) = self.shared.upgrade() { r.fetch_answered(self.ver_id); }
        let _ = caller.reply.send(reply);
        if !matches!(rec.respond, Respond::Done) { rec.caller = Some(caller); }
    }
}

pub(crate) fn spawn(spec: SwSpawn) -> std::io::Result<()> {
    std::thread::Builder::new().name(format!("web-sw-{}", spec.ver_id)).stack_size(WORKER_STACK_BYTES)
        .spawn(move || run(spec)).map(|_| ())
}

fn is_js_mime(content_type: Option<&str>) -> bool {
    let essence = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(&*essence, "text/javascript" | "application/javascript" | "application/x-javascript" | "text/ecmascript"
        | "application/ecmascript")
}

/// Service Workers §3.2.4 steps 9-10: the script, fetched around every service worker, and
/// whether `scope` may be served by it. Errors are a DOMException name and message.
fn load_script(client: &WorkerFetchClient, script_url: &Url, scope: &Url) -> Result<String, (&'static str, String)> {
    let job = FetchJob {
        nav_id: NavId(u64::MAX), fetch_id: FetchId(0), kind: ResourceKind::Script { script_id: 0 }, url: script_url.clone(),
        origin: Some(script_url.origin()), allow_file: false, method: "GET".into(),
        headers: vec![("Service-Worker".into(), "script".into())], body: vec![],
        mode: RequestMode::SameOrigin, credentials: CredentialsMode::SameOrigin, redirect: RedirectMode::Follow,
    };
    let failed = |e: String| ("TypeError", format!("Failed to register a ServiceWorker: {e}"));
    let DecodedPayload::Bytes { bytes, headers, content_type, final_url, .. } = client.fetch_bypass_sw(job, RequestDestination::ServiceWorker)
        .map_err(|e| failed(format!("the script could not be fetched ({e})")))? else { return Err(failed("bad script".into())) };
    if !final_url.eq_excluding_fragment(script_url) { return Err(failed("the script was redirected".into())); }
    if !is_js_mime(content_type.as_deref()) {
        return Err(("SecurityError", format!("The script has an unsupported MIME type ('{}')", content_type.unwrap_or_default())));
    }
    let allowed = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("service-worker-allowed")).map(|(_, v)| v.as_str());
    let max = Url::parse_with_base(allowed.unwrap_or("./"), script_url).map_err(|_| failed("bad Service-Worker-Allowed".into()))?;
    if !max.origin().same_origin(&scope.origin()) || !scope.path().starts_with(max.path()) {
        return Err(("SecurityError", format!("The path of the provided scope ('{}') is not under the max scope allowed ('{}'). \
            Adjust the scope, move the Service Worker script, or use the Service-Worker-Allowed HTTP header to allow the scope.",
            scope.path(), max.path())));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn scope_of<'a>(h: &'a mut WebHost) -> Option<&'a mut SwScope> { h.sub.sw_cache.scope.as_mut() }

/// The registry and version of this service worker realm.
fn me(cx: &mut JsContext) -> JsResult<(Arc<RegShared>, u64, Url)> {
    let (vm, h) = host_parts(cx)?;
    let s = scope_of(h).ok_or_else(|| vm.type_error("Not a service worker"))?;
    let shared = s.shared.upgrade().ok_or_else(|| vm.type_error("The service worker is gone"))?;
    Ok((shared, s.ver_id, s.scope.clone()))
}

/// A `Client` object: `id`, `url`, `type`, `frameType` and `postMessage` (on its prototype).
fn client_obj(cx: &mut JsContext, id: &str, url: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let class = scope_of(h).ok_or_else(|| vm.type_error("Not a service worker"))?.client_class;
    let id = vm.new_string(id);
    let o = vm.alloc_host_object(Some(h.proto(vm, "Client")), class, 0, vec![id]);
    field(vm, o, "id", id);
    for (k, v) in [("url", url), ("type", "window"), ("frameType", "top-level")] {
        let s = vm.new_string(v);
        field(vm, o, k, s);
    }
    Ok(JsValue::from_obj(o))
}

fn match_all(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let r = (|| {
        let (shared, ver, _) = me(cx)?;
        let all = crate::fetch_js::option(cx, arg(a, 0), "includeUncontrolled")?;
        let all = cx.vm.truthy(all);
        let mut list = Vec::new();
        for (id, url) in shared.clients_of(ver, all) {
            let c = client_obj(cx, &id, &url)?;
            cx.root(c);
            list.push(c);
        }
        Ok(JsValue::from_obj(cx.vm.new_array(list)))
    })();
    Capability::from_result(cx, r)
}

/// Installs the `ServiceWorkerGlobalScope` members in the realm `run` made.
fn install_scope(cx: &mut JsContext, shared: Weak<RegShared>, ver_id: u64, scope: Url) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let ext = define_interface(vm, h, "ExtendableEvent", "Event", illegal);
    method(vm, ext, "waitUntil", 1, |cx, t, a| extend(cx, t, arg(a, 0), false));
    let fetch = define_interface(vm, h, "FetchEvent", "ExtendableEvent", illegal);
    method(vm, fetch, "respondWith", 1, |cx, t, a| extend(cx, t, arg(a, 0), true));
    define_interface(vm, h, "ExtendableMessageEvent", "ExtendableEvent", illegal);
    let client = define_interface(vm, h, "Client", "", illegal);
    method(vm, client, "postMessage", 1, |cx, t, a| {
        let (shared, ver, _) = me(cx)?;
        let id = with_host(cx, |vm, h| {
            let class = scope_of(h).ok_or_else(|| vm.type_error("Not a service worker"))?.client_class;
            if dyn_id(vm, t, class).is_none() { return Err(vm.type_error("Illegal invocation")); }
            Ok(internal(vm, t, 0))
        })?;
        if a.is_empty() { return Err(cx.vm.type_error("postMessage requires at least 1 argument")); }
        let id = cx.to_string(id)?.to_string();
        let transfer = transfer_arg(cx, arg(a, 1))?;
        let payload = serialize_transfers(cx, a[0], &transfer, None)?;
        shared.post_to_client(ver, &id, payload);
        Ok(JsValue::UNDEFINED)
    });
    let clients = define_interface(vm, h, "Clients", "", illegal);
    method(vm, clients, "matchAll", 0, match_all);
    method(vm, clients, "claim", 0, |cx, _, _| {
        let r = me(cx).map(|(shared, ver, _)| { shared.claim(ver); JsValue::UNDEFINED });
        Capability::from_result(cx, r)
    });
    method(vm, clients, "get", 1, |cx, _, a| {
        let r = (|| {
            let (shared, ver, _) = me(cx)?;
            let want = cx.to_string(arg(a, 0))?.to_string();
            match shared.clients_of(ver, true).into_iter().find(|(id, _)| *id == want) {
                Some((id, url)) => client_obj(cx, &id, &url),
                None => Ok(JsValue::UNDEFINED),
            }
        })();
        Capability::from_result(cx, r)
    });
    method(vm, clients, "openWindow", 1, |cx, _, _| {
        let e = with_host(cx, |vm, h| Err(h.dom_exception(vm, "InvalidAccessError", "openWindow() needs a user gesture")));
        Capability::from_result(cx, e)
    });
    let global = vm.global;
    let clients = vm.alloc_ordinary(Some(clients));
    field(vm, global, "clients", JsValue::from_obj(clients));
    method(vm, global, "skipWaiting", 0, |cx, _, _| {
        let r = me(cx).map(|(shared, ver, _)| { shared.skip_waiting(ver); JsValue::UNDEFINED });
        Capability::from_result(cx, r)
    });
    let reg = vm.alloc_ordinary(Some(vm.realm.object_proto));
    let scope_url = vm.new_string(&scope.to_string());
    field(vm, reg, "scope", scope_url);
    method(vm, reg, "update", 0, |cx, _, _| Capability::from_result(cx, Ok(JsValue::UNDEFINED)));
    method(vm, reg, "unregister", 0, |cx, _, _| {
        let r = me(cx).map(|(shared, _, scope)| {
            let ids = shared.lookup(&scope.origin(), Some(&scope));
            JsValue::from_bool(ids.first().is_some_and(|&id| shared.unregister(id)))
        });
        Capability::from_result(cx, r)
    });
    field(vm, global, "registration", JsValue::from_obj(reg));
    h.sub.sw_cache.scope = Some(SwScope {
        shared, ver_id, scope, records: HashMap::new(),
        settle_fn: vm.new_native_fn("", 4, settled, false),
        client_class: vm.register_host_class("Client"),
    });
    Ok(())
}

/// `waitUntil(p)` (`respond` false) or `respondWith(p)`: tracks `p` until it settles.
fn extend(cx: &mut JsContext, t: JsValue, value: JsValue, respond: bool) -> JsResult<JsValue> {
    let (eid, settle) = with_host(cx, |vm, h| {
        let eid = h.receiver_id(vm, t, HostClass::Event)?;
        let s = scope_of(h).ok_or_else(|| vm.type_error("Not a service worker"))?;
        let settle = s.settle_fn;
        let Some(rec) = s.records.get_mut(&eid) else {
            return Err(h.dom_exception(vm, "InvalidStateError", "The event has already finished"));
        };
        if respond {
            if !matches!(rec.respond, Respond::NotCalled) {
                return Err(h.dom_exception(vm, "InvalidStateError", "respondWith() was already called"));
            }
            rec.respond = Respond::Waiting;
        } else {
            rec.pending += 1;
        }
        Ok((eid, settle))
    })?;
    let ctor = JsValue::from_obj(cx.vm.realm.promise_ctor);
    let resolve = prop(cx, ctor, "resolve")?;
    let promise = cx.call(resolve, ctor, &[value])?;
    cx.root(promise);
    let handlers = with_host(cx, |vm, h| {
        let mut bound = |ok: bool| {
            let args = vec![JsValue::number(eid as f64), JsValue::from_bool(respond), JsValue::from_bool(ok)];
            JsValue::from_obj(vm.alloc_bound_fn(Some(vm.realm.function_proto), settle, JsValue::UNDEFINED, args))
        };
        let (yes, no) = (bound(true), bound(false));
        if let Some(rec) = scope_of(h).and_then(|s| s.records.get_mut(&eid)) { rec.roots.extend([promise, yes, no]); }
        Ok((yes, no))
    })?;
    let then = prop(cx, promise, "then")?;
    cx.call(then, promise, &[handlers.0, handlers.1])?;
    Ok(JsValue::UNDEFINED)
}

/// A live stream may produce chunks over several turns. The byte collector
/// keeps one read outstanding and enforces the VM budget. The fetch worker
/// currently accepts the completed body as one owned buffer.
fn read_response(cx: &mut JsContext, eid: u64, response: crate::cache_storage::CacheResponse, stream: ObjId, url: Url) -> JsResult<()> {
    use crate::streams_js::{consume_stream, CollectTarget};
    let final_url = Url::parse(&response.url).unwrap_or(url);
    let cap = Capability::new(cx)?;
    let promise = cap.value();
    let (then, yes, no) = with_host(cx, |vm, h| {
        let then = h.realm_intrinsics(vm).promise_then;
        let rec = scope_of(h).and_then(|s| s.records.get_mut(&eid)).ok_or_else(|| vm.type_error("Fetch ended"))?;
        let done = vm.new_native_fn("", 3, stream_settled, false);
        let mut bind = |ok| JsValue::from_obj(vm.alloc_bound_fn(Some(vm.realm.function_proto), done,
            JsValue::UNDEFINED, vec![JsValue::number(eid as f64), JsValue::from_bool(ok)]));
        let (yes, no) = (bind(true), bind(false));
        rec.respond = Respond::Reading { status: response.status, headers: response.headers, final_url };
        rec.roots.extend([JsValue::from_obj(stream), promise, yes, no]);
        Ok((then, yes, no))
    })?;
    cx.call(JsValue::from_obj(then), promise, &[yes, no])?;
    consume_stream(cx, stream, CollectTarget::Body { cap, kind: "arrayBuffer", mime: String::new(), realm_doc: None })
}

fn stream_settled(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let eid = arg(args, 0).as_number().unwrap_or_default() as u64;
    let body = arg(args, 1).as_bool().filter(|ok| *ok).and_then(|_| arg(args, 2).as_obj())
        .and_then(|o| cx.vm.take_transferable_array_buffer(o));
    let (_, h) = host_parts(cx)?;
    let Some(rec) = scope_of(h).and_then(|s| s.records.get_mut(&eid)) else { return Ok(JsValue::UNDEFINED) };
    match std::mem::replace(&mut rec.respond, Respond::Done) {
        Respond::Reading { status, headers, final_url } => {
            let answer = match body {
                Some(body) => SwFetchInterceptResult::Responded { status, headers, final_url, body },
                None => SwFetchInterceptResult::NetworkError("The service worker response stream failed".into()),
            };
            if let Some(s) = scope_of(h) { s.reply(eid, SwReply::Settled(answer)); }
        }
        other => rec.respond = other,
    }
    Ok(JsValue::UNDEFINED)
}

/// A tracked promise settled: `(event id, respondWith?, fulfilled?, value)`.
fn settled(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let eid = arg(a, 0).as_number().unwrap_or(0.) as u64;
    let (respond, ok, value) = (cx.vm.truthy(arg(a, 1)), cx.vm.truthy(arg(a, 2)), arg(a, 3));
    let result = if respond && ok {
        let Some(url) = with_host(cx, |_, h| Ok(scope_of(h).and_then(|s| s.records.get(&eid)).and_then(|r| r.url.clone())))?
            else { return Ok(JsValue::UNDEFINED) };
        Some(match with_host(cx, |vm, h| crate::fetch_js::take_response(vm, h, value, |_| Ok(()))) {
            Ok((r, _)) if r.kind == "error" => SwFetchInterceptResult::NetworkError("respondWith() gave Response.error()".into()),
            Ok((r, None)) => SwFetchInterceptResult::Responded {
                final_url: Url::parse(&r.url).unwrap_or(url), status: r.status, headers: r.headers, body: r.body,
            },
            Ok((r, Some(stream))) => {
                with_host(cx, |_, h| { if let Some(s) = scope_of(h) { s.reply(eid, SwReply::Accepted); } Ok(()) })?;
                if read_response(cx, eid, r, stream, url).is_ok() { return Ok(JsValue::UNDEFINED); }
                SwFetchInterceptResult::NetworkError("The service worker response stream failed".into())
            }
            Err(_) => SwFetchInterceptResult::NetworkError("respondWith() was not given a usable Response".into()),
        })
    } else { None };
    let (_, h) = host_parts(cx)?;
    let Some(s) = scope_of(h) else { return Ok(JsValue::UNDEFINED) };
    if respond {
        let answer = result.unwrap_or_else(|| SwFetchInterceptResult::NetworkError("respondWith() promise rejected".into()));
        s.reply(eid, SwReply::Settled(answer));
    } else if let Some(rec) = s.records.get_mut(&eid) {
        rec.pending = rec.pending.saturating_sub(1);
        rec.failed |= !ok;
    }
    Ok(JsValue::UNDEFINED)
}

/// Dispatches a `kind` event of interface `class` at the global (`on<kind>` first); `init` sets
/// its fields; `fetch` is a fetch event's URL and request. The event's id, to follow its record.
fn fire(session: &mut PageSession, class: &'static str, kind: &str, fetch: Option<(Url, SwCaller)>, events: &mut Events,
    init: impl FnOnce(&mut JsContext, ObjId) -> JsResult<()>) -> Option<u64> {
    session.set_fuel(session.config.script_ops_budget);
    let js = session.js.as_mut()?;
    let result = js.with_context(Some(&mut session.host), |cx| {
        let mark = cx.root_mark();
        let mut started = None;
        let r = (|| {
            let (eid, ev) = with_host(cx, |vm, h| {
                let (eid, ev) = h.new_event(vm, class, LiveEvent::new(kind, false, class == "FetchEvent", JsValue::NULL));
                Ok((eid, ev))
            })?;
            cx.root(ev);
            init(cx, ev.as_obj().unwrap())?;
            let global = JsValue::from_obj(cx.vm.global);
            let handler = with_host(cx, |vm, h| {
                let (url, caller) = fetch.unzip();
                let rec = ExtRecord { pending: 0, failed: false, respond: Respond::NotCalled, url, caller, roots: vec![ev] };
                scope_of(h).ok_or_else(|| vm.type_error("Not a service worker"))?.records.insert(eid, rec);
                let kind = &h.live_events[&eid].event.event_type;
                Ok(own(vm, vm.global, &format!("on{kind}")))
            })?;
            started = Some(eid);
            if cx.vm.is_callable(handler) {
                if let Err(makepad_js::JsException::Thrown(e)) = cx.call(handler, global, &[ev]) {
                    with_host(cx, |_, h| { if let Some(r) = scope_of(h).and_then(|s| s.records.get_mut(&eid)) { r.failed = true; } Ok(()) })?;
                    crate::js_host::report_throw(cx, e)?;
                }
            }
            crate::events_js::dispatch(cx, global, ev)?;
            Ok(eid)
        })();
        if let (Err(_), Some(eid)) = (&r, started) {
            with_host(cx, |_, h| {
                if let Some(s) = scope_of(h) { s.records.remove(&eid); }
                Ok(())
            })?;
        }
        cx.root_reset(mark);
        r
    });
    session.record_ops();
    session.microtasks(events);
    match result {
        Ok(eid) => Some(eid),
        Err(e) => { session.report_error(e); None }
    }
}

/// Whether event `eid` failed, once it settled; a fetch event once its request has its answer.
fn finished(session: &mut PageSession, eid: u64, fetch: bool) -> Option<bool> {
    let s = scope_of(&mut session.host)?;
    let rec = s.records.get_mut(&eid)?;
    if fetch {
        if !matches!(rec.respond, Respond::Done) { return None; }
    } else if rec.pending != 0 { return None; }
    let failed = rec.failed;
    if rec.pending == 0 { s.records.remove(&eid); }
    Some(failed)
}

enum Kind { Install, Activate, Fetch(Instant), Message }

/// Writes the worker's console errors to the host's log; the rest is dropped.
fn log_console(events: &mut Events, href: &str) {
    for e in events.drain(..) {
        if let RuntimeEvent::Page(PageEvent::Console { level: 3, message }) = e { eprintln!("[service worker {href}] {message}"); }
    }
}

fn run(spec: SwSpawn) {
    let SwSpawn { timezone, shared, ver_id, script_url, scope, source, job, client, mailbox } = spec;
    let registry = || shared.upgrade();
    let source: Arc<str> = match source {
        Some(s) => s,
        None => match load_script(&client, &script_url, &scope) {
            Ok(s) => s.into(),
            Err((name, message)) => {
                if let (Some(r), Some(j)) = (registry(), job) { r.job_failed(&scope, j, name, message); }
                return;
            }
        },
    };
    if let (Some(j), Some(r)) = (&job, registry()) {
        if r.unchanged(j, &scope, &script_url, &source) { return; }
    }
    let weak = Arc::downgrade(&mailbox);
    let wake: WakeFn = Arc::new(move || if let Some(m) = weak.upgrade() { m.tasks.notify() });
    let jit_enabled = registry().and_then(|r| r.jit_enabled()).unwrap_or_else(|| client.config().effective_jit_enabled());
    let broadcast_hub = client.config().broadcast_hub.clone().or_else(|| registry().map(|r| r.broadcasts()));
    let worker_scope = Some(crate::worker_js::WorkerScope::service(script_url.clone(), mailbox.halt.clone()));
    let config = RuntimeConfig { wake: Some(wake.clone()), worker_scope, jit_enabled, broadcast_hub, ..on_worker_stack(client.config().clone()) };
    let href = script_url.to_string();
    let mut runtime = WorkerRuntime::new(timezone, config, client.spawn_pool_no_sw(Some(wake)));
    let session = &mut runtime.bindings;
    let mut events = Events::new();
    session.set_fuel(session.config.script_ops_budget);
    if let Some(on) = registry().and_then(|r| r.jit_enabled()) {
        if on != session.jit_enabled() { session.set_local_jit_enabled(on); }
    }
    let evaluated = session.js.as_mut().map(|js| {
        js.with_context(Some(&mut session.host), |cx| {
            install_scope(cx, shared.clone(), ver_id, scope.clone())?;
            crate::worker_scope::eval_classic(cx, &source, &href)
        })
    });
    session.record_ops();
    let evaluated = match evaluated {
        Some(Ok(())) => true,
        Some(Err(e)) => { session.report_script_error(e, &href, 1, 1); false }
        None => false,
    };
    session.microtasks(&mut events);
    events.append(&mut session.host.events_out);
    log_console(&mut events, &href);
    if !evaluated {
        if let (Some(r), Some(j)) = (registry(), job) {
            r.job_failed(&scope, j, "TypeError", format!("ServiceWorker script evaluation failed ({href})"));
        }
        return;
    }
    let mut inflight: Vec<(u64, Kind)> = Vec::new();
    if let (Some(j), Some(r)) = (&job, registry()) {
        r.begin_install(j, ver_id, &scope, &script_url, source.clone(), mailbox.clone());
        match fire(session, "ExtendableEvent", "install", None, &mut events, |_, _| Ok(())) {
            Some(eid) => inflight.push((eid, Kind::Install)),
            None => r.install_done(ver_id, false),
        }
    }
    if let Some(on) = registry().and_then(|r| r.jit_enabled()) {
        if on != session.jit_enabled() { session.set_local_jit_enabled(on); }
    }
    let mut idle_since = Instant::now();
    // Fetches wait while the version activates (Service Workers §4.6 "Handle Fetch" step 16).
    let mut deferred: Vec<SwTask> = Vec::new();
    'serve: loop {
        mailbox.idle.store(false, Ordering::Release);
        if mailbox.halt.load(Ordering::Acquire) || registry().is_none() { break; }
        let activating = |inflight: &[(u64, Kind)]| inflight.iter().any(|(_, k)| matches!(k, Kind::Activate));
        let mut queue = if activating(&inflight) { Vec::new() } else { std::mem::take(&mut deferred) };
        while let Some(task) = mailbox.tasks.pop() { queue.push(task); }
        if !queue.is_empty() { idle_since = Instant::now(); }
        for task in queue {
            if !task.wanted() { continue; }
            match task {
                SwTask::Terminate => break 'serve,
                SwTask::SetJitEnabled(enabled) => { runtime.bindings.set_local_jit_enabled(enabled); }
                task @ (SwTask::Fetch(..) | SwTask::Message { .. }) if activating(&inflight) => deferred.push(task),
                SwTask::Activate => match fire(&mut runtime.bindings, "ExtendableEvent", "activate", None, &mut events, |_, _| Ok(())) {
                    Some(eid) => inflight.push((eid, Kind::Activate)),
                    None => if let Some(r) = registry() { r.activate_done(ver_id) },
                },
                SwTask::Fetch(req, caller) => {
                    let fetch = Some((req.url.clone(), caller));
                    // An event that could not run drops its caller, who then decides.
                    if let Some(eid) = fire(&mut runtime.bindings, "FetchEvent", "fetch", fetch, &mut events, |cx, ev| fetch_fields(cx, ev, req)) {
                        inflight.push((eid, Kind::Fetch(Instant::now() + FETCH_EVENT_LIFETIME)));
                        if let Some(s) = scope_of(&mut runtime.bindings.host) {
                            if s.records.get(&eid).is_some_and(|rec| matches!(rec.respond, Respond::NotCalled)) {
                                s.reply(eid, SwReply::Settled(SwFetchInterceptResult::Fallthrough));
                            }
                        }
                    }
                }
                SwTask::Message { payload, client_id, client_url } => {
                    let init = |cx: &mut JsContext, ev: ObjId| message_fields(cx, ev, payload, &client_id, &client_url);
                    if let Some(eid) = fire(&mut runtime.bindings, "ExtendableMessageEvent", "message", None, &mut events, init) {
                        inflight.push((eid, Kind::Message));
                    }
                }
            }
        }
        // An activation that never ends keeps what waits for it, but not for requests that gave up.
        deferred.retain(SwTask::wanted);
        runtime.turn(&mut events);
        log_console(&mut events, &href);
        let now = Instant::now();
        inflight.retain_mut(|(eid, kind)| {
            let fetch = matches!(kind, Kind::Fetch(..));
            let Some(failed) = finished(&mut runtime.bindings, *eid, fetch) else {
                if let Kind::Fetch(deadline) = kind {
                    if *deadline <= now {
                        if let Some(s) = scope_of(&mut runtime.bindings.host) { s.records.remove(eid); }
                        return false;
                    }
                }
                return true;
            };
            match (&*kind, registry()) {
                (Kind::Install, Some(r)) => r.install_done(ver_id, !failed),
                (Kind::Activate, Some(r)) => r.activate_done(ver_id),
                (Kind::Fetch(_), _) => {
                    // Its request has the answer; the event stays until its waitUntil jobs finish.
                    if scope_of(&mut runtime.bindings.host).is_some_and(|s| s.records.contains_key(eid)) {
                        *kind = Kind::Message;
                        return true;
                    }
                }
                _ => {}
            }
            false
        });
        if !inflight.is_empty() { idle_since = now; }
        let idle = now.duration_since(idle_since);
        if inflight.is_empty() && deferred.is_empty() && idle >= SW_IDLE_TIMEOUT && registry().is_none_or(|r| r.idle_exit(ver_id, &mailbox)) { break; }
        let mut wait = SW_IDLE_TIMEOUT.saturating_sub(idle).max(Duration::from_millis(1));
        if let Some(d) = runtime.next_wakeup() { wait = wait.min(d.max(Duration::from_millis(1))); }
        for (_, kind) in &inflight {
            if let Kind::Fetch(deadline) = kind { wait = wait.min(deadline.saturating_duration_since(now)); }
        }
        if !deferred.is_empty() && !activating(&inflight) { continue; }
        mailbox.idle.store(inflight.is_empty() && deferred.is_empty(), Ordering::Release);
        mailbox.tasks.wait(Some(wait));
    }
    // Dropping the session ends its fetches, timers and pending cache answers.
    drop(runtime);
}

/// `FetchEvent` fields: `request`, `clientId`, `resultingClientId`, `replacesClientId`.
fn fetch_fields(cx: &mut JsContext, ev: ObjId, req: SwFetchInterceptRequest) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let dest = match req.destination { RequestDestination::Empty => "", d => d.as_str() };
    let request = crate::fetch_js::make_request(vm, h, req.url, req.method, req.headers, req.body, req.mode, req.credentials, dest);
    field(vm, ev, "request", request);
    let id = vm.new_string(&req.client_id);
    field(vm, ev, "clientId", id);
    let empty = vm.new_string("");
    field(vm, ev, "resultingClientId", empty);
    field(vm, ev, "replacesClientId", empty);
    Ok(())
}

/// `ExtendableMessageEvent` fields: `data`, `origin`, `source` (the sending client), `ports`.
fn message_fields(cx: &mut JsContext, ev: ObjId, payload: WirePayload, client_id: &str, client_url: &str) -> JsResult<()> {
    let (kind, data, ports) = deserialize_message(cx, payload)?;
    let source = client_obj(cx, client_id, client_url)?;
    cx.root(source);
    let origin = Url::parse(client_url).map(|u| u.origin().to_string()).unwrap_or_default();
    let (vm, h) = host_parts(cx)?;
    if kind == "messageerror" {
        let eid = h.receiver_id(vm, JsValue::from_obj(ev), HostClass::Event)?;
        h.live_events.get_mut(&eid).unwrap().event.event_type = kind.into();
    }
    field(vm, ev, "data", data);
    let origin = vm.new_string(&origin);
    field(vm, ev, "origin", origin);
    let empty = vm.new_string("");
    field(vm, ev, "lastEventId", empty);
    field(vm, ev, "source", source);
    let ports = crate::messaging_js::frozen_ports(vm, &ports);
    field(vm, ev, "ports", ports);
    Ok(())
}

#[test]
fn extendable_message_event_adopts_ports_in_transfer_order_and_releases_them() {
    let href = "https://app.example/sw.js";
    let worker_scope = Some(crate::worker_js::WorkerScope::service(Url::parse(href).unwrap(), Arc::default()));
    let config = RuntimeConfig { skip_service_worker: true, worker_scope, ..Default::default() };
    let pool = crate::FetchWorkerHandle::spawn_with_transport(makepad_web_net::MockTransport::default(), &config, Default::default());
    let mut runtime = WorkerRuntime::new(None, config, pool);
    let session = &mut runtime.bindings;
    let mut events = Events::new();
    let js = session.js.as_mut().unwrap();
    js.with_context(Some(&mut session.host), |cx| install_scope(cx, Weak::new(), 1, Url::parse(href).unwrap())).unwrap();
    let list = js.eval_with_host(r#"
        self.addEventListener('message', e => {
            self.received = e instanceof ExtendableMessageEvent && e.source instanceof Client &&
                e.source.id === 'sender' && Object.isFrozen(e.ports) && e.ports.length === 2 && e.ports[0] !== e.ports[1] &&
                e.ports[0] === e.data[0] && e.ports[1] === e.data[1];
            self.refs = e.ports.map(port => new WeakRef(port));
        });
        (() => { const c = new MessageChannel(); return [c.port2, c.port1]; })()
    "#, href, &mut session.host).unwrap();
    let payload = js.with_context(Some(&mut session.host), |cx| {
        let mark = cx.root_mark();
        cx.root(list);
        let result = crate::structured_wire::serialize_with_transfer(cx, list, list, None);
        cx.root_reset(mark);
        result
    }).unwrap();
    let eid = fire(session, "ExtendableMessageEvent", "message", None, &mut events,
        |cx, ev| message_fields(cx, ev, payload, "sender", href)).unwrap();
    assert_eq!(finished(session, eid, false), Some(false));
    let seen = session.js.as_mut().unwrap().eval_with_host("self.received", href, &mut session.host).unwrap();
    assert_eq!(seen.as_bool(), Some(true));
    session.collect_garbage();
    let gone = "self.refs.length === 2 && self.refs.every(ref => ref.deref() === undefined)";
    assert_eq!(session.js.as_mut().unwrap().eval_with_host(gone, href, &mut session.host).unwrap().as_bool(), Some(true));
}

/// A request hears what the worker decided within the event that decided it, not after others.
#[test]
fn a_fetch_event_tells_its_request_at_once_what_it_decided() {
    let href = "https://app.example/sw.js";
    let worker_scope = Some(crate::worker_js::WorkerScope::service(Url::parse(href).unwrap(), Arc::default()));
    let config = RuntimeConfig { skip_service_worker: true, worker_scope, ..Default::default() };
    let pool = crate::FetchWorkerHandle::spawn_with_transport(makepad_web_net::MockTransport::default(), &config, Default::default());
    let mut runtime = WorkerRuntime::new(None, config, pool);
    let session = &mut runtime.bindings;
    let mut events = Events::new();
    let js = session.js.as_mut().unwrap();
    js.with_context(Some(&mut session.host), |cx| install_scope(cx, Weak::new(), 1, Url::parse(href).unwrap())).unwrap();
    js.eval_with_host(r#"
        self.addEventListener('fetch', e => {
            if (e.request.url.endsWith('/rejected')) e.respondWith(Promise.reject(new Error('no')));
            if (e.request.url.endsWith('/slow')) e.respondWith(new Response(new ReadableStream({ start(c) { self.body = c; } })));
            if (e.request.url.endsWith('/unsettled')) e.respondWith(new Promise(() => {}));
        });
    "#, href, &mut session.host).unwrap();
    let waits = Arc::new(());
    let mut ask = |session: &mut PageSession, path: &str| {
        let url = Url::parse(&format!("https://app.example/{path}")).unwrap();
        let req = SwFetchInterceptRequest { url: url.clone(), method: "GET".into(), headers: Vec::new(), body: vec![], mode: RequestMode::Cors,
            credentials: CredentialsMode::Include, destination: RequestDestination::Empty, client_id: String::new() };
        let (reply, heard) = std::sync::mpsc::channel();
        let fetch = Some((url, SwCaller { reply, waits: Arc::downgrade(&waits) }));
        (fire(session, "FetchEvent", "fetch", fetch, &mut events, |cx, ev| fetch_fields(cx, ev, req)).unwrap(), heard)
    };
    let (eid, heard) = ask(session, "rejected");
    assert!(matches!(heard.try_recv(), Ok(SwReply::Settled(SwFetchInterceptResult::NetworkError(_)))));
    assert_eq!(finished(session, eid, true), Some(false));
    let (_, heard) = ask(session, "unsettled");
    assert!(matches!(heard.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    let (eid, heard) = ask(session, "slow");
    assert!(matches!(heard.try_recv(), Ok(SwReply::Accepted)));
    assert_eq!(finished(session, eid, true), None);
    session.js.as_mut().unwrap().eval_with_host("self.body.enqueue(new Uint8Array([111, 107])); self.body.close()", href, &mut session.host).unwrap();
    session.microtasks(&mut Events::new());
    assert!(matches!(heard.try_recv(), Ok(SwReply::Settled(SwFetchInterceptResult::Responded { body, .. })) if body == b"ok"));
    assert_eq!(finished(session, eid, true), Some(false));
}
