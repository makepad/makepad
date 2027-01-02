#![forbid(unsafe_code)]
//! Structured serialization within a realm, the web collection iterator
//! bindings, and the browser's identity and form surface: `navigator`,
//! `screen`, window and document properties, form submission from script and
//! `element.click()` (`navigator` itself and `Intl` are in `navigator_js`).
//!
//! Cost: the identity values are read on access; `document.forms`, the
//! `getElementsBy*` lookups and `form.elements` walk the document once per call.
use crate::blob_js;
use crate::dom_adapter::is_disabled;
use crate::events_js::{dispatch, LiveEvent};
use crate::interaction::{form_owner, is_submit_button, reset_form_node};
use crate::js_host::{accessor, arg, field, method, own, prop, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::page::PendingFormSubmit;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::{is_potentially_trustworthy, Url};
use makepad_js::error::JsResult;
use makepad_js::object::{ObjectClass, PropFlags};
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, ObjId};
use std::collections::HashMap;

#[derive(Clone, Copy)]
enum PairKind {
    Entries,
    Keys,
    Values,
}
enum PairSource {
    Collection(ObjId, HostClass, PairKind),
    Values(Vec<JsValue>),
}
pub(crate) struct PairIteratorState {
    source: PairSource,
    index: usize,
}
impl PairIteratorState {
    pub fn trace(&self, tr: &mut GcTracer) {
        match &self.source {
            PairSource::Collection(obj, ..) => tr.mark_obj(*obj),
            PairSource::Values(items) => {
                for &v in &items[self.index..] { tr.mark_value(v); }
            }
        }
    }
}

pub(crate) fn value_iterator(vm: &mut Vm, h: &mut WebHost, items: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    h.host_iters.insert(id, PairIteratorState { source: PairSource::Values(items), index: 0 });
    h.alloc(vm, HostClass::PairIterator, id, vec![])
}

/// Read just the requested fields of one live entry, without cloning the list.
fn pair_at(vm: &mut Vm, h: &mut WebHost, t: JsValue, class: HostClass, index: usize, kind: PairKind)
    -> JsResult<Option<(JsValue, JsValue)>> {
    let id = h.receiver_id(vm, t, class)?;
    let key = |vm: &mut Vm, name: &str| match kind {
        PairKind::Values => JsValue::UNDEFINED,
        _ => vm.new_string(name),
    };
    let (name, value) = match class {
        HostClass::UrlSearchParams => {
            let Some((k, v)) = h.host_params[&id].0.get(index) else { return Ok(None) };
            (k.as_str(), v.as_str())
        }
        HostClass::Headers => {
            let Some(pair) = h.host_headers.get_mut(&id).unwrap().pair(vm, index)? else { return Ok(None) };
            pair
        }
        HostClass::FormData => {
            let Some((name, _)) = h.host_form_data[&id].entries.get(index) else { return Ok(None) };
            vm.tick()?;
            let key = key(vm, name);
            let value = match kind {
                PairKind::Keys => JsValue::UNDEFINED,
                _ => blob_js::entry_value(vm, h, id, index),
            };
            return Ok(Some((key, value)));
        }
        _ => unreachable!(),
    };
    let value = if matches!(kind, PairKind::Keys) { JsValue::UNDEFINED } else { vm.new_string(value) };
    Ok(Some((key(vm, name), value)))
}
/// Each interface with a pair iterator has its own iterator prototype (Web IDL §3.7.9.2).
fn iterator_name(class: HostClass) -> &'static str {
    match class {
        HostClass::UrlSearchParams => "URLSearchParams Iterator",
        HostClass::Headers => "Headers Iterator",
        HostClass::FormData => "FormData Iterator",
        _ => "PairIterator",
    }
}
fn iterator(cx: &mut JsContext, t: JsValue, class: HostClass, kind: PairKind) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let _ = h.receiver_id(vm, t, class)?;
    let id = h.fresh_id();
    let source = PairSource::Collection(t.as_obj().unwrap(), class, kind);
    h.host_iters.insert(id, PairIteratorState { source, index: 0 });
    Ok(h.alloc_with_proto(vm, HostClass::PairIterator, h.proto(vm, iterator_name(class)), id, vec![]))
}
fn for_each(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: HostClass) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected a callback"));
    }
    // The collection is live: the callback sees what it removes and appends.
    for index in 0.. {
        let Some((k, v)) = with_host(cx, |vm, h| pair_at(vm, h, t, class, index, PairKind::Entries))? else { break };
        cx.vm.tick()?;
        cx.call(cb, arg(a, 1), &[v, k, t])?;
    }
    Ok(JsValue::UNDEFINED)
}
fn next_pair(cx: &mut JsContext, t: JsValue, iface: Option<HostClass>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::PairIterator)?;
    let iter = &h.host_iters[&id];
    let index = iter.index;
    let value = match iter.source {
        PairSource::Values(ref values) if iface.is_none() => values.get(index).copied(),
        PairSource::Collection(obj, class, kind) if iface.is_none_or(|c| c == class) => {
            pair_at(vm, h, JsValue::from_obj(obj), class, index, kind)?.map(|(key, value)| match kind {
                PairKind::Values => value,
                PairKind::Keys => key,
                PairKind::Entries => JsValue::from_obj(vm.new_array(vec![key, value])),
            })
        }
        _ => return Err(vm.type_error("Illegal invocation")),
    };
    if value.is_some() { h.host_iters.get_mut(&id).unwrap().index += 1; }
    let result = vm.new_object();
    field(vm, result, "value", value.unwrap_or(JsValue::UNDEFINED));
    field(vm, result, "done", JsValue::from_bool(value.is_none()));
    Ok(JsValue::from_obj(result))
}
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if h.config.broadcast_hub.is_none() {
        h.config.broadcast_hub = Some(h.config.shared_sw_registry.shared.broadcasts());
    }
    method(vm, vm.global, "structuredClone", 1, |cx, t, a| {
        let window = crate::window_attributes::receiver(cx, t, true)?;
        if a.is_empty() {
            return Err(cx.vm.type_error("Expected a value"));
        }
        let options = arg(a, 1);
        if !options.is_nullish() && !options.is_object() {
            return Err(cx.vm.type_error("Expected structured clone options"));
        }
        let transfer = if options.is_nullish() { JsValue::UNDEFINED } else { prop(cx, options, "transfer")? };
        let realm = with_host(cx, |_, h| {
            let frame = h.frames.by_window.get(&window).copied();
            let doc = crate::frame_proxy::context_doc(h, frame).unwrap_or(h.page.doc);
            Ok(h.doc_realm_id(doc))
        })?;
        if realm != cx.vm.current_realm() {
            let payload = crate::structured_wire::serialize_with_transfer(cx, a[0], transfer, None)?;
            let ports = payload.ports.clone();
            return cx.in_realm(realm, |cx| {
                let (copy, _) = crate::structured_wire::deserialize_wire(cx, payload)?;
                with_host(cx, |_, h| { crate::messaging_js::take_ports(h, &ports); Ok(copy) })
            });
        }
        if transfer.is_undefined() { return structured_clone_value(cx, a[0]); }
        let (copy, ports) = crate::structured_wire::clone_with_ports(cx, a[0], transfer)?;
        with_host(cx, |_, h| { crate::messaging_js::take_ports(h, &ports); Ok(copy) })
    });
    method(vm, h.bootstrap_root_proto("PairIterator"), "next", 0, |cx, t, _| next_pair(cx, t, None));
    macro_rules! iterator_proto {
        ($class:ident) => {{
            let name = iterator_name(HostClass::$class);
            let proto = vm.alloc_ordinary(Some(vm.realm.iterator_proto));
            h.install_proto(name, proto);
            vm.define_tag(proto, name);
            method(vm, proto, "next", 0, |cx, t, _| next_pair(cx, t, Some(HostClass::$class)));
        }};
    }
    iterator_proto!(UrlSearchParams);
    iterator_proto!(Headers);
    iterator_proto!(FormData);
    macro_rules! collection {
        ($name:literal,$class:ident) => {{
            let p = h.bootstrap_root_proto($name);
            method(vm, p, "entries", 0, |cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Entries));
            method(vm, p, "keys", 0, |cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Keys));
            method(vm, p, "values", 0, |cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Values));
            method(vm, p, "forEach", 1, |cx, t, a| for_each(cx, t, a, HostClass::$class));
            let entries = own(vm, p, "entries");
            vm.define_value(p, Atom::SYM_ITERATOR, entries, PropFlags::HIDDEN);
        }};
    }
    collection!("URLSearchParams", UrlSearchParams);
    collection!("Headers", Headers);
    collection!("FormData", FormData);
    crate::navigator_js::install(vm, h);
    install_window_and_document(vm, h);
    install_forms(vm, h);
}

