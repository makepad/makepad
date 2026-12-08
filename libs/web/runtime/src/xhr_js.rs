#![forbid(unsafe_code)]
//! XMLHttpRequest uses the document fetch pool. A worker ID identifies each send,
//! including during reentrant event handlers that abort or reopen the object.
mod response;
pub(crate) mod upload;

use crate::blob_js::body_from_js;
use crate::events_js::{dispatch, install_handler, LiveEvent};
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, FetchPool, NavId, ResourceKind};
use crate::js_host::{accessor, arg, internal, method, own, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_dom::NodeId;
use makepad_web_net::{CredentialsMode, FetchMetadata, RedirectMode, RequestDestination, RequestMode, Url};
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
    headers: Vec<(String, String)>,
    asynchronous: bool,
    credentials: bool,
    timeout: u32,
    response_type: String,
    override_mime: Option<String>,
    response: Option<response::Response>,
    active: Option<Active>,
}

struct Active {
    worker: FetchId,
    started: f64,
    deadline: Option<u64>,
    upload: Option<usize>,
}

pub(crate) struct Requests {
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
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            states: Default::default(),
            active: Default::default(),
            deadlines: Default::default(),
            pending: BTreeMap::new(),
            failed: vec![],
            aborted: vec![],
            navigation: Some(NavId(0)),
        }
    }
}

