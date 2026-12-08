//! `DedicatedWorkerGlobalScope` (HTML §10.2.1): what a worker's realm adds to and takes from the
//! document realm it is built from.
//!
//! The realm keeps the APIs workers share with windows (`setTimeout`/`setInterval`, `fetch`,
//! `Headers`/`Request`/`Response`, `AbortController`, `XMLHttpRequest` (synchronous too),
//! `WebSocket`, `Blob`/`FileReader`, `URL`, `TextEncoder`/`TextDecoder`, `atob`/`btoa`,
//! `crypto`, `MessageChannel`/`BroadcastChannel`, `console`, `navigator`). It loses the window
//! and its document, and gains `self.name`, `self.origin`, a `WorkerLocation`, `postMessage`,
//! `close`, `importScripts` and `FileReaderSync`. The global's prototype chain runs through
//! `DedicatedWorkerGlobalScope.prototype` and `WorkerGlobalScope.prototype`.
use crate::js_host::{arg, field, method, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto, transfer_arg};
use crate::worker_js::{WorkerScope, WorkerType};
use crate::worker_wire::{serialize, WorkerToMain};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsValue, ObjectKind, PropFlags};
use makepad_web_net::{CredentialsMode, RequestMode, Url};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Window-only globals a worker does not have.
const WINDOW_ONLY: &[&str] = &[
    "window", "document", "parent", "top", "frames", "frameElement", "opener", "Window", "localStorage",
    "sessionStorage", "history", "customElements", "alert", "confirm", "prompt", "print", "open",
];

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost, scope: &Arc<WorkerScope>) {
    let global = vm.global;
    for name in WINDOW_ONLY {
        let key = vm.atoms.intern(name);
        if !vm.delete_own(global, key) { vm.define_value(global, key, JsValue::UNDEFINED, PropFlags::HIDDEN); }
    }
    let window_proto = vm.object_proto(global);
    let wgs = define_interface(vm, h, "WorkerGlobalScope", "EventTarget", illegal);
    vm.set_object_proto(wgs, window_proto);
    let dedicated = define_interface(vm, h, "DedicatedWorkerGlobalScope", "WorkerGlobalScope", illegal);
    vm.set_object_proto(dedicated, Some(wgs));
    vm.set_object_proto(global, Some(dedicated));
    for (key, value) in [("name", scope.name.clone()), ("origin", h.page.origin.to_string())] {
        let v = vm.new_string(&value);
        field(vm, global, key, v);
    }
    field(vm, global, "self", JsValue::from_obj(global));
    let location = worker_location(vm, h, &scope.script_url);
    field(vm, global, "location", location);
    method(vm, global, "postMessage", 1, scope_post);
    method(vm, global, "close", 0, |cx, _, _| {
        if let Some(s) = current_scope(cx)? { s.closing.store(true, Ordering::Release); }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, global, "importScripts", 0, import_scripts);
    let reader = define_interface(vm, h, "FileReaderSync", "", |cx, _, _| {
        let proto = new_proto(cx, "FileReaderSync")?;
        Ok(JsValue::from_obj(cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary)))
    });
    method(vm, reader, "readAsArrayBuffer", 1, |cx, _, a| read_sync(cx, arg(a, 0), 0));
    method(vm, reader, "readAsText", 1, |cx, _, a| read_sync(cx, arg(a, 0), 1));
    method(vm, reader, "readAsDataURL", 1, |cx, _, a| read_sync(cx, arg(a, 0), 2));
    method(vm, reader, "readAsBinaryString", 1, |cx, _, a| read_sync(cx, arg(a, 0), 3));
}

/// A `WorkerLocation`: the script URL's parts, read-only.
fn worker_location(vm: &mut Vm, h: &mut WebHost, url: &Url) -> JsValue {
    let proto = define_interface(vm, h, "WorkerLocation", "", illegal);
    let obj = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    let host = url.host().map(|host| host.to_string()).unwrap_or_default();
    let port = url.port().map(|p| p.to_string()).unwrap_or_default();
    let parts = [
        ("href", url.to_string()), ("origin", url.origin().to_string()), ("protocol", format!("{}:", url.scheme())),
        ("host", if port.is_empty() { host.clone() } else { format!("{host}:{port}") }), ("hostname", host), ("port", port),
        ("pathname", url.path().to_string()), ("search", url.query().filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default()),
        ("hash", url.fragment().filter(|f| !f.is_empty()).map(|f| format!("#{f}")).unwrap_or_default()),
    ];
    for (key, value) in parts {
        let v = vm.new_string(&value);
        let key = vm.atoms.intern(key);
        vm.define_value(obj, key, v, PropFlags(PropFlags::ENUMERABLE));
    }
    method(vm, proto, "toString", 0, |cx, t, _| crate::js_host::prop(cx, t, "href"));
    JsValue::from_obj(obj)
}

