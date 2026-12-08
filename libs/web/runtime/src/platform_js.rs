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
use crate::interaction::{fire_submit_event, form_owner, is_submit_button, reset_form_node};
use crate::js_host::{accessor, arg, field, method, own, prop, with_host, HostClass, WebHost};
use crate::page::PendingFormSubmit;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_net::{is_potentially_trustworthy, Url};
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
    target: Option<(ObjId, HostClass)>,
    pairs: Vec<(String, JsValue)>,
    index: usize,
    kind: PairKind,
}
impl PairIteratorState {
    pub fn trace(&self, tr: &mut GcTracer) {
        if let Some((o, _)) = self.target { tr.mark_obj(o); }
        for (_, v) in self.pairs.get(self.index..).unwrap_or(&[]) {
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
            let mut merged = BTreeMap::<String, Vec<String>>::new();
            for (k, v) in &h.host_headers[&id].list {
                vm.tick()?;
                if k == "set-cookie" {
                    merged.entry(k.clone()).or_default().push(v.clone());
                } else {
                    let entry = merged.entry(k.clone()).or_default();
                    if let Some(first) = entry.first_mut() {
                        first.push_str(", ");
                        first.push_str(v);
                    } else {
                        entry.push(v.clone());
                    }
                }
            }
            let mut out = Vec::new();
            for (k, vals) in merged {
                for v in vals {
                    out.push((k.clone(), vm.new_string(&v)));
                }
            }
            Ok(out)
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
    h.host_iters.insert(id, PairIteratorState { target: None, pairs, index: 0, kind });
    h.alloc(vm, HostClass::PairIterator, id, vec![])
}
fn iterator(cx: &mut JsContext, t: JsValue, class: HostClass, kind: PairKind) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let _ = h.receiver_id(vm, t, class)?;
        let id = h.fresh_id();
        h.host_iters.insert(id, PairIteratorState { target: Some((t.as_obj().unwrap(), class)), pairs: Vec::new(), index: 0, kind });
        Ok(h.alloc(vm, HostClass::PairIterator, id, vec![]))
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
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    method(vm, vm.global, "structuredClone", 1, |cx, _, a| {
        if a.is_empty() {
            return Err(cx.vm.type_error("Expected a value"));
        }
        let options = arg(a, 1);
        let transfer = if options.is_nullish() { JsValue::UNDEFINED } else { prop(cx, options, "transfer")? };
        if transfer.is_undefined() { return structured_clone_value(cx, a[0], transfer); }
        let (copy, ports) = crate::structured_wire::clone_with_ports(cx, a[0], transfer)?;
        with_host(cx, |_, h| { crate::messaging_js::take_ports(h, &ports); Ok(copy) })
    });
    let next_fn = vm.new_native_fn("next", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::PairIterator)?;
            let (target, idx, kind) = {
                let iter = &h.host_iters[&id];
                (iter.target, iter.index, iter.kind)
            };
            let item = if let Some((obj, class)) = target {
                let live = pairs(vm, h, JsValue::from_obj(obj), class)?;
                live.into_iter().nth(idx)
            } else {
                h.host_iters[&id].pairs.get(idx).cloned()
            };
            let done = item.is_none();
            let value = if let Some((key, value)) = item {
                h.host_iters.get_mut(&id).unwrap().index += 1;
                match kind {
                    PairKind::Values => value,
                    PairKind::Keys => vm.new_string(&key),
                    PairKind::Entries => {
                        let key = vm.new_string(&key);
                        JsValue::from_obj(vm.new_array(vec![key, value]))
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
    }, false);
    let next_atom = vm.atoms.intern("next");
    vm.define_value(h.protos["PairIterator"], next_atom, JsValue::from_obj(next_fn), PropFlags::DEFAULT);
    macro_rules! collection {
        ($name:literal,$class:ident) => {{
            let p = h.protos[$name];
            for (mname, len, cb) in [
                ("entries", 0u16, (|cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Entries)) as makepad_js::NativeCallback),
                ("keys", 0, |cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Keys)),
                ("values", 0, |cx, t, _| iterator(cx, t, HostClass::$class, PairKind::Values)),
                ("forEach", 1, |cx, t, a| for_each(cx, t, a, HostClass::$class)),
            ] {
                let f = vm.new_native_fn(mname, len, cb, false);
                let k = vm.atoms.intern(mname);
                vm.define_value(p, k, JsValue::from_obj(f), PropFlags::DEFAULT);
            }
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
    let tag = vm.new_string(name);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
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

fn install_window_and_document(vm: &mut Vm, h: &mut WebHost) {
    let screen = interface(vm, "Screen");
    macro_rules! live {
        ($obj:expr, $($key:literal),*) => { $(accessor(vm, $obj, $key, Some(|cx, _, _| metric(cx, $key)), None);)* };
    }
    live!(screen, "width", "height", "availWidth", "availHeight");
    for (key, value) in [("availLeft", 0.), ("availTop", 25.), ("colorDepth", 24.), ("pixelDepth", 24.)] {
        field(vm, screen, key, JsValue::number(value));
    }
    let orientation = interface(vm, "ScreenOrientation");
    vm.set_object_proto(orientation, Some(h.protos["EventTarget"]));
    let ctor = own(vm, orientation, "constructor").as_obj().unwrap();
    let base = own(vm, h.protos["EventTarget"], "constructor").as_obj();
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
    h.screen_orientation = h.alloc_with_proto(vm, HostClass::EventTargetObj, orientation, id, vec![]).as_obj();
    accessor(vm, screen, "orientation", Some(|cx, _, _| with_host(cx, |_, h| {
        Ok(JsValue::from_obj(h.screen_orientation.unwrap()))
    })), None);
    let screen = vm.alloc_object(Some(screen), ObjectKind::Ordinary);
    field(vm, vm.global, "screen", JsValue::from_obj(screen));

    let global = vm.global;
    for key in ["top", "parent", "frames"] {
        field(vm, global, key, JsValue::from_obj(global));
    }
    let win = h.protos["Window"];
    method(vm, win, "open", 0, crate::session::navigation::window_open);
    method(vm, win, "postMessage", 2, post_message);
    accessor(vm, win, "name", Some(|cx, t, _| with_host(cx, |vm, h| {
        let name = match window_name_frame(vm, h, t)? {
            Some(f) => h.frames.by_iframe.get(&f).map_or("", |st| st.name.as_str()),
            None => h.frames.root_window_name.as_str(),
        };
        Ok(vm.new_string(name))
    })), Some(|cx, t, a| {
        let value = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            match window_name_frame(vm, h, t)? {
                Some(f) => if let Some(st) = h.frames.by_iframe.get_mut(&f) { st.name = value; },
                None => h.frames.root_window_name = value,
            }
            Ok(JsValue::UNDEFINED)
        })
    }));
    live!(win, "screenX", "screenLeft", "screenY", "screenTop", "outerWidth", "outerHeight", "pageXOffset", "pageYOffset");
    let origin = h.page.origin.to_string();
    strings(vm, global, &[("origin", origin.as_str())]);
    let secure = is_potentially_trustworthy(&h.page.url) || h.page.is_file;
    field(vm, global, "isSecureContext", JsValue::from_bool(secure));

    let doc = h.protos["Document"];
    accessor(vm, doc, "visibilityState", Some(|cx, _, _| with_host(cx, |vm, h| {
        Ok(vm.new_string(if h.media_playback.yt.page_visible { "visible" } else { "hidden" }))
    })), None);
    accessor(vm, doc, "compatMode", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = h.node(vm, t, HostClass::Node)?;
        let quirks = h.page.dom.quirks_mode(doc) == makepad_web_dom::QuirksMode::Quirks;
        Ok(vm.new_string(if quirks { "BackCompat" } else { "CSS1Compat" }))
    })), None);
    accessor(vm, doc, "hidden", Some(|cx, _, _| with_host(cx, |_, h| {
        Ok(JsValue::from_bool(!h.media_playback.yt.page_visible))
    })), None);
    method(vm, doc, "hasFocus", 0, |_, _, _| Ok(JsValue::TRUE));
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
        let host = h.document_url(doc).host().map(ToString::to_string).unwrap_or_default();
        Ok(vm.new_string(&host))
    })), None);
    accessor(vm, doc, "location", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.document_receiver(vm, t)?;
        let loc = if n == h.page.doc { h.location } else { h.frames.doc_location(n) };
        Ok(loc.map_or(JsValue::NULL, JsValue::from_obj))
    })),
        Some(|cx, t, a| {
            let (location, assign) = with_host(cx, |vm, h| {
                let doc=h.document_receiver(vm,t)?;
                Ok((if doc == h.page.doc { h.location } else { h.frames.doc_location(doc) }, own(vm, h.protos["Location"], "assign")))
            })?;
            let Some(location) = location else { return Ok(JsValue::UNDEFINED) };
            cx.call(assign, JsValue::from_obj(location), &[arg(a, 0)])?;
            Ok(JsValue::UNDEFINED)
        }));
    accessor(vm, doc, "forms", Some(|cx, t, _| elements_by(cx, t, Lookup::Forms, "")), None);
    for p in [doc, h.protos["Element"]] {
        method(vm, p, "getElementsByTagName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Tag, &s) });
        method(vm, p, "getElementsByTagNameNS", 2, |cx, t, a| {
            let ns = if arg(a, 0).is_nullish() { String::new() } else { cx.to_string(a[0])?.to_string() };
            let local = cx.to_string(arg(a, 1))?.to_string();
            elements_by_ns(cx, t, &ns, &local)
        });
        method(vm, p, "getElementsByClassName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Class, &s) });
    }
    method(vm, doc, "getElementsByName", 1, |cx, t, a| { let s = cx.to_string(arg(a, 0))?; elements_by(cx, t, Lookup::Name, &s) });
}

/// The child frame whose Window `t` is (`None` = the top-level Window); any other receiver is illegal.
fn window_name_frame(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Option<NodeId>> {
    if let Some(&f) = t.as_obj().and_then(|o| h.frames.by_window.get(&o)) { return Ok(Some(f)); }
    if t.is_undefined() || t.as_obj() == Some(h.frames.root_global_or(vm)) { return Ok(None); }
    Err(vm.type_error("Illegal invocation"))
}

/// `window.postMessage(message, targetOrigin, transfer)`.
fn post_message(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("postMessage requires at least 1 argument")); }
    let msg = a[0];
    let second = arg(a, 1);
    let (target_origin, transfer) = if second.is_object() {
        let o = prop(cx, second, "targetOrigin")?;
        let origin = if o.is_undefined() { "/".to_owned() } else { cx.to_string(o)?.to_string() };
        let tr = prop(cx, second, "transfer")?;
        (origin, tr)
    } else if a.len() >= 2 && !second.is_undefined() {
        (cx.to_string(second)?.to_string(), arg(a, 2))
    } else {
        ("/".to_owned(), arg(a, 2))
    };
    let (cloned, ports) = crate::structured_wire::clone_with_ports(cx, msg, transfer)?;
    let mark = cx.root_mark();
    cx.root(cloned);
    let res = with_host(cx, |vm, h| {
        let root_win = h.frames.root_global_or(vm);
        let source_win = vm.global;
        let target_win = match t.as_obj() {
            Some(o) if o == root_win || h.frames.by_window.contains_key(&o) => o,
            None if t.is_undefined() => root_win,
            _ => return Err(vm.type_error("Illegal invocation")),
        };
        let target_doc = if target_win == root_win {
            h.page.doc
        } else {
            h.frames.by_iframe[&h.frames.by_window[&target_win]].doc
        };
        let source_doc = if source_win == root_win {
            h.page.doc
        } else {
            h.frames.by_window.get(&source_win).and_then(|f| h.frames.by_iframe.get(f)).map_or(h.page.doc, |st| st.doc)
        };
        // Origins compare as origins: two opaque (sandboxed) documents never match as "null".
        let target_o = h.document_origin(target_doc);
        let source_o = h.document_origin(source_doc);
        let allowed = if target_origin == "*" {
            true
        } else if target_origin == "/" {
            target_doc == source_doc || target_o.same_origin(&source_o)
        } else if let Ok(parsed) = Url::parse(&target_origin) {
            parsed.origin().same_origin(&target_o)
        } else {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid targetOrigin"));
        };
        if !allowed { return Ok(JsValue::UNDEFINED); }
        let origin_str = vm.new_string(&source_o.to_string());
        let now = h.clock.now();
        h.timers.schedule_post_message(now, target_win, cloned, origin_str, source_win, ports);
        Ok(JsValue::UNDEFINED)
    });
    cx.root_reset(mark);
    res
}

