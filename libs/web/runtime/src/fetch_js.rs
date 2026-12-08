//! Promise capabilities stay in their originating realm. Workers receive only Rust data.
use crate::blob_js::{alloc_blob, body_from_js, BlobData};
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, ResourceKind};
use crate::js_host::{accessor, arg, internal, method, own, prop, report_throw, with_host, HostAction, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};
use makepad_web_net::{CredentialsMode, RequestMode, Url};

type HeaderList = Vec<(String, String)>;

#[derive(Clone, Copy, PartialEq)]
enum HeaderGuard { None, Request, RequestNoCors, Response, Immutable }

fn no_cors_name(key:&str)->bool {matches!(key,"accept"|"accept-language"|"content-language"|"content-type")}
fn no_cors_value(key:&str,value:&str)->bool {
    if !no_cors_name(key) || value.chars().count()>128 {return false;}
    if matches!(key,"accept-language"|"content-language"){
        return value.bytes().all(|b|b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b));
    }
    if value.bytes().any(|b|b<32 && b!=9 || b==127 || b"\"():<>?@[\\]`{}".contains(&b)){return false;}
    key=="accept" || matches!(value.split(';').next().unwrap_or("").trim_matches([' ','\t']).to_ascii_lowercase().as_str(),
        "application/x-www-form-urlencoded"|"multipart/form-data"|"text/plain")
}
fn allowed_no_cors_append(list:&HeaderList,key:&str,value:&str)->bool {
    let mut existing=list.iter().filter(|(k,_)|k==key).map(|(_,v)|v.as_str()).peekable();
    if existing.peek().is_none(){return no_cors_value(key,value);}
    no_cors_value(key,&existing.chain(std::iter::once(value)).collect::<Vec<_>>().join(", "))
}
impl HeaderGuard {
    fn allows(self, key: &str, value: &str) -> bool {
        match self {
            Self::Request => !forbidden_request_header(key,value),
            Self::RequestNoCors => no_cors_value(key,value),
            Self::Response => !matches!(key,"set-cookie" | "set-cookie2"),
            _ => true,
        }
    }
}

