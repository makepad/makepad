//! `CacheStorage` (`caches`) and `Cache` (Service Workers §5.4-5.5) over the profile's
//! `CacheStorageHub`, in every secure realm with a tuple origin: windows, dedicated workers
//! (their realms install the platform subsystems too) and service workers.
//!
//! Each method validates its arguments here, queues one operation on the hub's thread and
//! returns a promise; the answer comes back through this realm's channel, and
//! `PageSession::step_sw_cache` settles the promises once per turn. `add`/`addAll` fetch through
//! the realm's own `fetch` (a small script) and store every response in one batch.
use crate::cache_storage::{vary_fields, CacheError, CacheOp, CacheQueryOptions, CacheReply, CacheRequest, CacheResponse};
use crate::fetch_js::{option, request_parts, Capability};
use crate::js_host::{arg, method, own, prop, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, dyn_id, illegal};
use crate::session::{Events, PageSession};
use makepad_js::error::{ErrorKind, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_net::{CredentialsMode, Origin, RequestMode, Url};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

type Answer = (u64, Result<CacheReply, CacheError>);

/// What a settled operation resolves with.
#[derive(Clone)]
enum Want { Cache(String), Value, First, All, Requests }

/// `cache.addAll`: fetch every request (GET, http(s)), require ok responses, store them together.
const ADD_ALL: &str = "(async function (cache, requests, putAll) {
    const list = Array.from(requests, r => r instanceof Request ? r : new Request(r));
    for (const r of list) {
        if (r.method !== 'GET' || !/^https?:$/.test(new URL(r.url).protocol)) throw new TypeError('addAll() takes GET http(s) requests');
    }
    const responses = await Promise.all(list.map(r => fetch(r)));
    for (const r of responses) if (!r.ok) throw new TypeError('addAll() got a response that was not ok: ' + r.status);
    return putAll.call(cache, list, responses);
})";

pub(crate) struct CacheJsState {
    classes: Option<(HostClassId, HostClassId)>,
    /// A `Cache` object's cache name.
    names: HashMap<u64, String>,
    pending: HashMap<u64, (Capability, Want)>,
    tx: Sender<Answer>,
    rx: Receiver<Answer>,
    ready: Arc<AtomicUsize>,
    /// The `addAll` script and the native it stores through, made on first use.
    add_all: Option<(ObjId, ObjId)>,
}

impl Default for CacheJsState {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self { classes: None, names: HashMap::new(), pending: HashMap::new(), tx, rx, ready: Arc::default(), add_all: None }
    }
}

impl CacheJsState {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool { self.classes.is_some_and(|(a, b)| class == a || class == b) }
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for (cap, _) in self.pending.values() { cap.trace(tr); }
        if let Some((a, b)) = self.add_all { tr.mark_obj(a); tr.mark_obj(b); }
    }
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        if self.classes.is_some_and(|(_, c)| c == class) { self.names.remove(&id); }
    }
    /// The answers still on their way are dropped with the realm.
    pub(crate) fn shutdown(&mut self) { self.pending.clear(); }
    pub(crate) fn has_pending_work(&self) -> bool { self.ready.load(Ordering::Acquire) > 0 }
}

fn state(h: &mut WebHost) -> &mut CacheJsState { &mut h.sub.sw_cache.cache }