/// An interface object whose constructor throws, as `Navigator` and `Screen` are.
pub(crate) fn interface(vm: &mut Vm, name: &str) -> ObjId {
    let proto = vm.new_object();
    vm.define_tag(proto, name);
    let ctor = vm.new_native_fn(name, 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    let key = vm.atoms.intern("constructor");
    vm.define_value(proto, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    proto
}

pub(crate) fn strings(vm: &mut Vm, obj: ObjId, pairs: &[(&str, &str)]) {
    for &(key, value) in pairs {
        let value = vm.new_string(value);
        field(vm, obj, key, value);
    }
}

/// `document.domain`: the host of the document's origin (an `about:blank` or `srcdoc` document
/// has none in its URL) or what script set it to, empty for an opaque origin. A document a script
/// made (`new Document()`, an XHR's response) has the origin of the window that made it.
fn domain_of(h: &WebHost, doc: NodeId) -> String {
    let policy = h.documents.policies.get(&doc).or_else(|| h.documents.policies.get(&h.script_doc()));
    if let Some(domain) = policy.and_then(|p| p.domain()) { return domain; }
    origin_host(h, doc)
}

fn origin_host(h: &WebHost, doc: NodeId) -> String {
    let shown = doc == h.page.doc || h.frames.frame_of_doc(doc).is_some();
    let origin = if !shown && !h.documents.given_origins.contains_key(&doc) {
        h.frames.active_frame.and_then(|frame| h.frames.by_iframe.get(&frame)).map_or_else(|| h.page.origin.clone(), |f| f.origin.clone())
    } else {
        h.document_origin(doc)
    };
    match origin { makepad_web_net::Origin::Tuple { host, .. } => host.into(), _ => String::new() }
}

pub(crate) fn secure_context(h: &WebHost) -> bool {
    h.config.worker_scope.as_ref().map_or_else(
        || is_potentially_trustworthy(&h.page.url) || h.page.is_file, |scope| scope.secure_context)
}

fn install_window_and_document(vm: &mut Vm, h: &mut WebHost) {
    let screen = interface(vm, "Screen");
    h.install_proto("Screen", screen);
    macro_rules! screen_attributes {
        ($($key:literal),*) => { $(accessor(vm, screen, $key, Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                h.receiver_id(vm, t, HostClass::Screen)
            })?;
            match $key {
                "colorDepth" | "pixelDepth" => Ok(JsValue::number(24.)),
                "isExtended" => Ok(JsValue::FALSE),
                key => metric(cx, key),
            }
        }), None);)* };
    }
    screen_attributes!("width", "height", "availWidth", "availHeight", "availLeft", "availTop", "colorDepth", "pixelDepth", "isExtended");
    let orientation = interface(vm, "ScreenOrientation");
    h.install_proto("ScreenOrientation", orientation);
    vm.set_object_proto(orientation, Some(h.bootstrap_root_proto("EventTarget")));
    let ctor = own(vm, orientation, "constructor").as_obj().unwrap();
    let base = own(vm, h.bootstrap_root_proto("EventTarget"), "constructor").as_obj();
    vm.set_object_proto(ctor, base);
    accessor(vm, orientation, "type", Some(|cx, _, _| Ok(cx.vm.new_string("landscape-primary"))), None);
    accessor(vm, orientation, "angle", Some(|_, _, _| Ok(JsValue::number(0.))), None);
    accessor(vm, orientation, "onchange", Some(|_, _, _| Ok(JsValue::NULL)), Some(|_, _, _| Ok(JsValue::UNDEFINED)));
    method(vm, orientation, "unlock", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    method(vm, orientation, "lock", 1, |cx, _, _| {
        let cap = crate::fetch_js::Capability::new(cx)?;
        let error = with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Orientation lock is unavailable")));
        cap.settle(cx, error)
    });
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let orientation = h.alloc_with_proto(vm, HostClass::EventTargetObj, orientation, id, vec![]);
    accessor(vm, screen, "orientation", Some(|cx, t, _| with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::Screen)?;
        Ok(crate::js_host::internal(vm, t, 0))
    })), None);
    let screen = h.alloc_with_proto(vm, HostClass::Screen, screen, 0, vec![orientation]);
    field(vm, vm.global, "screen", screen);

    let external = crate::messaging_js::define_interface(vm, h, "External", "", crate::messaging_js::illegal);
    for name in ["AddSearchProvider", "IsSearchProviderInstalled"] {
        method(vm, external, name, 0, |_, _, _| Ok(JsValue::UNDEFINED));
    }
    let external = vm.alloc_ordinary(Some(external));
    field(vm, vm.global, "external", JsValue::from_obj(external));

    let global = vm.global;
    for key in ["top", "parent", "frames"] {
        field(vm, global, key, JsValue::from_obj(global));
    }
    if h.config.embedded_document {
        let parent = vm.alloc_ordinary(None);
        method(vm, parent, "postMessage", 1, post_message);
        for key in ["window", "self", "top", "parent"] { field(vm, parent, key, JsValue::from_obj(parent)); }
        for key in ["top", "parent"] { field(vm, global, key, JsValue::from_obj(parent)); }
        accessor(vm, parent, "document", Some(|cx, _, _| with_host(cx, |vm, h|
            Err(h.dom_exception(vm, "SecurityError", "Cross-origin document access")))), None);
        h.frames.remote_parent = Some(parent);
    }
    let win = vm.global;
    method(vm, win, "open", 0, crate::session::navigation::window_open);
    method(vm, win, "postMessage", 1, post_message);
    method(vm, win, "blur", 0, |cx, t, _| {
        crate::window_attributes::receiver(cx, t, false)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, win, "close", 0, |_, _, _| Ok(JsValue::UNDEFINED));
    // No host shows simple dialogs, so each answers as HTML §8.9 has it when it cannot.
    method(vm, win, "alert", 0, |cx, t, _| dialog(cx, t, JsValue::UNDEFINED));
    method(vm, win, "confirm", 0, |cx, t, _| dialog(cx, t, JsValue::FALSE));
    method(vm, win, "prompt", 0, |cx, t, _| dialog(cx, t, JsValue::NULL));
    method(vm, win, "print", 0, |cx, t, _| dialog(cx, t, JsValue::UNDEFINED));
    method(vm, win, "focus", 0, window_focus);
    let origin = h.page.origin.to_string();
    strings(vm, global, &[("origin", origin.as_str())]);
    field(vm, global, "isSecureContext", JsValue::from_bool(secure_context(h)));
    field(vm, global, "crossOriginIsolated", JsValue::from_bool(h.page.cross_origin_isolated()));

    let doc = h.bootstrap_root_proto("Document");
    accessor(vm, doc, "visibilityState", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        Ok(vm.new_string(if h.is_hidden(doc) { "hidden" } else { "visible" }))
    })), None);
    accessor(vm, doc, "compatMode", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        let quirks = h.page.dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks;
        Ok(vm.new_string(if quirks { "BackCompat" } else { "CSS1Compat" }))
    })), None);
    accessor(vm, doc, "hidden", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        Ok(JsValue::from_bool(h.is_hidden(doc)))
    })), None);
    method(vm, doc, "hasFocus", 0, |cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        if !h.is_active_doc(doc) || h.is_hidden(doc) { return Ok(JsValue::FALSE); }
        let focused = doc == h.page.doc || h.input.key_doc == Some(doc) || h.focus_in_document(doc).is_some()
            || h.input.focus.is_some_and(|n| h.frames.frame_of_doc(doc) == Some(n));
        Ok(JsValue::from_bool(focused))
    }));
    accessor(vm, doc, "referrer", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        let value = if doc == h.page.doc { h.page.referrer.as_deref() } else {
            h.frames.frame_of_doc(doc).and_then(|f| h.frames.by_iframe.get(&f)?.referrer.as_deref())
        };
        Ok(vm.new_string(value.unwrap_or("")))
    })), None);
    for key in ["characterSet", "charset", "inputEncoding"] {
        accessor(vm, doc, key, Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.document_receiver(vm, t)?;
            let name = if n == h.page.doc { h.page.charset_name } else { h.frames.doc_charset(n).unwrap_or("UTF-8") };
            Ok(vm.new_string(name))
        })), None);
    }
    accessor(vm, doc, "domain", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.document_receiver(vm, t)?;
        let host = domain_of(h, doc);
        Ok(vm.new_string(&host))
    })), Some(|cx, t, a| {
        let value = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        let (vm, h) = host_parts(cx)?;
        let doc = h.document_receiver(vm, t)?;
        // Only a document in a browsing context, without sandboxing flags, may set it.
        let shown = (doc == h.page.doc || h.frames.frame_of_doc(doc).is_some()) && !h.is_sandboxed(doc);
        let host = domain_of(h, doc);
        let tuple = |host: &str| makepad_web_net::Origin::Tuple { scheme: "https".into(), host: host.into(), port: 443 };
        let allowed = shown && !host.is_empty()
            && (value == host || host.ends_with(&format!(".{value}")) && tuple(&host).same_site(&tuple(&value)));
        if !allowed { return Err(h.dom_exception(vm, "SecurityError", "Invalid document.domain value")); }
        // In an origin-keyed agent cluster a valid value relaxes nothing.
        let policy = h.doc_policy(doc);
        if !policy.origin_keyed { policy.set_domain(value); }
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, doc, "forms", Some(|cx, t, _| elements_by(cx, t, Lookup::Forms, "")), None);
    accessor(vm, doc, "scripts", Some(|cx, t, _| elements_by(cx, t, Lookup::Scripts, "")), None);
    accessor(vm, doc, "images", Some(|cx, t, _| elements_by(cx, t, Lookup::Images, "")), None);
    accessor(vm, doc, "applets", Some(|cx, t, _| elements_by(cx, t, Lookup::Applets, "")), None);
    accessor(vm, doc, "links", Some(|cx, t, _| elements_by(cx, t, Lookup::Links, "")), None);
    accessor(vm, doc, "embeds", Some(|cx, t, _| elements_by(cx, t, Lookup::Embeds, "")), None);
    accessor(vm, doc, "plugins", Some(|cx, t, _| elements_by(cx, t, Lookup::Embeds, "")), None);
    accessor(vm, doc, "anchors", Some(|cx, t, _| elements_by(cx, t, Lookup::Anchors, "")), None);
    accessor(vm, doc, "all", Some(|cx, t, _| elements_by(cx, t, Lookup::All, "")), None);
    for p in [doc, h.bootstrap_root_proto("Element")] {
        method(vm, p, "getElementsByTagName", 1, |cx, t, a| { crate::dom_bindings::require_args(cx, a, 1)?; let s = cx.to_string(arg(a, 0))?; crate::js_host::in_receiver_realm(cx, t, |cx| elements_by(cx, t, Lookup::Tag, &s)) });
        method(vm, p, "getElementsByTagNameNS", 2, |cx, t, a| {
            crate::dom_bindings::require_args(cx, a, 2)?;
            let ns = if arg(a, 0).is_nullish() { String::new() } else { cx.to_string(a[0])?.to_string() };
            let local = cx.to_string(arg(a, 1))?.to_string();
            crate::js_host::in_receiver_realm(cx, t, |cx| elements_by_ns(cx, t, &ns, &local))
        });
        method(vm, p, "getElementsByClassName", 1, |cx, t, a| { crate::dom_bindings::require_args(cx, a, 1)?; let s = cx.to_string(arg(a, 0))?; crate::js_host::in_receiver_realm(cx, t, |cx| elements_by(cx, t, Lookup::Class, &s)) });
    }
    method(vm, doc, "getElementsByName", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let s = cx.to_string(a[0])?;
        elements_by(cx, t, Lookup::Name, &s)
    });
}

