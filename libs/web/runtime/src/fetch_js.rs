#![forbid(unsafe_code)]
//! Promise capabilities stay in their originating realm. Workers receive only Rust data.
pub(crate) use crate::abort_js::{
    abort_due, attach_abort_hook, parse_signal_opt, AbortHook, AbortState, AbortTimeout,
};
use crate::abort_js::dependent_signal;
use crate::blob_js::body_from_js;
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, ResourceFetchOverride, ResourceKind, ResourceOverrideKey};
use crate::frames::FrameTask;
pub(crate) use crate::js_host::Capability;
pub(crate) use crate::headers_js::{forbidden_request_header, token, HeaderData};
use crate::headers_js::{
    allowed_no_cors_append, header_init, headers_obj, install_headers, no_cors_value,
    HeaderGuard, HeaderList,
};
use crate::js_host::{accessor, arg, internal, method, own, prop, host_parts, with_host, HostAction, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_net::fetch::CacheMode;
use makepad_web_net::{CredentialsMode, FetchMetadata, Origin, RedirectMode, ReferrerPolicy, RequestDestination, RequestMode, Url};
use crate::cache_storage::CacheResponse;
use makepad_web_net::{CancelToken, IncomingBody};
use crate::xhr_js::upload::Exchange;

#[path = "fetch_later.rs"]
pub(crate) mod later;
#[path = "fetch_preload.rs"]
pub(crate) mod preload;

pub(crate) struct PendingJsFetch {
    cancel: CancelToken,
    _upload_link: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    event_source: bool,
    url: Url,
    pub(crate) capability: Capability,
    pub(crate) signal: JsValue,
    pub(crate) worker_id: Option<FetchId>,
    pub(crate) upload: Option<(u64, ObjId)>,
    origin: Origin,
    mode: RequestMode,
    head: bool,
    /// Body bytes held against the keepalive quota while this fetch is pending.
    keepalive_bytes: usize,
    /// A `keepalive` request outlives the document that made it.
    pub(crate) keepalive: bool,
}

/// Fetch "HTTP-network-or-cache fetch": pending keepalive bodies share this many bytes.
const KEEPALIVE_QUOTA: usize = 64 * 1024;
impl PendingJsFetch {
    pub fn trace(&self, tr: &mut GcTracer) {
        self.capability.trace(tr);
        tr.mark_value(self.signal);
        if let Some((_, stream)) = self.upload { tr.mark_obj(stream); }
    }

    pub fn root(&self, cx: &mut JsContext) {
        self.capability.root(cx);
        if let Some((_, stream)) = self.upload { cx.root(JsValue::from_obj(stream)); }
    }

    pub fn cancel(self, cx: &mut JsContext, reason: JsException) -> JsResult<()> {
        self.cancel.cancel();
        self.capability.settle(cx, Err(reason))?;
        if let (Some((sid, _)), JsException::Thrown(e)) = (self.upload, reason) {
            crate::streams_js::cancel_upload(cx, sid, e)?;
        }
        Ok(())
    }
}
pub(crate) struct PendingFetchJob {
    exchange: Exchange,
    pub id: FetchId,
    url: Url,
    method: String,
    headers: HeaderList,
    body: Vec<u8>,
    stream_body: bool,
    credentials: CredentialsMode,
    mode: RequestMode,
    origin: Origin,
    redirect: RedirectMode,
    referrer: Option<Url>,
    referrer_policy: ReferrerPolicy,
    embedder_policy: makepad_web_net::CrossOriginEmbedderPolicy,
    cache: CacheMode,
    integrity: String,
    /// For what a `<link rel=preload>` loads it, when no script waits for the answer.
    preload: Option<RequestDestination>,
}
pub(crate) fn upload_ended(cx: &mut JsContext, id: FetchId, result: JsResult<()>) -> JsResult<()> {
    let failed = with_host(cx, |_, h| {
        let Some(p) = h.pending_fetches.get_mut(&id) else { return Ok(None) };
        p.upload = None;
        if result.is_ok() { return Ok(None); }
        p.cancel.cancel();
        if let Some(worker) = p.worker_id { h.worker.cancel_fetch(worker); }
        Ok(h.pending_fetches.remove(&id))
    })?;
    if let Some(p) = failed { p.capability.settle(cx, result.map(|_| JsValue::UNDEFINED))?; }
    Ok(())
}

pub(crate) struct RequestData {
    pub url: String,
    pub method: String,
    pub headers_obj: ObjId,
    pub credentials: CredentialsMode,
    mode: RequestMode,
    pub signal: JsValue,
    pub body: Option<Vec<u8>>,
    pub stream: Option<ObjId>,
    // Reading .body also exposes a stream for replayable byte sources.
    stream_body: bool,
    pub has_body: bool,
    pub referrer: String,
    pub referrer_policy: String,
    pub cache: String,
    pub redirect: RedirectMode,
    pub integrity: String,
    pub keepalive: bool,
    pub duplex: String,
    pub has_dangling_markup: bool,
    pub realm_doc: Option<NodeId>,
    pub destination: &'static str,
}
impl RequestData {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.headers_obj);
        tr.mark_value(self.signal);
        if let Some(s) = self.stream { tr.mark_obj(s); }
    }
}
#[derive(Clone)]
pub(crate) struct ResponseData {
    kind: &'static str,
    body: Option<Vec<u8>>,
    stream: Option<ObjId>,
    has_body: bool,
    status: u16,
    url: String,
    redirected: bool,
    status_text: String,
    realm_doc: Option<NodeId>,
}
impl ResponseData {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(s) = self.stream { tr.mark_obj(s); }
    }
}

pub(crate) fn new_headers(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx, "Headers")?;
    let list = header_init(cx, arg(a, 0))?;
    with_host(cx, |vm, h| Ok(headers_obj(vm, h, list, HeaderGuard::None)))
}

pub(crate) fn construct_abort_controller(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx, "AbortController")?;
    crate::abort_js::new_abort_controller(cx, t, a)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    method(vm, vm.global, "fetch", 1, fetch);
    install_headers(vm, h);
    later::install(vm, h);
    let p = h.bootstrap_root_proto("Response");
    macro_rules! props { ($($k:literal),*) => { $(accessor(vm,p,$k,Some(|cx,t,_|response_get(cx,t,$k)),None);)* }; }
    props!("type", "status", "ok", "headers", "url", "redirected", "body", "bodyUsed", "statusText");
    macro_rules! body { ($($k:literal),*) => { $(method(vm,p,$k,0,|cx,t,_|consume_body(cx,t,$k,false));)* }; }
    body!("text", "json", "arrayBuffer", "bytes", "blob", "formData");
    method(vm,p,"textStream",0,|cx,t,_|body_text_stream(cx,t,false));
    method(vm,p,"clone",0,clone_response);
    let response = own(vm,vm.global,"Response").as_obj().unwrap();
    method(vm,response,"json",1,response_json);
    method(vm,response,"redirect",1,response_redirect);
    method(vm,response,"error",0,|cx,_,_| with_host(cx,|vm,h| Ok(empty_response(vm,h,0,vec![]))));
    let p = h.bootstrap_root_proto("Request");
    macro_rules! req_props { ($($k:literal),*) => { $(accessor(vm,p,$k,Some(|cx,t,_|request_get(cx,t,$k)),None);)* }; }
    req_props!("url","mode","method","headers","credentials","signal","body","bodyUsed",
        "destination","referrer","referrerPolicy","cache","redirect","integrity","keepalive",
        "duplex","isReloadNavigation","isHistoryNavigation");
    macro_rules! req_body { ($($k:literal),*) => { $(method(vm,p,$k,0,|cx,t,_|consume_body(cx,t,$k,true));)* }; }
    req_body!("text","json","arrayBuffer","bytes","blob","formData");
    method(vm,p,"textStream",0,|cx,t,_|body_text_stream(cx,t,true));
    method(vm,p,"clone",0,|cx,t,_| {
        with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::Request))?;
        let parts = request_parts(cx,t,JsValue::UNDEFINED,true)?;
        with_host(cx,|vm,h| Ok(request_obj(vm,h,parts,h.proto(vm, "Request"))))
    });
    crate::abort_js::install(vm, h);
}