/// Installs `caches` in a secure realm whose origin is a tuple.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let secure = own(vm, vm.global, "isSecureContext");
    if !vm.truthy(secure) || matches!(h.page.origin, Origin::Opaque(_)) || !matches!(h.page.url.scheme(), "http" | "https") {
        return;
    }
    let storage_class = WebHost::register_dynamic_class(vm, "CacheStorage");
    let cache_class = WebHost::register_dynamic_class(vm, "Cache");
    state(h).classes = Some((storage_class, cache_class));
    let storage = define_interface(vm, h, "CacheStorage", "", illegal);
    method(vm, storage, "open", 1, |cx, t, a| {
        storage_this(cx, t)?;
        let name = cx.to_string(arg(a, 0))?.to_string();
        submit(cx, CacheOp::Open(name.clone()), Want::Cache(name))
    });
    method(vm, storage, "has", 1, |cx, t, a| {
        storage_this(cx, t)?;
        let name = cx.to_string(arg(a, 0))?.to_string();
        submit(cx, CacheOp::Has(name), Want::Value)
    });
    method(vm, storage, "delete", 1, |cx, t, a| {
        storage_this(cx, t)?;
        let name = cx.to_string(arg(a, 0))?.to_string();
        submit(cx, CacheOp::DeleteCache(name), Want::Value)
    });
    method(vm, storage, "keys", 0, |cx, t, _| { storage_this(cx, t)?; submit(cx, CacheOp::Names, Want::Value) });
    method(vm, storage, "match", 1, |cx, t, a| {
        storage_this(cx, t)?;
        let req = cache_request(cx, arg(a, 0));
        let opts = query_options(cx, arg(a, 1));
        let (req, (opts, cache)) = match (req, opts) { (Ok(r), Ok(o)) => (r, o), (Err(e), _) | (_, Err(e)) => return reject(cx, Err(e)) };
        submit(cx, CacheOp::Match { cache, req: Some(req), opts, all: false }, Want::First)
    });
    let cache = define_interface(vm, h, "Cache", "", illegal);
    method(vm, cache, "match", 1, |cx, t, a| cache_match(cx, t, a, false));
    method(vm, cache, "matchAll", 0, |cx, t, a| cache_match(cx, t, a, true));
    method(vm, cache, "keys", 0, |cx, t, a| {
        let r = (|| {
            let name = cache_name(cx, t)?;
            let req = if arg(a, 0).is_undefined() { None } else { Some(cache_request(cx, a[0])?) };
            Ok(CacheOp::Keys { cache: name, req, opts: query_options(cx, arg(a, 1))?.0 })
        })();
        match r { Ok(op) => submit(cx, op, Want::Requests), Err(e) => reject(cx, Err(e)) }
    });
    method(vm, cache, "delete", 1, |cx, t, a| {
        let r = (|| Ok(CacheOp::Delete { cache: cache_name(cx, t)?, req: cache_request(cx, arg(a, 0))?, opts: query_options(cx, arg(a, 1))?.0 }))();
        match r { Ok(op) => submit(cx, op, Want::Value), Err(e) => reject(cx, Err(e)) }
    });
    method(vm, cache, "put", 2, |cx, t, a| {
        let r = (|| Ok(CacheOp::Put { cache: cache_name(cx, t)?, entries: vec![put_entry(cx, arg(a, 0), arg(a, 1))?] }))();
        match r { Ok(op) => submit(cx, op, Want::Value), Err(e) => reject(cx, Err(e)) }
    });
    method(vm, cache, "add", 1, |cx, t, a| {
        let list = JsValue::from_obj(cx.vm.new_array(vec![arg(a, 0)]));
        add_all(cx, t, list)
    });
    method(vm, cache, "addAll", 1, |cx, t, a| add_all(cx, t, arg(a, 0)));
    let obj = vm.alloc_object(Some(storage), ObjectKind::Host { class_id: storage_class, data_id: 0, internal: vec![] });
    let key = vm.atoms.intern("caches");
    vm.define_value(vm.global, key, JsValue::from_obj(obj), PropFlags(PropFlags::CONFIGURABLE | PropFlags::ENUMERABLE));
    h.frames.intrinsic_keys.push(key);
}

fn reject(cx: &mut JsContext, e: JsResult<JsValue>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    cap.settle(cx, e)
}

fn storage_this(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    with_host(cx, |vm, h| match state(h).classes {
        Some((c, _)) if dyn_id(vm, t, c).is_some() => Ok(()),
        _ => Err(vm.type_error("Illegal invocation")),
    })
}

fn cache_name(cx: &mut JsContext, t: JsValue) -> JsResult<String> {
    with_host(cx, |vm, h| {
        let st = state(h);
        st.classes.and_then(|(_, c)| dyn_id(vm, t, c)).and_then(|id| st.names.get(&id).cloned())
            .ok_or_else(|| vm.type_error("Illegal invocation"))
    })
}

/// A `RequestInfo` as the cache compares it.
fn cache_request(cx: &mut JsContext, v: JsValue) -> JsResult<CacheRequest> {
    let parts = request_parts(cx, v, JsValue::UNDEFINED, true)?;
    Ok(CacheRequest { url: parts.url.to_string(), method: parts.method, headers: parts.headers })
}

/// `CacheQueryOptions` (and `MultiCacheQueryOptions.cacheName`).
fn query_options(cx: &mut JsContext, v: JsValue) -> JsResult<(CacheQueryOptions, Option<String>)> {
    let flag = |cx: &mut JsContext, k| option(cx, v, k).map(|x| cx.vm.truthy(x));
    let opts = CacheQueryOptions { ignore_search: flag(cx, "ignoreSearch")?, ignore_method: flag(cx, "ignoreMethod")?, ignore_vary: flag(cx, "ignoreVary")? };
    let name = option(cx, v, "cacheName")?;
    Ok((opts, if name.is_undefined() { None } else { Some(cx.to_string(name)?.to_string()) }))
}

