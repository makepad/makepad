#![forbid(unsafe_code)]
//! Promise capabilities stay in their originating realm. Workers receive only Rust data.
pub(crate) use crate::abort_js::{
    abort_due, attach_abort_hook, parse_signal_opt, AbortHook, AbortState, AbortTimeout,
};
use crate::abort_js::dependent_signal;
use crate::blob_js::body_from_js;
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, ResourceKind};
pub(crate) use crate::headers_js::{forbidden_request_header, token, HeaderData};
use crate::headers_js::{
    allowed_no_cors_append, header_init, headers_obj, install_headers, no_cors_value,
    HeaderGuard, HeaderList,
};
use crate::js_host::{accessor, arg, internal, method, own, prop, with_host, HostAction, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_net::{CredentialsMode, FetchMetadata, Origin, RedirectMode, ReferrerPolicy, RequestDestination, RequestMode, Url};
use crate::cache_storage::CacheResponse;

#[derive(Clone, Copy)]
pub(crate) struct Capability {
    promise: ObjId,
    resolve: ObjId,
    reject: ObjId,
}
impl Capability {
    pub(crate) fn promise(self) -> ObjId { self.promise }
    pub(crate) fn trace(self, tr: &mut GcTracer<'_>) {
        for obj in [self.promise, self.resolve, self.reject] { tr.mark_obj(obj); }
    }
    pub(crate) fn new(cx: &mut JsContext) -> JsResult<Self> {
        let f = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().promise_with_resolvers))?;
        let this = JsValue::from_obj(cx.vm.realm.promise_ctor);
        let object = cx.call(JsValue::from_obj(f), this, &[])?;
        cx.root(object);
        let mut get = |key| own(cx.vm, object.as_obj().unwrap(), key).as_obj().unwrap();
        Ok(Self { promise: get("promise"), resolve: get("resolve"), reject: get("reject") })
    }
    pub(crate) fn settle(self, cx: &mut JsContext, result: JsResult<JsValue>) -> JsResult<JsValue> {
        let (f, v) = match result {
            Ok(v) => (self.resolve, v),
            Err(JsException::Thrown(e)) => (self.reject, e),
            Err(e) => return Err(e),
        };
        cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[v])?;
        Ok(JsValue::from_obj(self.promise))
    }
    pub(crate) fn root(self, cx: &mut JsContext) {
        for f in [self.promise, self.resolve, self.reject] {
            cx.root(JsValue::from_obj(f));
        }
    }
}