/// The child frame whose Window `t` is (`None` = the top-level Window); enforces same-origin
/// access when invoked across frames, and rejects any non-Window receiver.
/// `window.focus()` of a child window focuses its container in the parent document.
fn dialog(cx: &mut JsContext, t: JsValue, answer: JsValue) -> JsResult<JsValue> {
    crate::window_attributes::receiver(cx, t, true)?;
    Ok(answer)
}

fn window_focus(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = JsValue::from_obj(crate::window_attributes::receiver(cx, t, false)?);
    let container = with_host(cx, |vm, h| {
        let frame = crate::frame_proxy::resolve_window_ctx(vm, h, window).flatten()
            .filter(|f| !h.frames.popups.contains_key(f) && h.is_in_active_doc(*f));
        Ok(frame.map(|f| h.wrap_node(vm, f)))
    })?;
    match container {
        Some(element) => crate::focus_js::focus_element(cx, element, &[], true),
        None => Ok(JsValue::UNDEFINED),
    }
}

pub(crate) fn window_closed(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let closed = match crate::frame_proxy::resolve_window_ctx(vm, h, t) {
        Some(None) => false,
        Some(Some(iframe)) => !h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) || !h.is_in_active_doc(iframe),
        None => return Err(vm.type_error("Illegal invocation")),
    };
    Ok(JsValue::from_bool(closed))
}

