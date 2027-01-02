//! Dedicated, shared and service worker globals use the common Web API bindings.
//!
//! The realm keeps the APIs workers share with windows (`setTimeout`/`setInterval`, `fetch`,
//! `Headers`/`Request`/`Response`, `AbortController`, `XMLHttpRequest` (synchronous too),
//! `WebSocket`, `Blob`/`FileReader`, `URL`, `TextEncoder`/`TextDecoder`, `atob`/`btoa`,
//! `crypto`, `MessageChannel`/`BroadcastChannel`, `console`, `navigator`). It loses the window
//! and its document, and gains `self.origin`, a `WorkerLocation`, `importScripts` and
//! `FileReaderSync`. Only the dedicated worker has a global `postMessage` method.
use crate::blob_js::read_now;
use crate::js_host::{accessor, arg, field, method, with_host, WebHost};
use crate::messaging_js::{define_interface, illegal, new_proto, transfer_arg};
use crate::worker_js::{WorkerKind, WorkerScope, WorkerType};
use crate::worker_wire::{serialize, WorkerToMain};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsValue};
use makepad_web_net::Url;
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
    "MutationObserver", "ResizeObserver", "ResizeObserverEntry", "ResizeObserverSize",
    "IntersectionObserver", "IntersectionObserverEntry", "getComputedStyle", "Option", "event", "screen", "IdleDeadline",
    "HTMLScriptElement", "HTMLSlotElement", "HTMLIFrameElement", "HTMLCanvasElement", "HTMLStyleElement",
    "SVGElement", "MathMLElement", "NodeList", "HTMLCollection", "MutationRecord", "DocumentType", "ShadowRoot",
    "NamedNodeMap", "Attr", "CharacterData", "CDATASection", "ProcessingInstruction", "AbstractRange", "NodeRange",
    "StaticRange", "OpaqueRange", "Selection", "NodeIterator", "TreeWalker", "NodeFilter", "DOMTokenList",
    "DOMStringMap", "HTMLAllCollection", "RadioNodeList", "XPathEvaluator", "XPathResult", "XPathExpression",
    "ValidityState", "MediaError", "AudioTrackList", "AudioTrack", "VideoTrackList", "VideoTrack", "TextTrackList",
    "TextTrack", "TextTrackCueList", "TextTrackCue", "TimeRanges", "TrackEvent", "VTTCue", "SubmitEvent",
    "FormDataEvent", "CanvasRenderingContext2D", "CustomElementRegistry", "ToggleEvent", "DataTransfer",
    "DataTransferItemList", "DataTransferItem", "DragEvent", "Location", "History", "PopStateEvent", "HashChangeEvent",
    "PageTransitionEvent", "BeforeUnloadEvent", "Worklet", "Storage", "StorageEvent", "UIEvent", "FocusEvent",
    "MouseEvent", "WheelEvent", "InputEvent", "KeyboardEvent", "CompositionEvent", "PointerEvent", "TouchEvent",
];

/// Finish after all subsystems have installed their interfaces, before running author code.
pub(crate) fn finish(vm: &mut Vm, h: &WebHost) {
    let global = vm.global;
    for name in WINDOW_ONLY.iter().copied().chain(crate::html_interfaces::ELEMENT_INTERFACES.iter().map(|p| p.0)) {
        let key = vm.atoms.intern(name);
        vm.delete_own(global, key);
    }
    // WindowOrWorkerGlobalScope is included on the non-global base interface in workers.
    let base = h.bootstrap_root_proto("WorkerGlobalScope");
    for name in ["reportError", "btoa", "atob", "setTimeout", "clearTimeout", "setInterval", "clearInterval",
        "createImageBitmap", "structuredClone"] {
        let key = vm.atoms.intern(name);
        if let Some((value, flags)) = vm.get_own(global, key) {
            vm.delete_own(global, key);
            vm.define_own(base, key, value, flags);
        }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost, scope: &Arc<WorkerScope>) {
    let global = vm.global;
    for name in ["postMessage", "close", "location", "onlanguagechange", "onmessageerror"] {
        let key = vm.atoms.intern(name);
        vm.delete_own(global, key);
    }
    let class = match scope.kind {
        WorkerKind::Dedicated => "DedicatedWorkerGlobalScope",
        WorkerKind::Shared => "SharedWorkerGlobalScope",
        WorkerKind::Service => "ServiceWorkerGlobalScope",
    };
    let base = define_interface(vm, h, "WorkerGlobalScope", "EventTarget", illegal);
    let proto = define_interface(vm, h, class, "WorkerGlobalScope", illegal);
    vm.set_immutable_prototype(base);
    vm.set_immutable_prototype(proto);
    vm.set_object_proto(global, Some(proto));
    let origin = vm.new_string(&h.page.origin.to_string());
    field(vm, global, "origin", origin);
    field(vm, global, "self", JsValue::from_obj(global));
    field(vm, global, "isSecureContext", JsValue::from_bool(scope.secure_context));
    field(vm, global, "crossOriginIsolated", JsValue::from_bool(scope.cross_origin_isolated));
    install_location(vm, h);
    accessor(vm, base, "location", Some(|cx, t, _| {
        receiver(cx, t)?;
        with_host(cx, |vm, h| h.location.map(JsValue::from_obj).ok_or_else(|| vm.type_error("Illegal invocation")))
    }), None);
    method(vm, base, "importScripts", 0, import_scripts);
    crate::events_js::event_handlers!(vm, base, handler;
        "error", "languagechange", "offline", "online", "rejectionhandled", "unhandledrejection");
    if scope.kind == WorkerKind::Shared {
        crate::events_js::event_handlers!(vm, global, handler; "connect");
    } else {
        crate::events_js::event_handlers!(vm, global, handler; "message", "messageerror");
        if scope.kind == WorkerKind::Dedicated { method(vm, global, "postMessage", 1, scope_post); }
    }
    if scope.kind != WorkerKind::Service {
        accessor(vm, global, "name", Some(|cx, t, _| {
            let scope = current_scope(cx, t)?;
            Ok(cx.vm.new_string(&scope.name))
        }), Some(|cx, t, a| {
            receiver(cx, t)?;
            let key = cx.vm.atoms.intern("name");
            cx.create_data_property_or_throw(cx.vm.global, key, arg(a, 0))?;
            Ok(JsValue::UNDEFINED)
        }));
        method(vm, global, "close", 0, |cx, t, _| {
            current_scope(cx, t)?.closing.store(true, Ordering::Release);
            Ok(JsValue::UNDEFINED)
        });
    }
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
fn install_location(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "WorkerLocation", "", illegal);
    h.location = Some(vm.alloc_ordinary(Some(proto)));
    macro_rules! parts { ($($key:literal),*) => { $(
        accessor(vm, proto, $key, Some(|cx, t, _| location_part(cx, t, $key)), None);
    )* }; }
    parts!("href", "origin", "protocol", "host", "hostname", "port", "pathname", "search", "hash");
    method(vm, proto, "toString", 0, |cx, t, _| location_part(cx, t, "href"));
}

fn location_part(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if t.as_obj().is_none() || t.as_obj() != h.location { return Err(vm.type_error("Illegal invocation")); }
        Ok(vm.new_string(&crate::web_apis::component(&h.page.url, key)))
    })
}