pub(crate) fn option(cx: &mut JsContext, init: JsValue, key: &str) -> JsResult<JsValue> {
    if init.is_nullish() {
        Ok(JsValue::UNDEFINED)
    } else {
        let v = prop(cx, init, key)?;
        cx.root(v);
        Ok(v)
    }
}
fn response_obj(vm: &mut Vm, h: &mut WebHost, data: ResponseData, headers: HeaderList, guard: HeaderGuard) -> JsValue {
    let headers = headers_obj(vm, h, headers, guard);
    let id = h.fresh_id();
    h.host_responses.insert(id, data);
    h.alloc(vm, HostClass::Response, id, vec![headers])
}
fn require_new(cx: &mut JsContext, name: &str) -> JsResult<()> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error(&format!("Constructor {name} requires 'new'"))); }
    Ok(())
}
pub(crate) fn new_response(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    require_new(cx, "Response")?;
    build_response(cx,arg(a,0),arg(a,1),None)
}
fn build_response(cx: &mut JsContext, v: JsValue, init: JsValue, default_mime: Option<&str>) -> JsResult<JsValue> {
    let status = option(cx, init, "status")?;
    let status = if status.is_undefined() { 200 } else { cx.to_integer(status)? as u16 };
    if !(200..=599).contains(&status) {
        return Err(cx.vm.range_error("Invalid response status"));
    }
    let label = option(cx, init, "statusText")?;
    let status_text = if label.is_undefined() { String::new() } else { cx.to_string(label)?.to_string() };
    if !status_text.chars().all(|c| {
        let u = c as u32;
        u == 0x09 || (0x20..=0x7E).contains(&u) || (0x80..=0xFF).contains(&u)
    }) {
        return Err(cx.vm.type_error("Invalid response statusText"));
    }
    let raw_headers = option(cx, init, "headers")?;
    let mut headers = header_init(cx, raw_headers)?;
    if !v.is_nullish() && matches!(status, 204 | 205 | 304) {
        return Err(cx.vm.type_error("Body disallowed for this status"));
    }
    if let Some(mime) = default_mime {
        if !headers.iter().any(|(k,_)| k.eq_ignore_ascii_case("content-type")) { headers.push(("content-type".into(),mime.into())); }
    }
    let stream_id = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::ReadableStream)))?;
    let paged = with_host(cx, |vm, h| {
        Ok(h.try_id(vm, v, HostClass::Blob).and_then(|id| h.host_blobs.get(&id)).filter(|b| b.is_paged()).cloned())
    })?;
    let (body, stream, has_body) = if let Some(sid) = stream_id {
        let bad = with_host(cx, |_, h| Ok(h.host_streams.get(&sid).is_some_and(|s| s.is_locked_or_disturbed())))?;
        if bad { return Err(cx.vm.type_error("ReadableStream is locked or disturbed")); }
        (None, v.as_obj(), true)
    } else if let Some(blob) = paged {
        // A paged blob is read from its file as the body is.
        if !blob.mime.is_empty() && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            headers.push(("content-type".into(), blob.mime.as_str().into()));
        }
        (None, Some(with_host(cx, |vm, h| Ok(crate::streams_js::blob_stream(vm, h, blob)))?), true)
    } else {
        let (bytes, has) = body_from_js(cx, v, &mut headers)?;
        (Some(bytes), None, has)
    };
    let (vm, h) = host_parts(cx)?;
    let realm_doc = crate::frames_nav::realm_doc(vm, h);
    Ok(response_obj(
        vm,
        h,
        ResponseData {
            kind: "default",
            body,
            stream,
            has_body,
            status,
            url: String::new(),
            redirected: false,
            status_text,
            realm_doc,
        },
        headers,
        HeaderGuard::Response,
    ))
}
pub(crate) fn response_get(cx: &mut JsContext, t: JsValue, k: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Response)?;
    if k == "body" {
        let d = &h.host_responses[&id];
        if !d.has_body { return Ok(JsValue::NULL); }
        if let Some(s) = d.stream { return Ok(JsValue::from_obj(s)); }
        let body = h.host_responses.get_mut(&id).unwrap().body.take();
        let s = match body {
            Some(bytes) => crate::streams_js::stream_from_bytes(vm, h, bytes),
            None => crate::streams_js::stream_consumed(vm, h),
        };
        h.host_responses.get_mut(&id).unwrap().stream = Some(s);
        return Ok(JsValue::from_obj(s));
    }
    let d = &h.host_responses[&id];
    Ok(match k {
        "headers" => internal(vm, t, 0),
        "type" => vm.new_string(d.kind),
        "url" => vm.new_string(&d.url),
        "redirected" => JsValue::from_bool(d.redirected),
        "status" => JsValue::number(f64::from(d.status)),
        "statusText" => vm.new_string(&d.status_text),
        "ok" => JsValue::from_bool((200..300).contains(&d.status)),
        _ => JsValue::from_bool(d.has_body && match d.stream {
            Some(s) => crate::streams_js::is_disturbed(vm, h, s),
            None => d.body.is_none(),
        }),
    })
}
fn clone_response(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (id, mut cloned) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm,t,HostClass::Response)?;
        let d = &h.host_responses[&id];
        if d.has_body {
            if let Some(s) = d.stream {
                if crate::streams_js::is_locked_or_disturbed(vm, h, s) {
                    return Err(vm.type_error("Body already consumed"));
                }
            } else if d.body.is_none() {
                return Err(vm.type_error("Body already consumed"));
            }
        }
        if let Some(bytes) = &d.body { vm.check_alloc(bytes.len())?; }
        Ok((id, d.clone()))
    })?;
    if let Some(source) = cloned.stream {
        let (left, right) = crate::streams_js::split_body(cx, source, true)?;
        with_host(cx, |_, h| { h.host_responses.get_mut(&id).unwrap().stream = Some(left); Ok(()) })?;
        cloned.stream = Some(right);
    }
    let (vm, h) = host_parts(cx)?;
    let obj = internal(vm,t,0);
    let hid = h.receiver_id(vm,obj,HostClass::Headers)?;
    Ok(response_obj(vm,h,cloned,h.host_headers[&hid].list().clone(),h.host_headers[&hid].guard))
}
fn response_json(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let stringify = with_host(cx,|vm,h| Ok(h.realm_intrinsics(vm).json_stringify))?;
    let text = cx.call(JsValue::from_obj(stringify),JsValue::UNDEFINED,&[arg(a,0)])?;
    if text.is_undefined() { return Err(cx.vm.type_error("Value cannot be serialized as JSON")); }
    cx.root(text);
    build_response(cx,text,arg(a,1),Some("application/json"))
}
fn empty_response(vm: &mut Vm,h:&mut WebHost,status:u16,headers:HeaderList) -> JsValue {
    response_obj(vm,h,ResponseData { kind:if status==0 {"error"}else{"default"},body:None,stream:None,has_body:false,status,url:String::new(),redirected:false,status_text:String::new(),realm_doc:None },headers,HeaderGuard::Immutable)
}
/// A stored or service-worker response handed to script, its headers immutable.
pub(crate) fn make_response(vm: &mut Vm, h: &mut WebHost, r: CacheResponse) -> JsValue {
    let kind = match r.kind.as_str() { "basic" => "basic", "cors" => "cors", "opaque" => "opaque", _ => "default" };
    let has_body = !matches!(r.status, 204 | 205 | 304) && kind != "opaque";
    response_obj(vm, h, ResponseData { kind, body: Some(r.body), stream: None, has_body, status: r.status, url: r.url,
        redirected: false, status_text: r.status_text, realm_doc: None }, r.headers, HeaderGuard::Immutable)
}
/// Snapshot the response before consuming its body. A live stream needs
/// asynchronous collection, unlike a replayable byte source.
pub(crate) fn take_response(vm: &mut Vm, h: &mut WebHost, v: JsValue,
    validate: impl FnOnce(&CacheResponse) -> Result<(), &'static str>) -> JsResult<(CacheResponse, Option<ObjId>)> {
    let id = h.receiver_id(vm, v, HostClass::Response)?;
    let hid = h.receiver_id(vm, internal(vm, v, 0), HostClass::Headers)?;
    let headers = h.host_headers[&hid].list().clone();
    let d = &h.host_responses[&id];
    let (kind, status, status_text, url, stream) = (d.kind.into(), d.status, d.status_text.clone(), d.url.clone(), d.stream);
    let mut response = CacheResponse { status, status_text, kind, url, headers, body: Vec::new() };
    validate(&response).map_err(|message| vm.type_error(message))?;
    response.body = match (d.has_body, stream) {
        (false, _) => return Ok((response, None)),
        (true, Some(s)) => match crate::streams_js::take_simple_body(vm, h, s)? {
            Some(bytes) => bytes,
            None => return Ok((response, Some(s))),
        },
        (true, None) => h.host_responses.get_mut(&id).unwrap().body.take().ok_or_else(|| vm.type_error("Response body already used"))?,
    };
    Ok((response, None))
}
/// A `Request` made by the runtime (cache keys, a service worker's `FetchEvent.request`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_request(vm: &mut Vm, h: &mut WebHost, url: Url, method: String, headers: HeaderList, body: Vec<u8>,
    mode: RequestMode, credentials: CredentialsMode, destination: &'static str) -> JsValue {
    let has_body = !body.is_empty();
    let parts = RequestParts { url, method, headers, credentials, mode, signal: JsValue::NULL, body: Some(body), stream: None, stream_body: false,
        has_body, referrer: "about:client".into(), referrer_policy: String::new(), cache: "default".into(), redirect: RedirectMode::Follow,
        integrity: String::new(), keepalive: false, duplex: "half".into(), has_dangling_markup: false, realm_doc: None };
    let proto = h.proto(vm, "Request");
    let request = request_obj(vm, h, parts, proto);
    if let Some(id) = h.try_id(vm, request, HostClass::Request) { h.host_requests.get_mut(&id).unwrap().destination = destination; }
    request
}