impl Requests {
    pub fn trace_active(&self, tr: &mut GcTracer<'_>) {
        for id in &self.active {
            tr.mark_obj(self.states[id].obj);
        }
    }
    pub fn trace(&self, id: u64, tr: &mut GcTracer<'_>) {
        if let Some(res) = self.states.get(&id).and_then(|r| r.response.as_ref()) {
            if let Some(value) = res.cached {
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
    pub(crate) fn submit_pending(&mut self, worker: &FetchPool) {
        for (_, (id, job, meta, auth)) in std::mem::take(&mut self.pending) {
            let fetch = job.fetch_id;
            if worker.submit_with_meta(job, meta, None, auth).is_err() {
                self.failed.push((id, fetch));
            }
        }
    }

    pub fn wakeup(&self, now: f64) -> Option<Duration> {
        if !self.failed.is_empty() || !self.pending.is_empty() || !self.aborted.is_empty() {
            return Some(Duration::ZERO);
        }
        let &(d, _) = self.deadlines.first()?;
        Some(Duration::from_secs_f64(((f64::from_bits(d) - now) / 1000.).max(0.)))
    }
    pub fn abort_inflight_on_stop(&mut self, worker: &FetchPool) {
        self.pending.clear();
        self.deadlines.clear();
        self.failed.clear();
        for &id in &self.active {
            if let Some(r) = self.states.get_mut(&id) {
                if let Some(a) = &mut r.active {
                    worker.cancel_fetch(a.worker);
                    a.worker = FetchId(0);
                    a.deadline = None;
                }
                if !self.aborted.iter().any(|&(aid, _)| aid == id) {
                    self.aborted.push((id, r.generation));
                }
            }
        }
    }

    pub fn abandon(&mut self, nav: NavId) {
        for id in std::mem::take(&mut self.active) {
            let r = self.states.get_mut(&id).unwrap();
            r.generation += 1;
            r.active = None;
            r.ready = Ready::Done;
            r.response = None;
        }
        self.deadlines.clear();
        self.pending.clear();
        self.failed.clear();
        self.aborted.clear();
        self.navigation = Some(nav);
    }

    pub(crate) fn inflight_count(&self) -> usize { self.active.len() }
    pub(crate) fn method_of(&self, id: u64) -> Option<&str> { self.states.get(&id).map(|r| r.method.as_str()) }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    (name == "XMLHttpRequest").then_some(construct)
}

fn construct(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("XMLHttpRequest requires new"));
    }
    let fallback = with_host(cx, |_, h| Ok(h.protos["XMLHttpRequest"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    with_host(cx, |vm, h| {
        let upload_id = h.fresh_id();
        let upload = h.alloc_with_proto(
            vm,
            HostClass::EventTargetObj,
            h.protos["XMLHttpRequestUpload"],
            upload_id,
            vec![],
        );
        h.host_event_targets.insert(upload_id, vec![]);
        let id = h.fresh_id();
        let value = h.alloc_with_proto(vm, HostClass::Xhr, proto, id, vec![upload]);
        h.host_event_targets.insert(id, vec![]);
        h.xhrs.states.insert(
            id,
            Request {
                doc: h.page.doc,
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
    })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["XMLHttpRequest"];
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
    for kind in ["loadstart", "progress", "load", "error", "abort", "timeout", "loadend"] {
        install_handler(vm, h.protos["XMLHttpRequestEventTarget"], kind);
    }
    install_handler(vm, proto, "readystatechange");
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
        "responseXML",
        "responseURL",
        "upload"
    );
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
    with_host(cx, |vm, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        match key {
            "withCredentials" => {
                if r.ready > Ready::Opened || r.active.is_some() {
                    return Err(h.dom_exception(vm, "InvalidStateError", "The request has already been sent"));
                }
                r.credentials = vm.truthy(v);
            }
            "timeout" => {
                if !r.asynchronous {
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
                if !matches!(ty.as_str(), "" | "text" | "json" | "blob" | "arraybuffer" | "document") {
                    return Ok(JsValue::UNDEFINED);
                }
                if r.ready >= Ready::Loading {
                    return Err(h.dom_exception(vm, "InvalidStateError", "The response has started loading"));
                }
                if !r.asynchronous {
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
    })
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
        let method = match raw.to_ascii_uppercase().as_str() {
            "CONNECT" | "TRACE" | "TRACK" => return Err(h.dom_exception(vm, "SecurityError", "Forbidden HTTP method")),
            upper @ ("DELETE" | "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT") => upper.to_owned(),
            _ => raw.to_string(),
        };
        let doc = crate::frames_nav::caller_doc(vm, h).unwrap_or(h.page.doc);
        let base = h.document_base(doc);
        let mut url = Url::parse_with_base(&address, &base)
            .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid URL"))?;
        let mut basic_auth = None;
        if matches!(url.scheme(), "http" | "https") {
            let (user, pass) = (
                user.map(String::into_bytes)
                    .unwrap_or_else(|| decode_credential(url.username())),
                password
                    .map(String::into_bytes)
                    .unwrap_or_else(|| decode_credential(url.password())),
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
        if !asynchronous && (!r.response_type.is_empty() || r.timeout != 0) {
            return Err(h.dom_exception(
                vm,
                "InvalidAccessError",
                "Synchronous Window requests require the default responseType and timeout",
            ));
        }
        if let Some(active) = h.xhrs.finish(id) {
            h.worker.cancel_fetch(active.worker);
        }
        let r = h.xhrs.states.get_mut(&id).unwrap();
        let changed = r.ready != Ready::Opened;
        r.generation += 1;
        r.ready = Ready::Opened;
        r.doc = doc;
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

fn decode_credential(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes();
    let mut out = Vec::new();
    while let Some((&first, rest)) = bytes.split_first() {
        if first == b'%' && rest.len() >= 2 {
            if let (Some(a), Some(b)) = ((rest[0] as char).to_digit(16), (rest[1] as char).to_digit(16)) {
                out.push((a * 16 + b) as u8);
                bytes = &rest[2..];
                continue;
            }
        }
        out.push(first);
        bytes = rest;
    }
    out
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

fn send(cx: &mut JsContext, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = receiver(cx, t)?;
    let (generation, ignore_body, mut headers) = with_host(cx, |vm, h| {
        let r = &h.xhrs.states[&id];
        if r.ready != Ready::Opened || r.active.is_some() {
            return Err(h.dom_exception(vm, "InvalidStateError", "Request is not open for sending"));
        }
        Ok((
            r.generation,
            matches!(r.method.as_str(), "GET" | "HEAD"),
            r.headers.clone(),
        ))
    })?;
    let (body, has_body) = if ignore_body {
        (vec![], false)
    } else {
        let v = arg(args, 0);
        let document = with_host(cx, |vm, h| {
            let node = h.try_id(vm, v, HostClass::Node).map(crate::shadow_js::node_id);
            Ok(node
                .filter(|&n| h.page.dom.node(n).is_some_and(|n| n.is_document()))
                .map(|n| h.page.dom.serialize_children(n)))
        })?;
        if let Some(html) = document {
            cx.vm.check_alloc(html.len())?;
            if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                headers.push(("content-type".into(), "text/html;charset=UTF-8".into()));
            }
            (html.into_bytes(), true)
        } else {
            body_from_js(cx, v, &mut headers)?
        }
    };
    let (job, meta, auth, async_mode, upload, nav, worker, sync_timeout) = with_host(cx, |vm, h| {
        let upload = internal(vm, t, 0);
        let upload_id = h.receiver_id(vm, upload, HostClass::EventTargetObj)?;
        let listeners = !h.host_event_targets[&upload_id].is_empty();
        let doc = h.xhrs.states[&id].doc;
        let origin = h.document_origin(doc);
        let meta = FetchMetadata {
            destination: RequestDestination::Empty,
            referrer: h.document_referrer_url(doc),
            referrer_policy: h.document_referrer_policy(doc),
            user_activated: false,
        };
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if r.generation != generation || r.ready != Ready::Opened || r.active.is_some() {
            return Err(h.dom_exception(vm, "InvalidStateError", "The request changed during body conversion"));
        }
        let worker_id = FetchId(h.worker.handle());
        let upload_len = (has_body && listeners && r.asynchronous).then_some(body.len());
        let nav = h.xhrs.navigation;
        let job = FetchJob {
            nav_id: nav.unwrap_or(NavId(0)),
            fetch_id: worker_id,
            kind: ResourceKind::Xhr {
                id,
                upload_listeners: listeners,
            },
            url: r.url.clone().unwrap(),
            origin: Some(origin),
            allow_file: h.page.is_file,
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
        r.active = Some(Active {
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
            h.config.sync_xhr_timeout,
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
            with_host(cx, |_, h| {h.xhrs.submit_pending(&worker); Ok(())})?;
            let (tx, rx) = channel();
            let outcome = if nav.is_none() || worker.submit_with_meta(job, meta, Some(tx), auth).is_err() {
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
                Ok(done) => complete(cx, id, fetch, done.result)?,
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
                h.xhrs.finish(id);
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
    with_host(cx, |_, h| {
        let r = h.xhrs.states.get_mut(&id).unwrap();
        if r.ready == Ready::Done && r.generation == generation + u64::from(active) {
            r.ready = Ready::Unsent;
            r.response = None;
            r.generation += 1;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn fail(cx: &mut JsContext, id: u64, kind: &str) -> JsResult<()> {
    let (generation, t, upload, async_mode) = with_host(cx, |_, h| {
        let active = h.xhrs.finish(id).expect("active XHR");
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
    let upload_target = internal(cx.vm, t, 0);
    for target in upload.map(|_| upload_target).into_iter().chain([t]) {
        for event in [kind, "loadend"] {
            if !current(cx, id, generation)? {
                return Ok(());
            }
            fire(cx, target, event, 0, None)?;
        }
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
        content_type,
        final_url,
        status,
        ..
    }) = result
    else {
        return fail(cx, id, "error");
    };
    if cx.vm.check_alloc(bytes.len()).is_err() {
        return fail(cx, id, "error");
    }
    let loaded = bytes.len();
    let total = headers
        .iter()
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
        r.response = Some(response::Response::new(bytes, headers, content_type, final_url, status));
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
    with_host(cx, |_, h| {
        h.xhrs.finish(id);
        h.xhrs.states.get_mut(&id).unwrap().ready = Ready::Done;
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

impl PageSession {
    fn xhr_task(&mut self, events: &mut Events, f: impl FnOnce(&mut JsContext) -> JsResult<()>) {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let result = f(cx);
            cx.root_reset(mark);
            result
        });
        self.record_ops();
        if let Err(e) = result {
            self.report_error(e);
        }
        self.microtasks(events);
        self.after_turn(events);
    }
    pub(crate) fn xhr_arrived(
        &mut self,
        id: u64,
        fetch: FetchId,
        result: Result<DecodedPayload, String>,
        events: &mut Events,
    ) {
        self.xhr_task(events, |cx| {
            guard_request(cx, id, fetch, |cx| complete(cx, id, fetch, result))
        });
    }
    pub(crate) fn step_xhr_deadlines(&mut self, events: &mut Events) {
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
                self.xhr_task(events, |cx| fail(cx, id, "abort"));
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
                self.xhr_task(events, |cx| fail(cx, id, "timeout"));
                if self.document != document {
                    return;
                }
            }
        }
    }
}