fn receiver(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    if t.is_nullish() || t.as_obj() == Some(cx.vm.global) { Ok(()) }
    else { Err(cx.vm.type_error("Illegal invocation")) }
}

fn handler(cx: &mut JsContext, t: JsValue, kind: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    receiver(cx, t)?;
    crate::events_js::idl(cx, JsValue::from_obj(cx.vm.global), kind, set)
}

fn current_scope(cx: &mut JsContext, t: JsValue) -> JsResult<Arc<WorkerScope>> {
    receiver(cx, t)?;
    with_host(cx, |vm, h| h.config.worker_scope.clone().ok_or_else(|| vm.type_error("Illegal invocation")))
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

pub(crate) fn compile_classic(vm: &mut Vm, source: &str, url: &str) -> JsResult<JsValue> {
    let name = vm.heap.alloc_string(url.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name));
    let func = compiled.map_err(|e| {
        let err = vm.new_error(ErrorKind::SyntaxError, &e.message);
        // A parse error has no frame of its own. Preserve the imported source location.
        let trace = vm.capture_stack();
        vm.set_error_stack(err, &format!("SyntaxError: {}\n    at <script> ({url}:{})\n{trace}", e.message, e.line));
        JsException::Thrown(JsValue::from_obj(err))
    })?;
    Ok(JsValue::from_obj(vm.alloc_script_closure(func)))
}

/// Runs a service worker or an imported classic script in the global scope.
pub(crate) fn eval_classic(cx: &mut JsContext, source: &str, url: &str) -> JsResult<()> {
    let script = compile_classic(cx.vm, source, url)?;
    cx.call(script, JsValue::from_obj(cx.vm.global), &[]).map(|_| ())
}

/// `self.postMessage(message, transfer)` / `(message, { transfer })`: to the `Worker` object.
fn scope_post(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let scope = current_scope(cx, t)?;
    if scope.link.terminate.load(Ordering::Acquire) { return Err(JsException::BudgetExceeded); }
    crate::dom_bindings::require_args(cx, a, 1)?;
    let transfer = transfer_arg(cx, arg(a, 1))?;
    let payload = serialize(cx, arg(a, 0), transfer, scope.cross_origin_isolated)?;
    scope.link.send_to_main(WorkerToMain::Message(payload));
    Ok(JsValue::UNDEFINED)
}

/// `importScripts(...urls)`: each URL fetched synchronously and run in order (HTML §10.3.2).
fn import_scripts(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let scope = current_scope(cx, t)?;
    if scope.worker_type == WorkerType::Module {
        return Err(cx.vm.type_error("Module scripts don't support importScripts()."));
    }
    let mut urls = Vec::with_capacity(a.len());
    for &v in a {
        let raw = crate::trusted_types_js::verify_trusted_sink(cx, crate::trusted_types_js::TrustedKind::ScriptUrl,
            v, "WorkerGlobalScope importScripts")?;
        urls.push(with_host(cx, |vm, h| {
            let url = Url::parse_with_base(&raw, &h.page.base)
                .map_err(|_| h.dom_exception(vm, "SyntaxError", &format!("Invalid script URL '{raw}'")))?;
            // Resolve every object URL before the first script can revoke one.
            let blob = if url.scheme() == "blob" {
                h.blob_url(&url).filter(|entry| entry.url.origin().same_origin(&h.page.origin)).map(|entry| entry.blob.clone())
            } else { None };
            Ok((url, blob))
        })?);
    }
    for (url, blob) in urls {
        let fetched = with_host(cx, |_, h| Ok(crate::worker_thread::fetch_script(h, &url, blob, None, &scope.link.terminate)))?;
        if scope.link.terminate.load(Ordering::Acquire) { return Err(JsException::BudgetExceeded); }
        let script = match fetched {
            Ok(script) => script,
            Err(e) => return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NetworkError", &e))),
        };
        match eval_classic(cx, &script.source, &script.url.to_string()) {
            Err(JsException::Thrown(_)) if script.muted => {
                return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NetworkError", "An imported script failed")));
            }
            result => result?,
        }
    }
    Ok(JsValue::UNDEFINED)
}