fn response_redirect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("Response.redirect requires a URL")); }
    let raw = cx.to_string(a[0])?;
    let status = if arg(a,1).is_undefined() { 302 } else { cx.to_uint32(a[1])? as u16 };
    let (vm, h) = host_parts(cx)?;
    let base = crate::frames_nav::realm_doc(vm, h).map_or_else(|| h.page.base.clone(), |doc| h.document_base(doc));
    let url = Url::parse_with_base(&raw,&base).map_err(|_| vm.type_error("Invalid redirect URL"))?;
    if !matches!(status,301|302|303|307|308) { return Err(vm.range_error("Invalid redirect status")); }
    Ok(empty_response(vm,h,status,vec![("location".into(),url.to_string().into())]))
}
fn body_text_stream(cx: &mut JsContext, t: JsValue, request: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (stream, body, has_body) = if request {
        let id = h.receiver_id(vm, t, HostClass::Request)?;
        let d = h.host_requests.get_mut(&id).unwrap();
        (d.stream, &mut d.body, d.has_body)
    } else {
        let id = h.receiver_id(vm, t, HostClass::Response)?;
        let d = h.host_responses.get_mut(&id).unwrap();
        (d.stream, &mut d.body, d.has_body)
    };
    let text = if !has_body {
        crate::streams_js::text_stream_from_bytes(vm, h, &[])?
    } else if let Some(s) = stream {
        crate::streams_js::text_stream_from_stream(vm, h, s)?
    } else {
        let bytes = body.take().ok_or_else(|| vm.type_error("Body already consumed"))?;
        crate::streams_js::text_stream_from_bytes(vm, h, &bytes)?
    };
    Ok(JsValue::from_obj(text))
}

fn consume_body(cx: &mut JsContext, t: JsValue, k: &'static str, request: bool) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    enum ConsumeMode { Bytes(Vec<u8>, String, Option<NodeId>), Stream(ObjId, String, Option<NodeId>) }
    let prep = with_host(cx, |vm, h| {
        let (id, headers) = if request {
            let id = h.receiver_id(vm, t, HostClass::Request)?;
            (id, JsValue::from_obj(h.host_requests[&id].headers_obj))
        } else {
            let id = h.receiver_id(vm, t, HostClass::Response)?;
            (id, internal(vm, t, 0))
        };
        let hid = h.receiver_id(vm, headers, HostClass::Headers)?;
        let mime = if k == "formData" {
            crate::form_data::extract_mime_type(h.host_headers[&hid].list())
        } else if k == "blob" {
            let cts: Vec<&str> = h.host_headers[&hid].list().iter()
                .filter(|(n, _)| n == "content-type").map(|(_, v)| v.as_str()).collect();
            if cts.len() > 1 || cts.first().is_some_and(|v| v.contains(',')) {
                crate::form_data::extract_mime_type(h.host_headers[&hid].list())
            } else {
                cts.first().copied().unwrap_or("").to_owned()
            }
        } else { String::new() };
        let (stream, body, has_body, realm_doc) = if request {
            let d = h.host_requests.get_mut(&id).unwrap();
            (d.stream, &mut d.body, d.has_body, d.realm_doc)
        } else {
            let d = h.host_responses.get_mut(&id).unwrap();
            (d.stream, &mut d.body, d.has_body, d.realm_doc)
        };
        if !has_body {
            return Ok(ConsumeMode::Bytes(Vec::new(), mime, realm_doc));
        }
        if let Some(s) = stream {
            return Ok(ConsumeMode::Stream(s, mime, realm_doc));
        }
        let bytes = body.take().ok_or_else(|| vm.type_error("Body already consumed"))?;
        Ok(ConsumeMode::Bytes(bytes, mime, realm_doc))
    });
    let out = match prep {
        Ok(ConsumeMode::Stream(s, mime, realm_doc)) => {
            let target = crate::streams_js::CollectTarget::Body { cap, kind: k, mime, realm_doc };
            match crate::streams_js::consume_stream(cx, s, target) {
                Ok(()) => Ok(cap.value()),
                Err(e) => cap.settle(cx, Err(e)),
            }
        }
        Ok(ConsumeMode::Bytes(bytes, mime, realm_doc)) => {
            let res = crate::streams_js::finish_body(cx, bytes, k, &mime, realm_doc);
            cap.settle(cx, res)
        }
        Err(e) => cap.settle(cx, Err(e)),
    };
    cx.root_reset(mark);
    out
}