pub(crate) struct PendingJsFetch {
    url: Url,
    pub(crate) capability: Capability,
    pub(crate) signal: JsValue,
    pub(crate) worker_id: Option<FetchId>,
    origin: Origin,
    mode: RequestMode,
}
impl PendingJsFetch {
    pub fn trace(&self, tr: &mut GcTracer) {
        self.capability.trace(tr);
        tr.mark_value(self.signal);
    }
}
pub(crate) struct PendingFetchJob {
    pub id: FetchId,
    url: Url,
    method: String,
    headers: HeaderList,
    body: Vec<u8>,
    credentials: CredentialsMode,
    mode: RequestMode,
    origin: Origin,
    redirect: RedirectMode,
    referrer: Option<Url>,
    referrer_policy: ReferrerPolicy,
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

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    Some(match name {
        "Headers" => |cx, _, a| {
            let list = header_init(cx, arg(a, 0))?;
            with_host(cx, |vm, h| Ok(headers_obj(vm, h, list, HeaderGuard::None)))
        },
        "Response" => new_response,
        "Request" => new_request,
        "AbortController" => crate::abort_js::new_abort_controller,
        _ => return None,
    })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    method(vm, vm.global, "fetch", 1, fetch);
    install_headers(vm, h);
    let p = h.protos["Response"];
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
    let f_redir = vm.new_native_fn("__fRedir", 3, frame_response_redirect, false);
    let fk = vm.atoms.intern("__fRedir");
    vm.define_value(vm.global, fk, JsValue::from_obj(f_redir), makepad_js::PropFlags(0));
    let p = h.protos["Request"];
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
        with_host(cx,|vm,h| Ok(request_obj(vm,h,parts,h.protos["Request"])))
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
fn new_response(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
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
        if !headers.iter().any(|(k,_)| k == "content-type") { headers.push(("content-type".into(),mime.into())); }
    }
    let stream_id = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::ReadableStream)))?;
    let (body, stream, has_body) = if let Some(sid) = stream_id {
        let bad = with_host(cx, |_, h| Ok(h.host_streams.get(&sid).is_some_and(|s| s.is_locked_or_disturbed())))?;
        if bad { return Err(cx.vm.type_error("ReadableStream is locked or disturbed")); }
        (None, v.as_obj(), true)
    } else {
        let (bytes, has) = body_from_js(cx, v, &mut headers)?;
        (Some(bytes), None, has)
    };
    let realm_doc = cx
        .vm
        .native_new_target
        .as_obj()
        .and_then(|o| own(cx.vm, o, "__makepadDocId").as_number())
        .filter(|&n| n > 0.0)
        .map(|n| crate::shadow_js::node_id(n as u64));
    with_host(cx, |vm, h| {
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
    })
}
fn response_get(cx: &mut JsContext, t: JsValue, k: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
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
    })
}
fn clone_response(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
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
        let mut cloned = d.clone();
        if let Some(s) = cloned.stream {
            if let Some(bytes) = crate::streams_js::stream_bytes_if_simple(vm, h, s) {
                vm.check_alloc(bytes.len())?;
                let s1 = crate::streams_js::stream_from_bytes(vm, h, bytes.clone());
                let s2 = crate::streams_js::stream_from_bytes(vm, h, bytes);
                h.host_responses.get_mut(&id).unwrap().stream = Some(s1);
                cloned.stream = Some(s2);
            }
        } else if let Some(bytes) = &cloned.body {
            vm.check_alloc(bytes.len())?;
        }
        let obj = internal(vm,t,0);
        let hid = h.receiver_id(vm,obj,HostClass::Headers)?;
        Ok(response_obj(vm,h,cloned,h.host_headers[&hid].list.clone(),h.host_headers[&hid].guard))
    })
}
fn response_json(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let stringify = with_host(cx,|_,h| Ok(h.intrinsics.unwrap().json_stringify))?;
    let text = cx.call(JsValue::from_obj(stringify),JsValue::UNDEFINED,&[arg(a,0)])?;
    if text.is_undefined() { return Err(cx.vm.type_error("Value cannot be serialized as JSON")); }
    cx.root(text);
    build_response(cx,text,arg(a,1),Some("application/json"))
}
fn empty_response(vm: &mut Vm,h:&mut WebHost,status:u16,headers:HeaderList) -> JsValue {
    response_obj(vm,h,ResponseData { kind:if status==0 {"error"}else{"default"},body:None,stream:None,has_body:false,status,url:String::new(),redirected:false,status_text:String::new(),realm_doc:None },headers,HeaderGuard::Immutable)
}
pub(crate) fn new_response_pub(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { new_response(cx, t, a) }
pub(crate) fn new_request_pub(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> { new_request(cx, t, a) }
/// A stored or service-worker response handed to script, its headers immutable.
pub(crate) fn make_response(vm: &mut Vm, h: &mut WebHost, r: CacheResponse) -> JsValue {
    let kind = match r.kind.as_str() { "basic" => "basic", "cors" => "cors", "opaque" => "opaque", _ => "default" };
    let has_body = !matches!(r.status, 204 | 205 | 304) && kind != "opaque";
    response_obj(vm, h, ResponseData { kind, body: Some(r.body), stream: None, has_body, status: r.status, url: r.url,
        redirected: false, status_text: r.status_text, realm_doc: None }, r.headers, HeaderGuard::Immutable)
}
/// A `Response`'s parts with its body taken; a TypeError when the body was used or streams.
pub(crate) fn take_response(vm: &mut Vm, h: &mut WebHost, v: JsValue) -> JsResult<CacheResponse> {
    let id = h.receiver_id(vm, v, HostClass::Response)?;
    let hid = h.receiver_id(vm, internal(vm, v, 0), HostClass::Headers)?;
    let headers = h.host_headers[&hid].list.clone();
    let d = &h.host_responses[&id];
    let (kind, status, status_text, url, stream) = (d.kind.into(), d.status, d.status_text.clone(), d.url.clone(), d.stream);
    let body = match (d.has_body, stream) {
        (false, _) => Vec::new(),
        (true, Some(s)) if !crate::streams_js::is_locked_or_disturbed(vm, h, s) => crate::streams_js::stream_bytes_if_simple(vm, h, s)
            .ok_or_else(|| vm.type_error("Response body is a stream that cannot be stored"))?,
        (true, Some(_)) => return Err(vm.type_error("Response body already used")),
        (true, None) => h.host_responses.get_mut(&id).unwrap().body.take().ok_or_else(|| vm.type_error("Response body already used"))?,
    };
    Ok(CacheResponse { status, status_text, kind, url, headers, body })
}
/// A `Request` made by the runtime (cache keys, a service worker's `FetchEvent.request`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_request(vm: &mut Vm, h: &mut WebHost, url: Url, method: String, headers: HeaderList, body: Vec<u8>,
    mode: RequestMode, credentials: CredentialsMode, destination: &'static str) -> JsValue {
    let has_body = !body.is_empty();
    let parts = RequestParts { url, method, headers, credentials, mode, signal: JsValue::NULL, body: Some(body), stream: None,
        has_body, referrer: "about:client".into(), referrer_policy: String::new(), cache: "default".into(), redirect: RedirectMode::Follow,
        integrity: String::new(), keepalive: false, duplex: "half".into(), has_dangling_markup: false, realm_doc: None };
    let request = request_obj(vm, h, parts, h.protos["Request"]);
    if let Some(id) = h.try_id(vm, request, HostClass::Request) { h.host_requests.get_mut(&id).unwrap().destination = destination; }
    request
}

fn frame_response_redirect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc_id = arg(a, 0).as_number().unwrap_or(0.0) as u64;
    let raw = cx.to_string(arg(a, 1))?;
    let status = if arg(a, 2).is_undefined() { 302 } else { cx.to_integer(a[2])? as u16 };
    if !matches!(status, 301|302|303|307|308) { return Err(cx.vm.range_error("Invalid redirect status")); }
    with_host(cx, |vm, h| {
        let base = if doc_id != 0 { h.document_base(crate::shadow_js::node_id(doc_id)) } else { h.page.base.clone() };
        let url = Url::parse_with_base(&raw, &base).map_err(|_| vm.type_error("Invalid redirect URL"))?;
        Ok(empty_response(vm, h, status, vec![("location".into(), url.to_string())]))
    })
}

