#![forbid(unsafe_code)]
//! XMLHttpRequest uses the document fetch pool. A worker ID identifies each send,
//! including during reentrant event handlers that abort or reopen the object.
mod response;
pub(crate) mod upload;

use crate::blob_js::body_from_js;
use crate::events_js::{dispatch, event_handlers, LiveEvent};
use crate::fetch_worker::{DecodedPayload, FetchCompleted, FetchId, FetchJob, FetchPool, NavId, ResourceKind};
use crate::js_host::{accessor, arg, internal, method, own, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use crate::frames::FrameTask;
use crate::fetch_worker::Transfer;
use makepad_web_net::{CancelToken, Headers};
use makepad_web_net::url::percent_decode_bytes;
use crate::timers::PageClock;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::{CredentialsMode, FetchMetadata, MimeType, RedirectMode, RequestDestination, RequestMode, Url};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ready {
    Unsent,
    Opened,
    Headers,
    Loading,
    Done,
}

struct Request {
    doc: NodeId,
    obj: ObjId,
    ready: Ready,
    generation: u64,
    url: Option<Url>,
    basic_auth: Option<String>,
    method: String,
    /// Repeats grow a value in place.
    headers: Vec<(String, String)>,
    asynchronous: bool,
    credentials: bool,
    timeout: u32,
    response_type: String,
    override_mime: Option<MimeType>,
    response: Option<response::Response>,
    active: Option<Active>,
}

struct Active {
    owner: FrameTask,
    cancel: CancelToken,
    redirects: Option<Box<crate::csp::RedirectCheck>>,
    total: Option<u64>,
    worker: FetchId,
    started: f64,
    deadline: Option<u64>,
    upload: Option<usize>,
}

pub(crate) struct Requests {
    pub(crate) reads: HashMap<FetchId, (u64, ObjId, FrameTask)>,
    receiving: HashMap<FetchId, u64>,
    states: HashMap<u64, Request>,
    active: BTreeSet<u64>,
    // PageClock is nonnegative. Its f64 bits have the same ordering as time.
    deadlines: BTreeSet<(u64, u64)>,
    // Keep requests in send order until the script task returns. An abort
    // or reopen in the same task drops the body before it reaches transport.
    pending: BTreeMap<u64, (u64, FetchJob, FetchMetadata, Option<String>)>,
    failed: Vec<(u64, FetchId)>,
    aborted: Vec<(u64, u64)>,
    pub navigation: Option<NavId>,
    /// The page clock, for a request's time of submission; set by the first `send()`.
    clock: Option<PageClock>,
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            reads: HashMap::new(), receiving: HashMap::new(),
            states: Default::default(),
            active: Default::default(),
            deadlines: Default::default(),
            pending: BTreeMap::new(),
            failed: vec![],
            aborted: vec![],
            navigation: Some(NavId(0)),
            clock: None,
        }
    }
}

impl Requests {
    pub fn trace_active(&self, tr: &mut GcTracer<'_>) {
        for (_, ctrl, _) in self.reads.values() { tr.mark_obj(*ctrl); }
        for id in &self.active {
            tr.mark_obj(self.states[id].obj);
        }
    }
    pub fn trace(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(res) = self.states.get(&id).and_then(|r| r.response.as_ref()) {
            for value in [res.text, res.cached].into_iter().flatten() {
                tr.mark_value(value);
            }
        }
    }
    pub fn forget(&mut self, id: u64) {
        self.states.remove(&id);
    }
    fn finish(&mut self, id: u64) -> Option<Active> {
        let active = self.states.get_mut(&id)?.active.take()?;
        self.active.remove(&id);
        self.receiving.remove(&active.worker);
        self.pending.remove(&active.worker.0);
        if let Some(d) = active.deadline {
            self.deadlines.remove(&(d, id));
        }
        Some(active)
    }
    fn update_deadline(&mut self, id: u64) {
        let r = self.states.get_mut(&id).unwrap();
        let Some(a) = &mut r.active else { return };
        if let Some(d) = a.deadline.take() {
            self.deadlines.remove(&(d, id));
        }
        if r.timeout > 0 && r.asynchronous {
            let d = (a.started + f64::from(r.timeout)).to_bits();
            self.deadlines.insert((d, id));
            a.deadline = Some(d);
        }
    }
    /// The document that made request `id`.
    pub(crate) fn document_of(&self, id: u64) -> Option<NodeId> { self.states.get(&id).map(|r| r.doc) }