pub(crate) struct RequestParts {
    pub url: Url,
    pub method: String,
    pub headers: HeaderList,
    pub credentials: CredentialsMode,
    pub mode: RequestMode,
    pub signal: JsValue,
    pub body: Option<Vec<u8>>,
    pub stream: Option<ObjId>,
    stream_body: bool,
    pub has_body: bool,
    pub referrer: String,
    pub referrer_policy: String,
    pub cache: String,
    pub redirect: RedirectMode,
    pub integrity: String,
    pub keepalive: bool,
    pub duplex: String,
    pub has_dangling_markup: bool,
    pub realm_doc: Option<NodeId>,
}
pub(crate) fn request_parts(cx: &mut JsContext, input: JsValue, init: JsValue, clone_body: bool) -> JsResult<RequestParts> {
    let (source, realm_doc, doc) = with_host(cx, |vm, h| {
        let realm_doc = crate::frames_nav::realm_doc(vm, h);
        Ok((h.try_id(vm, input, HostClass::Request), realm_doc, realm_doc.unwrap_or(h.page.doc)))
    })?;
    let (url,mut method,mut headers,mut credentials,mut mode,mut signal,mut referrer,mut referrer_policy,mut cache,mut redirect,mut integrity,mut keepalive,has_dangling_markup) = if let Some(id) = source {
        with_host(cx,|vm,h| {
            let r = &h.host_requests[&id];
            let hid = h.receiver_id(vm,JsValue::from_obj(r.headers_obj),HostClass::Headers)?;
            Ok((Url::parse(&r.url).map_err(|_| vm.type_error("Invalid request URL"))?,r.method.clone(),
                h.host_headers[&hid].spelled(),r.credentials,r.mode,r.signal,
                r.referrer.clone(),r.referrer_policy.clone(),r.cache.clone(),r.redirect,r.integrity.clone(),r.keepalive,r.has_dangling_markup))
        })?
    } else {
        let raw = cx.to_string(input)?;
        let url = with_host(cx,|vm,h| {
            let base = h.document_base(doc);
            let url = Url::parse_with_base(&raw,&base).map_err(|_| vm.type_error("Invalid request URL"))?;
            // Local files are no script's to read, not even that of another local file.
            if !url.username().is_empty() || !url.password().is_empty() || url.scheme() == "file" {
                return Err(vm.type_error("URL unavailable to this document"));
            }
            Ok(url)
        })?;
        let dangling = Url::contains_dangling_markup(&raw) && matches!(url.scheme(), "http" | "https");
        (url,"GET".into(),Vec::new(),CredentialsMode::SameOrigin,RequestMode::Cors,JsValue::NULL,
            "about:client".into(),String::new(),"default".into(),RedirectMode::Follow,String::new(),false,dangling)
    };
    let win_opt = option(cx, init, "window")?;
    if !win_opt.is_nullish() {
        return Err(cx.vm.type_error("RequestInit window must be null"));
    }
    let duplex_opt = option(cx, init, "duplex")?;
    let duplex_explicit = if duplex_opt.is_undefined() {
        None
    } else {
        let d = cx.to_string(duplex_opt)?.to_string();
        if d != "half" { return Err(cx.vm.type_error("Invalid RequestInit duplex")); }
        Some(d)
    };
    let ref_opt = option(cx, init, "referrer")?;
    if !ref_opt.is_undefined() {
        let r = cx.to_string(ref_opt)?.to_string();
        if r.is_empty() || r == "about:client" {
            referrer = r;
        } else {
            let parsed = with_host(cx, |vm, h| {
                let u = Url::parse_with_base(&r, &h.document_base(doc)).map_err(|_| vm.type_error("Invalid referrer URL"))?;
                // Request constructor: a cross-origin referrer falls back to the client.
                if !h.document_origin(doc).same_origin(&u.origin()) {
                    return Ok("about:client".into());
                }
                Ok(u.to_string())
            })?;
            referrer = parsed;
        }
    }
    let rp_opt = option(cx, init, "referrerPolicy")?;
    if !rp_opt.is_undefined() {
        let rp = cx.to_string(rp_opt)?.to_string();
        if !matches!(rp.as_str(), "" | "no-referrer" | "no-referrer-when-downgrade" | "same-origin" | "origin" | "strict-origin" | "origin-when-cross-origin" | "strict-origin-when-cross-origin" | "unsafe-url") {
            return Err(cx.vm.type_error("Invalid referrerPolicy"));
        }
        referrer_policy = rp;
    }
    let priority = option(cx, init, "priority")?;
    if !priority.is_undefined() && !matches!(&*cx.to_string(priority)?, "high" | "low" | "auto") {
        return Err(cx.vm.type_error("Invalid request priority"));
    }
    let cache_opt = option(cx, init, "cache")?;
    if !cache_opt.is_undefined() {
        let c = cx.to_string(cache_opt)?.to_string();
        if !matches!(c.as_str(), "default" | "no-store" | "reload" | "no-cache" | "force-cache" | "only-if-cached") {
            return Err(cx.vm.type_error("Invalid cache mode"));
        }
        cache = c;
    }
    let redir_opt = option(cx, init, "redirect")?;
    if !redir_opt.is_undefined() {
        redirect = match &*cx.to_string(redir_opt)? {
            "follow" => RedirectMode::Follow,
            "error" => RedirectMode::Error,
            "manual" => RedirectMode::Manual,
            _ => return Err(cx.vm.type_error("Invalid redirect mode")),
        };
    }
    let int_opt = option(cx, init, "integrity")?;
    if !int_opt.is_undefined() { integrity = cx.to_string(int_opt)?.to_string(); }
    let ka_opt = option(cx, init, "keepalive")?;
    if !ka_opt.is_undefined() { keepalive = cx.vm.truthy(ka_opt); }
    let m = option(cx,init,"method")?;
    if !m.is_undefined() {
        method = cx.to_string(m)?.to_string();
        if !token(&method) { return Err(cx.vm.type_error("Invalid request method")); }
        if makepad_web_net::is_forbidden_method(&method) {
            return Err(cx.vm.type_error("Forbidden request method"));
        }
        method = makepad_web_net::normalize_method(&method)
            .map_err(|_| cx.vm.type_error("Invalid HTTP method"))?;
    }
    let raw_mode=option(cx,init,"mode")?;
    if !raw_mode.is_undefined(){
        mode=match &*cx.to_string(raw_mode)?{
            "cors"=>RequestMode::Cors,"no-cors"=>RequestMode::NoCors,"same-origin"=>RequestMode::SameOrigin,
            _=>return Err(cx.vm.type_error("Invalid request mode")),
        };
    }
    if cache == "only-if-cached" && mode != RequestMode::SameOrigin {
        return Err(cx.vm.type_error("only-if-cached requires same-origin mode"));
    }
    if mode==RequestMode::NoCors && !matches!(method.as_str(),"GET"|"HEAD"|"POST"){
        return Err(cx.vm.type_error("Method is not allowed in no-cors mode"));
    }
    let hdr = option(cx,init,"headers")?;
    if !hdr.is_undefined() { headers = header_init(cx,hdr)?; }
    headers.retain(|(k,v)| !forbidden_request_header(k,v));
    if mode==RequestMode::NoCors {
        let mut filtered=Vec::new();
        for (k,v) in headers { if allowed_no_cors_append(&filtered,&k,&v){filtered.push((k,v));} }
        headers=filtered;
    }
    let c = option(cx,init,"credentials")?;
    if !c.is_undefined() {
        credentials = match &*cx.to_string(c)? {
            "omit"=>CredentialsMode::Omit, "include"=>CredentialsMode::Include, "same-origin"=>CredentialsMode::SameOrigin,
            _=>return Err(cx.vm.type_error("Invalid credentials mode")),
        };
    }
    let sig = option(cx,init,"signal")?;
    if !sig.is_undefined() { signal = sig; }
    cx.root(signal);
    if !signal.is_nullish() { with_host(cx,|vm,h| h.receiver_id(vm,signal,HostClass::AbortSignal))?; }
    let raw = option(cx,init,"body")?;
    cx.root(raw);
    let forbidden = matches!(&*method,"GET"|"HEAD");
    let stream_body = with_host(cx, |vm, h| Ok(if raw.is_nullish() {
        source.is_some_and(|id| h.host_requests[&id].stream_body)
    } else {
        h.try_id(vm, raw, HostClass::ReadableStream).is_some()
    }))?;
    if stream_body && (keepalive || !matches!(mode, RequestMode::Cors | RequestMode::SameOrigin)) {
        return Err(cx.vm.type_error("A stream upload requires cors or same-origin mode and cannot use keepalive"));
    }
    let (body, mut stream, has_body) = if raw.is_nullish() {
        if let Some(id) = source {
            with_host(cx,|vm,h| {
                let (has_b, src_stream) = {
                    let r = &h.host_requests[&id];
                    (r.has_body, r.stream)
                };
                if !has_b { return Ok((None, None, false)); }
                if forbidden { return Err(vm.type_error("GET and HEAD requests cannot have a body")); }
                if let Some(s) = src_stream {
                    if crate::streams_js::is_locked_or_disturbed(vm, h, s) {
                        return Err(vm.type_error("Request body already consumed"));
                    }
                    if clone_body {
                        return Ok((None, Some(s), true));
                    } else {
                        let transferred = crate::streams_js::transfer_stream(vm, h, s);
                        return Ok((None, Some(transferred), true));
                    }
                }
                let r = h.host_requests.get_mut(&id).unwrap();
                let bytes = if clone_body {
                    let b = r.body.as_ref().ok_or_else(|| vm.type_error("Request body already consumed"))?;
                    vm.check_alloc(b.len())?;
                    b.clone()
                } else {
                    r.body.take().ok_or_else(|| vm.type_error("Request body already consumed"))?
                };
                Ok((Some(bytes), None, true))
            })?
        } else { (None, None, false) }
    } else {
        if forbidden { return Err(cx.vm.type_error("GET and HEAD requests cannot have a body")); }
        if stream_body {
            if duplex_explicit.is_none() {
                return Err(cx.vm.type_error("RequestInit duplex option is required when sending a ReadableStream body"));
            }
            let s_obj = raw.as_obj().unwrap();
            with_host(cx, |vm, h| {
                if crate::streams_js::is_locked_or_disturbed(vm, h, s_obj) {
                    return Err(vm.type_error("ReadableStream body is locked or disturbed"));
                }
                Ok(())
            })?;
            (None, Some(s_obj), true)
        } else {
            let (b, has) = body_from_js(cx, raw, &mut headers)?;
            (Some(b), None, has)
        }
    };
    if clone_body && raw.is_nullish() {
        if let (Some(id), Some(s)) = (source, stream) {
            let (left, right) = crate::streams_js::split_body(cx, s, true)?;
            with_host(cx, |_, h| { h.host_requests.get_mut(&id).unwrap().stream = Some(left); Ok(()) })?;
            stream = Some(right);
        }
    }
    if mode==RequestMode::NoCors {headers.retain(|(k,v)|no_cors_value(k,v));}
    let duplex = duplex_explicit.unwrap_or_else(|| "half".into());
    Ok(RequestParts {url,method,headers,credentials,mode,signal,body,stream,stream_body,has_body,referrer,referrer_policy,cache,redirect,integrity,keepalive,duplex,has_dangling_markup,realm_doc})
}
fn request_obj(vm: &mut Vm, h: &mut WebHost, parts: RequestParts, proto: ObjId) -> JsValue {
    let headers = headers_obj(vm,h,parts.headers,if parts.mode==RequestMode::NoCors{HeaderGuard::RequestNoCors}else{HeaderGuard::Request});
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(headers);
    let signal = dependent_signal(vm,h,parts.signal);
    vm.temp_roots.push(signal);
    let id = h.fresh_id();
    h.host_requests.insert(id,RequestData {
        url:parts.url.to_string(),method:parts.method,headers_obj:headers.as_obj().unwrap(),credentials:parts.credentials,mode:parts.mode,
        signal,body:parts.body,stream:parts.stream,stream_body:parts.stream_body,has_body:parts.has_body,
        referrer:parts.referrer,referrer_policy:parts.referrer_policy,cache:parts.cache,redirect:parts.redirect,integrity:parts.integrity,keepalive:parts.keepalive,duplex:parts.duplex,
        has_dangling_markup:parts.has_dangling_markup,realm_doc:parts.realm_doc,destination:"",
    });
    let request = h.alloc_with_proto(vm,HostClass::Request,proto,id,vec![]);
    vm.temp_roots.truncate(mark);
    request
}
pub(crate) fn new_request(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.is_empty() { return Err(cx.vm.type_error("Request requires new and an input")); }
    let base = with_host(cx,|vm,h| Ok(h.proto(vm, "Request")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,base)?;
    cx.root(JsValue::from_obj(proto));
    let parts = request_parts(cx,a[0],arg(a,1),false)?;
    with_host(cx,|vm,h| Ok(request_obj(vm,h,parts,proto)))
}
fn request_get(cx: &mut JsContext, t: JsValue, k: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm,t,HostClass::Request)?;
    if k == "body" {
        let d = &h.host_requests[&id];
        if !d.has_body { return Ok(JsValue::NULL); }
        if let Some(s) = d.stream { return Ok(JsValue::from_obj(s)); }
        let body = h.host_requests.get_mut(&id).unwrap().body.take();
        let s = match body {
            Some(bytes) => crate::streams_js::stream_from_bytes(vm, h, bytes),
            None => crate::streams_js::stream_consumed(vm, h),
        };
        h.host_requests.get_mut(&id).unwrap().stream = Some(s);
        return Ok(JsValue::from_obj(s));
    }
    let d = &h.host_requests[&id];
    Ok(match k {
        "headers"=>JsValue::from_obj(d.headers_obj), "method"=>vm.new_string(&d.method), "url"=>vm.new_string(&d.url),
        "mode"=>vm.new_string(match d.mode {RequestMode::NoCors=>"no-cors",RequestMode::SameOrigin=>"same-origin",RequestMode::Cors=>"cors",RequestMode::Navigate=>"navigate"}),
        "credentials"=>vm.new_string(match d.credentials { CredentialsMode::Omit=>"omit",CredentialsMode::Include=>"include",CredentialsMode::SameOrigin=>"same-origin" }),
        "signal"=>d.signal,
        "destination"=>vm.new_string(d.destination),
        "referrer"=>vm.new_string(&d.referrer),
        "referrerPolicy"=>vm.new_string(&d.referrer_policy),
        "cache"=>vm.new_string(&d.cache),
        "redirect"=>vm.new_string(match d.redirect { RedirectMode::Follow => "follow", RedirectMode::Error => "error", RedirectMode::Manual => "manual" }),
        "integrity"=>vm.new_string(&d.integrity),
        "keepalive"=>JsValue::from_bool(d.keepalive),
        "duplex"=>vm.new_string(&d.duplex),
        "isReloadNavigation"|"isHistoryNavigation"=>JsValue::FALSE,
        _=>JsValue::from_bool(d.has_body && match d.stream {
            Some(s) => crate::streams_js::is_disturbed(vm, h, s),
            None => d.body.is_none(),
        }),
    })
}
/// The referrer and policy of a request of `doc`, of origin `origin`, from what a `Request` says.
fn referrer_url(h: &WebHost, doc: NodeId, origin: &Origin, referrer: &str, policy: &str) -> (Option<Url>, ReferrerPolicy) {
    let referrer = match referrer {
        "" => None,
        "about:client" => h.document_referrer_url(doc),
        explicit => Url::parse(explicit).ok().filter(|url| origin.same_origin(&url.origin())),
    };
    (referrer, ReferrerPolicy::parse_header(policy).unwrap_or_else(|| h.document_referrer_policy(doc)))
}

