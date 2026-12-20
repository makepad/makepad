//! Dedicated, shared and service worker globals use the common Web API bindings.
//!
//! The realm keeps the APIs workers share with windows (`setTimeout`/`setInterval`, `fetch`,
//! `Headers`/`Request`/`Response`, `AbortController`, `XMLHttpRequest` (synchronous too),
//! `WebSocket`, `Blob`/`FileReader`, `URL`, `TextEncoder`/`TextDecoder`, `atob`/`btoa`,
//! `crypto`, `MessageChannel`/`BroadcastChannel`, `console`, `navigator`). It loses the window
//! and its document, and gains `self.origin`, a `WorkerLocation`, `importScripts` and
//! `FileReaderSync`. Only the dedicated worker has a global `postMessage` method.
use crate::blob_js::read_now;
use crate::js_host::{arg, field, method, with_host, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto, transfer_arg};
use crate::worker_js::{WorkerKind, WorkerScope, WorkerType};
use crate::worker_wire::{serialize, WorkerToMain};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsValue, PropFlags};
use makepad_web_net::{CredentialsMode, RequestMode, Url};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Window-only globals a worker does not have.
const WINDOW_ONLY: &[&str] = &[
    "window", "document", "parent", "top", "frames", "frameElement", "opener", "Window", "localStorage",
    "sessionStorage", "history", "customElements", "alert", "confirm", "prompt", "print", "open", "stop",
    "focus", "blur", "getSelection", "find", "matchMedia", "scroll", "scrollTo", "scrollBy", "moveTo", "moveBy",
    "resizeTo", "resizeBy", "requestResize", "external", "External", "ElementInternals", "CustomStateSet",
    "UserActivation", "locationbar", "menubar", "personalbar", "scrollbars", "statusbar", "toolbar",
    "Document", "Node", "Element", "HTMLElement", "DocumentFragment", "HTMLDocument", "XMLDocument",
    "DOMParser", "XMLSerializer", "DOMImplementation", "Text", "Comment", "Range", "Image", "Audio",
    "MutationObserver", "ResizeObserver", "IntersectionObserver", "getComputedStyle", "postMessage", "close",
];

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost, scope: &Arc<WorkerScope>) {
    let global = vm.global;
    for name in WINDOW_ONLY {
        let key = vm.atoms.intern(name);
        if !vm.delete_own(global, key) { vm.define_value(global, key, JsValue::UNDEFINED, PropFlags::HIDDEN); }
    }
    let class = match scope.kind {
        WorkerKind::Dedicated => "DedicatedWorkerGlobalScope",
        WorkerKind::Shared => "SharedWorkerGlobalScope",
        WorkerKind::Service => "ServiceWorkerGlobalScope",
    };
    define_interface(vm, h, "WorkerGlobalScope", "EventTarget", illegal);
    let proto = define_interface(vm, h, class, "WorkerGlobalScope", illegal);
    vm.set_object_proto(global, Some(proto));
    for (key, value) in [("name", scope.name.clone()), ("origin", h.page.origin.to_string())] {
        let v = vm.new_string(&value);
        field(vm, global, key, v);
    }
    field(vm, global, "self", JsValue::from_obj(global));
    field(vm, global, "isSecureContext", JsValue::from_bool(scope.secure_context));
    field(vm, global, "crossOriginIsolated", JsValue::from_bool(scope.cross_origin_isolated));
    let location = worker_location(vm, h, &scope.script_url);
    field(vm, global, "location", location);
    if scope.kind == WorkerKind::Shared {
        crate::events_js::event_handlers!(vm, global; "connect");
    } else if scope.kind == WorkerKind::Dedicated {
        method(vm, global, "postMessage", 1, scope_post);
    }
    if scope.kind != WorkerKind::Service {
        method(vm, global, "close", 0, |cx, _, _| {
            if let Some(s) = current_scope(cx)? { s.closing.store(true, Ordering::Release); }
            Ok(JsValue::UNDEFINED)
        });
    }
    method(vm, global, "importScripts", 0, import_scripts);
    let reader = define_interface(vm, h, "FileReaderSync", "", |cx, _, _| {
        let proto = new_proto(cx, "FileReaderSync")?;
        Ok(JsValue::from_obj(cx.vm.alloc_ordinary(Some(proto))))
    });
    method(vm, reader, "readAsArrayBuffer", 1, |cx, _, a| read_now(cx, arg(a, 0), "buffer", JsValue::UNDEFINED));
    method(vm, reader, "readAsText", 1, |cx, _, a| read_now(cx, arg(a, 0), "text", arg(a, 1)));
    method(vm, reader, "readAsDataURL", 1, |cx, _, a| read_now(cx, arg(a, 0), "url", JsValue::UNDEFINED));
    method(vm, reader, "readAsBinaryString", 1, |cx, _, a| read_now(cx, arg(a, 0), "binary", JsValue::UNDEFINED));
}

/// A `WorkerLocation`: the script URL's parts, read-only.
fn worker_location(vm: &mut Vm, h: &mut WebHost, url: &Url) -> JsValue {
    let proto = define_interface(vm, h, "WorkerLocation", "", illegal);
    let obj = vm.alloc_ordinary(Some(proto));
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

/// Runs script the embedder wrote for a native interface; its functions print as native code.
pub(crate) fn eval_builtin_classic(cx: &mut JsContext, source: &str, url: &str) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(url.into());
    let func = crate::cache_js::compile_builtin_script(vm, source, name)
        .map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({url}:{})", e.message, e.line)))?;
    let script = vm.alloc_script_closure(func);
    let global = JsValue::from_obj(vm.global);
    cx.call(JsValue::from_obj(script), global, &[]).map(|_| ())
}

/// Runs `source` as a classic script in the global scope (the worker's top level, `importScripts`).
pub(crate) fn eval_classic(cx: &mut JsContext, source: &str, url: &str) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(url.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name));
    let func = compiled.map_err(|e| vm.throw_error(ErrorKind::SyntaxError, &format!("{} ({url}:{})", e.message, e.line)))?;
    let script = vm.alloc_script_closure(func);
    let global = JsValue::from_obj(vm.global);
    cx.call(JsValue::from_obj(script), global, &[]).map(|_| ())
}

/// `self.postMessage(message, transfer)` / `(message, { transfer })`: to the `Worker` object.
fn scope_post(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(scope) = current_scope(cx)? else { return Err(cx.vm.type_error("Illegal invocation")) };
    if scope.link.terminate.load(Ordering::Acquire) { return Err(JsException::BudgetExceeded); }
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, scope.cross_origin_isolated)?;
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