    pub(crate) fn submit_pending(&mut self, worker: &FetchPool) {
        for (_, (id, job, meta, auth)) in std::mem::take(&mut self.pending) {
            let fetch = job.fetch_id;
            let Some(active) = self.states.get_mut(&id).and_then(|r| r.active.as_mut()) else { continue };
            let exchange = upload::Exchange { cancel: active.cancel.clone(), keepalive: false, upload: None, last_id: None };
            if worker.submit_stream(job, meta, auth, active.redirects.take(), exchange, None).is_err() {
                self.failed.push((id, fetch));
            }
            // The request leaves now, however long the task that sent it ran on: its
            // `timeout` counts from here.
            if let Some(now) = self.clock.as_ref().map(PageClock::timer_base) {
                if let Some(a) = self.states.get_mut(&id).and_then(|r| r.active.as_mut()) {
                    a.started = now;
                    self.update_deadline(id);
                }
            }
        }
    }

    pub fn wakeup(&self, now: f64) -> Option<Duration> {
        if !self.failed.is_empty() || !self.pending.is_empty() || !self.aborted.is_empty() {
            return Some(Duration::ZERO);
        }
        // A body completion wakes the embedder even when no timer is due.
        // Keep a blocking page pump receptive while its reader is away.
        let Some(&(d, _)) = self.deadlines.first() else {
            return (!self.reads.is_empty() || !self.receiving.is_empty()).then(|| makepad_web_net::NetLimits::default().idle_progress_timeout);
        };
        Some(Duration::from_secs_f64(((f64::from_bits(d) - now) / 1000.).max(0.)))
    }
    pub fn abort_inflight_on_stop(&mut self, worker: &FetchPool, doc: Option<NodeId>) {
        for &id in &self.active {
            let Some(r) = self.states.get_mut(&id) else { continue };
            if doc.is_some_and(|doc| r.doc != doc) { continue; }
            let Some(a) = &mut r.active else { continue };
            if a.worker == FetchId(0) { continue; }
            a.cancel.cancel();
            worker.cancel_fetch(a.worker);
            self.pending.remove(&a.worker.0);
            self.receiving.remove(&a.worker);
            if let Some(deadline) = a.deadline.take() { self.deadlines.remove(&(deadline, id)); }
            a.worker = FetchId(0);
            self.aborted.push((id, r.generation));
        }
    }

    pub fn abandon(&mut self, nav: NavId) {
        self.reads.clear();
        self.receiving.clear();
        for id in std::mem::take(&mut self.active) {
            let r = self.states.get_mut(&id).unwrap();
            r.generation += 1;
            if let Some(active) = r.active.take() { active.cancel.cancel(); }
            r.ready = Ready::Done;
            r.response = None;
        }
        self.deadlines.clear();
        self.pending.clear();
        self.failed.clear();
        self.aborted.clear();
        self.navigation = Some(nav);
    }

    pub(crate) fn inflight_count(&self) -> usize { self.active.len() + self.reads.len() }
    pub(crate) fn method_of(&self, id: u64) -> Option<&str> { self.states.get(&id).map(|r| r.method.as_str()) }
}

pub(crate) fn construct(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("XMLHttpRequest requires new"));
    }
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "XMLHttpRequest")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (vm, h) = host_parts(cx)?;
    let upload_id = h.fresh_id();
    let upload = h.alloc_with_proto(
        vm,
        HostClass::EventTargetObj,
        h.proto(vm, "XMLHttpRequestUpload"),
        upload_id,
        vec![],
    );
    h.host_event_targets.insert(upload_id, vec![]);
    let id = h.fresh_id();
    let value = h.alloc_with_proto(vm, HostClass::Xhr, proto, id, vec![upload]);
    h.host_event_targets.insert(id, vec![]);
    // The object's own realm, not the caller's, gives its base URL and origin.
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    h.xhrs.states.insert(
        id,
        Request {
            doc,
            obj: value.as_obj().unwrap(),
            ready: Ready::Unsent,
            generation: 0,
            url: None,
            basic_auth: None,
            method: String::new(),
            headers: vec![],
            asynchronous: true,
            credentials: false,
            timeout: 0,
            response_type: String::new(),
            override_mime: None,
            response: None,
            active: None,
        },
    );
    Ok(value)
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.bootstrap_root_proto("XMLHttpRequest");
    let ctor = own(vm, vm.global, "XMLHttpRequest").as_obj().unwrap();
    for (state, name) in ["UNSENT", "OPENED", "HEADERS_RECEIVED", "LOADING", "DONE"]
        .iter()
        .enumerate()
    {
        let key = vm.atoms.intern(name);
        for o in [ctor, proto] {
            vm.define_value(
                o,
                key,
                JsValue::from_i32(state as i32),
                PropFlags(PropFlags::ENUMERABLE),
            );
        }
    }
    event_handlers!(vm, h.bootstrap_root_proto("XMLHttpRequestEventTarget");
        "loadstart", "progress", "load", "error", "abort", "timeout", "loadend");
    event_handlers!(vm, proto; "readystatechange");
    method(vm, proto, "open", 2, open);
    method(vm, proto, "send", 0, send);
    method(vm, proto, "abort", 0, abort);
    method(vm, proto, "setRequestHeader", 2, response::set_header);
    method(vm, proto, "getResponseHeader", 1, response::get_header);
    method(vm, proto, "getAllResponseHeaders", 0, response::all_headers);
    method(vm, proto, "overrideMimeType", 1, response::override_mime);
    macro_rules! readonly { ($($key:literal),*) => { $(accessor(vm,proto,$key,Some(|cx,t,_|response::get(cx,t,$key)),None);)* }; }
    readonly!(
        "readyState",
        "status",
        "statusText",
        "responseText",
        "responseURL",
        "upload"
    );
    if h.config.worker_scope.is_none() {
        readonly!("responseXML");
    }
    accessor(vm, proto, "response", Some(response::value), None);
    macro_rules! writable { ($($key:literal),*) => { $(accessor(vm,proto,$key,Some(|cx,t,_|response::get(cx,t,$key)),
        Some(|cx,t,a|set(cx,t,arg(a,0),$key)));)* }; }
    writable!("withCredentials", "timeout", "responseType");
}