fn cache_mode(name: &str) -> CacheMode {
    match name {
        "no-store" => CacheMode::NoStore,
        "reload" => CacheMode::Reload,
        "no-cache" => CacheMode::NoCache,
        "force-cache" => CacheMode::ForceCache,
        "only-if-cached" => CacheMode::OnlyIfCached,
        _ => CacheMode::Default,
    }
}

fn fetch(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if let Err(error) = crate::window_attributes::receiver(cx, t, true) {
        return Capability::from_result(cx, Err(error));
    }
    start_fetch(cx, a, None)
}

pub(crate) fn event_source_fetch(cx: &mut JsContext, a: &[JsValue], last_id: String) -> JsResult<JsValue> {
    if !makepad_web_net::is_valid_header_value(&last_id) { return Err(cx.vm.type_error("Invalid Last-Event-ID")); }
    start_fetch(cx, a, Some(last_id))
}

fn start_fetch(cx: &mut JsContext, a: &[JsValue], last_id: Option<String>) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        if a.is_empty() { return Err(cx.vm.type_error("fetch requires an input")); }
        let RequestParts { url,method,headers,credentials,mode,signal,body,stream,stream_body,has_dangling_markup,redirect,referrer,referrer_policy,realm_doc,cache,integrity,keepalive,.. } = request_parts(cx,a[0],arg(a,1),false)?;
        if has_dangling_markup { return Err(cx.vm.type_error("Blocked dangling markup request URL")); }
        let (upload, aborted) = with_host(cx, |vm, h| {
            let upload = stream.map(|s| h.receiver_id(vm, JsValue::from_obj(s), HostClass::ReadableStream)
                .map(|sid| (sid, s))).transpose()?;
            let aborted = h.try_id(vm, signal, HostClass::AbortSignal).and_then(|id| h.host_aborts[&id].reason);
            Ok((upload, aborted))
        })?;
        if let Some(reason) = aborted {
            if let Some((sid, s)) = upload {
                cx.root(JsValue::from_obj(s));
                crate::streams_js::cancel_upload(cx, sid, reason)?;
            }
            return Err(JsException::Thrown(reason));
        }
        let upload = with_host(cx, |vm, h| {
            // FetchPool limits concurrent dispatch. Pending promises include queued jobs and uploads.
            if h.config.max_inflight_fetches == 0 { return Err(vm.type_error("Fetch is disabled")); }
            let id = FetchId(h.fresh_id());
            let doc = realm_doc.unwrap_or(h.page.doc);
            let origin = h.document_origin(doc);
            let (referrer, referrer_policy) = referrer_url(h, doc, &origin, &referrer, &referrer_policy);
            let embedder_policy = h.document_coep(doc);
            let owner = FrameTask::of(h, h.frames.frame_of_doc(doc));
            let mut capability = cap;
            capability.owner = owner;
            let cache = cache_mode(&cache);
            // A `data:` URL reads no body: a stream that never closes must not hold it up.
            let sends = url.scheme() != "data";
            let (mut upload, mut stream) = (upload.filter(|_| sends), stream.filter(|_| sends));
            // Reading Request.body creates a wrapper, but a byte source is
            // still replayable on 307/308 and Basic authentication retries.
            let mut body = body;
            if let Some(s) = stream.filter(|_| !stream_body) {
                if let Some(bytes) = crate::streams_js::take_simple_body(vm, h, s)? {
                    body = Some(bytes);
                    stream = None;
                    upload = None;
                }
            }
            // Reading Request.body must leave the byte charge unchanged.
            let keepalive_bytes = if keepalive && sends { body.as_ref().map_or(0, Vec::len) } else { 0 };
            if keepalive_bytes > 0 {
                let pending: usize = h.pending_fetches.values().map(|p| p.keepalive_bytes).sum();
                if pending.saturating_add(keepalive_bytes) > KEEPALIVE_QUOTA {
                    return Err(vm.type_error("Keepalive request body quota exceeded"));
                }
            }
            let cancel = CancelToken::new();
            let (writer, reader, link) = if stream.is_some() {
                // A server can stop reading an upload and still send a valid response.
                let upload_cancel = CancelToken::new();
                let (writer, reader) = IncomingBody::pipe(16 * 1024, upload_cancel.clone()).map_err(|e| vm.type_error(&e.to_string()))?;
                (Some(writer), Some(reader), Some(cancel.on_cancel(move || upload_cancel.cancel())))
            } else { (None, None, None) };
            h.pending_fetches.insert(id, PendingJsFetch { cancel: cancel.clone(), _upload_link: link, event_source: last_id.is_some(),
                url: url.clone(), capability, signal, mode, worker_id: None, upload, origin: origin.clone(),
                head: method == "HEAD", keepalive_bytes, keepalive });
            let job = PendingFetchJob {
                exchange: Exchange { cancel, keepalive, upload: reader, last_id },
                id, url, method, headers: crate::headers_js::combined_for_wire(headers), body: body.unwrap_or_default(), stream_body, credentials, mode, origin, redirect, referrer, referrer_policy, embedder_policy, cache, integrity, preload: None,
            };
            h.actions.push(HostAction::JsFetch(job));
            Ok(stream.zip(writer).map(|(stream, writer)| (id, stream, writer)))
        })?;
        if let Some((id, s, writer)) = upload {
            let target = crate::streams_js::CollectTarget::Upload { id, writer: Some(writer) };
            if let Err(e) = crate::streams_js::consume_stream(cx, s, target) {
                with_host(cx, |_, h| { h.forget_js_fetch(id); Ok(()) })?;
                return Err(e);
            }
        }
        Ok(())
    })
}
impl WebHost {
    /// A frame in a hosted window uses that window's site, even when it is
    /// same-origin with a frame in another window sharing the fetch pool.
    pub(crate) fn fetch_top_level(&self, doc: NodeId) -> Option<Origin> {
        if let Some(scope) = &self.config.worker_scope {
            return scope.creator.as_ref().and_then(|c| c.meta.top_level.clone());
        }
        if doc == self.page.doc || self.config.embedded_document { return None; }
        let top = crate::frame_proxy::top_context_of(self, self.frames.frame_of_doc(doc));
        crate::frame_proxy::context_origin(self, top)
    }