fn metric(cx: &mut JsContext, key: &str) -> JsResult<JsValue> {
    with_host(cx, |_, h| {
        let (vw, vh) = (f64::from(h.viewport.width), f64::from(h.viewport.height));
        let (width, height) = (vw.max(1440.), vh.max(900.));
        let scroll = h.paint_tree.viewport_scroll;
        Ok(JsValue::number(match key {
            "width" | "availWidth" => width, "height" => height, "availHeight" => (height - 95.).max(vh),
            "outerWidth" => vw, "outerHeight" => vh + 88., "screenX" | "screenLeft" => 24., "screenY" | "screenTop" => 25., "pageXOffset" => f64::from(scroll.x), _ => f64::from(scroll.y),
        }))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Lookup { Forms, Tag, Class, Name, Elements }

/// The elements under `t` (`document.forms`, `getElementsBy*`, `form.elements`), in document order.
fn elements_by(cx: &mut JsContext, t: JsValue, lookup: Lookup, query: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let root = h.node(vm, t, HostClass::Node)?;
        use crate::collections_js::{wrap_collection, LiveCollection, LiveCollectionKind};
        let kind = match lookup {
            Lookup::Forms => LiveCollectionKind::Forms,
            Lookup::Tag => LiveCollectionKind::Tag {
                query: query.to_owned(),
                html: !h.documents.xml.contains(&h.owner_document(root)),
            },
            Lookup::Class => LiveCollectionKind::Class(query.split(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')).filter(|s| !s.is_empty()).map(str::to_owned).collect()),
            Lookup::Elements => LiveCollectionKind::Elements,
            Lookup::Name => return Ok(crate::collections_js::wrap_live_nodelist(vm, h, LiveCollection { root, kind: LiveCollectionKind::Name(query.to_owned()) })),
        };
        Ok(wrap_collection(vm, h, LiveCollection { root, kind }))
    })
}

fn elements_by_ns(cx: &mut JsContext, t: JsValue, ns: &str, local: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let root = h.node(vm, t, HostClass::Node)?;
        use crate::collections_js::{wrap_collection, LiveCollection, LiveCollectionKind};
        Ok(wrap_collection(vm, h, LiveCollection {
            root, kind: LiveCollectionKind::TagNs { ns: ns.to_owned(), local: local.to_owned() },
        }))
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
    let el = h.protos["HTMLFormElement"];
    method(vm, el, "submit", 0, |cx, t, _| with_host(cx, |vm, h| {
        let form = is_form(vm, h, t)?;
        let user_activated = h.consume_user_activation();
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
    method(vm, h.protos["HTMLElement"], "click", 0, click);
    accessor(vm, el, "elements", Some(|cx, t, _| {
        if with_host(cx, |vm, h| is_form(vm, h, t)).is_err() { return Ok(JsValue::UNDEFINED); }
        elements_by(cx, t, Lookup::Elements, "")
    }), None);
    for name in ["HTMLInputElement", "HTMLButtonElement", "HTMLSelectElement", "HTMLTextAreaElement",
                 "HTMLFieldSetElement", "HTMLObjectElement", "HTMLOutputElement"] {
        let Some(&control) = h.protos.get(name) else { continue };
        accessor(vm, control, "form", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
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

/// Fires `submit` with its `submitter`; unless cancelled, the form is sent
/// once the script's turn ends.
pub(crate) fn submit_with_event(cx: &mut JsContext, form: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
    let mark = cx.root_mark();
    let (target, event) = with_host(cx, |vm, h| fire_submit_event(vm, h, form, submitter))?;
    cx.root(target);
    cx.root(event);
    let allowed = dispatch(cx, target, event);
    cx.root_reset(mark);
    if allowed? {
        with_host(cx, |_, h| {
            let user_activated = h.consume_user_activation();
            h.page.pending_form_submit = Some(PendingFormSubmit { form, submitter, user_activated });
            Ok(())
        })?;
    }
    Ok(())
}

pub(crate) fn reset_with_event(cx: &mut JsContext, form: NodeId) -> JsResult<()> {
    if fire_simple(cx, form, "reset", true)? {
        with_host(cx, |_, h| { reset_form_node(h, form); Ok(()) })?;
    }
    Ok(())
}

/// A plain bubbling `Event` of `kind` at `node`; false when cancelled.
pub(crate) fn fire_simple(cx: &mut JsContext, node: NodeId, kind: &str, cancelable: bool) -> JsResult<bool> {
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

/// `element.click()`: a synthetic `click` whose activation behavior runs inside
/// `events_js::dispatch` per WHATWG DOM §2.9.
pub(crate) fn click(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let node = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let dom = &h.page.dom;
        let control = dom.element_data(n).is_some_and(|e| is_listed(e) && e.tag != "object" && e.tag != "output");
        Ok((dom.element_data(n).is_some() && !(control && is_disabled(dom, n))).then_some(n))
    })?;
    let Some(node) = node else { return Ok(JsValue::UNDEFINED) };
    let _ = fire_at(cx, node, "MouseEvent", "click", true)?;
    Ok(JsValue::UNDEFINED)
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
                    let proto = vm.object_proto(src);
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
                if !cx.vm.is_transferable_array_buffer(src)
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
        if state.transfers.keys().any(|&src| !cx.vm.is_transferable_array_buffer(src)) {
            return clone_error(cx, "A transferred buffer was detached during serialization");
        }
        // No fallible work or script calls past this point.
        for (src, dest) in state.transfers {
            let Some(bytes) = cx.vm.take_transferable_array_buffer(src) else { unreachable!() };
            let ObjectKind::ArrayBuffer { data, .. } = &mut cx.vm.heap.obj_mut(dest).kind else { unreachable!() };
            *data = bytes;
        }
        Ok(copy)
    })();
    cx.root_reset(mark);
    result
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