pub(crate) struct HeaderData {
    pub list: HeaderList,
    guard: HeaderGuard,
}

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
    capability: Capability,
    signal: JsValue,
    worker_id: Option<FetchId>,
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
}
pub(crate) struct RequestData {
    pub url: String,
    pub method: String,
    pub headers_obj: ObjId,
    pub credentials: CredentialsMode,
    mode: RequestMode,
    pub signal: JsValue,
    pub body: Option<Vec<u8>>,
    pub has_body: bool,
}
impl RequestData {
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        tr.mark_obj(self.headers_obj);
        tr.mark_value(self.signal);
    }
}
pub(crate) struct AbortTimeout {
    pub due_ms: f64,
    pub signal_id: u64,
    pub signal_obj: ObjId,
}
pub(crate) enum AbortHook {
    RemoveDomListener(makepad_web_dom::ListenerId),
    RemoveTargetListener { target_id: u64, listener_id: u64 },
    RemoveFontListener(u64),
    RemoveWsListener { ws_id: u64, listener_id: u64 },
    RemoveReaderListener { reader_id: u64, listener_id: u64 },
    DependentSignal { signal_id: u64, signal_obj: ObjId },
}
#[derive(Clone)]
pub(crate) struct ResponseData {
    kind: &'static str,
    body: Option<Vec<u8>>,
    has_body: bool,
    status: u16,
    url: String,
    redirected: bool,
    status_text: String,
}
#[derive(Default)]
pub(crate) struct AbortState {
    aborted: bool,
    hooks: Vec<AbortHook>,
    // Weak source ids let the first abort release this dependent from its other sources.
    sources: Vec<u64>,
    reason: Option<JsValue>,
    listeners: Vec<(ObjId, bool, bool)>,
    onabort: Option<ObjId>,
}
impl AbortState {
    pub fn trace(&self, tr: &mut GcTracer) {
        for hook in &self.hooks {
            if let AbortHook::DependentSignal {signal_obj,..} = hook { tr.mark_obj(*signal_obj); }
        }
        if let Some(v) = self.reason {
            tr.mark_value(v);
        }
        for &(cb, _, _) in &self.listeners {
            tr.mark_obj(cb);
        }
        if let Some(cb) = self.onabort {
            tr.mark_obj(cb);
        }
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
        "AbortController" => |cx, _, _| {
            with_host(cx, |vm, h| {
                let id = h.fresh_id();
                h.host_aborts.insert(id, AbortState::default());
                let s = h.alloc(vm, HostClass::AbortSignal, id, vec![]);
                Ok(h.alloc(vm, HostClass::AbortController, id, vec![s]))
            })
        },
        _ => return None,
    })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    method(vm, vm.global, "fetch", 1, fetch);
    let p = h.protos["Headers"];
    macro_rules! headers { ($($k:literal => $n:literal),*) => { $(method(vm,p,$k,$n,|cx,t,a|header_op(cx,t,a,$k));)* }; }
    headers!("append"=>2,"set"=>2,"get"=>1,"has"=>1,"delete"=>1);
    method(vm,p,"getSetCookie",0,|cx,t,_| with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::Headers)?;
        let values = h.host_headers[&id].list.iter().filter(|(k,_)| k == "set-cookie")
            .map(|(_,v)| vm.new_string(v)).collect();
        Ok(JsValue::from_obj(vm.new_array(values)))
    }));
    let p = h.protos["Response"];
    macro_rules! props { ($($k:literal),*) => { $(accessor(vm,p,$k,Some(|cx,t,_|response_get(cx,t,$k)),None);)* }; }
    props!("type", "status", "ok", "headers", "url", "redirected", "bodyUsed", "statusText");
    macro_rules! body { ($($k:literal),*) => { $(method(vm,p,$k,0,|cx,t,_|consume_body(cx,t,$k,false));)* }; }
    body!("text", "json", "arrayBuffer", "bytes", "blob", "formData");
    method(vm,p,"clone",0,clone_response);
    let response = own(vm,vm.global,"Response").as_obj().unwrap();
    method(vm,response,"json",1,response_json);
    method(vm,response,"redirect",1,response_redirect);
    method(vm,response,"error",0,|cx,_,_| with_host(cx,|vm,h| Ok(empty_response(vm,h,0,vec![]))));
    let p = h.protos["Request"];
    macro_rules! req_props { ($($k:literal),*) => { $(accessor(vm,p,$k,Some(|cx,t,_|request_get(cx,t,$k)),None);)* }; }
    req_props!("url","mode","method","headers","credentials","signal","bodyUsed");
    macro_rules! req_body { ($($k:literal),*) => { $(method(vm,p,$k,0,|cx,t,_|consume_body(cx,t,$k,true));)* }; }
    req_body!("text","json","arrayBuffer","bytes","blob","formData");
    method(vm,p,"clone",0,|cx,t,_| {
        with_host(cx,|vm,h| h.receiver_id(vm,t,HostClass::Request))?;
        let parts = request_parts(cx,t,JsValue::UNDEFINED,true)?;
        with_host(cx,|vm,h| Ok(request_obj(vm,h,parts,h.protos["Request"])))
    });
    let signal_ctor = own(vm,vm.global,"AbortSignal").as_obj().unwrap();
    method(vm,signal_ctor,"abort",0,static_abort);
    method(vm,signal_ctor,"timeout",1,static_timeout);
    method(vm,signal_ctor,"any",1,static_any);
    let p = h.protos["AbortController"];
    accessor(
        vm,
        p,
        "signal",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                h.receiver_id(vm, t, HostClass::AbortController)?;
                Ok(internal(vm, t, 0))
            })
        }),
        None,
    );
    method(vm, p, "abort", 0, abort);
    let p = h.protos["AbortSignal"];
    accessor(vm, p, "aborted", Some(|cx, t, _| signal_prop(cx, t, "aborted")), None);
    accessor(vm, p, "reason", Some(|cx, t, _| signal_prop(cx, t, "reason")), None);
    accessor(
        vm,
        p,
        "onabort",
        Some(|cx, t, _| signal_prop(cx, t, "onabort")),
        Some(|cx, t, a| {
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
                let v = arg(a, 0);
                h.host_aborts.get_mut(&id).unwrap().onabort = v.as_obj().filter(|_| vm.is_callable(v));
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    method(vm, p, "addEventListener", 2, |cx, t, a| signal_listener(cx, t, a, true));
    method(vm, p, "removeEventListener", 2, |cx, t, a| signal_listener(cx, t, a, false));
    method(vm, p, "throwIfAborted", 0, |cx, t, _| {
        let reason = signal_prop(cx, t, "reason")?;
        if reason.is_undefined() {
            Ok(reason)
        } else {
            Err(JsException::Thrown(reason))
        }
    });
}

pub(crate) fn token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}
pub(crate) fn forbidden_request_header(name: &str, value: &str) -> bool {
    name.starts_with("sec-")
        || name.starts_with("proxy-")
        || matches!(
            name,
            "accept-charset"
                | "accept-encoding"
                | "access-control-request-headers"
                | "access-control-request-method"
                | "connection"
                | "content-length"
                | "cookie"
                | "cookie2"
                | "date"
                | "dnt"
                | "expect"
                | "host"
                | "keep-alive"
                | "origin"
                | "permissions-policy"
                | "referer"
                | "set-cookie"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "via"
        )
        || (matches!(name, "x-http-method" | "x-http-method-override" | "x-method-override")
            && value
                .split(',')
                .any(|s| matches!(s.trim().to_ascii_uppercase().as_str(), "CONNECT" | "TRACE" | "TRACK")))
}

fn normalized(vm: &mut Vm, name: &str, value: &str) -> JsResult<(String, String)> {
    let v = value.trim_matches([' ', '\t', '\r', '\n']);
    if !token(name) || v.contains(['\r', '\n', '\0']) || v.chars().any(|c| c as u32 > 255) {
        return Err(vm.type_error("Invalid HTTP header"));
    }
    Ok((name.to_ascii_lowercase(), v.into()))
}
fn header_init(cx: &mut JsContext, v: JsValue) -> JsResult<HeaderList> {
    if v.is_undefined() {
        return Ok(vec![]);
    }
    if let Some(list) = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Headers).map(|id| h.host_headers[&id].list.clone())))? {
        return Ok(list);
    }
    crate::web_apis::init_pairs(cx, v)?.into_iter().map(|(k, v)| normalized(cx.vm, &k, &v)).collect()
}
fn headers_obj(vm: &mut Vm, h: &mut WebHost, list: HeaderList, guard: HeaderGuard) -> JsValue {
    let id = h.fresh_id();
    let list = list.into_iter().map(|(k,v)| (k.to_ascii_lowercase(),v)).filter(|(k,v)| guard.allows(k,v)).collect();
    h.host_headers.insert(id,HeaderData { list, guard });
    h.alloc(vm, HostClass::Headers, id, vec![])
}
fn header_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let write = matches!(op, "append" | "set");
    if a.len() < if write { 2 } else { 1 } { return Err(cx.vm.type_error("Missing header argument")); }
    let key = cx.to_string(a[0])?;
    let value = if write { cx.to_string(arg(a, 1))? } else { "".into() };
    let (key, value) = normalized(cx.vm, &key, &value)?;
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Headers)?;
        let data = h.host_headers.get_mut(&id).unwrap();
        if write || op == "delete" {
            if data.guard == HeaderGuard::Immutable { return Err(vm.type_error("Headers are immutable")); }
            let allowed = match (data.guard,op) {
                (HeaderGuard::RequestNoCors,"delete")=>no_cors_name(&key) || key=="range",
                (HeaderGuard::RequestNoCors,"append")=>allowed_no_cors_append(&data.list,&key,&value),
                _=>data.guard.allows(&key,&value),
            };
            if !allowed { return Ok(JsValue::UNDEFINED); }
        }
        let list = &mut data.list;
        match op {
            "has" => return Ok(JsValue::from_bool(list.iter().any(|(k, _)| k == &key))),
            "get" => {
                let vals: Vec<_> = list.iter().filter(|(k, _)| k == &key).map(|(_, v)| v.as_str()).collect();
                return Ok(if vals.is_empty() { JsValue::NULL } else { vm.new_string(&vals.join(", ")) });
            }
            "delete" => list.retain(|(k, _)| k != &key),
            "set" => {
                list.retain(|(k, _)| k != &key);
                list.push((key, value));
            }
            _ => list.push((key, value)),
        }
        Ok(JsValue::UNDEFINED)
    })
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
    let raw_headers = option(cx, init, "headers")?;
    let mut headers = header_init(cx, raw_headers)?;
    if !v.is_nullish() && matches!(status, 204 | 205 | 304) {
        return Err(cx.vm.type_error("Body disallowed for this status"));
    }
    if let Some(mime) = default_mime {
        if !headers.iter().any(|(k,_)| k == "content-type") { headers.push(("content-type".into(),mime.into())); }
    }
    let (body,has_body) = body_from_js(cx,v,&mut headers)?;
    with_host(cx, |vm, h| {
        Ok(response_obj(
            vm,
            h,
            ResponseData {
                kind:"default",
                body: Some(body),
                has_body,
                status,
                url: String::new(),
                redirected: false,
                status_text,
            },
            headers,
            HeaderGuard::Response,
        ))
    })
}
fn response_get(cx: &mut JsContext, t: JsValue, k: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Response)?;
        let d = &h.host_responses[&id];
        Ok(match k {
            "headers" => internal(vm, t, 0),
            "type" => vm.new_string(d.kind),
            "url" => vm.new_string(&d.url),
            "redirected" => JsValue::from_bool(d.redirected),
            "status" => JsValue::number(f64::from(d.status)),
            "statusText" => vm.new_string(&d.status_text),
            "ok" => JsValue::from_bool((200..300).contains(&d.status)),
            _ => JsValue::from_bool(d.has_body && d.body.is_none()),
        })
    })
}
fn clone_response(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::Response)?;
        let d = &h.host_responses[&id];
        if d.has_body && d.body.is_none() { return Err(vm.type_error("Body already consumed")); }
        if let Some(bytes) = &d.body { vm.check_alloc(bytes.len())?; }
        let d = d.clone();
        let obj = internal(vm,t,0);
        let id = h.receiver_id(vm,obj,HostClass::Headers)?;
        Ok(response_obj(vm,h,d,h.host_headers[&id].list.clone(),h.host_headers[&id].guard))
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
    response_obj(vm,h,ResponseData { kind:if status==0 {"error"}else{"default"},body:None,has_body:false,status,url:String::new(),redirected:false,status_text:String::new() },headers,HeaderGuard::Immutable)
}
fn response_redirect(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let raw = cx.to_string(arg(a,0))?;
    let status = if arg(a,1).is_undefined() { 302 } else { cx.to_integer(a[1])? as u16 };
    if !matches!(status,301|302|303|307|308) { return Err(cx.vm.range_error("Invalid redirect status")); }
    with_host(cx,|vm,h| {
        let url = Url::parse_with_base(&raw,&h.page.base).map_err(|_| vm.type_error("Invalid redirect URL"))?;
        Ok(empty_response(vm,h,status,vec![("location".into(),url.to_string())]))
    })
}
fn consume_body(cx: &mut JsContext, t: JsValue, k: &str, request: bool) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = (|| {
        let (bytes,mime) = with_host(cx, |vm, h| {
            let (body,has_body,headers) = if request {
                let id = h.receiver_id(vm,t,HostClass::Request)?;
                let d = h.host_requests.get_mut(&id).unwrap();
                (&mut d.body,d.has_body,JsValue::from_obj(d.headers_obj))
            } else {
                let id = h.receiver_id(vm,t,HostClass::Response)?;
                let d = h.host_responses.get_mut(&id).unwrap();
                (&mut d.body,d.has_body,internal(vm,t,0))
            };
            let bytes = if has_body { body.take().ok_or_else(|| vm.type_error("Body already consumed"))? } else { Vec::new() };
            let hid = h.receiver_id(vm,headers,HostClass::Headers)?;
            let mime = if matches!(k,"blob"|"formData") { h.host_headers[&hid].list.iter().find(|(k,_)| k == "content-type").map(|(_,v)|v.clone()).unwrap_or_default() }
                else { String::new() };
            Ok((bytes,mime))
        })?;
        if k == "formData" { return with_host(cx,|vm,h|crate::form_data::decode(vm,h,&mime,&bytes)); }
        if k == "blob" { return with_host(cx,|vm,h| Ok(alloc_blob(vm,h,BlobData::new(bytes,&mime)))); }
        if k == "arrayBuffer" || k == "bytes" {
            cx.vm.check_alloc(bytes.len())?;
            return Ok(JsValue::from_obj(if k == "bytes" { cx.vm.new_uint8_array(bytes) } else { cx.vm.new_array_buffer(bytes) }));
        }
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        cx.vm.check_string_len(crate::web_apis::utf8_lossy_len(bytes))?;
        let text = cx.vm.new_string(&String::from_utf8_lossy(bytes));
        if k == "text" {
            return Ok(text);
        }
        let parse = with_host(cx, |_, h| Ok(h.intrinsics.unwrap().json_parse))?;
        cx.call(JsValue::from_obj(parse), JsValue::UNDEFINED, &[text])
    })();
    cap.settle(cx, result)
}