    /// Capture the affected requests now. Script can start new requests in
    /// the same document before the queued abort notifications run.
    pub(crate) fn abort_frame_requests(&mut self, doc: NodeId) {
        self.xhrs.abort_inflight_on_stop(&self.worker, Some(doc));
        let affected = |p: &PendingJsFetch| !p.keepalive && p.capability.owner().doc == Some(doc);
        let mut ids = Vec::new();
        for (&id, request) in &self.pending_fetches {
            if !affected(request) { continue; }
            request.cancel.cancel();
            if let Some(worker) = request.worker_id { self.worker.cancel_fetch(worker); }
            ids.push(id);
        }
        if ids.is_empty() { return; }
        self.actions.retain(|a| !matches!(a, HostAction::JsFetch(job) if self.pending_fetches.get(&job.id).is_some_and(affected)));
        self.actions.push(HostAction::AbortFetches(ids));
    }

    fn forget_js_fetch(&mut self, id: FetchId) {
        let Some(p) = self.pending_fetches.remove(&id) else { return };
        p.cancel.cancel();
        if let Some(worker) = p.worker_id { self.worker.cancel_fetch(worker); }
        if let Some((sid, _)) = p.upload { crate::streams_js::forget_upload(self, sid); }
    }

    /// Forgets the fetches of frame documents that are gone and stops their downloads; their
    /// promises never settle, as no callback of a gone document runs. What `fetchLater()` left
    /// for then is sent.
    pub(crate) fn drop_stale_fetches(&mut self) {
        self.send_deferred_fetches(false);
        let stale: Vec<FetchId> = self.pending_fetches.iter()
            .filter(|(_, p)| !p.keepalive && !self.frame_task_live(p.capability.owner())).map(|(&id, _)| id).collect();
        for id in stale { self.forget_js_fetch(id); }
        crate::streams_js::drop_stale_network(self);
        crate::cache_js::drop_stale_writes(self);
        self.drop_stale_xhrs();
    }
}