pub(crate) fn window_name(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let name = match window_name_frame(vm, h, t)? {
        // A discarded browsing context has no name.
        Some(f) => h.frames.by_iframe.get(&f).filter(|st| st.active).map_or("", |st| st.name.as_str()),
        None => h.frames.root_window_name.as_str(),
    };
    Ok(vm.new_string(name))
}

pub(crate) fn set_window_name(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?.to_string();
    let (vm, h) = host_parts(cx)?;
    match window_name_frame(vm, h, t)? {
        Some(f) => if let Some(st) = h.frames.by_iframe.get_mut(&f) { st.name = value; },
        None => h.frames.root_window_name = value,
    }
    Ok(JsValue::UNDEFINED)
}

fn window_name_frame(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Option<NodeId>> {
    let target = if let Some(ctx) = crate::frame_proxy::resolve_window_ctx(vm, h, t) {
        ctx
    } else {
        return Err(vm.type_error("Illegal invocation"));
    };
    let caller = crate::frame_proxy::caller_context(vm, h);
    if !crate::frame_proxy::contexts_same_origin_domain(h, caller, target) {
        return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked cross-origin access to Window.name"));
    }
    Ok(target)
}

/// `window.postMessage(message, targetOrigin, transfer)`.
pub(crate) fn post_message(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let external_parent = h.frames.remote_parent.is_some() && t.as_obj() == h.frames.remote_parent;
    let target_ctx = if t.is_nullish() {
        crate::frame_proxy::current_frame_realm(vm, h).map(|r| r.iframe)
    } else if external_parent {
        None
    } else {
        crate::frame_proxy::resolve_window_ctx(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation"))?
    };
    if a.is_empty() { return Err(cx.vm.type_error("postMessage requires at least 1 argument")); }
    let msg = a[0];
    let second = arg(a, 1);
    let (target_origin, transfer) = if a.len() < 3 && second.is_object() {
        // The inherited StructuredSerializeOptions dictionary is converted first.
        let tr = prop(cx, second, "transfer")?;
        let transfer = crate::messaging_js::transfer_sequence(cx, tr)?;
        let o = prop(cx, second, "targetOrigin")?;
        let origin = if o.is_undefined() { "/".to_owned() } else { cx.to_string(o)?.to_string() };
        (origin, transfer)
    } else if a.len() < 3 && second.is_nullish() {
        ("/".to_owned(), Vec::new())
    } else {
        (cx.to_string(second)?.to_string(), crate::messaging_js::transfer_sequence(cx, arg(a, 2))?)
    };
    // HTML post message steps parse targetOrigin before serializing or detaching anything.
    let parsed = match target_origin.as_str() {
        "/" | "*" => None,
        _ => match Url::parse(&target_origin) {
            Ok(url) => Some(url.origin()),
            Err(_) => return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", "Invalid targetOrigin"))),
        }
    };
    let payload = crate::structured_wire::serialize_transfers(cx, msg, &transfer, None)?;
    let (vm, h) = host_parts(cx)?;
    let Some(source_doc) = crate::frame_proxy::incumbent_document(vm, h) else { return Ok(JsValue::UNDEFINED) };
    let source_ctx = crate::frame_proxy::doc_context(h, source_doc);
    let remote_child = target_ctx.and_then(|id| h.frames.by_iframe.get(&id)?.remote?.1);
    if external_parent || remote_child.is_some() {
        if !h.document_origin(source_doc).same_origin(&h.page.origin) { return Ok(JsValue::UNDEFINED); }
        let origin = match parsed {
            Some(origin) => origin.to_string(),
            None if target_origin == "/" => h.document_origin(source_doc).to_string(),
            None => target_origin,
        };
        h.frames.outbound.push(crate::site_wire::FrameMessage { child: remote_child, target_origin: origin, payload });
        return Ok(JsValue::UNDEFINED);
    }
    let Some(target_doc) = crate::frame_proxy::context_doc(h, target_ctx) else {
        return Ok(JsValue::UNDEFINED);
    };
    // Origins compare as origins: two opaque (sandboxed) documents never match as "null".
    let target_o = h.document_origin(target_doc);
    let source_o = h.document_origin(source_doc);
    let allowed = match parsed {
        Some(origin) => origin.same_origin(&target_o),
        None if target_origin == "/" => target_doc == source_doc || target_o.same_origin(&source_o),
        None => true,
    };
    if !allowed { return Ok(JsValue::UNDEFINED); }
    let target = crate::frames::FrameTask::of(h, target_ctx);
    h.timers.posted.post(target, payload, source_o.to_string(), source_ctx);
    Ok(JsValue::UNDEFINED)
}

/// The top-level window on a desktop Mac screen (CSSOM View `Window` and `Screen` geometry): the
/// browser's toolbar above the viewport, the window at `WINDOW_LEFT` just under the menu bar, and a
/// dock below. The screen is at least 1440×900 and grows with the window, whose outer box always
/// lies within the screen's available area.
pub(crate) fn metric(cx: &mut JsContext, key: &str) -> JsResult<JsValue> {
    const TOOLBAR: f64 = 88.;
    const MENU_BAR: f64 = 25.;
    const DOCK: f64 = 70.;
    const WINDOW_LEFT: f64 = 24.;
    let (_, h) = host_parts(cx)?;
    let (outer_width, outer_height) = (f64::from(h.viewport.width), f64::from(h.viewport.height) + TOOLBAR);
    let width = (WINDOW_LEFT + outer_width).max(1440.);
    let height = (MENU_BAR + outer_height + DOCK).max(900.);
    let scroll = h.paint_tree.viewport_scroll;
    Ok(JsValue::number(match key {
        "width" | "availWidth" => width, "height" => height, "availLeft" => 0., "availTop" => MENU_BAR,
        "availHeight" => height - MENU_BAR - DOCK, "outerWidth" => outer_width, "outerHeight" => outer_height,
        "screenX" | "screenLeft" => WINDOW_LEFT, "screenY" | "screenTop" => MENU_BAR, "pageXOffset" => f64::from(scroll.x), _ => f64::from(scroll.y),
    }))
}

#[derive(Clone, Copy, PartialEq)]
enum Lookup { Forms, Scripts, Images, Applets, Links, Embeds, Anchors, All, Tag, Class, Name, Elements, FieldsetElements }

/// The elements under `t` (`document.forms`, `getElementsBy*`, `form.elements`), in document order.
fn elements_by(cx: &mut JsContext, t: JsValue, lookup: Lookup, query: &str) -> JsResult<JsValue> {
    let (vm, h, root) = node_parts(cx, t)?;
    use crate::collections_js::{query_collection, wrap_collection, wrap_html_all_collection, LiveCollection, LiveCollectionKind};
    if !matches!(lookup, Lookup::Tag | Lookup::Class | Lookup::Elements | Lookup::FieldsetElements)
        && !h.page.dom.node(root).is_some_and(|node| node.is_document()) {
        return Err(vm.type_error("Expected Document"));
    }
    let kind = match lookup {
        Lookup::Forms => LiveCollectionKind::Forms,
        Lookup::Scripts => LiveCollectionKind::Scripts,
        Lookup::Images => LiveCollectionKind::Images,
        Lookup::Applets => LiveCollectionKind::Applets,
        Lookup::Links => LiveCollectionKind::Links,
        Lookup::Embeds => LiveCollectionKind::Embeds,
        Lookup::Anchors => LiveCollectionKind::Anchors,
        Lookup::All => LiveCollectionKind::All,
        Lookup::Tag => LiveCollectionKind::Tag {
            query: query.to_owned(),
            html: !h.documents.xml.contains(&h.owner_document(root)),
        },
        Lookup::Class => LiveCollectionKind::Class(query.split(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')).filter(|s| !s.is_empty()).map(str::to_owned).collect()),
        Lookup::Elements => LiveCollectionKind::Elements,
        Lookup::FieldsetElements => LiveCollectionKind::FieldsetElements,
        Lookup::Name => return Ok(crate::collections_js::wrap_live_nodelist(vm, h, LiveCollection { root, kind: LiveCollectionKind::Name(query.to_owned()) })),
    };
    if let Some(slot) = kind.cache_slot() {
        if let Some(&obj) = h.cached_collections.get(&(root, slot)) {
            return Ok(JsValue::from_obj(obj));
        }
        let v = if matches!(kind, LiveCollectionKind::All) {
            wrap_html_all_collection(vm, h, root)
        } else {
            wrap_collection(vm, h, LiveCollection { root, kind })
        };
        if let Some(obj) = v.as_obj() { h.cached_collections.insert((root, slot), obj); }
        return Ok(v);
    }
    Ok(query_collection(vm, h, root, kind))
}

fn elements_by_ns(cx: &mut JsContext, t: JsValue, ns: &str, local: &str) -> JsResult<JsValue> {
    let (vm, h, root) = node_parts(cx, t)?;
    use crate::collections_js::{query_collection, LiveCollectionKind};
    let kind = LiveCollectionKind::TagNs { ns: ns.to_owned(), local: local.to_owned() };
    Ok(query_collection(vm, h, root, kind))
}

/// The listed form-associated elements: what `form.elements` holds and `.form` is read on.
pub(crate) fn is_listed(e: &makepad_web_dom::ElementData) -> bool {
    e.form_associated || e.ns == Namespace::Html && matches!(e.tag.as_str(), "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea")
}

fn is_form(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    let n = h.node(vm, t, HostClass::Node)?;
    if !h.page.dom.is_element(n, Namespace::Html, "form") { return Err(vm.type_error("Not an HTMLFormElement")); }
    Ok(n)
}

fn install_forms(vm: &mut Vm, h: &WebHost) {
    let el = h.bootstrap_root_proto("HTMLFormElement");
    method(vm, el, "submit", 0, |cx, t, _| {
        let form = with_host(cx, |vm, h| is_form(vm, h, t))?;
        submit(cx, form, None, false)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, el, "requestSubmit", 0, |cx, t, a| {
        let submitter = arg(a, 0);
        let (form, submitter) = with_host(cx, |vm, h| {
            let form = is_form(vm, h, t)?;
            if submitter.is_nullish() { return Ok((form, None)); }
            let s = h.node(vm, submitter, HostClass::Node)?;
            if !h.page.dom.element_data(s).is_some_and(is_submit_button) {
                return Err(vm.type_error("The submitter is not a submit button"));
            }
            if form_owner(&h.page.dom, h.page.doc, s) != Some(form) {
                return Err(h.dom_exception(vm, "NotFoundError", "The submitter is not owned by this form"));
            }
            Ok((form, Some(s)))
        })?;
        submit(cx, form, submitter, true)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, el, "reset", 0, |cx, t, _| {
        let form = with_host(cx, |vm, h| is_form(vm, h, t))?;
        reset_with_event(cx, form)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, h.bootstrap_root_proto("HTMLElement"), "click", 0, click);
    accessor(vm, el, "elements", Some(|cx, t, _| {
        if with_host(cx, |vm, h| is_form(vm, h, t)).is_err() { return Ok(JsValue::UNDEFINED); }
        elements_by(cx, t, Lookup::Elements, "")
    }), None);
    accessor(vm, h.bootstrap_root_proto("HTMLFieldSetElement"), "elements", Some(|cx, t, _| elements_by(cx, t, Lookup::FieldsetElements, "")), None);
    for name in ["HTMLInputElement", "HTMLButtonElement", "HTMLSelectElement", "HTMLTextAreaElement",
                 "HTMLFieldSetElement", "HTMLObjectElement", "HTMLOutputElement"] {
        let Some(control) = h.try_bootstrap_root_proto(name) else { continue };
        accessor(vm, control, "form", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        if !h.page.dom.element_data(n).is_some_and(is_listed) { return Ok(JsValue::UNDEFINED); }
        Ok(form_owner(&h.page.dom, h.page.doc, n).map_or(JsValue::NULL, |f| h.wrap_node(vm, f)))
    })), None);
    }
    macro_rules! form_attr {
        ($($key:literal),*) => { $(accessor(vm, el, $key, Some(|cx, t, _| form_attr(cx, t, $key, None)),
            Some(|cx, t, a| form_attr(cx, t, $key, Some(arg(a, 0)))));)* };
    }
    form_attr!("action", "method", "enctype");
}

/// `form.action` / `.method` / `.enctype`: reflected and normalised on a
/// form; on any other element a plain property.
fn form_attr(cx: &mut JsContext, t: JsValue, key: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    let form = with_host(cx, |vm, h| Ok(is_form(vm, h, t).is_ok().then(|| { let element = h.proto(vm, "Element"); own(vm, element, "setAttribute") })))?;
    match (form, set) {
        (None, None) => Ok(JsValue::UNDEFINED),
        (None, Some(value)) => {
            let obj = t.as_obj().ok_or_else(|| cx.vm.type_error("Illegal invocation"))?;
            field(cx.vm, obj, key, value);
            Ok(JsValue::UNDEFINED)
        }
        (Some(set_attribute), Some(value)) => {
            let name = cx.vm.new_string(key);
            cx.call(set_attribute, t, &[name, value])?;
            Ok(JsValue::UNDEFINED)
        }
        (Some(_), None) => with_dom_node(cx, t, |vm, h, n| {
            let raw = h.page.dom.get_attr(n, key).map(|v| v.trim().to_ascii_lowercase());
            let text = match (key, raw.as_deref()) {
                ("action", _) => match h.page.dom.get_attr(n, "action").map(str::trim).filter(|a| !a.is_empty()) {
                    Some(a) => Url::parse_with_base(a, &h.document_base(h.owner_document(n))).map_or_else(|_| a.to_string(), |u| u.to_string()),
                    None => h.document_url(h.owner_document(n)).to_string(),
                },
                ("method", Some(m @ ("post" | "dialog"))) => m.to_string(),
                ("method", _) => "get".into(),
                ("enctype", Some(e @ ("multipart/form-data" | "text/plain"))) => e.to_string(),
                _ => "application/x-www-form-urlencoded".into(),
            };
            Ok(vm.new_string(&text))
        }),
    }
}

/// Submits `form`, with its `submit` event where `event` is asked for: what it holds now is sent
/// once the script's turn ends.
pub(crate) fn submit(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>, event: bool) -> JsResult<()> {
    let Some(entries) = crate::form_entries::begin_submission(cx, form, submitter, event)? else { return Ok(()) };
    let (_, h) = host_parts(cx)?;
    // Dangling markup: a control the document's end closed blocks its form.
    if event && crate::interaction::has_control_closed_by_eof(&h.page.dom, form) { return Ok(()); }
    let user_activated = h.consume_user_activation();
    PendingFormSubmit { form, submitter, entries, user_activated }.plan(&mut h.page.pending_form_submits);
    Ok(())
}

pub(crate) fn reset_with_event(cx: &mut JsContext, form: NodeId) -> JsResult<()> {
    if fire_simple(cx, form, "reset", true)? {
        with_host(cx, |_, h| { reset_form_node(h, form); Ok(()) })?;
        crate::html_controls::reset_outputs(cx, form)?;
        crate::custom_elements_js::drain_reactions(cx)?;
    }
    Ok(())
}

/// A plain bubbling `Event` of `kind` at `node`; false when cancelled.
pub(crate) fn fire_simple(cx: &mut JsContext, node: NodeId, kind: &str, cancelable: bool) -> JsResult<bool> {
    fire_at(cx, node, "Event", kind, true, cancelable)
}

pub(crate) fn fire_at(cx: &mut JsContext, node: NodeId, class: &str, kind: &str, bubbles: bool, cancelable: bool) -> JsResult<bool> {
    let (target, event) = with_host(cx, |vm, h| {
        let target = h.wrap_node(vm, node);
        let mut live = LiveEvent::new(kind, bubbles, cancelable, JsValue::NULL);
        if kind == "click" { live.trusted = false; }
        let (_, event) = h.new_event(vm, class, live);
        if class == "MouseEvent" {
            for key in ["clientX", "clientY", "screenX", "screenY", "button", "buttons"] {
                field(vm, event.as_obj().unwrap(), key, JsValue::number(0.));
            }
            field(vm, event.as_obj().unwrap(), "detail", JsValue::number(1.));
        }
        Ok((target, event))
    })?;
    dispatch(cx, target, event)
}

/// `element.click()`: a synthetic `click` whose activation behavior runs inside
/// `events_js::dispatch` per WHATWG DOM §2.9.
pub(crate) fn click(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let node = with_dom_node(cx, t, |vm, h, n| {
        if !crate::html_interfaces::implements(h, n, "HTMLElement") { return Err(vm.type_error("Expected HTMLElement")); }
        let dom = &h.page.dom;
        let control = dom.element_data(n).is_some_and(|e| is_listed(e) && e.tag != "object" && e.tag != "output");
        if control && is_disabled(dom, n) { return Ok(None); }
        Ok(h.events.click_in_progress.insert(n).then_some(n))
    })?;
    let Some(node) = node else { return Ok(JsValue::UNDEFINED) };
    let result = fire_at(cx, node, "MouseEvent", "click", true, true);
    host_parts(cx)?.1.events.click_in_progress.remove(&node);
    result.map(|_| JsValue::UNDEFINED)
}

fn clone_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", message)))
}
const MAX_CLONE_NODES: usize = 65_536;
const MAX_CLONE_DEPTH: usize = 128;

#[derive(Default)]
struct Serializer {
    seen: HashMap<ObjId, JsValue>,
}
impl Serializer {
    fn remember(&mut self, cx: &mut JsContext, src: ObjId, dest: ObjId) -> JsValue {
        // A getter can remove either side of an edge while serialization is running.
        cx.root(JsValue::from_obj(src));
        let copy = cx.root(JsValue::from_obj(dest));
        self.seen.insert(src, copy);
        copy
    }
    fn copy(&mut self, cx: &mut JsContext, value: JsValue, depth: usize) -> JsResult<JsValue> {
        cx.vm.tick()?;
        if value.is_symbol() {
            return clone_error(cx, "Cannot clone a Symbol");
        }
        let Some(src) = value.as_obj() else { return Ok(value) };
        if let Some(copy) = self.seen.get(&src) {
            return Ok(*copy);
        }
        if depth > MAX_CLONE_DEPTH || self.seen.len() >= MAX_CLONE_NODES {
            return clone_error(cx, "Structured clone exceeds the object graph limit");
        }
        if src == cx.vm.global {
            return clone_error(cx, "Cannot clone Window");
        }
        cx.root(value);
        cx.vm.check_alloc(128)?;
        let class = cx.vm.object_class(src);
        if class == ObjectClass::Ordinary {
            if let Some(files) = with_host(cx, |vm, h| Ok(crate::blob_js::file_list_contents(vm, h, value)))? {
                let mut copies = Vec::with_capacity(files.len());
                for file in files { copies.push(self.copy(cx, file, depth + 1)?.as_obj().unwrap()); }
                let list = with_host(cx, |vm, h| Ok(crate::blob_js::file_list(vm, h, &copies)))?;
                return Ok(self.remember(cx, src, list));
            }
            if let Some((kind, values)) = crate::cssom_extra::geometry::serialize(cx, src)? {
                let copy = crate::cssom_extra::geometry::deserialize(cx, kind, &values)?;
                let Some(copy) = copy.as_obj() else { return clone_error(cx, "Cannot clone this geometry object") };
                return Ok(self.remember(cx, src, copy));
            }
        }
        if matches!(class, ObjectClass::DataView | ObjectClass::TypedArray) && !cx.vm.view_range_valid(src) {
            return clone_error(cx, "Cannot clone an out-of-bounds view");
        }
        let r = &cx.vm.realm;
        let dest = match class {
            ObjectClass::Ordinary => cx.vm.alloc_ordinary(Some(r.object_proto)),
            ObjectClass::Array => cx.vm.new_array_with_len(cx.vm.array_len(src).unwrap()),
            ObjectClass::Date => cx.vm.alloc_date(cx.vm.date_value(src).unwrap()),
            ObjectClass::BoxedPrimitive => {
                let v = cx.vm.boxed_primitive(src).unwrap();
                let p = if v.is_bool() {
                    r.boolean_proto
                } else if v.as_number().is_some() {
                    r.number_proto
                } else if v.is_bigint() {
                    r.bigint_proto
                } else if v.as_str_id().is_some() {
                    r.string_proto
                } else {
                    return clone_error(cx, "Cannot clone boxed symbol");
                };
                cx.vm.alloc_boxed_primitive(Some(p), v)
            }
            ObjectClass::RegExp => cx.vm.alloc_regexp(cx.vm.regexp_compiled(src).unwrap().clone()),
            ObjectClass::Error => {
                let name = prop(cx, value, "name")?;
                let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
                let dom = with_host(cx, |vm, h| Ok(vm.object_proto(src).is_some_and(|p| h.is_dom_exception_proto(p))))?;
                let has_message = dom || cx.vm.own_flags(src, Atom::MESSAGE).is_some_and(|f| f.0 & PropFlags::ACCESSOR == 0);
                let message = if has_message {
                    let msg = cx.get_v(value, Atom::MESSAGE)?;
                    cx.to_string(msg)?.to_string()
                } else { String::new() };
                let dest = with_host(cx, |vm, h| {
                    let proto = vm.object_proto(src);
                    if dom {
                        let JsException::Thrown(v) = h.dom_exception(vm, &name, &message) else { unreachable!() };
                        Ok(v.as_obj().unwrap())
                    } else {
                        let p = proto.filter(|p| vm.realm.error_protos.contains(p)).unwrap_or(vm.realm.error_protos[0]);
                        let o = vm.new_error_with_proto(p, &name, &message);
                        if !has_message { vm.delete_own(o, Atom::MESSAGE); }
                        let v = vm.new_string(&name);
                        vm.define_value(o, Atom::NAME, v, PropFlags::HIDDEN);
                        Ok(o)
                    }
                })?;
                let out = self.remember(cx, src, dest);
                if cx.vm.own_flags(src, Atom::CAUSE).is_some() {
                    let cause = cx.get_v(value, Atom::CAUSE)?;
                    let cause = self.copy(cx, cause, depth + 1)?;
                    cx.vm.define_value(dest, Atom::CAUSE, cause, PropFlags::HIDDEN);
                }
                return Ok(out);
            }
            ObjectClass::ArrayBuffer => {
                // A `MediaSourceHandle` wraps an empty buffer and only moves.
                if with_host(cx, |_, h| Ok(crate::html_media::mse_worker::handle_index(h, src).is_some()))? {
                    return clone_error(cx, "A MediaSourceHandle must be transferred");
                }
                if let Some(block) = cx.vm.shared_block(src) {
                    if !with_host(cx, |_, h| Ok(crate::structured_wire::isolated(h)))? {
                        return clone_error(cx, "SharedArrayBuffer requires cross-origin isolation");
                    }
                    cx.vm.check_alloc(block.byte_len())?;
                    cx.vm.wrap_shared_buffer(block)
                } else {
                    let Some(bytes) = cx.vm.array_buffer_bytes(src) else { return clone_error(cx, "Cannot serialize this value") };
                    let len = bytes.len();
                    cx.vm.check_alloc(len)?;
                    let bytes = cx.vm.array_buffer_bytes(src).unwrap().to_vec();
                    let copy = cx.vm.new_array_buffer(bytes);
                    // A resizable buffer's copy is resizable to the same `maxByteLength`.
                    if let Some(max) = cx.vm.array_buffer_max_byte_length(src) { cx.vm.make_array_buffer_resizable(copy, max); }
                    copy
                }
            }
            ObjectClass::DataView => {
                let view = cx.vm.data_view_info(src).unwrap();
                let b = self.copy(cx, JsValue::from_obj(view.buffer), depth + 1)?.as_obj().unwrap();
                let copy = if cx.vm.view_tracks_length(view.buffer, src) {
                    cx.vm.try_alloc_tracking_view(None, b, view.byte_offset)
                } else { cx.vm.try_alloc_data_view(b, view.byte_offset, view.byte_len) };
                match copy {
                    Some(o) => o,
                    None => return clone_error(cx, "Cannot serialize this value"),
                }
            }
            ObjectClass::TypedArray => {
                let view = cx.vm.typed_array_info(src).unwrap();
                let b = self.copy(cx, JsValue::from_obj(view.buffer), depth + 1)?.as_obj().unwrap();
                let copy = if cx.vm.view_tracks_length(view.buffer, src) {
                    cx.vm.try_alloc_tracking_view(Some(view.kind), b, view.byte_offset)
                } else { cx.vm.try_alloc_typed_array(view.kind, b, view.byte_offset, view.len) };
                match copy {
                    Some(o) => o,
                    None => return clone_error(cx, "Cannot serialize this value"),
                }
            }
            ObjectClass::Map => cx.vm.alloc_map(Some(r.collection_protos[0])),
            ObjectClass::Set => cx.vm.alloc_set(Some(r.collection_protos[1])),
            ObjectClass::Host => {
                let key = with_host(cx, |vm, h| Ok(crate::subtle_js::serialize_key(vm, h, value)))?;
                if let Some(key) = key {
                    let out = with_host(cx, |vm, h| crate::subtle_js::deserialize_key(vm, h, &key))?;
                    return Ok(self.remember(cx, src, out.as_obj().unwrap()));
                }
                #[cfg(feature = "wasm")]
                if let Some(out) = with_host(cx, |vm, h| Ok(h.sub.wasm.module(vm, value).map(|module| {
                    let id = h.fresh_id() as usize;
                    h.sub.wasm.alloc_module(vm, id, module)
                })))? { return Ok(self.remember(cx, src, out)); }
                if let Some((data, width, height, space)) = crate::structured_wire::image_parts(&cx.vm, value) {
                    let float = data.as_obj().and_then(|d| cx.vm.typed_array_info(d))
                        .is_some_and(|i| i.kind == makepad_js::object::TypedArrayKind::Float16);
                    let data = self.copy(cx, data, depth + 1)?;
                    let out = with_host(cx, |vm, h| {
                        if h.try_proto(vm, "ImageData").is_none() {
                            return Err(h.dom_exception(vm, "DataCloneError", "ImageData is not available in this context"));
                        }
                        Ok(crate::structured_wire::image_wrapper(vm, h, width, height, data, space, float))
                    })?;
                    return Ok(self.remember(cx, src, out.as_obj().unwrap()));
                }
                match with_host(cx, |vm, h| Ok(crate::offscreen_js::bitmap_pixels(vm, h, value)))? {
                    Some(Ok(pixels)) => {
                        cx.vm.check_alloc(pixels.2.len())?;
                        let out = with_host(cx, |vm, h| {
                            let wide = crate::webcodecs_js::bitmap_wide(vm, h, value);
                            let copy = crate::offscreen_js::bitmap_from_pixels(vm, h, pixels)
                                .ok_or_else(|| h.dom_exception(vm, "DataCloneError", "ImageBitmap is not available in this context"))?;
                            if let Some(wide) = wide { crate::webcodecs_js::set_bitmap_wide(vm, h, copy, wide); }
                            copy.as_obj().ok_or_else(|| vm.type_error("Corrupt ImageBitmap"))
                        })?;
                        return Ok(self.remember(cx, src, out));
                    }
                    Some(Err(why)) => return clone_error(cx, why),
                    None => {}
                }
                let data = with_host(cx, |vm, h| {
                    Ok(h.try_id(vm, value, HostClass::Blob).map(|id| h.host_blobs[&id].clone()))
                })?;
                let Some(data) = data else { return clone_error(cx, "Cannot clone this host object") };
                let out = with_host(cx, |vm, h| Ok(blob_js::alloc_blob(vm, h, data)))?;
                return Ok(self.remember(cx, src, out.as_obj().unwrap()));
            }
            _ => return clone_error(cx, "Cannot serialize this value"),
        };
        let out = self.remember(cx, src, dest);
        match class {
            ObjectClass::Map | ObjectClass::Set => {
                let size = cx.vm.collection_size(src).unwrap();
                cx.vm.check_alloc(size.saturating_mul(16))?;
                let is_map = class == ObjectClass::Map;
                let entries: Vec<_> = cx.vm.collection_entries(src).unwrap().iter().flatten().copied().collect();
                for &(k, v) in &entries {
                    cx.root(k);
                    cx.root(v);
                }
                let add = with_host(cx, |vm, h| {
                    let funcs = h.realm_intrinsics(vm);
                    Ok(JsValue::from_obj(if is_map { funcs.map_set } else { funcs.set_add }))
                })?;
                for (k, v) in entries {
                    let key = self.copy(cx, k, depth + 1)?;
                    if is_map {
                        let val = self.copy(cx, v, depth + 1)?;
                        cx.call(add, out, &[key, val])?;
                    } else {
                        cx.call(add, out, &[key])?;
                    }
                }
            }
            ObjectClass::Ordinary | ObjectClass::Array => {
                let keys = cx.vm.own_keys(src);
                cx.root_atoms(&keys);
                for key in keys {
                    cx.vm.tick()?;
                    if cx.vm.atoms.is_symbol(key)
                        || cx.vm.atoms.is_private(key)
                        || !cx.vm.own_flags(src, key).is_some_and(|p| p.enumerable())
                    {
                        continue;
                    }
                    let v = cx.get_v(value, key)?;
                    let v = self.copy(cx, v, depth + 1)?;
                    cx.vm.define_value(dest, key, v, PropFlags::DEFAULT);
                }
            }
            _ => {}
        }
        Ok(out)
    }
}
/// The local copy path never transfers ownership. Explicit transfer lists
/// go through structured_wire, including an explicitly empty list.
pub(crate) fn structured_clone_value(cx: &mut JsContext, value: JsValue) -> JsResult<JsValue> {
    cx.with_temp_roots(|cx| {
        cx.root(value);
        Serializer::default().copy(cx, value, 0)
    })
}

impl WebHost {
    pub(crate) fn document_referrer_policy(&self, doc: NodeId) -> makepad_web_net::ReferrerPolicy {
        self.frames.frame_of_doc(doc).and_then(|f| self.frames.by_iframe.get(&f))
            .map_or(self.page.referrer_policy, |f| f.referrer_policy)
    }

    pub(crate) fn frame_referrer_source(&self, iframe: Option<NodeId>, doc: NodeId) -> (Option<Url>, makepad_web_net::ReferrerPolicy) {
        let policy = iframe.and_then(|n| self.page.dom.get_attr(n, "referrerpolicy"))
            .and_then(makepad_web_net::ReferrerPolicy::parse_token).unwrap_or_else(|| self.document_referrer_policy(doc));
        (self.document_referrer_url(doc), policy)
    }
}
