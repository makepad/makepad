//! Structured serialization within a realm, the web collection iterator
//! bindings, and the browser's identity and form surface: `navigator`,
//! `screen`, window and document properties, form submission from script,
//! `element.click()` and `Intl.DateTimeFormat`.
//!
//! Cost: the identity values are read on access; `document.forms`, the
//! `getElementsBy*` lookups and `form.elements` walk the document once per call.
use crate::blob_js;
use crate::dom_adapter::{is_disabled, is_link};
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_worker::BeaconJob;
use crate::interaction::{fire_submit_event, form_owner, is_submit_button, labelled_control, pick_radio, reset_form_node, set_checked};
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostAction, HostClass, WebHost};
use crate::page::PendingFormSubmit;
use crate::tree_build::input_type;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::{is_potentially_trustworthy, RequestMode, Url};
use makepad_js::error::JsResult;
use makepad_js::object::{ObjectKind, PropFlags};
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, ObjId};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy)]
pub(crate) enum PairKind {
    Entries,
    Keys,
    Values,
}
pub(crate) struct PairIteratorState {
    pairs: Vec<(String, JsValue)>,
    index: usize,
    kind: PairKind,
}
impl PairIteratorState {
    pub fn trace(&self, tr: &mut GcTracer) {
        for (_, v) in &self.pairs[self.index..] {
            tr.mark_value(*v);
        }
    }
}