impl PageSession {
    /// A worker can close in the task that initiated the fetch, before host
    /// actions have been processed. Hand the request to its pool exactly once.
    pub(crate) fn flush_keepalive_fetches(&mut self, events: &mut Events) {
        let jobs = self.host.actions.extract_if(.., |action| {
            matches!(action, HostAction::JsFetch(job) if job.exchange.keepalive)
        }).collect::<Vec<_>>();
        for action in jobs {
            if let HostAction::JsFetch(job) = action { self.submit_js_fetch(job, events); }
        }
    }

    pub(crate) fn cancel_js_fetches(&mut self, ids: Vec<FetchId>, message: &str) {
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let error = with_host(cx, |vm, h| Ok(h.dom_exception(vm, "AbortError", message)))?;
            cx.with_temp_roots(|cx| {
                if let JsException::Thrown(e) = error {
                    cx.root(e);
                }
                for id in ids {
                    if let Some(p) = with_host(cx, |_, h| Ok(h.pending_fetches.remove(&id)))? {
                        p.root(cx);
                        p.cancel(cx, error)?;
                    }
                }
                Ok(())
            })
        });
        if let Err(e) = result {
            self.report_error(e);
        }
    }

    pub(crate) fn submit_js_fetch(&mut self, mut job: PendingFetchJob, events: &mut Events) {
        if let Some(destination) = job.preload { return self.submit_preload(job, destination, events); }
        if !self.host.pending_fetches.contains_key(&job.id) {
            return;
        }
        let worker_id = FetchId(self.handle());
        let pending = self.host.pending_fetches.get_mut(&job.id).unwrap();
        pending.worker_id = Some(worker_id);
        let doc = pending.capability.owner().frame
            .and_then(|f| self.host.frames.by_iframe.get(&f)).map_or(self.host.page.doc, |f| f.doc);
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut job.url);
        let connect = crate::csp::Request::new(&job.url, crate::csp::Destination::Connect);
        let redirects = self.host.csp(doc).map(|csp| crate::csp::RedirectCheck::new(csp, &connect));
        let result = if self.pending.is_some() {
            Err("Document is navigating".into())
        } else if !self.host.csp_allows_request(doc, &connect, None) {
            Err("refused by Content-Security-Policy".into())
        } else {
            let meta = FetchMetadata {
                destination: RequestDestination::Empty,
                referrer: job.referrer,
                referrer_policy: job.referrer_policy,
                user_activated: false,
                top_level: self.host.fetch_top_level(doc).or_else(|| job.exchange.keepalive.then(|| self.host.page.origin.clone())),
                embedder_policy: job.embedder_policy,
                ..Default::default()
            };
            let fetch_job = FetchJob {
                fetch_id: worker_id,
                nav_id: self.nav_id,
                kind: ResourceKind::JsFetch { fetch_id: job.id, stream_body: job.stream_body, cache: job.cache },
                url: job.url,
                origin: Some(job.origin),
                allow_file: false,
                method: job.method,
                headers: job.headers,
                body: job.body,
                mode: job.mode,
                credentials: job.credentials,
                redirect: job.redirect,
            };
            let method = fetch_job.method.clone();
            let integrity = (!job.integrity.is_empty()).then_some(job.integrity);
            self.worker.set_override(ResourceOverrideKey::JsFetch(job.id.0), ResourceFetchOverride { integrity, ..Default::default() });
            let submitted = self.worker.submit_stream(fetch_job, meta, None, redirects, job.exchange, None);
            if submitted.is_ok() {
                self.a11y.on_net_start(worker_id, &method);
            }
            submitted
        };
        if let Err(e) = result {
            self.js_fetch_arrived(job.id, Err(e), events);
        }
    }
    pub(crate) fn js_fetch_arrived(&mut self, id: FetchId, result: Result<DecodedPayload, String>, events: &mut Events) {
        let broken = self.host.worker.take_body_error(id);
        let loaded = matches!(&result, Ok(DecodedPayload::Bytes { status: 200..=299, .. })) && broken.is_none();
        if self.preload_ended(id, loaded, events) { return; }
        let Some(pending) = self.host.pending_fetches.remove(&id) else { return };
        let incoming = pending.worker_id.and_then(|worker| self.worker.take_body(worker));
        if !self.host.frame_task_live(pending.capability.owner()) { return; }
        if makepad_web_net::diag::diag_enabled() {
            match &result {
                Err(e) => makepad_web_net::diag::resource_failure("fetch", &pending.url, e),
                Ok(DecodedPayload::Bytes { status, .. }) if *status >= 400 =>
                    makepad_web_net::diag::resource_failure("fetch", &pending.url, &status.to_string()),
                _ => {}
            }
        }
        let frame = pending.capability.owner().frame;
        if !self.run_js_task(events, |cx| crate::frames::with_frame(cx, frame.map(Some), |cx| {
            pending.root(cx);
            cx.root(pending.signal);
            if let Some((sid, _)) = pending.upload {
                let reason = crate::transform_stream_js::thrown(cx.vm.type_error("Upload ended"))?;
                crate::streams_js::cancel_upload(cx, sid, reason)?;
            }
            let value = with_host(cx, |vm, h| match result {
                Ok(DecodedPayload::Bytes { bytes, headers, final_url, status, status_text, redirected, manual_redirect, same_origin_chain, .. }) => {
                    if manual_redirect {
                        return Ok(response_obj(vm, h, ResponseData {
                            kind: "opaqueredirect", body: None, stream: None, has_body: false, status: 0,
                            url: final_url.to_string(), redirected: false, status_text: String::new(), realm_doc: None,
                        }, vec![], HeaderGuard::Immutable));
                    }
                    let cross=matches!(final_url.scheme(),"https"|"http") && !pending.origin.same_origin(&final_url.origin());
                    if pending.mode==RequestMode::NoCors && (cross || !same_origin_chain){
                        return Ok(response_obj(vm,h,ResponseData{kind:"opaque",body:None,stream:None,has_body:false,status:0,url:String::new(),
                            redirected:false,status_text:String::new(),realm_doc:None},vec![],HeaderGuard::Immutable));
                    }
                    vm.check_alloc(bytes.len())?;
                    let has_body = !pending.head && !matches!(status, 204 | 205 | 304);
                    let signal = h.try_id(vm, pending.signal, HostClass::AbortSignal);
                    // A CORS chain that ends back at the request's origin stays "cors".
                    let cors = cross || (pending.mode == RequestMode::Cors && !same_origin_chain);
                    let (body, stream) = if let Some(error) = broken.as_deref().filter(|_| has_body) {
                        let error = crate::transform_stream_js::thrown(vm.type_error(error))?;
                        (None, Some(crate::streams_js::errored_stream(vm, h, error, true)))
                    } else if let Some(body) = incoming.filter(|_| has_body) {
                        (None, Some(crate::streams_js::network_stream(vm, h, body, pending.capability.owner(), signal)))
                    } else if has_body && signal.is_some() && !bytes.is_empty() {
                        (None, Some(crate::streams_js::response_stream(vm, h, bytes, signal)))
                    } else {
                        (Some(if has_body { bytes } else { Vec::new() }), None)
                    };
                    Ok(response_obj(
                        vm,
                        h,
                        ResponseData {
                            kind:if cors {"cors"} else {"basic"},
                            body,
                            stream,
                            has_body,
                            status,
                            // The fragment is never part of `Response.url`.
                            url: final_url.without_fragment(),
                            redirected,
                            status_text: status_text.unwrap_or_default(),
                            realm_doc: crate::frames_nav::realm_doc(vm, h),
                        },
                        headers, HeaderGuard::Immutable,
                    ))
                }
                Ok(_) => Err(vm.type_error("Unexpected fetch payload")),
                Err(e) if pending.event_source && (e == "Cors" || e.contains("policy")
                    || e.contains("Content-Security-Policy") || e.contains("local network access refused")) =>
                    Err(h.dom_exception(vm, "SecurityError", &e)),
                Err(e) => Err(vm.type_error(&e)),
            });
            pending.capability.settle(cx, value)
        })) { return; }
        self.after_turn(events);
    }
}