fn current_scope(cx: &mut JsContext) -> JsResult<Option<Arc<WorkerScope>>> {
    with_host(cx, |_, h| Ok(h.config.worker_scope.clone()))
}

/// Runs `source` as a classic script in the global scope (the worker's top level, `importScripts`).
pub(crate) fn eval_classic(cx: &mut JsContext, source: &str, url: &str) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(url.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name));
    let func = compiled.map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({url}:{})", e.message, e.line)))?;
    let script = vm.alloc_object(Some(vm.realm.function_proto), ObjectKind::Closure {
        func, upvalues: vec![], home_object: None, field_init: None, is_arrow: false,
    });
    let global = JsValue::from_obj(vm.global);
    cx.call(JsValue::from_obj(script), global, &[]).map(|_| ())
}

/// `self.postMessage(message, transfer)` / `(message, { transfer })`: to the `Worker` object.
fn scope_post(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(scope) = current_scope(cx)? else { return Err(cx.vm.type_error("Illegal invocation")) };
    if scope.link.terminate.load(Ordering::Acquire) { return Err(JsException::BudgetExceeded); }
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, scope.allow_shared)?;
    scope.link.send_to_main(WorkerToMain::Message(payload));
    Ok(JsValue::UNDEFINED)
}

/// `importScripts(...urls)`: each URL fetched synchronously and run in order (HTML §10.3.2).
fn import_scripts(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(scope) = current_scope(cx)? else { return Err(cx.vm.type_error("Illegal invocation")) };
    if scope.worker_type == WorkerType::Module {
        return Err(cx.vm.type_error("Module scripts don't support importScripts()."));
    }
    let mut urls = Vec::with_capacity(a.len());
    for &v in a {
        let raw = cx.to_string(v)?.to_string();
        let url = with_host(cx, |vm, h| Url::parse_with_base(&raw, &h.page.base)
            .map_err(|_| h.dom_exception(vm, "SyntaxError", &format!("Invalid script URL '{raw}'"))))?;
        urls.push(url);
    }
    for url in urls {
        let fetched = with_host(cx, |_, h| Ok(crate::worker_thread::fetch_script(h, &url, RequestMode::NoCors,
            CredentialsMode::Include, &scope.link.terminate)))?;
        if scope.link.terminate.load(Ordering::Acquire) { return Err(JsException::BudgetExceeded); }
        let (source, final_url) = match fetched {
            Ok(script) => script,
            Err(e) => return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NetworkError", &e))),
        };
        eval_classic(cx, &source, &final_url.to_string())?;
    }
    Ok(JsValue::UNDEFINED)
}

/// `FileReaderSync.readAs*(blob)`: 0 ArrayBuffer, 1 text (UTF-8), 2 data URL, 3 binary string.
fn read_sync(cx: &mut JsContext, blob: JsValue, how: u8) -> JsResult<JsValue> {
    let data = with_host(cx, |vm, h| Ok(h.try_id(vm, blob, HostClass::Blob).and_then(|id| h.host_blobs.get(&id).cloned())))?;
    let Some(data) = data else { return Err(cx.vm.type_error("Failed to read: the argument is not a Blob")) };
    let bytes = data.slice_bytes();
    cx.vm.check_alloc(bytes.len().saturating_mul(2))?;
    Ok(match how {
        0 => JsValue::from_obj(cx.vm.new_array_buffer(bytes.to_vec())),
        1 => cx.vm.new_string(&String::from_utf8_lossy(bytes)),
        2 => {
            let b64 = makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD);
            let mime = if data.mime.is_empty() { "application/octet-stream" } else { &data.mime };
            cx.vm.new_string(&format!("data:{mime};base64,{}", String::from_utf8_lossy(&b64)))
        }
        _ => cx.vm.new_string(&bytes.iter().map(|&b| b as char).collect::<String>()),
    })
}