fn pairs(vm: &mut Vm, h: &mut WebHost, t: JsValue, class: HostClass) -> JsResult<Vec<(String, JsValue)>> {
    let id = h.receiver_id(vm, t, class)?;
    match class {
        HostClass::UrlSearchParams => {
            vm.check_alloc(h.host_params[&id].0.len().saturating_mul(32))?;
            Ok(h.host_params[&id].0.iter().map(|(k, v)| (k.clone(), vm.new_string(v))).collect())
        }
        HostClass::Headers => {
            let mut merged = BTreeMap::<String, String>::new();
            for (k, v) in &h.host_headers[&id].list {
                vm.tick()?;
                merged
                    .entry(k.clone())
                    .and_modify(|s| {
                        s.push_str(", ");
                        s.push_str(v);
                    })
                    .or_insert_with(|| v.clone());
            }
            Ok(merged.into_iter().map(|(k, v)| (k, vm.new_string(&v))).collect())
        }
        HostClass::FormData => blob_js::pair_values(vm, h, t),
        _ => unreachable!(),
    }
}
pub(crate) fn new_pair_iterator(
    vm: &mut Vm,
    h: &mut WebHost,
    pairs: Vec<(String, JsValue)>,
    kind: PairKind,
) -> JsValue {
    let id = h.fresh_id();
    h.host_iters.insert(id, PairIteratorState { pairs, index: 0, kind });
    h.alloc(vm, HostClass::PairIterator, id, vec![])
}
fn iterator(cx: &mut JsContext, t: JsValue, class: HostClass, kind: PairKind) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let pairs = pairs(vm, h, t, class)?;
        Ok(new_pair_iterator(vm, h, pairs, kind))
    })
}
fn for_each(cx: &mut JsContext, t: JsValue, a: &[JsValue], class: HostClass) -> JsResult<JsValue> {
    let cb = arg(a, 0);
    if !cx.vm.is_callable(cb) {
        return Err(cx.vm.type_error("Expected a callback"));
    }
    let list = with_host(cx, |vm, h| pairs(vm, h, t, class))?;
    for (_, v) in &list {
        cx.root(*v);
    }
    for (key, v) in list {
        cx.vm.tick()?;
        let k = cx.vm.new_string(&key);
        cx.call(cb, arg(a, 1), &[v, k, t])?;
    }
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    method(vm, vm.global, "structuredClone", 1, |cx, _, a| {
        if a.is_empty() {
            return Err(cx.vm.type_error("Expected a value"));
        }
        let options = arg(a, 1);
        let transfer = if options.is_nullish() { JsValue::UNDEFINED } else { prop(cx, options, "transfer")? };
        structured_clone_value(cx, a[0], transfer)
    });
    method(vm, h.protos["PairIterator"], "next", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::PairIterator)?;
            let iter = h.host_iters.get_mut(&id).unwrap();
            let item = iter.pairs.get(iter.index);
            let done = item.is_none();
            let value = if let Some((key, value)) = item {
                iter.index += 1;
                match iter.kind {
                    PairKind::Values => *value,
                    PairKind::Keys => vm.new_string(key),
                    PairKind::Entries => {
                        let key = vm.new_string(key);
                        JsValue::from_obj(vm.new_array(vec![key, *value]))
                    }
                }
            } else {
                JsValue::UNDEFINED
            };
            let result = vm.new_object();
            field(vm, result, "value", value);
            field(vm, result, "done", JsValue::from_bool(done));
            Ok(JsValue::from_obj(result))
        })
    });
    macro_rules! collection {
        ($name:literal,$class:ident) => {{
            let p = h.protos[$name];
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
    install_navigator(vm, h);
    install_window_and_document(vm, h);
    install_forms(vm, h);
    install_intl(vm);
}

/// An interface object whose constructor throws, as `Navigator` and `Screen` are.
fn interface(vm: &mut Vm, name: &str) -> ObjId {
    let proto = vm.new_object();
    let ctor = vm.new_native_fn(name, 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    let key = vm.atoms.intern("constructor");
    vm.define_value(proto, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    proto
}

fn strings(vm: &mut Vm, obj: ObjId, pairs: &[(&str, &str)]) {
    for &(key, value) in pairs {
        let value = vm.new_string(value);
        field(vm, obj, key, value);
    }
}

/// The language tags of an `Accept-Language` value, best first.
fn languages(accept_language: &str) -> Vec<&str> {
    accept_language.split(',').filter_map(|t| t.split(';').next()).map(str::trim).filter(|t| !t.is_empty()).collect()
}

fn install_navigator(vm: &mut Vm, h: &WebHost) {
    let proto = interface(vm, "Navigator");
    let ua = &h.config.user_agent;
    let langs = languages(&h.config.accept_language);
    strings(vm, proto, &[
        ("userAgent", ua.as_str()), ("appVersion", ua.strip_prefix("Mozilla/").unwrap_or(ua)),
        ("vendor", "Apple Computer, Inc."), ("vendorSub", ""), ("platform", "MacIntel"), ("appName", "Netscape"),
        ("appCodeName", "Mozilla"), ("product", "Gecko"), ("productSub", "20030107"),
        ("language", langs.first().copied().unwrap_or("en-US")),
    ]);
    let tags = langs.iter().map(|l| vm.new_string(l)).collect();
    let tags = vm.new_array(tags);
    field(vm, proto, "languages", JsValue::from_obj(tags));
    for (key, on) in [("cookieEnabled", true), ("onLine", true), ("webdriver", false), ("pdfViewerEnabled", true)] {
        field(vm, proto, key, JsValue::from_bool(on));
    }
    field(vm, proto, "maxTouchPoints", JsValue::number(0.));
    field(vm, proto, "hardwareConcurrency", JsValue::number(8.));
    for key in ["plugins", "mimeTypes"] {
        let empty = vm.new_array(vec![]);
        field(vm, proto, key, JsValue::from_obj(empty));
    }
    method(vm, proto, "javaEnabled", 0, |_, _, _| Ok(JsValue::FALSE));
    method(vm, proto, "sendBeacon", 1, send_beacon);
    let navigator = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    field(vm, vm.global, "navigator", JsValue::from_obj(navigator));
}

/// `navigator.sendBeacon`: queues a POST that outlives the document; false
/// for a URL that is not http(s) or a body over 64 KiB.
fn send_beacon(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("sendBeacon: 1 argument required")); }
    let text = cx.to_string(arg(a, 0))?;
    let mut headers = Vec::new();
    let (body, _) = blob_js::body_from_js(cx, arg(a, 1), &mut headers)?;
    with_host(cx, |vm, h| {
        let url = Url::parse_with_base(&text, &h.page.base).map_err(|_| vm.type_error("Invalid URL"))?;
        if !matches!(url.scheme(), "http" | "https") || body.len() > 65_536 {
            return Ok(JsValue::FALSE);
        }
        let essence = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
        let safelisted = essence.as_deref().is_none_or(|e| {
            matches!(e, "text/plain" | "application/x-www-form-urlencoded" | "multipart/form-data")
        });
        let job = BeaconJob {
            url, origin: h.page.origin.clone(), referrer: Some(h.page.url.clone()),
            referrer_policy: h.page.referrer_policy, headers, body,
            mode: if safelisted { RequestMode::NoCors } else { RequestMode::Cors },
        };
        Ok(JsValue::from_bool(h.worker.submit_beacon(job)))
    })
}

fn install_window_and_document(vm: &mut Vm, h: &WebHost) {
    let screen = interface(vm, "Screen");
    macro_rules! live {
        ($obj:expr, $($key:literal),*) => { $(accessor(vm, $obj, $key, Some(|cx, _, _| metric(cx, $key)), None);)* };
    }
    live!(screen, "width", "height", "availWidth", "availHeight");
    for (key, value) in [("availLeft", 0.), ("availTop", 25.), ("colorDepth", 24.), ("pixelDepth", 24.)] {
        field(vm, screen, key, JsValue::number(value));
    }
    let orientation = vm.new_object();
    strings(vm, orientation, &[("type", "landscape-primary")]);
    field(vm, orientation, "angle", JsValue::number(0.));
    field(vm, screen, "orientation", JsValue::from_obj(orientation));
    let screen = vm.alloc_object(Some(screen), ObjectKind::Ordinary);
    field(vm, vm.global, "screen", JsValue::from_obj(screen));

    let global = vm.global;
    for key in ["top", "parent", "frames"] {
        field(vm, global, key, JsValue::from_obj(global));
    }
    for key in ["screenX", "screenY", "screenLeft", "screenTop"] {
        field(vm, global, key, JsValue::number(0.));
    }
    let win = h.protos["Window"];
    method(vm, win, "open", 0, crate::session::navigation::window_open);
    live!(win, "outerWidth", "outerHeight", "pageXOffset", "pageYOffset");
    let origin = h.page.origin.to_string();
    strings(vm, global, &[("origin", origin.as_str())]);
    let secure = is_potentially_trustworthy(&h.page.url) || h.page.is_file;
    field(vm, global, "isSecureContext", JsValue::from_bool(secure));

    let doc = h.protos["Document"];
    strings(vm, doc, &[("visibilityState", "visible")]);
    accessor(vm, doc, "compatMode", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.node(vm, t, HostClass::Node)?;
        let quirks = h.page.dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks;
        Ok(vm.new_string(if quirks { "BackCompat" } else { "CSS1Compat" }))
    })), None);
    field(vm, doc, "hidden", JsValue::FALSE);
    method(vm, doc, "hasFocus", 0, |_, _, _| Ok(JsValue::TRUE));
    accessor(vm, doc, "referrer", Some(|cx, _, _| with_host(cx, |vm, h| Ok(vm.new_string(h.page.referrer.as_deref().unwrap_or(""))))), None);
    for key in ["characterSet", "charset", "inputEncoding"] {
        accessor(vm, doc, key, Some(|cx, t, _| with_host(cx, |vm, h| { let n=h.document_receiver(vm,t)?;Ok(vm.new_string(if n==h.page.doc {h.page.charset_name} else {"UTF-8"})) })), None);
    }
    accessor(vm, doc, "domain", Some(|cx, _, _| with_host(cx, |vm, h| {
        let host = h.page.url.host().map(ToString::to_string).unwrap_or_default();
        Ok(vm.new_string(&host))
    })), None);
    accessor(vm, doc, "location", Some(|cx, t, _| with_host(cx, |vm, h| {let n=h.document_receiver(vm,t)?; Ok(if n==h.page.doc {h.location.map_or(JsValue::NULL, JsValue::from_obj)}else{JsValue::NULL})})),
        Some(|cx, t, a| {
            let (location, assign) = with_host(cx, |vm, h| {
                let doc=h.document_receiver(vm,t)?;
                Ok((h.location.filter(|_|doc==h.page.doc), own(vm, h.protos["Location"], "assign")))
            })?;
            let Some(location) = location else { return Ok(JsValue::UNDEFINED) };
            cx.call(assign, JsValue::from_obj(location), &[arg(a, 0)])?;
            Ok(JsValue::UNDEFINED)
        }));
    accessor(vm, doc, "forms", Some(|cx, t, _| elements_by(cx, t, Lookup::Forms, "")), None);
    for p in [doc, h.protos["Element"]] {
        method(vm, p, "getElementsByTagName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Tag, &s) });
        method(vm, p, "getElementsByClassName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Class, &s) });
    }
    method(vm, doc, "getElementsByName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Name, &s) });
}

fn metric(cx: &mut JsContext, key: &str) -> JsResult<JsValue> {
    with_host(cx, |_, h| {
        let (vw, vh) = (f64::from(h.viewport.width), f64::from(h.viewport.height));
        let (width, height) = (vw.max(1440.), vh.max(900.));
        let scroll = h.paint_tree.viewport_scroll;
        Ok(JsValue::number(match key {
            "width" | "availWidth" => width, "height" => height, "availHeight" => (height - 25.).max(vh),
            "outerWidth" => vw, "outerHeight" => vh, "pageXOffset" => f64::from(scroll.x), _ => f64::from(scroll.y),
        }))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Lookup { Forms, Tag, Class, Name, Elements }

/// The elements under `t` (`document.forms`, `getElementsBy*`, `form.elements`), in document order.
fn elements_by(cx: &mut JsContext, t: JsValue, lookup: Lookup, query: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let root = h.node(vm, t, HostClass::Node)?;
        let (dom, doc) = (&h.page.dom, h.page.doc);
        let html = !h.documents.xml.contains(&h.owner_document(root));
        let lower = query.to_ascii_lowercase();
        let classes: Vec<&str> = query.split_ascii_whitespace().collect();
        let (scope, form) = if lookup == Lookup::Elements { (crate::js_host::arena_root(dom, root), Some(root)) } else { (root, None) };
        let nodes: Vec<NodeId> = dom.descendants(scope).filter(|&n| n != scope).filter(|&n| {
            let Some(e) = dom.element_data(n) else { return false };
            match lookup {
                Lookup::Forms => e.is_html("form"),
                Lookup::Tag => {
                    let needle = if html && e.ns==Namespace::Html {lower.as_str()}else{query};
                    query=="*" || match h.documents.names.get(&n).and_then(|(_,p)|p.as_deref()) {
                        Some(prefix) => needle.strip_prefix(prefix).and_then(|s|s.strip_prefix(':'))==Some(e.tag.as_str()),
                        None => e.tag==needle,
                    }
                },
                Lookup::Class => !classes.is_empty() && e.attr("class").is_some_and(|c| {
                    let own: Vec<&str> = c.split_ascii_whitespace().collect();
                    classes.iter().all(|k| own.contains(k))
                }),
                Lookup::Name => e.attr("name") == Some(query),
                Lookup::Elements => is_listed(e) && !(e.is_html("input") && input_type(e) == "image")
                    && form_owner(dom, doc, n) == form,
            }
        }).collect();
        let names: Vec<Vec<String>> = nodes.iter().map(|&n| ["id", "name"].iter()
            .filter_map(|k| dom.get_attr(n, k).filter(|v| !v.is_empty()).map(str::to_owned)).collect()).collect();
        let items: Vec<JsValue> = nodes.into_iter().map(|n| h.wrap_node(vm, n)).collect();
        let list = vm.new_array(items.clone());
        if lookup == Lookup::Elements {
            // `form.elements.q`: the first control with that id or name.
            for (keys, item) in names.into_iter().zip(items) {
                for name in keys.into_iter().filter(|n| n.parse::<u32>().is_err() && n != "length") {
                    if own(vm, list, &name).is_undefined() { field(vm, list, &name, item); }
                }
            }
        }
        Ok(JsValue::from_obj(list))
    })
}

/// The listed form-associated elements: what `form.elements` holds and `.form` is read on.
fn is_listed(e: &makepad_web_dom::ElementData) -> bool {
    e.ns == Namespace::Html && matches!(e.tag.as_str(), "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea")
}

fn is_form(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    let n = h.node(vm, t, HostClass::Node)?;
    if !h.page.dom.is_element(n, Namespace::Html, "form") { return Err(vm.type_error("Not an HTMLFormElement")); }
    Ok(n)
}

fn install_forms(vm: &mut Vm, h: &WebHost) {
    let el = h.protos["HTMLElement"];
    method(vm, el, "submit", 0, |cx, t, _| with_host(cx, |vm, h| {
        let form = is_form(vm, h, t)?;
        let user_activated = h.event_dispatch_depth > 0;
        h.page.pending_form_submit = Some(PendingFormSubmit { form, submitter: None, user_activated });
        Ok(JsValue::UNDEFINED)
    }));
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
        submit_with_event(cx, form, submitter)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, el, "reset", 0, |cx, t, _| {
        let form = with_host(cx, |vm, h| is_form(vm, h, t))?;
        reset_with_event(cx, form)?;
        Ok(JsValue::UNDEFINED)
    });
    method(vm, el, "click", 0, click);
    accessor(vm, el, "elements", Some(|cx, t, _| {
        if with_host(cx, |vm, h| is_form(vm, h, t)).is_err() { return Ok(JsValue::UNDEFINED); }
        elements_by(cx, t, Lookup::Elements, "")
    }), None);
    accessor(vm, el, "form", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.element_data(n).is_some_and(is_listed) { return Ok(JsValue::UNDEFINED); }
        Ok(form_owner(&h.page.dom, h.page.doc, n).map_or(JsValue::NULL, |f| h.wrap_node(vm, f)))
    })), None);
    macro_rules! form_attr {
        ($($key:literal),*) => { $(accessor(vm, el, $key, Some(|cx, t, _| form_attr(cx, t, $key, None)),
            Some(|cx, t, a| form_attr(cx, t, $key, Some(arg(a, 0)))));)* };
    }
    form_attr!("action", "method", "enctype");
}