struct RequestParts {
    url: Url,
    method: String,
    headers: HeaderList,
    credentials: CredentialsMode,
    mode:RequestMode,
    signal: JsValue,
    body: Vec<u8>,
    has_body: bool,
}
fn request_parts(cx: &mut JsContext, input: JsValue, init: JsValue, clone_body: bool) -> JsResult<RequestParts> {
    let source = with_host(cx,|vm,h| Ok(h.try_id(vm,input,HostClass::Request)))?;
    let (url,mut method,mut headers,mut credentials,mut mode,mut signal) = if let Some(id) = source {
        with_host(cx,|vm,h| {
            let r = &h.host_requests[&id];
            if r.has_body && r.body.is_none() { return Err(vm.type_error("Request body already consumed")); }
            let hid = h.receiver_id(vm,JsValue::from_obj(r.headers_obj),HostClass::Headers)?;
            Ok((Url::parse(&r.url).map_err(|_| vm.type_error("Invalid request URL"))?,r.method.clone(),
                h.host_headers[&hid].list.clone(),r.credentials,r.mode,r.signal))
        })?
    } else {
        let raw = cx.to_string(input)?;
        let url = with_host(cx,|vm,h| {
            let url = Url::parse_with_base(&raw,&h.page.base).map_err(|_| vm.type_error("Invalid request URL"))?;
            if !url.username().is_empty() || !url.password().is_empty() ||
                (url.scheme()=="file" && !(h.config.allow_file_urls && h.page.is_file)) {
                return Err(vm.type_error("URL unavailable to this document"));
            }
            Ok(url)
        })?;
        (url,"GET".into(),Vec::new(),CredentialsMode::SameOrigin,RequestMode::Cors,JsValue::NULL)
    };
    let m = option(cx,init,"method")?;
    if !m.is_undefined() {
        method = cx.to_string(m)?.to_string();
        if !token(&method) { return Err(cx.vm.type_error("Invalid request method")); }
        let upper = method.to_ascii_uppercase();
        match upper.as_str() {
            "CONNECT"|"TRACE"|"TRACK" => return Err(cx.vm.type_error("Forbidden request method")),
            "DELETE"|"GET"|"HEAD"|"OPTIONS"|"POST"|"PUT" => method = upper,
            _ => {}
        }
    }
    let raw_mode=option(cx,init,"mode")?;
    if !raw_mode.is_undefined(){
        mode=match &*cx.to_string(raw_mode)?{
            "cors"=>RequestMode::Cors,"no-cors"=>RequestMode::NoCors,"same-origin"=>RequestMode::SameOrigin,
            _=>return Err(cx.vm.type_error("Invalid request mode")),
        };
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
    let (body,has_body) = if raw.is_nullish() {
        if let Some(id) = source {
            with_host(cx,|vm,h| {
                let r = h.host_requests.get_mut(&id).unwrap();
                if !r.has_body { return Ok((Vec::new(),false)); }
                if forbidden { return Err(vm.type_error("GET and HEAD requests cannot have a body")); }
                let body = if clone_body {
                    let bytes = r.body.as_ref().ok_or_else(|| vm.type_error("Request body already consumed"))?;
                    vm.check_alloc(bytes.len())?;
                    bytes.clone()
                } else { r.body.take().ok_or_else(|| vm.type_error("Request body already consumed"))? };
                Ok((body,true))
            })?
        } else { (Vec::new(),false) }
    } else {
        if forbidden { return Err(cx.vm.type_error("GET and HEAD requests cannot have a body")); }
        body_from_js(cx,raw,&mut headers)?
    };
    if mode==RequestMode::NoCors {headers.retain(|(k,v)|no_cors_value(k,v));}
    Ok(RequestParts {url,method,headers,credentials,mode,signal,body,has_body})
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
        signal,body:Some(parts.body),has_body:parts.has_body,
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
        let d = &h.host_requests[&id];
        Ok(match k {
            "headers"=>JsValue::from_obj(d.headers_obj), "method"=>vm.new_string(&d.method), "url"=>vm.new_string(&d.url),
            "mode"=>vm.new_string(match d.mode {RequestMode::NoCors=>"no-cors",RequestMode::SameOrigin=>"same-origin",RequestMode::Cors=>"cors",RequestMode::Navigate=>"navigate"}),
            "credentials"=>vm.new_string(match d.credentials { CredentialsMode::Omit=>"omit",CredentialsMode::Include=>"include",CredentialsMode::SameOrigin=>"same-origin" }),
            "signal"=>d.signal,_=>JsValue::from_bool(d.has_body && d.body.is_none()),
        })
    })
}
fn fetch(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = (|| {
        if a.is_empty() { return Err(cx.vm.type_error("fetch requires an input")); }
        let RequestParts { url,method,headers,credentials,mode,signal,body,.. } = request_parts(cx,a[0],arg(a,1),false)?;
        with_host(cx,|vm,h| {
            if let Some(s) = h.try_id(vm,signal,HostClass::AbortSignal) {
                if let Some(reason) = h.host_aborts[&s].reason { return Err(JsException::Thrown(reason)); }
            }
            if h.pending_fetches.len() >= h.config.max_inflight_fetches { return Err(vm.type_error("Too many pending requests")); }
            let id = FetchId(h.fresh_id());
            h.pending_fetches.insert(id,PendingJsFetch { capability:cap,signal,mode,worker_id:None });
            h.actions.push(HostAction::JsFetch(PendingFetchJob { id,url,method,headers,body,credentials,mode }));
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
            self.worker.submit(FetchJob {
                fetch_id: worker_id,
                nav_id: self.nav_id,
                kind: ResourceKind::JsFetch { fetch_id: job.id },
                url: job.url,
                origin: Some(self.host.page.origin.clone()),
                allow_file: self.host.page.is_file,
                method: job.method,
                headers: job.headers,
                body: job.body,
                mode: job.mode,
                credentials: job.credentials,
            })
        };
        if let Err(e) = result {
            self.js_fetch_arrived(job.id, Err(e), events);
        }
    }
    pub(crate) fn js_fetch_arrived(&mut self, id: FetchId, result: Result<DecodedPayload, String>, events: &mut Events) {
        let Some(pending) = self.host.pending_fetches.remove(&id) else { return };
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            pending.capability.root(cx);
            let value = with_host(cx, |vm, h| match result {
                Ok(DecodedPayload::Bytes { bytes, headers, final_url, status, redirected, .. }) => {
                    let cross=matches!(final_url.scheme(),"https"|"http") && !h.page.origin.same_origin(&final_url.origin());
                    // The transport exposes only the final URL. Until it also exposes
                    // redirect-chain taint, treat redirected no-cors results as opaque.
                    if pending.mode==RequestMode::NoCors && (cross || redirected){
                        return Ok(response_obj(vm,h,ResponseData{kind:"opaque",body:None,has_body:false,status:0,url:String::new(),
                            redirected:false,status_text:String::new()},vec![],HeaderGuard::Immutable));
                    }
                    vm.check_alloc(bytes.len())?;
                    Ok(response_obj(
                        vm,
                        h,
                        ResponseData {
                            kind:if cross {"cors"} else {"basic"},
                            body: Some(bytes),
                            has_body: !matches!(status, 204 | 205 | 304),
                            status,
                            url: final_url.to_string(),
                            redirected,
                            status_text: String::new(),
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
fn signal_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
        let s = &h.host_aborts[&id];
        Ok(match key {
            "aborted" => JsValue::from_bool(s.aborted),
            "onabort" => s.onabort.map_or(JsValue::NULL, JsValue::from_obj),
            _ => s.reason.unwrap_or(JsValue::UNDEFINED),
        })
    })
}
fn signal_listener(cx: &mut JsContext, t: JsValue, a: &[JsValue], add: bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?;
    let cb = arg(a, 1);
    let opt = arg(a, 2);
    let capture = if opt.is_object() {
        let v = prop(cx, opt, "capture")?;
        cx.vm.truthy(v)
    } else {
        cx.vm.truthy(opt)
    };
    let once = if opt.is_object() && add {
        let v = prop(cx, opt, "once")?;
        cx.vm.truthy(v)
    } else {
        false
    };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::AbortSignal)?;
        if &*kind == "abort" && vm.is_callable(cb) {
            let cb = cb.as_obj().unwrap();
            let list = &mut h.host_aborts.get_mut(&id).unwrap().listeners;
            if let Some(i) = list.iter().position(|&(f, c, _)| f == cb && c == capture) {
                if !add {
                    list.remove(i);
                }
            } else if add {
                list.push((cb, capture, once));
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
pub(crate) fn parse_signal_opt(cx: &mut JsContext, opt: JsValue) -> JsResult<Option<u64>> {
    if !opt.is_object() { return Ok(None); }
    let sig = option(cx,opt,"signal")?;
    if sig.is_undefined() { Ok(None) } else { with_host(cx,|vm,h| h.receiver_id(vm,sig,HostClass::AbortSignal).map(Some)) }
}
pub(crate) fn attach_abort_hook(h: &mut WebHost, sig_id: u64, hook: AbortHook) -> bool {
    let Some(s) = h.host_aborts.get_mut(&sig_id) else { return false; };
    if s.aborted { return false; }
    let dependent = match &hook {
        AbortHook::DependentSignal {signal_id,..} => Some(*signal_id), _ => None,
    };
    s.hooks.push(hook);
    if let Some(id) = dependent { h.host_aborts.get_mut(&id).unwrap().sources.push(sig_id); }
    true
}
fn new_signal(vm: &mut Vm, h: &mut WebHost) -> (u64,JsValue) {
    let id = h.fresh_id();
    h.host_aborts.insert(id,AbortState::default());
    (id,h.alloc(vm,HostClass::AbortSignal,id,vec![]))
}
fn dependent_signal(vm: &mut Vm, h: &mut WebHost, source: JsValue) -> JsValue {
    let (id,signal) = new_signal(vm,h);
    if let Some(parent) = h.try_id(vm,source,HostClass::AbortSignal) {
        if let Some(reason) = h.host_aborts[&parent].reason {
            let state = h.host_aborts.get_mut(&id).unwrap();
            state.reason = Some(reason);
            state.aborted = true;
        } else {
            attach_abort_hook(h,parent,AbortHook::DependentSignal {signal_id:id,signal_obj:signal.as_obj().unwrap()});
        }
    }
    signal
}
fn exception_reason(vm: &mut Vm, h: &WebHost, name: &str, msg: &str) -> JsValue {
    let JsException::Thrown(e) = h.dom_exception(vm,name,msg) else { unreachable!() };
    e
}
fn abort_reason(vm: &mut Vm,h:&WebHost, reason:JsValue) -> JsValue {
    if reason.is_undefined() { exception_reason(vm,h,"AbortError","The operation was aborted") } else { reason }
}
fn static_abort(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let (id,sig) = new_signal(vm,h);
        let reason = abort_reason(vm,h,arg(a,0));
        let state = h.host_aborts.get_mut(&id).unwrap();
        state.aborted = true;
        state.reason = Some(reason);
        Ok(sig)
    })
}
fn static_timeout(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ms = cx.to_number(arg(a,0))?.trunc();
    if !ms.is_finite() || !(0.0..18_446_744_073_709_551_616.0).contains(&ms) {
        return Err(cx.vm.type_error("Timeout outside unsigned long long range"));
    }
    with_host(cx,|vm,h| {
        if h.abort_timeouts.len() >= h.config.max_timers { return Err(vm.range_error("Timer limit exceeded")); }
        let (id,sig) = new_signal(vm,h);
        h.abort_timeouts.push(AbortTimeout { due_ms:h.clock.now()+ms,signal_id:id,signal_obj:sig.as_obj().unwrap() });
        if let Some(wake) = &h.config.wake { wake(); }
        Ok(sig)
    })
}
fn static_any(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let roots = cx.vm.new_object();
    cx.root(JsValue::from_obj(roots));
    let mut inputs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    crate::web_apis::for_each_iterable(cx,arg(a,0),|cx,v| {
        let id = with_host(cx,|vm,h| h.receiver_id(vm,v,HostClass::AbortSignal))?;
        if seen.insert(id) {
            let index = u32::try_from(inputs.len()).ok().and_then(makepad_js::Atom::from_index)
                .ok_or_else(|| cx.vm.range_error("Too many signals"))?;
            cx.vm.define_value(roots,index,v,makepad_js::PropFlags::DEFAULT);
            inputs.push(id);
        }
        Ok(())
    })?;
    with_host(cx,|vm,h| {
        let (id,sig) = new_signal(vm,h);
        if let Some(reason) = inputs.iter().find_map(|i| h.host_aborts[i].reason) {
            let state = h.host_aborts.get_mut(&id).unwrap();
            state.aborted = true;
            state.reason = Some(reason);
        } else {
            for source in inputs { attach_abort_hook(h,source,AbortHook::DependentSignal {signal_id:id,signal_obj:sig.as_obj().unwrap()}); }
        }
        Ok(sig)
    })
}
fn abort(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (id,signal,reason) = with_host(cx,|vm,h| {
        let id = h.receiver_id(vm,t,HostClass::AbortController)?;
        Ok((id,internal(vm,t,0),abort_reason(vm,h,arg(a,0))))
    })?;
    trigger_abort(cx,id,signal,reason)?;
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn trigger_abort(cx: &mut JsContext, sig_id: u64, signal: JsValue, reason: JsValue) -> JsResult<()> {
    // All dependent signals must observe the same reason before any abort listener runs.
    let mark = cx.root_mark();
    cx.root(reason);
    let result = (|| {
        let signals = with_host(cx,|vm,h| {
            let mut queue = std::collections::VecDeque::from([(sig_id,signal)]);
            let mut work = Vec::new();
            let mut sources = std::collections::HashSet::new();
            while let Some((id,sig)) = queue.pop_front() {
                let Some(state) = h.host_aborts.get_mut(&id) else { continue; };
                if state.aborted { continue; }
                state.aborted = true;
                state.reason = Some(reason);
                vm.temp_roots.push(sig);
                let hooks = std::mem::take(&mut state.hooks);
                sources.extend(std::mem::take(&mut state.sources));
                for hook in hooks {
                    match hook {
                        AbortHook::DependentSignal {signal_id,signal_obj} => queue.push_back((signal_id,JsValue::from_obj(signal_obj))),
                        AbortHook::RemoveDomListener(listener) => h.events.remove(&mut h.page.dom,listener),
                        AbortHook::RemoveTargetListener {target_id,listener_id} => crate::events_js::remove_target_listener(h,target_id,listener_id),
                        AbortHook::RemoveReaderListener {reader_id,listener_id} => crate::events_js::remove_target_listener(h,reader_id,listener_id),
                        AbortHook::RemoveFontListener(id) => crate::fonts_js::remove_listener(h,id),
                        AbortHook::RemoveWsListener {ws_id,listener_id} => crate::ws_js::remove_ws_listener(h,ws_id,listener_id),
                    }
                }
                work.push((id,sig));
            }
            if !sources.is_empty() {
                let aborted: std::collections::HashSet<_> = work.iter().map(|(id,_)| *id).collect();
                for source in sources {
                    if let Some(s) = h.host_aborts.get_mut(&source) {
                        s.hooks.retain(|hook| !matches!(hook,AbortHook::DependentSignal { signal_id,.. } if aborted.contains(signal_id)));
                    }
                }
            }
            Ok(work)
        })?;
        for (id,sig) in signals {
            let (caps,callbacks,eid,event) = with_host(cx,|vm,h| {
                let ids:Vec<_> = h.pending_fetches.iter().filter(|(_,p)| p.signal==sig).map(|(&id,_)| id).collect();
                let mut caps = Vec::new();
                for id in ids {
                    let p = h.pending_fetches.remove(&id).unwrap();
                    if let Some(worker) = p.worker_id { h.worker.cancel_fetch(worker); }
                    caps.push(p.capability);
                }
                let mut event = crate::events_js::LiveEvent::new("abort",false,false,JsValue::NULL);
                event.target = sig;
                event.current = sig;
                event.event.phase = makepad_web_dom::EventPhase::AtTarget;
                event.dispatching = true;
                let (eid,ev) = h.new_event(vm,"Event",event);
                h.event_dispatch_depth += 1;
                Ok((caps,h.host_aborts[&id].listeners.clone(),eid,ev))
            })?;
            let evt_mark = cx.root_mark();
            cx.root(event);
            for cap in &caps { cap.root(cx); }
            let fired = (|| {
                for cap in caps { cap.settle(cx,Err(JsException::Thrown(reason)))?; }
                for (f,capture,once) in callbacks {
                    let live = with_host(cx,|_,h| {
                        if h.live_events[&eid].stop_immediate { return Ok(false); }
                        let s = h.host_aborts.get_mut(&id).unwrap();
                        let Some(i) = s.listeners.iter().position(|&(cb,c,_)| cb==f && c==capture) else { return Ok(false); };
                        if once { s.listeners.remove(i); }
                        Ok(true)
                    })?;
                    if live { invoke_abort(cx,f,sig,event)?; }
                }
                if let Some(f) = with_host(cx,|_,h| Ok(h.host_aborts[&id].onabort.filter(|_| !h.live_events[&eid].stop_immediate)))? {
                    invoke_abort(cx,f,sig,event)?;
                }
                Ok(())
            })();
            with_host(cx,|_,h| {
                h.event_dispatch_depth -= 1;
                h.live_events.get_mut(&eid).unwrap().finish_dispatch();
                Ok(())
            })?;
            cx.root_reset(evt_mark);
            fired?;
        }
        Ok(())
    })();
    cx.root_reset(mark);
    result
}
pub(crate) fn abort_due(due_ms: f64, now_ms: f64) -> bool {
    ((due_ms - now_ms) * 1_000_000.0).round() <= 0.0
}
impl PageSession {
    pub(crate) fn step_abort_timeouts(&mut self, events: &mut Events) {
        let now = self.host.clock.now();
        let mut due = Vec::new();
        self.host.abort_timeouts.retain(|t| {
            if !abort_due(t.due_ms, now) { return true; }
            due.push((t.due_ms, t.signal_id, t.signal_obj));
            false
        });
        if due.is_empty() { return; }
        self.host.firing_aborts.extend(due.iter().map(|t| t.2));
        due.sort_by(|a,b| a.0.total_cmp(&b.0));
        let doc = self.document;
        for (_,id,obj) in due {
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { break; };
            let fired = js.with_context(Some(&mut self.host),|cx| {
                let reason = with_host(cx,|vm,h| Ok(exception_reason(vm,h,"TimeoutError","The operation timed out")))?;
                trigger_abort(cx,id,JsValue::from_obj(obj),reason)
            });
            self.record_ops();
            if let Err(e) = fired { self.report_error(e); }
            self.microtasks(events);
            self.after_turn(events);
            if self.document != doc { return; }
        }
        self.host.firing_aborts.clear();
        self.host.abort_timeouts.retain(|t| self.host.host_aborts.get(&t.signal_id).is_some_and(|s| !s.aborted));
    }
}
fn invoke_abort(cx: &mut JsContext, f: ObjId, signal: JsValue, event: JsValue) -> JsResult<()> {
    match cx.call(JsValue::from_obj(f), signal, &[event]) {
        Err(JsException::Thrown(e)) => {
            cx.root(e);
            report_throw(cx, e)
        }
        other => other.map(|_| ()),
    }
}