/// Service Workers §5.4.3 `put()` checks: a GET http(s) request, a whole response with no
/// `Vary: *`. The response's body is taken.
fn put_entry(cx: &mut JsContext, req: JsValue, resp: JsValue) -> JsResult<(CacheRequest, CacheResponse)> {
    let req = cache_request(cx, req)?;
    if !(req.url.starts_with("http:") || req.url.starts_with("https:")) {
        return Err(cx.vm.type_error("Cache.put() takes http and https requests only"));
    }
    if req.method != "GET" { return Err(cx.vm.type_error("Cache.put() takes GET requests only")); }
    with_host(cx, |vm, h| {
        h.receiver_id(vm, resp, HostClass::Response)?;
        let resp = crate::fetch_js::take_response(vm, h, resp)?;
        if resp.status == 206 { return Err(vm.type_error("Partial (206) responses cannot be cached")); }
        if resp.kind == "error" { return Err(vm.type_error("A network error cannot be cached")); }
        if vary_fields(&resp.headers).iter().any(|f| f == "*") { return Err(vm.type_error("Responses with Vary: * cannot be cached")); }
        Ok((req, resp))
    })
}

fn cache_match(cx: &mut JsContext, t: JsValue, a: &[JsValue], all: bool) -> JsResult<JsValue> {
    let r = (|| {
        let name = cache_name(cx, t)?;
        let req = if all && arg(a, 0).is_undefined() { None } else { Some(cache_request(cx, arg(a, 0))?) };
        Ok(CacheOp::Match { cache: Some(name), req, opts: query_options(cx, arg(a, 1))?.0, all })
    })();
    match r { Ok(op) => submit(cx, op, if all { Want::All } else { Want::First }), Err(e) => reject(cx, Err(e)) }
}

/// Queues `op` for this realm's origin; the promise settles in a later turn.
fn submit(cx: &mut JsContext, op: CacheOp, want: Want) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let queued = with_host(cx, |vm, h| {
        if matches!(h.page.origin, Origin::Opaque(_)) { return Err(h.dom_exception(vm, "SecurityError", "This origin has no caches")); }
        let id = h.fresh_id();
        let origin = h.page.origin.to_string();
        let wake = h.config.wake.clone();
        let st = state(h);
        let (tx, ready) = (st.tx.clone(), st.ready.clone());
        st.pending.insert(id, (cap, want));
        h.config.shared_cache_storage.submit(origin, op, Box::new(move |r| {
            if tx.send((id, r)).is_ok() { ready.fetch_add(1, Ordering::AcqRel); }
            if let Some(w) = wake { w(); }
        }));
        Ok(())
    });
    match queued { Ok(()) => Ok(JsValue::from_obj(cap.promise())), Err(e) => cap.settle(cx, Err(e)) }
}

fn add_all(cx: &mut JsContext, t: JsValue, requests: JsValue) -> JsResult<JsValue> {
    if let Err(e) = cache_name(cx, t) { return reject(cx, Err(e)); }
    let made = with_host(cx, |_, h| Ok(state(h).add_all))?;
    let (script, put_all) = match made {
        Some(pair) => pair,
        None => {
            let script = compile_function(cx, ADD_ALL, "cache-add-all")?;
            let put_all = cx.vm.new_native_fn("putAll", 2, put_all, false);
            with_host(cx, |_, h| { state(h).add_all = Some((script, put_all)); Ok((script, put_all)) })?
        }
    };
    cx.call(JsValue::from_obj(script), JsValue::UNDEFINED, &[t, requests, JsValue::from_obj(put_all)])
}

/// The `addAll` script's last step: every request with its fetched response, as one batch.
fn put_all(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let r = (|| {
        let name = cache_name(cx, t)?;
        let len = prop(cx, arg(a, 0), "length")?;
        let len = cx.to_uint32(len)?;
        let mut entries = Vec::new();
        for i in 0..len {
            let key = i.to_string();
            let req = prop(cx, arg(a, 0), &key)?;
            cx.root(req);
            let resp = prop(cx, arg(a, 1), &key)?;
            cx.root(resp);
            entries.push(put_entry(cx, req, resp)?);
        }
        Ok(CacheOp::Put { cache: name, entries })
    })();
    match r { Ok(op) => submit(cx, op, Want::Value), Err(e) => reject(cx, Err(e)) }
}