fn response_redirect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let raw = cx.to_string(arg(a,0))?;
    let status = if arg(a,1).is_undefined() { 302 } else { cx.to_integer(a[1])? as u16 };
    if !matches!(status,301|302|303|307|308) { return Err(cx.vm.range_error("Invalid redirect status")); }
    with_host(cx,|vm,h| {
        let base = h.frames.active_frame
            .and_then(|f| h.frames.by_iframe.get(&f).map(|st| h.document_base(st.doc)))
            .unwrap_or_else(|| h.page.base.clone());
        let url = Url::parse_with_base(&raw,&base).map_err(|_| vm.type_error("Invalid redirect URL"))?;
        Ok(empty_response(vm,h,status,vec![("location".into(),url.to_string())]))
    })
}
fn body_text_stream(cx: &mut JsContext, t: JsValue, request: bool) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (stream, body, has_body) = if request {
            let id = h.receiver_id(vm, t, HostClass::Request)?;
            let d = h.host_requests.get_mut(&id).unwrap();
            (d.stream, &mut d.body, d.has_body)
        } else {
            let id = h.receiver_id(vm, t, HostClass::Response)?;
            let d = h.host_responses.get_mut(&id).unwrap();
            (d.stream, &mut d.body, d.has_body)
        };
        if !has_body {
            return Ok(JsValue::from_obj(crate::streams_js::stream_from_text_chunks(vm, h, vec![])));
        }
        if let Some(s) = stream {
            return Ok(JsValue::from_obj(crate::streams_js::text_stream_from_stream(vm, h, s)?));
        }
        let bytes = body.take().ok_or_else(|| vm.type_error("Body already consumed"))?;
        let chunks = if bytes.is_empty() {
            vec![]
        } else {
            let s = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            vm.check_string_len(crate::web_apis::utf8_lossy_len(s))?;
            vec![vm.new_string(&String::from_utf8_lossy(s))]
        };
        Ok(JsValue::from_obj(crate::streams_js::stream_from_text_chunks(vm, h, chunks)))
    })
}