/// `form.action` / `.method` / `.enctype`: reflected and normalised on a
/// form; on any other element a plain property.
fn form_attr(cx: &mut JsContext, t: JsValue, key: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    let form = with_host(cx, |vm, h| Ok(is_form(vm, h, t).is_ok().then(|| own(vm, h.protos["Element"], "setAttribute"))))?;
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
        (Some(_), None) => with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let raw = h.page.dom.get_attr(n, key).map(|v| v.trim().to_ascii_lowercase());
            let text = match (key, raw.as_deref()) {
                ("action", _) => match h.page.dom.get_attr(n, "action").map(str::trim).filter(|a| !a.is_empty()) {
                    Some(a) => Url::parse_with_base(a, &h.page.base).map_or_else(|_| a.to_string(), |u| u.to_string()),
                    None => h.page.url.to_string(),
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

/// Fires `submit` with its `submitter`; unless cancelled, the form is sent
/// once the script's turn ends.
fn submit_with_event(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
    let mark = cx.root_mark();
    let (target, event) = with_host(cx, |vm, h| fire_submit_event(vm, h, form, submitter))?;
    cx.root(target);
    cx.root(event);
    let allowed = dispatch(cx, target, event);
    cx.root_reset(mark);
    if allowed? {
        with_host(cx, |_, h| {
            let user_activated = h.event_dispatch_depth > 0;
            h.page.pending_form_submit = Some(PendingFormSubmit { form, submitter, user_activated });
            Ok(())
        })?;
    }
    Ok(())
}

fn reset_with_event(cx: &mut JsContext, form: NodeId) -> JsResult<()> {
    if fire_simple(cx, form, "reset", true)? {
        with_host(cx, |_, h| { reset_form_node(h, form); Ok(()) })?;
    }
    Ok(())
}

/// A plain bubbling `Event` of `kind` at `node`; false when cancelled.
fn fire_simple(cx: &mut JsContext, node: NodeId, kind: &str, cancelable: bool) -> JsResult<bool> {
    fire_at(cx, node, "Event", kind, cancelable)
}

fn fire_at(cx: &mut JsContext, node: NodeId, class: &str, kind: &str, cancelable: bool) -> JsResult<bool> {
    let mark = cx.root_mark();
    let (target, event) = with_host(cx, |vm, h| {
        let target = h.wrap_node(vm, node);
        let mut live = LiveEvent::new(kind, true, cancelable, JsValue::NULL);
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
    cx.root(target);
    cx.root(event);
    let allowed = dispatch(cx, target, event);
    cx.root_reset(mark);
    allowed
}

/// `element.click()`: a synthetic `click`, then, unless cancelled, the
/// element's activation behaviour.
fn click(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let node = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let dom = &h.page.dom;
        let control = dom.element_data(n).is_some_and(|e| is_listed(e) && e.tag != "object" && e.tag != "output");
        Ok((dom.element_data(n).is_some() && !(control && is_disabled(dom, n))).then_some(n))
    })?;
    let Some(node) = node else { return Ok(JsValue::UNDEFINED) };
    if fire_at(cx, node, "MouseEvent", "click", true)? {
        activate(cx, node)?;
    }
    Ok(JsValue::UNDEFINED)
}

enum Activation { Label(NodeId), Link(Url), Toggle(bool), Submit(NodeId), Reset(NodeId), None }

fn activate(cx: &mut JsContext, node: NodeId) -> JsResult<()> {
    let action = with_host(cx, |_, h| {
        let (dom, doc) = (&h.page.dom, h.page.doc);
        let Some(e) = dom.element_data(node) else { return Ok(Activation::None) };
        let kind = if e.is_html("input") { input_type(e) } else { String::new() };
        let is_reset = kind == "reset" || (e.is_html("button") && e.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("reset")));
        Ok(if e.is_html("label") {
            labelled_control(dom, doc, node).filter(|&c| c != node).map_or(Activation::None, Activation::Label)
        } else if is_link(e) {
            e.attr("href").and_then(|href| Url::parse_with_base(href, &h.page.base).ok())
                .filter(|u| u.scheme() != "javascript").map_or(Activation::None, Activation::Link)
        } else if kind == "checkbox" {
            Activation::Toggle(false)
        } else if kind == "radio" {
            Activation::Toggle(true)
        } else if is_submit_button(e) {
            form_owner(dom, doc, node).map_or(Activation::None, Activation::Submit)
        } else if is_reset {
            form_owner(dom, doc, node).map_or(Activation::None, Activation::Reset)
        } else {
            Activation::None
        })
    })?;
    match action {
        Activation::Label(control) => {
            let control = with_host(cx, |vm, h| Ok(h.wrap_node(vm, control)))?;
            click(cx, control, &[])?;
        }
        Activation::Link(url) => with_host(cx, |_, h| { h.actions.push(HostAction::LocationNavigate(url, false)); Ok(()) })?,
        Activation::Toggle(radio) => {
            let changed = with_host(cx, |_, h| {
                let was = h.page.dom.element_data(node).is_some_and(crate::dom_adapter::is_checked);
                if radio { pick_radio(h, node) } else { set_checked(h, node, Some(!was)) }
                Ok(!radio || !was)
            })?;
            if changed {
                fire_simple(cx, node, "input", false)?;
                fire_simple(cx, node, "change", false)?;
            }
        }
        Activation::Submit(form) => submit_with_event(cx, form, Some(node))?,
        Activation::Reset(form) => reset_with_event(cx, form)?,
        Activation::None => {}
    }
    Ok(())
}

/// `Intl.DateTimeFormat`, when the engine has no `Intl`: the time zone the
/// host runs in and a numeric `M/D/YYYY` date (in UTC).
fn install_intl(vm: &mut Vm) {
    let global = vm.global;
    let intl = match own(vm, global, "Intl").as_obj() {
        Some(intl) => intl,
        None => {
            let intl = vm.new_object();
            let key = vm.atoms.intern("Intl");
            vm.define_value(global, key, JsValue::from_obj(intl), PropFlags::HIDDEN);
            intl
        }
    };
    if !own(vm, intl, "DateTimeFormat").is_undefined() { return; }
    let proto = vm.new_object();
    let ctor = vm.new_native_fn("DateTimeFormat", 0, |cx, _, a| {
        let locale = arg(a, 0);
        let locale = if locale.is_undefined() { None } else { Some(cx.to_string(locale)?.to_string()) };
        let intl = prop(cx, JsValue::from_obj(cx.vm.global), "Intl")?;
        let ctor = prop(cx, intl, "DateTimeFormat")?;
        let proto = prop(cx, ctor, "prototype")?.as_obj().ok_or_else(|| cx.vm.type_error("DateTimeFormat.prototype"))?;
        let format = cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary);
        let locale = match locale {
            Some(l) => l,
            None => with_host(cx, |_, h| Ok(languages(&h.config.accept_language).first().unwrap_or(&"en-US").to_string()))?,
        };
        let locale = cx.vm.new_string(&locale);
        let key = cx.vm.atoms.intern("__locale");
        cx.vm.define_value(format, key, locale, PropFlags::HIDDEN);
        Ok(JsValue::from_obj(format))
    }, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    let key = vm.atoms.intern("constructor");
    vm.define_value(proto, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("DateTimeFormat");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    method(vm, proto, "resolvedOptions", 0, |cx, t, _| {
        let locale = prop(cx, t, "__locale")?;
        let options = cx.vm.new_object();
        let locale = if locale.is_undefined() { cx.vm.new_string("en-US") } else { locale };
        field(cx.vm, options, "locale", locale);
        let zone = time_zone();
        strings(cx.vm, options, &[("calendar", "gregory"), ("numberingSystem", "latn"), ("timeZone", zone.as_str())]);
        Ok(JsValue::from_obj(options))
    });
    method(vm, proto, "format", 1, |cx, _, a| {
        let date = arg(a, 0);
        let ms = match date.as_obj().map(|o| &cx.vm.heap.obj(o).kind) {
            Some(ObjectKind::Date(ms)) => *ms,
            _ if date.is_undefined() => with_host(cx, |_, h| Ok(h.clock.date_now()))?,
            _ => cx.to_number(date)?,
        };
        if !ms.is_finite() || ms.abs() > 8.64e15 { return Err(cx.vm.throw_error(makepad_js::error::ErrorKind::RangeError, "Invalid time value")); }
        let (y, m, d) = civil_from_days((ms / 86_400_000.).floor() as i64);
        Ok(cx.vm.new_string(&format!("{m}/{d}/{y}")))
    });
}

/// The IANA zone the host runs in: `TZ`, else the zone `/etc/localtime` links to, else UTC.
fn time_zone() -> String {
    let from_env = std::env::var("TZ").ok().map(|tz| tz.trim_start_matches(':').to_string()).filter(|tz| !tz.is_empty());
    from_env.or_else(|| {
        let link = std::fs::read_link("/etc/localtime").ok()?;
        let link = link.to_string_lossy();
        link.split_once("zoneinfo/").map(|(_, zone)| zone.to_string())
    }).unwrap_or_else(|| "UTC".into())
}

/// The Gregorian (year, month, day) of a day count from 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn clone_error<T>(cx: &mut JsContext, message: &str) -> JsResult<T> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "DataCloneError", message)))
}
const MAX_CLONE_NODES: usize = 65_536;
const MAX_CLONE_DEPTH: usize = 128;

#[derive(Default)]
struct Serializer {
    seen: HashMap<ObjId, JsValue>,
    transfers: HashMap<ObjId, ObjId>,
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
        let r = &cx.vm.realm;
        let (proto, kind) = match &cx.vm.heap.obj(src).kind {
            ObjectKind::Ordinary => (r.object_proto, ObjectKind::Ordinary),
            ObjectKind::Array { len, .. } => {
                (r.array_proto, ObjectKind::Array { elements: vec![], len: *len, length_writable: true })
            }
            ObjectKind::Date(ms) => (r.date_proto, ObjectKind::Date(*ms)),
            ObjectKind::BoxedPrimitive(v) => {
                let p = if v.is_bool() {
                    r.boolean_proto
                } else if v.as_number().is_some() {
                    r.number_proto
                } else if v.as_str_id().is_some() {
                    r.string_proto
                } else {
                    return clone_error(cx, "Cannot clone boxed symbol");
                };
                (p, ObjectKind::BoxedPrimitive(*v))
            }
            ObjectKind::RegExp(re) => (r.regexp_proto, ObjectKind::RegExp(re.clone())),
            ObjectKind::Error => {
                let name = prop(cx, value, "name")?;
                let name = name.as_str_id().map_or_else(|| "Error".into(), |s| cx.vm.str_of(s).to_string());
                let message = prop(cx, value, "message")?;
                let message = cx.to_string(message)?;
                let dest = with_host(cx, |vm, h| {
                    let proto = vm.heap.obj(src).proto;
                    if proto == Some(h.protos["DOMException"]) {
                        let JsException::Thrown(v) = h.dom_exception(vm, &name, &message) else { unreachable!() };
                        Ok(v.as_obj().unwrap())
                    } else {
                        let p = proto.filter(|p| vm.realm.error_protos.contains(p)).unwrap_or(vm.realm.error_protos[0]);
                        let o = vm.new_error_with_proto(p, &name, &message);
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
            ObjectKind::ArrayBuffer { data, detached: false } => {
                let len = data.len();
                cx.vm.check_alloc(len)?;
                let ObjectKind::ArrayBuffer { data, .. } = &cx.vm.heap.obj(src).kind else { unreachable!() };
                let bytes = data.clone();
                let dest = cx.vm.new_array_buffer(bytes);
                return Ok(self.remember(cx, src, dest));
            }
            ObjectKind::DataView { buffer, byte_offset, byte_len } => {
                let (buffer, byte_offset, byte_len) = (*buffer, *byte_offset, *byte_len);
                let b = self.copy(cx, JsValue::from_obj(buffer), depth + 1)?.as_obj().unwrap();
                (cx.vm.realm.data_view_proto, ObjectKind::DataView { buffer: b, byte_offset, byte_len })
            }
            ObjectKind::TypedArray { kind, buffer, byte_offset, len } => {
                let (kind, buffer, byte_offset, len) = (*kind, *buffer, *byte_offset, *len);
                let b = self.copy(cx, JsValue::from_obj(buffer), depth + 1)?.as_obj().unwrap();
                (cx.vm.realm.typed_protos[kind as usize], ObjectKind::TypedArray { kind, buffer: b, byte_offset, len })
            }
            ObjectKind::Map(_) => (r.collection_protos[0], ObjectKind::Map(Default::default())),
            ObjectKind::Set(_) => (r.collection_protos[1], ObjectKind::Set(Default::default())),
            ObjectKind::Host { .. } => {
                let data = with_host(cx, |vm, h| {
                    Ok(h.try_id(vm, value, HostClass::Blob).map(|id| h.host_blobs[&id].clone()))
                })?;
                let Some(data) = data else { return clone_error(cx, "Cannot clone this host object") };
                let out = with_host(cx, |vm, h| Ok(blob_js::alloc_blob(vm, h, data)))?;
                return Ok(self.remember(cx, src, out.as_obj().unwrap()));
            }
            _ => return clone_error(cx, "Cannot serialize this value"),
        };
        let dest = cx.vm.alloc_object(Some(proto), kind);
        let out = self.remember(cx, src, dest);
        match &cx.vm.heap.obj(src).kind {
            ObjectKind::RegExp(_) => {
                cx.vm.define_value(dest, Atom::LAST_INDEX, JsValue::number(0.), PropFlags(PropFlags::WRITABLE))
            }
            ObjectKind::Map(d) | ObjectKind::Set(d) => {
                let size = d.size;
                cx.vm.check_alloc(size.saturating_mul(16))?;
                let is_map = matches!(cx.vm.heap.obj(src).kind, ObjectKind::Map(_));
                let (ObjectKind::Map(d) | ObjectKind::Set(d)) = &cx.vm.heap.obj(src).kind else { unreachable!() };
                let entries: Vec<_> = d.entries.iter().flatten().copied().collect();
                for &(k, v) in &entries {
                    cx.root(k);
                    cx.root(v);
                }
                let add = with_host(cx, |_, h| {
                    let funcs = h.intrinsics.unwrap();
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
            ObjectKind::Ordinary | ObjectKind::Array { .. } => {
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
pub(crate) fn structured_clone_value(cx: &mut JsContext, value: JsValue, transfer: JsValue) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root(value);
    cx.root(transfer);
    let result = (|| {
        let mut state = Serializer::default();
        if !transfer.is_undefined() {
            // The iterator may yield fresh buffers and run arbitrary script on each step.
            let keep = cx.vm.new_array(vec![]);
            cx.root(JsValue::from_obj(keep));
            crate::web_apis::for_each_iterable(cx, transfer, |cx, item| {
                let Some(src) = item.as_obj() else { return clone_error(cx, "Invalid transferable") };
                if !matches!(cx.vm.heap.obj(src).kind, ObjectKind::ArrayBuffer { detached: false, .. })
                    || state.transfers.contains_key(&src)
                {
                    return clone_error(cx, "Invalid or duplicate transferable");
                }
                if state.transfers.len() >= MAX_CLONE_NODES {
                    return clone_error(cx, "Transfer list too large");
                }
                let dest = cx.vm.new_array_buffer(vec![]);
                let base = state.transfers.len() as u32 * 2;
                cx.vm.define_value(keep, Atom::from_index(base).unwrap(), item, PropFlags::DEFAULT);
                cx.vm.define_value(
                    keep,
                    Atom::from_index(base + 1).unwrap(),
                    JsValue::from_obj(dest),
                    PropFlags::DEFAULT,
                );
                state.transfers.insert(src, dest);
                state.seen.insert(src, JsValue::from_obj(dest));
                Ok(())
            })?;
        }
        let copy = state.copy(cx, value, 0)?;
        if state
            .transfers
            .keys()
            .any(|&src| !matches!(cx.vm.heap.obj(src).kind, ObjectKind::ArrayBuffer { detached: false, .. }))
        {
            return clone_error(cx, "A transferred buffer was detached during serialization");
        }
        // No fallible work or script calls past this point.
        for (src, dest) in state.transfers {
            let ObjectKind::ArrayBuffer { data, detached } = &mut cx.vm.heap.obj_mut(src).kind else { unreachable!() };
            *detached = true;
            let bytes = std::mem::take(data);
            let ObjectKind::ArrayBuffer { data, .. } = &mut cx.vm.heap.obj_mut(dest).kind else { unreachable!() };
            *data = bytes;
        }
        Ok(copy)
    })();
    cx.root_reset(mark);
    result
}