/// The function a script source evaluates to.
pub(crate) fn compile_function(cx: &mut JsContext, source: &str, name: &str) -> JsResult<ObjId> {
    let vm = &mut *cx.vm;
    let file = vm.heap.alloc_string(name.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, file));
    let func = compiled.map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &e.message))?;
    let script = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::Closure {
        func, upvalues: vec![], home_object: None, field_init: None, is_arrow: false,
    });
    let global = JsValue::from_obj(cx.vm.global);
    let f = cx.call(JsValue::from_obj(script), global, &[])?;
    f.as_obj().ok_or_else(|| cx.vm.type_error("not a function"))
}

fn error_value(vm: &mut Vm, h: &WebHost, e: CacheError) -> makepad_js::JsException {
    match e {
        CacheError::Security => h.dom_exception(vm, "SecurityError", "This origin has no caches"),
        CacheError::QuotaExceeded => h.dom_exception(vm, "QuotaExceededError", "The origin's cache storage quota is exceeded"),
        CacheError::Type(m) => vm.type_error(&m),
        CacheError::NotFound => h.dom_exception(vm, "NotFoundError", "The cache was deleted"),
        CacheError::Io(m) => h.dom_exception(vm, "UnknownError", &m),
    }
}

fn answer(vm: &mut Vm, h: &mut WebHost, want: Want, reply: Result<CacheReply, CacheError>) -> JsResult<JsValue> {
    let reply = reply.map_err(|e| error_value(vm, h, e))?;
    Ok(match (want, reply) {
        (Want::Cache(name), _) => {
            let id = h.fresh_id();
            let class = state(h).classes.map_or(HostClassId(0), |(_, c)| c);
            state(h).names.insert(id, name);
            JsValue::from_obj(vm.alloc_object(Some(h.protos["Cache"]), ObjectKind::Host { class_id: class, data_id: id, internal: vec![] }))
        }
        (_, CacheReply::Bool(b)) => JsValue::from_bool(b),
        (_, CacheReply::Unit) => JsValue::UNDEFINED,
        (_, CacheReply::Names(names)) => {
            let values = names.iter().map(|n| vm.new_string(n)).collect();
            JsValue::from_obj(vm.new_array(values))
        }
        (Want::First, CacheReply::Responses(r)) => match r.into_iter().next() {
            Some(r) => crate::fetch_js::make_response(vm, h, r),
            None => JsValue::UNDEFINED,
        },
        (_, CacheReply::Responses(list)) => {
            let mark = vm.temp_roots.len();
            for r in list {
                let v = crate::fetch_js::make_response(vm, h, r);
                vm.temp_roots.push(v);
            }
            let values = vm.temp_roots[mark..].to_vec();
            let array = vm.new_array(values);
            vm.temp_roots.truncate(mark);
            JsValue::from_obj(array)
        }
        (_, CacheReply::Requests(list)) => {
            let mark = vm.temp_roots.len();
            for r in list {
                let Ok(url) = Url::parse(&r.url) else { continue };
                let v = crate::fetch_js::make_request(vm, h, url, r.method, r.headers, vec![], RequestMode::Cors, CredentialsMode::SameOrigin, "");
                vm.temp_roots.push(v);
            }
            let values = vm.temp_roots[mark..].to_vec();
            let array = vm.new_array(values);
            vm.temp_roots.truncate(mark);
            JsValue::from_obj(array)
        }
    })
}

impl PageSession {
    /// Settles the cache operations the hub has answered.
    pub(crate) fn step_cache_ops(&mut self, events: &mut Events) {
        let st = &self.host.sub.sw_cache.cache;
        if st.ready.load(Ordering::Acquire) == 0 { return; }
        let answers: Vec<Answer> = st.rx.try_iter().collect();
        st.ready.fetch_sub(answers.len(), Ordering::AcqRel);
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = self.js.as_mut() else { return };
        let result = js.with_context(Some(&mut self.host), |cx| {
            for (id, reply) in answers {
                let Some((cap, want)) = with_host(cx, |_, h| Ok(state(h).pending.remove(&id)))? else { continue };
                let mark = cx.root_mark();
                cap.root(cx);
                let value = with_host(cx, |vm, h| answer(vm, h, want, reply));
                let settled = cap.settle(cx, value);
                cx.root_reset(mark);
                settled?;
            }
            Ok(())
        });
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
    }
}