fn consume_body(cx: &mut JsContext, t: JsValue, k: &'static str, request: bool) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let mark = cx.root_mark();
    cap.root(cx);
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
            crate::form_data::extract_mime_type(&h.host_headers[&hid].list)
        } else if k == "blob" {
            let cts: Vec<&str> = h.host_headers[&hid].list.iter()
                .filter(|(n, _)| n == "content-type").map(|(_, v)| v.as_str()).collect();
            if cts.len() > 1 || cts.first().is_some_and(|v| v.contains(',')) {
                crate::form_data::extract_mime_type(&h.host_headers[&hid].list)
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
            match crate::streams_js::consume_stream(cx, s, k, mime, realm_doc, cap) {
                Ok(p) => Ok(p),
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
    let source = with_host(cx,|vm,h| Ok(h.try_id(vm,input,HostClass::Request)))?;
    let realm_doc = cx.vm.native_new_target.as_obj()
        .and_then(|o| own(cx.vm, o, "__makepadDocId").as_number())
        .filter(|&n| n > 0.0)
        .map(|n| crate::shadow_js::node_id(n as u64));
    let doc = with_host(cx, |vm, h| Ok(realm_doc.or_else(|| crate::frames_nav::caller_doc(vm, h)).unwrap_or(h.page.doc)))?;
    let (url,mut method,mut headers,mut credentials,mut mode,mut signal,mut referrer,mut referrer_policy,mut cache,mut redirect,mut integrity,mut keepalive,has_dangling_markup) = if let Some(id) = source {
        with_host(cx,|vm,h| {
            let r = &h.host_requests[&id];
            let hid = h.receiver_id(vm,JsValue::from_obj(r.headers_obj),HostClass::Headers)?;
            Ok((Url::parse(&r.url).map_err(|_| vm.type_error("Invalid request URL"))?,r.method.clone(),
                h.host_headers[&hid].list.clone(),r.credentials,r.mode,r.signal,
                r.referrer.clone(),r.referrer_policy.clone(),r.cache.clone(),r.redirect,r.integrity.clone(),r.keepalive,r.has_dangling_markup))
        })?
    } else {
        let raw = cx.to_string(input)?;
        let url = with_host(cx,|vm,h| {
            let base = h.document_base(doc);
            let url = Url::parse_with_base(&raw,&base).map_err(|_| vm.type_error("Invalid request URL"))?;
            if !url.username().is_empty() || !url.password().is_empty() ||
                (url.scheme()=="file" && !(h.config.allow_file_urls && h.page.is_file)) {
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
                if !h.document_origin(doc).same_origin(&u.origin()) {
                    return Err(vm.type_error("Cross-origin referrer is not allowed"));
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
    let (body, stream, has_body) = if raw.is_nullish() {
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
                        if let Some(bytes) = crate::streams_js::stream_bytes_if_simple(vm, h, s) {
                            let s1 = crate::streams_js::stream_from_bytes(vm, h, bytes.clone());
                            let s2 = crate::streams_js::stream_from_bytes(vm, h, bytes);
                            h.host_requests.get_mut(&id).unwrap().stream = Some(s1);
                            return Ok((None, Some(s2), true));
                        }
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
        let is_stream = with_host(cx, |vm, h| Ok(h.try_id(vm, raw, HostClass::ReadableStream).is_some()))?;
        if is_stream {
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
    if mode==RequestMode::NoCors {headers.retain(|(k,v)|no_cors_value(k,v));}
    let duplex = duplex_explicit.unwrap_or_else(|| "half".into());
    Ok(RequestParts {url,method,headers,credentials,mode,signal,body,stream,has_body,referrer,referrer_policy,cache,redirect,integrity,keepalive,duplex,has_dangling_markup,realm_doc})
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
        signal,body:parts.body,stream:parts.stream,has_body:parts.has_body,
        referrer:parts.referrer,referrer_policy:parts.referrer_policy,cache:parts.cache,redirect:parts.redirect,integrity:parts.integrity,keepalive:parts.keepalive,duplex:parts.duplex,
        has_dangling_markup:parts.has_dangling_markup,realm_doc:parts.realm_doc,destination:"",
    });
    let request = h.alloc_with_proto(vm,HostClass::Request,proto,id,vec![]);
    vm.temp_roots.truncate(mark);
    request
}
fn new_request(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.is_empty() { return Err(cx.vm.type_error("Request requires new and an input")); }
    let base = with_host(cx,|_,h| Ok(h.protos["Request"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target,base)?;
    cx.root(JsValue::from_obj(proto));
    let parts = request_parts(cx,a[0],arg(a,1),false)?;
    with_host(cx,|vm,h| Ok(request_obj(vm,h,parts,proto)))
}
fn request_get(cx: &mut JsContext, t: JsValue, k: &str) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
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
    })
}
fn fetch(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = (|| {
        if a.is_empty() { return Err(cx.vm.type_error("fetch requires an input")); }
        let RequestParts { url,method,headers,credentials,mode,signal,body,stream,has_dangling_markup,redirect,referrer,referrer_policy,realm_doc,.. } = request_parts(cx,a[0],arg(a,1),false)?;
        if has_dangling_markup { return Err(cx.vm.type_error("Blocked dangling markup request URL")); }
        with_host(cx,|vm,h| {
            if let Some(s) = h.try_id(vm,signal,HostClass::AbortSignal) {
                if let Some(reason) = h.host_aborts[&s].reason { return Err(JsException::Thrown(reason)); }
            }
            let body_bytes = match (body, stream) {
                (Some(b), _) => b,
                (None, Some(s)) => crate::streams_js::stream_bytes_if_simple(vm, h, s).unwrap_or_default(),
                (None, None) => Vec::new(),
            };
            if h.pending_fetches.len() >= h.config.max_inflight_fetches { return Err(vm.type_error("Too many pending requests")); }
            let id = FetchId(h.fresh_id());
            let doc = realm_doc.or_else(|| crate::frames_nav::caller_doc(vm, h)).unwrap_or(h.page.doc);
            let origin = h.document_origin(doc);
            let referrer = match referrer.as_str() {
                "" => None,
                "about:client" => h.document_referrer_url(doc),
                explicit => Url::parse(explicit).ok().filter(|url| origin.same_origin(&url.origin())),
            };
            let referrer_policy = ReferrerPolicy::parse_header(&referrer_policy).unwrap_or_else(|| h.document_referrer_policy(doc));
            h.pending_fetches.insert(id, PendingJsFetch { url: url.clone(), capability: cap, signal, mode, worker_id: None, origin: origin.clone() });
            h.actions.push(HostAction::JsFetch(PendingFetchJob {
                id, url, method, headers, body: body_bytes, credentials, mode, origin, redirect, referrer, referrer_policy,
            }));
            Ok(())
        })
    })();
    match result { Ok(()) => Ok(JsValue::from_obj(cap.promise)), Err(e) => cap.settle(cx,Err(e)) }
}
impl PageSession {
    pub(crate) fn cancel_js_fetches(&mut self, ids: Vec<FetchId>, message: &str) {
        let Some(js) = &mut self.js else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let error = cx.vm.type_error(message);
            let mark = cx.root_mark();
            if let JsException::Thrown(e) = error {
                cx.root(e);
            }
            let result = (|| {
                for id in ids {
                    if let Some(p) = with_host(cx, |_, h| Ok(h.pending_fetches.remove(&id)))? {
                        p.capability.root(cx);
                        p.capability.settle(cx, Err(error))?;
                    }
                }
                Ok(())
            })();
            cx.root_reset(mark);
            result
        });
        if let Err(e) = result {
            self.report_error(e);
        }
    }

    pub(crate) fn submit_js_fetch(&mut self, job: PendingFetchJob, events: &mut Events) {
        if !self.host.pending_fetches.contains_key(&job.id) {
            return;
        }
        let worker_id = FetchId(self.handle());
        self.host.pending_fetches.get_mut(&job.id).unwrap().worker_id = Some(worker_id);
        let result = if self.pending.is_some() {
            Err("Document is navigating".into())
        } else {
            let meta = FetchMetadata {
                destination: RequestDestination::Empty,
                referrer: job.referrer,
                referrer_policy: job.referrer_policy,
                user_activated: false,
            };
            let fetch_job = FetchJob {
                fetch_id: worker_id,
                nav_id: self.nav_id,
                kind: ResourceKind::JsFetch { fetch_id: job.id },
                url: job.url,
                origin: Some(job.origin),
                allow_file: self.host.page.is_file,
                method: job.method,
                headers: job.headers,
                body: job.body,
                mode: job.mode,
                credentials: job.credentials,
                redirect: job.redirect,
            };
            self.worker.submit_with_meta(fetch_job, meta, None, None)
        };
        if let Err(e) = result {
            self.js_fetch_arrived(job.id, Err(e), events);
        }
    }
    pub(crate) fn js_fetch_arrived(&mut self, id: FetchId, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some(pending) = self.host.pending_fetches.remove(&id) else { return };
        if makepad_web_net::diag::diag_enabled() {
            match &result {
                Err(e) => makepad_web_net::diag::resource_failure("fetch", &pending.url, e),
                Ok(DecodedPayload::Bytes { status, .. }) if *status >= 400 =>
                    makepad_web_net::diag::resource_failure("fetch", &pending.url, &status.to_string()),
                _ => {}
            }
        }
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            pending.capability.root(cx);
            let value = with_host(cx, |vm, h| match result {
                Ok(DecodedPayload::Bytes { bytes, headers, final_url, status, redirected, manual_redirect, same_origin_chain, .. }) => {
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
                    Ok(response_obj(
                        vm,
                        h,
                        ResponseData {
                            kind:if cross {"cors"} else {"basic"},
                            body: Some(bytes),
                            stream: None,
                            has_body: !matches!(status, 204 | 205 | 304),
                            status,
                            url: final_url.to_string(),
                            redirected,
                            status_text: if final_url.scheme() == "data" { "OK".into() } else { String::new() },
                            realm_doc: None,
                        },
                        headers, HeaderGuard::Immutable,
                    ))
                }
                Ok(_) => Err(vm.type_error("Unexpected fetch payload")),
                Err(e) => Err(vm.type_error(&e)),
            });
            let settled = pending.capability.settle(cx, value);
            cx.root_reset(mark);
            settled
        });
        self.record_ops();
        if let Err(e) = result {
            self.report_error(e);
        }
        self.microtasks(events);
        self.after_turn(events);
    }
}