fn receiver(cx: &mut JsContext, target: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| h.receiver_id(vm, target, HostClass::Xhr))
}
fn set(cx: &mut JsContext, t: JsValue, v: JsValue, key: &str) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    let ty = if key == "responseType" {
        Some(cx.to_string(v)?.to_string())
    } else {
        None
    };
    let timeout = if key == "timeout" { cx.to_uint32(v)? } else { 0 };
    let (vm, h) = host_parts(cx)?;
    let r = h.xhrs.states.get_mut(&id).unwrap();
    match key {
        "withCredentials" => {
            if r.ready > Ready::Opened || r.active.is_some() {
                return Err(h.dom_exception(vm, "InvalidStateError", "The request has already been sent"));
            }
            r.credentials = vm.truthy(v);
        }
        "timeout" => {
            if !r.asynchronous && h.config.worker_scope.is_none() {
                return Err(h.dom_exception(
                    vm,
                    "InvalidAccessError",
                    "Synchronous Window requests cannot set timeout",
                ));
            }
            r.timeout = timeout;
            h.xhrs.update_deadline(id);
        }
        _ => {
            let ty = ty.unwrap();
            // Workers have no documents: the value is ignored there.
            if !matches!(ty.as_str(), "" | "text" | "json" | "blob" | "arraybuffer" | "document")
                || ty == "document" && h.config.worker_scope.is_some()
            {
                return Ok(JsValue::UNDEFINED);
            }
            if r.ready >= Ready::Loading {
                return Err(h.dom_exception(vm, "InvalidStateError", "The response has started loading"));
            }
            if !r.asynchronous && h.config.worker_scope.is_none() {
                return Err(h.dom_exception(
                    vm,
                    "InvalidAccessError",
                    "Synchronous document requests use text responses",
                ));
            }
            r.response_type = ty;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn open(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    if a.len() < 2 {
        return Err(cx.vm.type_error("open requires a method and URL"));
    }
    let raw = cx.to_string(a[0])?;
    if raw.chars().any(|c| u32::from(c) > 255) {
        return Err(cx.vm.type_error("HTTP method is not a ByteString"));
    }
    let address = cx.to_string(a[1])?;
    let asynchronous = a.get(2).is_none_or(|v| v.is_undefined() || cx.vm.truthy(*v));
    let mut credential = |i| -> JsResult<Option<String>> {
        let v = arg(a, i);
        if v.is_nullish() {
            Ok(None)
        } else {
            Ok(Some(cx.to_string(v)?.to_string()))
        }
    };
    let user = credential(3)?;
    let password = credential(4)?;
    let changed = with_host(cx, |vm, h| {
        if !crate::fetch_js::token(&raw) {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid HTTP method"));
        }
        let method = makepad_web_net::normalize_method(&raw)
            .map_err(|_| h.dom_exception(vm, "SecurityError", "Forbidden HTTP method"))?;
        let doc = h.xhrs.states[&id].doc;
        if !h.is_active_doc(doc) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The document is not fully active"));
        }
        let base = h.document_base(doc);
        let mut url = Url::parse_with_base(&address, &base)
            .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid URL"))?;
        crate::charset::encode_url_query(&mut url, &address, h.document_charset(doc));
        let mut basic_auth = None;
        if matches!(url.scheme(), "http" | "https") {
            let (user, pass) = (
                user.map(String::into_bytes)
                    .unwrap_or_else(|| percent_decode_bytes(url.username())),
                password
                    .map(String::into_bytes)
                    .unwrap_or_else(|| percent_decode_bytes(url.password())),
            );
            if !user.is_empty() || !pass.is_empty() {
                let encoded = makepad_base64::base64_encode(
                    &[&user[..], b":", &pass[..]].concat(),
                    &makepad_base64::BASE64_STANDARD,
                );
                basic_auth = Some(format!("Basic {}", std::str::from_utf8(&encoded).unwrap()));
            }
            // Credentials never form part of the exposed response URL or the referrer.
            if !url.username().is_empty() || !url.password().is_empty() {
                let address = format!(
                    "{}{}{}",
                    url.origin(),
                    url.path(),
                    url.query().map_or_else(String::new, |q| format!("?{q}"))
                );
                url = Url::parse(&address).map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid URL"))?;
            }
        }
        let r = &h.xhrs.states[&id];
        if !asynchronous && h.config.worker_scope.is_none() && (!r.response_type.is_empty() || r.timeout != 0) {
            return Err(h.dom_exception(
                vm,
                "InvalidAccessError",
                "Synchronous Window requests require the default responseType and timeout",
            ));
        }
        if let Some(active) = h.xhrs.finish(id) {
            active.cancel.cancel();
            h.worker.cancel_fetch(active.worker);
        }
        let r = h.xhrs.states.get_mut(&id).unwrap();
        let changed = r.ready != Ready::Opened;
        r.generation += 1;
        r.ready = Ready::Opened;
        r.url = Some(url);
        r.basic_auth = basic_auth;
        r.method = method;
        r.headers.clear();
        r.asynchronous = asynchronous;
        r.response = None;
        Ok(changed)
    })?;
    if changed {
        fire(cx, t, "readystatechange", 0, None)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn fire(cx: &mut JsContext, target: JsValue, kind: &str, loaded: usize, total: Option<u64>) -> JsResult<()> {
    let ev = with_host(cx, |vm, h| {
        let progress = kind != "readystatechange";
        let mut live = LiveEvent::new(kind, false, false, JsValue::NULL);
        if progress {
            live.progress = Some((total.is_some_and(|n| n != 0), loaded as f64, total.unwrap_or(0) as f64));
        }
        let (_, v) = h.new_event(vm, if progress { "ProgressEvent" } else { "Event" }, live);
        Ok(v)
    })?;
    dispatch(cx, target, ev).map(|_| ())
}

fn current(cx: &mut JsContext, id: u64, generation: u64) -> JsResult<bool> {
    with_host(cx, |_, h| Ok(h.xhrs.states[&id].generation == generation))
}

/// The body a `send()` argument makes, with the `Content-Type` it brings.
struct SendBody {
    bytes: Vec<u8>,
    present: bool,
    content_type: Option<String>,
    /// A string, a document or `URLSearchParams`: an author's `charset` must then say UTF-8.
    utf8_text: bool,
}

fn send_body(cx: &mut JsContext, v: JsValue) -> JsResult<SendBody> {
    let (document, object) = with_host(cx, |vm, h| {
        let node = h.try_id(vm, v, HostClass::Node).map(crate::shadow_js::node_id);
        let document = node.filter(|&n| h.page.dom.node(n).is_some_and(|n| n.is_document())).map(|n| {
            if h.documents.xml.contains(&n) {
                (h.serialize_xml(n, true), "application/xml")
            } else {
                (h.page.dom.serialize_children(n), "text/html")
            }
        });
        let object = [HostClass::Blob, HostClass::FormData].into_iter()
            .any(|class| h.try_id(vm, v, class).is_some());
        Ok((document, object))
    })?;
    if let Some((text, mime)) = document {
        cx.vm.check_alloc(text.len())?;
        return Ok(SendBody { bytes: text.into_bytes(), present: true,
            content_type: Some(format!("{mime};charset=UTF-8")), utf8_text: true });
    }
    let utf8_text = !object && !v.is_nullish() && cx.vm.as_bytes_view(v).is_none();
    let mut headers = Vec::new();
    let (bytes, present) = body_from_js(cx, v, &mut headers)?;
    Ok(SendBody { bytes, present, content_type: headers.pop().map(|(_, v)| v.into()), utf8_text })
}

/// `content_type` with a `charset` parameter other than UTF-8 rewritten, else `None`.
fn with_utf8_charset(content_type: &str) -> Option<String> {
    let mut mime = MimeType::parse(content_type)?;
    let charset = mime.parameters.iter_mut().find(|(name, _)| name == "charset")?;
    if charset.1.eq_ignore_ascii_case("utf-8") {
        return None;
    }
    charset.1 = "UTF-8".into();
    Some(mime.serialize())
}

fn send(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    // The argument is converted before any step of send() reads the request.
    let body = send_body(cx, arg(args, 0))?;
    let (generation, ignore_body, mut headers) = with_host(cx, |vm, h| {
        let r = &h.xhrs.states[&id];
        if r.ready != Ready::Opened || r.active.is_some() || !h.is_active_doc(r.doc) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Request is not open for sending"));
        }
        Ok((
            r.generation,
            matches!(r.method.as_str(), "GET" | "HEAD"),
            r.headers.iter().map(|(k, v)| (k.into(), v.into())).collect::<Headers>(),
        ))
    })?;
    let (body, has_body) = if ignore_body {
        (vec![], false)
    } else {
        if let Some((_, value)) = headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            if let Some(utf8) = body.utf8_text.then(|| with_utf8_charset(value)).flatten() {
                *value = utf8.into();
            }
        } else if let Some(content_type) = body.content_type {
            headers.push(("Content-Type".into(), content_type.into()));
        }
        (body.bytes, body.present)
    };
    let (job, meta, auth, async_mode, upload, nav, worker, sync_timeout) = with_host(cx, |vm, h| {
        let upload = internal(vm, t, 0);
        let upload_id = h.receiver_id(vm, upload, HostClass::EventTargetObj)?;
        let listeners = !h.host_event_targets[&upload_id].is_empty();
        let doc = h.xhrs.states[&id].doc;
        h.settle_meta_policies(doc);
        let mut url = h.xhrs.states[&id].url.clone().unwrap();
        h.upgrade_insecure(doc, &mut url);
        let allowed = (h.xhrs.states[&id].asynchronous || h.feature_allowed(doc, "sync-xhr", true))
            && h.csp_allows_request(doc, &crate::csp::Request::new(&url, crate::csp::Destination::Connect), Some(vm));
        let origin = h.document_origin(doc);
        let meta = FetchMetadata {
            destination: RequestDestination::Empty,
            referrer: h.document_referrer_url(doc),
            referrer_policy: h.document_referrer_policy(doc),
            user_activated: false,
            top_level: h.fetch_top_level(doc),
            embedder_policy: h.document_coep(doc),
            ..Default::default()
        };
        let owner = FrameTask::of(h, h.frames.frame_of_doc(doc));
        let redirects = h.csp(doc).map(|csp| crate::csp::RedirectCheck::new(csp,
            &crate::csp::Request::new(&url, crate::csp::Destination::Connect)));
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if r.generation != generation || r.ready != Ready::Opened || r.active.is_some() {
            return Err(h.dom_exception(vm, "InvalidStateError", "The request changed during body conversion"));
        }
        let worker_id = FetchId(h.worker.handle());
        let upload_len = (has_body && listeners && r.asynchronous).then_some(body.len());
        let nav = h.xhrs.navigation.filter(|_| allowed);
        let job = FetchJob {
            nav_id: nav.unwrap_or(NavId(0)),
            fetch_id: worker_id,
            kind: ResourceKind::Xhr {
                id,
                // Listeners force a preflight only when there is a body to upload.
                // A synchronous request reports no upload, so it forces no preflight.
                upload_listeners: listeners && has_body && r.asynchronous,
            },
            url,
            origin: Some(origin),
            allow_file: false,
            method: r.method.clone(),
            headers,
            body,
            mode: RequestMode::Cors,
            redirect: RedirectMode::Follow,
            credentials: if r.credentials {
                CredentialsMode::Include
            } else {
                CredentialsMode::SameOrigin
            },
        };
        let started = h.clock.now();
        h.xhrs.clock = Some(h.clock.clone());
        r.active = Some(Active {
            owner, redirects, cancel: CancelToken::new(), total: None,
            worker: worker_id,
            started,
            deadline: None,
            upload: upload_len,
        });
        let result = (
            job,
            meta,
            r.basic_auth.clone(),
            r.asynchronous,
            upload_len,
            nav,
            h.worker.clone(),
            // Only a worker's synchronous request can carry a `timeout` of its own.
            match r.timeout {
                0 => h.config.sync_xhr_timeout,
                ms => std::time::Duration::from_millis(ms.into()).min(h.config.sync_xhr_timeout),
            },
        );
        h.xhrs.active.insert(id);
        h.xhrs.update_deadline(id);
        Ok(result)
    })?;
    let fetch = job.fetch_id;
    guard_request(cx, id, fetch, |cx| {
        if async_mode {
            fire(cx, t, "loadstart", 0, None)?;
            if !current(cx, id, generation)? {
                return Ok(JsValue::UNDEFINED);
            }
            if let Some(n) = upload {
                fire(cx, internal(cx.vm, t, 0), "loadstart", 0, Some(n as u64))?;
                if !current(cx, id, generation)? {
                    return Ok(JsValue::UNDEFINED);
                }
            }
            with_host(cx, |_, h| {
                if nav.is_some() {
                    h.xhrs.pending.insert(fetch.0, (id, job, meta, auth));
                } else {
                    h.xhrs.failed.push((id, fetch));
                }
                if let Some(wake) = &h.config.wake { wake(); }
                Ok(())
            })?;
        } else {
            let (redirects, exchange) = with_host(cx, |_, h| {
                h.xhrs.submit_pending(&worker);
                let active = h.xhrs.states.get_mut(&id).unwrap().active.as_mut().unwrap();
                Ok((active.redirects.take(), upload::Exchange { cancel: active.cancel.clone(), keepalive: false, upload: None, last_id: None }))
            })?;
            let (tx, rx) = channel();
            let outcome = if nav.is_none() || worker.submit_stream(job, meta, auth, redirects, exchange, Some(tx)).is_err() {
                Err("error")
            } else {
                rx.recv_timeout(sync_timeout).map_err(|e| {
                    if e == RecvTimeoutError::Timeout {
                        "timeout"
                    } else {
                        "error"
                    }
                })
            };
            match outcome {
                Ok(done) => {
                    let (_, h) = host_parts(cx)?;
                    if let Some(sample) = PageSession::resource_net_sample(h, &done) {
                        crate::perf_observer_js::record_resource_from_net(h, sample);
                    }
                    complete(cx, id, fetch, done.result)?;
                }
                Err(kind) => fail(cx, id, kind)?,
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

// A handler may exhaust its script budget before the request can be submitted
// or finished. Release its pending root, preserving a replacement request.
fn guard_request<T>(
    cx: &mut JsContext,
    id: u64,
    fetch: FetchId,
    run: impl FnOnce(&mut JsContext) -> JsResult<T>,
) -> JsResult<T> {
    let result = run(cx);
    if result.is_err() {
        with_host(cx, |_, h| {
            if h.xhrs
                .states
                .get(&id)
                .and_then(|r| r.active.as_ref())
                .is_some_and(|a| a.worker == fetch)
            {
                h.worker.cancel_fetch(fetch);
                if let Some(active) = h.xhrs.finish(id) { active.cancel.cancel(); }
                let r = h.xhrs.states.get_mut(&id).unwrap();
                r.ready = Ready::Done;
                r.response = None;
                r.generation += 1;
            }
            Ok(())
        })?;
    }
    result
}

fn abort(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    let (active, generation) = with_host(cx, |_, h| {
        let r = &h.xhrs.states[&id];
        Ok((r.active.is_some(), r.generation))
    })?;
    if active {
        fail(cx, id, "abort")?;
    }
    let (_, h) = host_parts(cx)?;
    let r = h.xhrs.states.get_mut(&id).unwrap();
    if r.ready == Ready::Done && r.generation == generation + u64::from(active) {
        r.ready = Ready::Unsent;
        r.response = None;
        r.generation += 1;
    }
    Ok(JsValue::UNDEFINED)
}

fn fail(cx: &mut JsContext, id: u64, kind: &str) -> JsResult<()> {
    let (generation, t, upload, async_mode) = with_host(cx, |_, h| {
        let active = h.xhrs.finish(id).expect("active XHR");
        active.cancel.cancel();
        h.worker.cancel_fetch(active.worker);
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if matches!(kind, "error" | "timeout") && makepad_web_net::diag::diag_enabled() {
            if let Some(url) = &r.url { makepad_web_net::diag::resource_failure("xhr", url, kind); }
        }
        r.ready = Ready::Done;
        r.response = None;
        r.generation += 1;
        Ok((r.generation, JsValue::from_obj(r.obj), active.upload, r.asynchronous))
    })?;
    if !async_mode {
        return with_host(cx, |vm, h| {
            Err(h.dom_exception(
                vm,
                if kind == "timeout" {
                    "TimeoutError"
                } else {
                    "NetworkError"
                },
                if kind == "timeout" {
                    "The request timed out"
                } else {
                    "The request failed"
                },
            ))
        });
    }
    cx.root(t);
    fire(cx, t, "readystatechange", 0, None)?;
    // A handler that reopened the object unset the upload listener flag; the object's own
    // events of the ended request still fire.
    if upload.is_some() && current(cx, id, generation)? {
        let target = internal(cx.vm, t, 0);
        for event in [kind, "loadend"] {
            fire(cx, target, event, 0, None)?;
        }
    }
    for event in [kind, "loadend"] {
        fire(cx, t, event, 0, None)?;
    }
    Ok(())
}

fn complete(cx: &mut JsContext, id: u64, fetch: FetchId, result: Result<DecodedPayload, String>) -> JsResult<()> {
    let request = with_host(cx, |_, h| {
        Ok(h.xhrs.states.get(&id).and_then(|r| {
            let a = r.active.as_ref().filter(|a| a.worker == fetch)?;
            Some((r.generation, JsValue::from_obj(r.obj), r.asynchronous, a.upload))
        }))
    })?;
    let Some((generation, t, asynchronous, upload)) = request else {
        return Ok(());
    };
    cx.root(t);
    let Ok(DecodedPayload::Bytes {
        bytes,
        headers,
        final_url,
        status,
        status_text,
        ..
    }) = result
    else {
        return fail(cx, id, "error");
    };
    if cx.vm.check_alloc(bytes.len()).is_err() {
        return fail(cx, id, "error");
    }
    let loaded = bytes.len();
    // A decoded body no longer has the length the wire named.
    let encoded = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-encoding") && !v.trim().eq_ignore_ascii_case("identity"));
    let total = headers
        .iter()
        .filter(|_| !encoded)
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok());
    if let Some(n) = upload {
        let target = internal(cx.vm, t, 0);
        with_host(cx, |_, h| {
            h.xhrs.states.get_mut(&id).unwrap().active.as_mut().unwrap().upload = None;
            Ok(())
        })?;
        for kind in ["progress", "load", "loadend"] {
            fire(cx, target, kind, n, Some(n as u64))?;
            if !current(cx, id, generation)? {
                return Ok(());
            }
        }
    }
    with_host(cx, |_, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if status >= 400 && makepad_web_net::diag::diag_enabled() {
            if let Some(url) = &r.url { makepad_web_net::diag::resource_failure("xhr", url, &status.to_string()); }
        }
        r.response = Some(response::Response::new(bytes, headers, final_url, status, status_text));
        r.active.as_mut().unwrap().total = total;
        if asynchronous {
            r.ready = Ready::Headers;
        }
        Ok(())
    })?;
    if asynchronous {
        fire(cx, t, "readystatechange", 0, None)?;
        if !current(cx, id, generation)? {
            return Ok(());
        }
        let body = with_host(cx, |_, h| Ok(h.worker.take_body(fetch)))?;
        if let Some(body) = body {
            return with_host(cx, |_, h| {
                h.xhrs.receiving.insert(fetch, id);
                h.worker.pull(fetch, body);
                Ok(())
            });
        }
        if loaded != 0 {
            with_host(cx, |_, h| {
                h.xhrs.states.get_mut(&id).unwrap().ready = Ready::Loading;
                Ok(())
            })?;
            fire(cx, t, "readystatechange", 0, None)?;
            if !current(cx, id, generation)? {
                return Ok(());
            }
        }
        fire(cx, t, "progress", loaded, total)?;
        if !current(cx, id, generation)? {
            return Ok(());
        }
    }
    finish_response(cx, id, generation, t, loaded, total)
}

fn finish_response(cx: &mut JsContext, id: u64, generation: u64, t: JsValue, loaded: usize, total: Option<u64>) -> JsResult<()> {
    with_host(cx, |_, h| {
        h.xhrs.finish(id);
        let request = h.xhrs.states.get_mut(&id).unwrap();
        request.ready = Ready::Done;
        if let Some(response) = &mut request.response { response.text = None; }
        Ok(())
    })?;
    fire(cx, t, "readystatechange", 0, None)?;
    for kind in ["load", "loadend"] {
        if !current(cx, id, generation)? {
            return Ok(());
        }
        fire(cx, t, kind, loaded, total)?;
    }
    Ok(())
}

impl WebHost {
    pub(crate) fn drop_stale_xhrs(&mut self) {
        let stale: Vec<_> = self.xhrs.active.iter().copied().filter(|id|
            self.xhrs.states[id].active.as_ref().is_some_and(|a| !self.frame_task_live(a.owner))).collect();
        for id in stale {
            if let Some(active) = self.xhrs.finish(id) {
                active.cancel.cancel();
                self.worker.cancel_fetch(active.worker);
            }
        }
    }
}

fn receive(cx: &mut JsContext, id: u64, transfer: Transfer) -> JsResult<()> {
    let Transfer::Read { id: fetch, body, result } = transfer else { return Ok(()) };
    let Ok(bytes) = result else { return fail(cx, id, "error") };
    let (generation, t, loaded, total) = with_host(cx, |vm, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        let response = r.response.as_mut().unwrap();
        if let Some(bytes) = &bytes {
            vm.check_alloc(response.bytes.len().saturating_add(bytes.len()))?;
            response.bytes.try_reserve(bytes.len()).map_err(|_| vm.range_error("XHR allocation failed"))?;
            response.bytes.extend_from_slice(bytes);
            response.text = None;
            r.ready = Ready::Loading;
        }
        Ok((r.generation, JsValue::from_obj(r.obj), response.bytes.len(), r.active.as_ref().unwrap().total))
    })?;
    cx.root(t);
    if bytes.is_some() {
        fire(cx, t, "readystatechange", 0, None)?;
        if !current(cx, id, generation)? { return Ok(()); }
    }
    if bytes.is_some() || loaded == 0 {
        fire(cx, t, "progress", loaded, total)?;
        if !current(cx, id, generation)? { return Ok(()); }
    }
    if bytes.is_some() {
        with_host(cx, |_, h| { h.worker.pull(fetch, body); Ok(()) })
    } else {
        finish_response(cx, id, generation, t, loaded, total)
    }
}

impl PageSession {
    fn deliver_transfers(&mut self, events: &mut Events) {
        for mut transfer in self.worker.take_transfers() {
            if let Some(mut done) = transfer.finished().filter(|done| done.nav_id == self.nav_id) {
                if let Some(sample) = Self::resource_net_sample(&self.host, &done) {
                    crate::perf_observer_js::record_resource_from_net(&mut self.host, sample);
                }
                self.expire_overrun_xhr(&done, events);
                self.devtools_net_answered(&mut done);
            }
            let (sid, root, owner) = match &transfer {
                Transfer::Read { id, .. } => {
                    let fetch = *id;
                    if let Some(&id) = self.host.xhrs.receiving.get(&fetch) {
                        self.xhr_task(id, events, |cx| guard_request(cx, id, fetch, |cx| receive(cx, id, transfer)));
                        continue;
                    }
                    let Some(read) = self.host.xhrs.reads.remove(&fetch) else { continue };
                    read
                }
                Transfer::Written { id, .. } => {
                    let Some(p) = self.host.pending_fetches.get(id) else { continue };
                    let Some((sid, obj)) = p.upload else { continue };
                    (sid, obj, p.capability.owner())
                }
            };
            if !self.host.frame_task_live(owner) { continue; }
            if !self.invoke_callback(|cx| crate::frames::with_frame(cx, owner.frame.map(Some), |cx| {
                cx.root(JsValue::from_obj(root));
                crate::streams_js::transfer_ready(cx, sid, transfer)
            })) { continue; }
            self.microtasks_in(owner.frame, events);
            self.after_turn(events);
        }
    }

    /// Runs a task of request `id` in its document's frame; a request whose document is gone
    /// ends without a callback.
    fn xhr_task(&mut self, id: u64, events: &mut Events, f: impl FnOnce(&mut JsContext) -> JsResult<()>) {
        let Some(doc) = self.host.xhrs.states.get(&id).map(|r| r.doc) else { return };
        if !self.host.is_active_doc(doc) || self.host.xhrs.states[&id].active.as_ref().is_some_and(|a| !self.host.frame_task_live(a.owner)) {
            if let Some(active) = self.host.xhrs.finish(id) { active.cancel.cancel(); self.host.worker.cancel_fetch(active.worker); }
            return;
        }
        let frame = self.host.frames.frame_of_doc(doc);
        if !self.invoke_callback(|cx| crate::frames::with_frame(cx, frame.map(Some), f)) { return; }
        self.microtasks_in(frame, events);
        self.after_turn(events);
    }
    pub(crate) fn xhr_arrived(
        &mut self,
        id: u64,
        fetch: FetchId,
        result: Result<DecodedPayload, String>,
        events: &mut Events,
    ) {
        self.xhr_task(id, events, |cx| {
            guard_request(cx, id, fetch, |cx| complete(cx, id, fetch, result))
        });
    }
    /// An answer that took longer than its request's `timeout` lost the race, whenever the
    /// turn that sees it runs.
    pub(crate) fn expire_overrun_xhr(&mut self, done: &FetchCompleted, events: &mut Events) {
        let ResourceKind::Xhr { id, .. } = done.kind else { return };
        let Some(t) = done.telemetry.as_ref().filter(|_| done.nav_id == self.nav_id) else { return };
        let took = t.finished.saturating_duration_since(t.started).as_secs_f64() * 1000.;
        let overran = self.host.xhrs.states.get(&id).is_some_and(|r| {
            r.active.as_ref().is_some_and(|a| a.worker == done.fetch_id && a.deadline.is_some()) && took > f64::from(r.timeout)
        });
        if overran {
            self.xhr_task(id, events, |cx| fail(cx, id, "timeout"));
        }
    }
    /// Starts queued requests and reports the ones aborted or unable to start.
    pub(crate) fn step_xhr_requests(&mut self, events: &mut Events) {
        let document = self.document;
        self.host.xhrs.submit_pending(&self.worker);
        for (id, generation) in std::mem::take(&mut self.host.xhrs.aborted) {
            let still_active = self
                .host
                .xhrs
                .states
                .get(&id)
                .is_some_and(|r| r.active.is_some() && r.generation == generation);
            if still_active {
                self.xhr_task(id, events, |cx| fail(cx, id, "abort"));
                if self.document != document {
                    return;
                }
            }
        }
        for (id, fetch) in std::mem::take(&mut self.host.xhrs.failed) {
            self.xhr_arrived(id, fetch, Err("Request could not start".into()), events);
            if self.document != document {
                return;
            }
        }
    }
    /// Times out what is still unanswered past its deadline. Runs once the answers that came
    /// are delivered: a long task never times out a response that arrived in time.
    pub(crate) fn step_xhr_deadlines(&mut self, events: &mut Events) {
        self.deliver_transfers(events);
        let document = self.document;
        let now = self.host.clock.now();
        // Take a snapshot before dispatch. A handler can reopen, cancel or
        // change the timeout of any request, including ones due on this turn.
        let due: Vec<_> = self
            .host
            .xhrs
            .deadlines
            .range(..=(now.to_bits(), u64::MAX))
            .copied()
            .collect();
        for (d, id) in due {
            if self.host.xhrs.deadlines.contains(&(d, id)) {
                self.xhr_task(id, events, |cx| fail(cx, id, "timeout"));
                if self.document != document {
                    return;
                }
            }
        }
    }
}