#[test]
fn response_abort_tracking_releases_consumed_canceled_and_collected_bodies() {
    use crate::{AiSettleOptions, AiWaitCondition, RuntimeConfig};
    use makepad_web_net::{MockTransport, RawHttpResponse};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

    let mut mock = MockTransport::default();
    mock.insert("GET", &Url::parse("https://wire.test/segment").unwrap(), RawHttpResponse::new(200, b"abcd"));
    let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://wire.test/".into(),
        html: r#"<script>
            var controller = new AbortController(), live, dropped, canceled, read, byob;
            fetch('/segment', {signal: controller.signal}).then(async r => {
                live = r;
                dropped = r.clone();
                canceled = r.clone();
                read = r.clone();
                byob = r.clone().body.getReader({mode:'byob'});
                canceled.body.cancel();
                await read.bytes();
                await byob.read(new Uint8Array(4));
            });
        </script>"#.into(),
    }, &mut FixedTextMeasurer);
    let (report, _) = page.a11y_wait_blocking(
        &AiWaitCondition::Settled,
        AiSettleOptions { timeout_ms: 1000, quiet_ms: 0, ignore_continuous_anims: true, max_raf_ticks: 2 },
        &mut FixedTextMeasurer,
    );
    assert!(report.settled, "{report:?}");
    let tracked = |p: &PageSession| p.host.host_aborts.values().map(|s| s.response_streams.len()).sum::<usize>();
    assert_eq!(tracked(&page), 2, "only the two unread clones remain");
    page.handle_command(PageCommand::EvalJs { id: 1, source: "dropped = null".into() }, &mut FixedTextMeasurer);
    page.collect_garbage();
    assert_eq!(tracked(&page), 1, "the signal cannot pin a discarded branch");
    page.handle_command(PageCommand::EvalJs { id: 2, source: "controller.abort()".into() }, &mut FixedTextMeasurer);
    assert_eq!(tracked(&page), 0);
}
