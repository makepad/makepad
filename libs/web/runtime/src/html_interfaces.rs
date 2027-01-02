#![forbid(unsafe_code)]
//! Standard HTML, SVG, and MathML element interface hierarchy and live Proxy-backed `DOMTokenList`.
use crate::collections_js::{canonical_index, eval_collection, readonly_descriptor, parse_col_index, window_named_elements, wrap_collection, DocumentItem, LiveCollection, LiveCollectionKind};
use crate::custom_elements_js::{is_valid_custom_element_name, mutated, set_attr as ce_attr};
use crate::js_host::{accessor, arg, field, method, own, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost, WrapperKind, UNCACHED_TOKEN_LIST};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_dom::{ElementData, Namespace, NodeId};
use std::rc::Rc;

#[path = "svg_fe_js.rs"]
mod svg_fe_js;

fn select_option(h: &WebHost, select: NodeId, index: i32) -> Option<NodeId> {
    let index = usize::try_from(index).ok()?;
    crate::html_controls::options_of(h, select).get(index).copied()
}

fn select_add(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let option = arg(a, 0);
    let before = arg(a, 1);
    let index = if !before.is_nullish() && before.as_obj().is_none() {
        Some(cx.to_int32(before)?)
    } else { None };
    let placement = with_dom_node(cx, t, |vm, h, select| {
        let element = h.node(vm, option, HostClass::Node)?;
        let dom = &h.page.dom;
        if !dom.element_data(element).is_some_and(|e| e.is_html("option") || e.is_html("optgroup")) {
            return Err(vm.type_error("Expected an option or optgroup"));
        }
        if dom.contains(element, select) {
            return Err(h.dom_exception(vm, "HierarchyRequestError", "Option contains the select"));
        }
        let reference = if let Some(i) = index {
            select_option(h, select, i)
        } else if before.is_nullish() {
            None
        } else {
            let node = h.node(vm, before, HostClass::Node)?;
            if dom.element_data(node).is_none() { return Err(vm.type_error("Expected an element")); }
            if node == select || !dom.contains(select, node) {
                return Err(h.dom_exception(vm, "NotFoundError", "Reference is outside the select"));
            }
            Some(node)
        };
        if reference == Some(element) { return Ok(None); }
        let parent = reference.and_then(|n| dom.parent(n)).unwrap_or(select);
        let before = reference.map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
        Ok(Some((h.wrap_node(vm, parent), before)))
    })?;
    if let Some((parent, before)) = placement {
        crate::dom_bindings::mutate(cx, parent, &[option, before], "insert")?;
    }
    Ok(JsValue::UNDEFINED)
}

fn select_remove(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some(&v) = a.first() else { return crate::dom_bindings::mutate(cx, t, &[], "remove") };
    let i = cx.to_int32(v)?;
    let option = with_dom_node(cx, t, |vm, h, select| {
        Ok(select_option(h, select, i).map(|n| h.wrap_node(vm, n)))
    })?;
    if let Some(option) = option { crate::dom_bindings::mutate(cx, option, &[], "remove")?; }
    Ok(JsValue::UNDEFINED)
}

fn indexed_nodes(cx: &mut JsContext, target: JsValue, kind: LiveCollectionKind) -> JsResult<Rc<[NodeId]>> {
    with_dom_node(cx, target, |_, h, root| Ok(eval_collection(h, &LiveCollection { root, kind })))
}

fn indexed_item(cx: &mut JsContext, target: JsValue, kind: LiveCollectionKind, index: usize) -> JsResult<Option<JsValue>> {
    let (vm, h, root) = node_parts(cx, target)?;
    let nodes = eval_collection(h, &LiveCollection { root, kind });
    Ok(nodes.get(index).map(|&n| h.wrap_node(vm, n)))
}

/// The indexed setter of `HTMLSelectElement`: `select[i] = option | null`.
fn select_set_item(cx: &mut JsContext, target: JsValue, index: usize, value: JsValue) -> JsResult<()> {
    let options = indexed_nodes(cx, target, LiveCollectionKind::Options)?;
    if value.is_nullish() {
        if let Some(&old) = options.get(index) {
            let old = with_host(cx, |vm, h| Ok(h.wrap_node(vm, old)))?;
            crate::dom_bindings::mutate(cx, old, &[], "remove")?;
        }
        return Ok(());
    }
    with_dom_node(cx, value, |vm, h, option| {
        if !h.page.dom.element_data(option).is_some_and(|e| e.is_html("option")) {
            return Err(vm.type_error("Expected an option element"));
        }
        Ok(())
    })?;
    if let Some(&old) = options.get(index) {
        let (parent, old) = with_host(cx, |vm, h| {
            let parent = h.page.dom.parent(old).expect("a listed option has a parent");
            Ok((h.wrap_node(vm, parent), h.wrap_node(vm, old)))
        })?;
        if old != value { crate::dom_bindings::mutate(cx, parent, &[value, old], "replace")?; }
        return Ok(());
    }
    // Past the end: blank options fill the gap. The list is bounded as `options.length` is.
    const MAX_OPTIONS: usize = 100_000;
    if index >= MAX_OPTIONS { return Ok(()); }
    for _ in options.len()..index {
        crate::dom_bindings::maybe_reap_dom(cx, 1)?;
        let filler = with_host(cx, |vm, h| {
            if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
            let select = h.node(vm, target, HostClass::Node)?;
            let n = h.page.dom.create_element(makepad_web_dom::Namespace::Html, "option");
            let doc = h.owner_document(select);
            h.own_detached(n, doc);
            Ok(h.wrap_node(vm, n))
        })?;
        crate::dom_bindings::mutate(cx, target, &[filler, JsValue::NULL], "insert")?;
    }
    crate::dom_bindings::mutate(cx, target, &[value, JsValue::NULL], "insert")?;
    Ok(())
}

/// The index a property key names, for the traps of an indexed platform object.
fn index_key(cx: &mut JsContext, key: JsValue) -> JsResult<Option<usize>> {
    if key.is_symbol() { return Ok(None); }
    Ok(parse_col_index(&cx.to_string(key)?))
}

/// Legacy platform objects capture the ordinary descriptor operations at installation.
fn platform_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    let reflect = own(vm, vm.global, "Reflect").as_obj().unwrap();
    for (name, slot) in [("defineProperty", "define"), ("getOwnPropertyDescriptor", "descriptor")] {
        let f = own(vm, reflect, name);
        field(vm, handler, slot, f);
    }
    handler
}

/// The internal methods of a `<select>` wrapper: its options are its indexed properties.
pub(crate) fn build_select_handler(vm: &mut Vm) -> ObjId {
    let handler = platform_handler(vm);
    method(vm, handler, "get", 3, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(indexed_item(cx, a[0], LiveCollectionKind::Options, i)?.unwrap_or(JsValue::UNDEFINED));
        }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    method(vm, handler, "set", 4, |cx, _, a| {
        // Only an assignment to the element itself reaches its indexed setter.
        let own_receiver = with_host(cx, |vm, h| Ok(h.try_id(vm, a[0], HostClass::Node) == h.try_id(vm, a[3], HostClass::Node)))?;
        if own_receiver {
            if let Some(i) = index_key(cx, a[1])? {
                select_set_item(cx, a[3], i, a[2])?;
                return Ok(JsValue::TRUE);
            }
        }
        let key = cx.to_property_key(a[1])?;
        cx.set_prop(a[0].as_obj().unwrap(), key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(JsValue::from_bool(i < indexed_nodes(cx, a[0], LiveCollectionKind::Options)?.len()));
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, t, a| {
        if let Some(i) = index_key(cx, a[1])? {
            let Some(value) = indexed_item(cx, a[0], LiveCollectionKind::Options, i)? else { return Ok(JsValue::UNDEFINED) };
            let desc = cx.vm.new_object();
            field(cx.vm, desc, "value", value);
            for k in ["writable", "enumerable", "configurable"] { field(cx.vm, desc, k, JsValue::TRUE); }
            return Ok(JsValue::from_obj(desc));
        }
        let f = own(cx.vm, t.as_obj().unwrap(), "descriptor");
        cx.call(f, t, a)
    });
    method(vm, handler, "defineProperty", 3, |cx, t, a| {
        if let Some(i) = index_key(cx, a[1])? {
            let desc = a[2].as_obj().unwrap();
            let data = [cx.vm.atoms.intern("value"), cx.vm.atoms.intern("writable")]
                .into_iter().any(|k| cx.vm.get_own(desc, k).is_some());
            if !data { return Ok(JsValue::FALSE); }
            let value = own(cx.vm, desc, "value");
            select_set_item(cx, a[0], i, value)?;
            return Ok(JsValue::TRUE);
        }
        let f = own(cx.vm, t.as_obj().unwrap(), "define");
        cx.call(f, t, a)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(JsValue::from_bool(i >= indexed_nodes(cx, a[0], LiveCollectionKind::Options)?.len()));
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_delete(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let count = indexed_nodes(cx, a[0], LiveCollectionKind::Options)?.len();
        let mut keys: Vec<JsValue> = (0..count).map(|i| cx.vm.new_string(&i.to_string())).collect();
        for atom in cx.vm.own_keys(a[0].as_obj().unwrap()) {
            keys.push(cx.vm.atom_to_value(atom));
        }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    method(vm, handler, "preventExtensions", 1, |_, _, _| Ok(JsValue::FALSE));
    handler
}

/// Whether `name` is one of the form's supported property names. Read once per
/// DOM generation: every property access on a form asks.
fn form_has_name(h: &mut WebHost, form: NodeId, name: &str) -> bool {
    let generation = h.page.dom.generation();
    if h.form_names.get(&form).is_none_or(|(at, _)| *at != generation) {
        let dom = &h.page.dom;
        let images = dom.descendants(form).filter(|&n| dom.is_element(n, Namespace::Html, "img"));
        let mut names = std::collections::HashSet::new();
        let elements = eval_collection(h, &LiveCollection { root: form, kind: LiveCollectionKind::Elements });
        for n in elements.iter().copied().chain(images) {
            let Some(e) = dom.element_data(n) else { continue };
            names.extend([e.attr("id"), e.attr("name")].into_iter().flatten().filter(|v| !v.is_empty()).map(str::to_owned));
        }
        h.form_names.insert(form, (generation, names));
    }
    h.form_names[&form].1.contains(name)
}

/// The named property `key` of the form behind `target`: absent when the object
/// has an own property of that name. `[LegacyOverrideBuiltIns]`: it shadows
/// the interface's members.
fn form_named(cx: &mut JsContext, target: JsValue, key: JsValue) -> JsResult<Option<JsValue>> {
    if key.is_symbol() { return Ok(None); }
    let atom = cx.to_property_key(key)?;
    if cx.vm.get_own(target.as_obj().unwrap(), atom).is_some() { return Ok(None); }
    let name = cx.to_string(key)?.to_string();
    let (vm, h, form) = node_parts(cx, target)?;
    if !form_has_name(h, form, &name) { return Ok(None); }
    let col = LiveCollection { root: form, kind: LiveCollectionKind::FormNamed(name) };
    let found = eval_collection(h, &col);
    Ok(match found[..] {
        [] => None,
        [only] => Some(h.wrap_node(vm, only)),
        _ => {
            let list = crate::collections_js::wrap_live_nodelist(vm, h, col);
            let proto = h.proto(vm, "RadioNodeList");
            let target = vm.proxy_info(list.as_obj().unwrap()).and_then(|p| p.target).unwrap();
            vm.set_object_proto(target, Some(proto));
            Some(list)
        }
    })
}

fn property(vm: &mut Vm, value: JsValue, enumerable: bool) -> JsValue {
    let desc = vm.new_object();
    field(vm, desc, "value", value);
    field(vm, desc, "writable", JsValue::FALSE);
    field(vm, desc, "enumerable", JsValue::from_bool(enumerable));
    field(vm, desc, "configurable", JsValue::TRUE);
    JsValue::from_obj(desc)
}

/// Check visibility without constructing a collection or opening a frame.
fn document_named(cx: &mut JsContext, target: JsValue, key: Atom) -> JsResult<Option<DocumentItem>> {
    if cx.vm.atoms.is_symbol(key) || cx.vm.has_property(target.as_obj().unwrap(), key) {
        return Ok(None);
    }
    let (vm, h, doc) = node_parts(cx, target)?;
    Ok(crate::collections_js::document_item(h, doc, vm.atoms.to_rc(key)))
}

impl DocumentItem {
    fn value(self, cx: &mut JsContext) -> JsResult<JsValue> {
        let (vm, h) = host_parts(cx)?;
        match self {
            Self::Group(doc, key) => {
                let kind = LiveCollectionKind::DocumentNamed(key.to_string());
                Ok(crate::collections_js::query_collection(vm, h, doc, kind))
            }
            Self::Single(n) => {
                if !h.page.dom.is_element(n, Namespace::Html, "iframe") { return Ok(h.wrap_node(vm, n)); }
                let window = crate::frames::content_window(cx, n)?;
                if !window.is_null() { return Ok(window); }
                with_host(cx, |vm, h| Ok(h.wrap_node(vm, n)))
            }
        }
    }
}

pub(crate) fn build_document_handler(vm: &mut Vm) -> ObjId {
    let handler = platform_handler(vm);
    method(vm, handler, "get", 3, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if let Some(item) = document_named(cx, a[0], key)? { return item.value(cx); }
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(a[0].as_obj().unwrap(), key)? { return Ok(JsValue::TRUE); }
        if a[1].is_symbol() { return Ok(JsValue::FALSE); }
        let (vm, h, doc) = node_parts(cx, a[0])?;
        Ok(JsValue::from_bool(crate::collections_js::document_item(h, doc, vm.atoms.to_rc(key)).is_some()))
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, t, a| {
        let key = cx.to_property_key(a[1])?;
        if let Some(item) = document_named(cx, a[0], key)? {
            let value = item.value(cx)?;
            return Ok(property(cx.vm, value, true));
        }
        let f = own(cx.vm, t.as_obj().unwrap(), "descriptor");
        cx.call(f, t, a)
    });
    method(vm, handler, "defineProperty", 3, |cx, t, a| {
        let key = cx.to_property_key(a[1])?;
        if document_named(cx, a[0], key)?.is_some() { return Ok(JsValue::FALSE); }
        let f = own(cx.vm, t.as_obj().unwrap(), "define");
        cx.call(f, t, a)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if document_named(cx, a[0], key)?.is_some() { return Ok(JsValue::FALSE); }
        cx.mop_delete(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (_, h, doc) = node_parts(cx, a[0])?;
        let names = crate::collections_js::document_names(h, doc);
        let mut keys = Vec::with_capacity(names.len());
        for name in names {
            let key = cx.vm.atoms.intern_rc(&name);
            if !cx.vm.has_property(target, key) { keys.push(cx.vm.new_string(&name)); }
        }
        for key in cx.vm.own_keys(target) { keys.push(cx.vm.atom_to_value(key)); }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    method(vm, handler, "preventExtensions", 1, |_, _, _| Ok(JsValue::FALSE));
    handler
}

/// The internal methods of a `<form>` wrapper (WebIDL legacy platform object).
pub(crate) fn build_form_handler(vm: &mut Vm) -> ObjId {
    let handler = platform_handler(vm);
    method(vm, handler, "get", 3, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(indexed_item(cx, a[0], LiveCollectionKind::Elements, i)?.unwrap_or(JsValue::UNDEFINED));
        }
        if let Some(v) = form_named(cx, a[0], a[1])? { return Ok(v); }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    // [[Set]] ignores named properties, so the interface's setters still run.
    method(vm, handler, "set", 4, |cx, _, a| {
        if index_key(cx, a[1])?.is_some() { return Ok(JsValue::FALSE); }
        let key = cx.to_property_key(a[1])?;
        cx.set_prop(a[0].as_obj().unwrap(), key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(JsValue::from_bool(i < indexed_nodes(cx, a[0], LiveCollectionKind::Elements)?.len()));
        }
        if form_named(cx, a[0], a[1])?.is_some() { return Ok(JsValue::TRUE); }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, t, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(match indexed_item(cx, a[0], LiveCollectionKind::Elements, i)? { Some(v) => property(cx.vm, v, true), None => JsValue::UNDEFINED });
        }
        if let Some(v) = form_named(cx, a[0], a[1])? { return Ok(property(cx.vm, v, false)); }
        let f = own(cx.vm, t.as_obj().unwrap(), "descriptor");
        cx.call(f, t, a)
    });
    method(vm, handler, "defineProperty", 3, |cx, t, a| {
        if index_key(cx, a[1])?.is_some() || form_named(cx, a[0], a[1])?.is_some() { return Ok(JsValue::FALSE); }
        let f = own(cx.vm, t.as_obj().unwrap(), "define");
        cx.call(f, t, a)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(JsValue::from_bool(i >= indexed_nodes(cx, a[0], LiveCollectionKind::Elements)?.len()));
        }
        if form_named(cx, a[0], a[1])?.is_some() { return Ok(JsValue::FALSE); }
        let key = cx.to_property_key(a[1])?;
        cx.mop_delete(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let count = indexed_nodes(cx, a[0], LiveCollectionKind::Elements)?.len();
        let own_keys = cx.vm.own_keys(a[0].as_obj().unwrap());
        let mut names = with_host(cx, |vm, h| {
            let form = h.node(vm, a[0], HostClass::Node)?;
            form_has_name(h, form, "");
            Ok(h.form_names[&form].1.iter().cloned().collect::<Vec<_>>())
        })?;
        names.sort_unstable();
        let mut keys: Vec<JsValue> = (0..count).map(|i| cx.vm.new_string(&i.to_string())).collect();
        for name in names {
            if parse_col_index(&name).is_none() && !own_keys.contains(&cx.vm.atoms.intern(&name)) {
                keys.push(cx.vm.new_string(&name));
            }
        }
        for atom in own_keys { keys.push(cx.vm.atom_to_value(atom)); }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    method(vm, handler, "preventExtensions", 1, |_, _, _| Ok(JsValue::FALSE));
    handler
}

/// `RadioNodeList.value`: that of its checked radio button.
pub(crate) fn install_radio_node_list(vm: &mut Vm, h: &WebHost) {
    accessor(vm, h.bootstrap_root_proto("RadioNodeList"), "value", Some(|cx, t, _| {
        for i in 0.. {
            let item = cx.get_index(t, i)?;
            if item.is_undefined() { break; }
            if let Some(value) = radio_value(cx, item)? {
                if cx.get_named(item, "checked")? == JsValue::TRUE { return Ok(value); }
            }
        }
        Ok(cx.vm.new_string(""))
    }), Some(|cx, t, a| {
        let wanted = cx.to_string(arg(a, 0))?.to_string();
        for i in 0.. {
            let item = cx.get_index(t, i)?;
            if item.is_undefined() { break; }
            if let Some(value) = radio_value(cx, item)? {
                if cx.to_string(value)?.as_ref() == wanted {
                    let key = cx.vm.atoms.intern("checked");
                    cx.set_prop(item.as_obj().unwrap(), key, JsValue::TRUE, item)?;
                    break;
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    }));
}

/// The value of `item` when it is a radio button.
fn radio_value(cx: &mut JsContext, item: JsValue) -> JsResult<Option<JsValue>> {
    let radio = with_dom_node(cx, item, |_, h, n| {
        Ok(h.page.dom.element_data(n).is_some_and(|e| e.is_html("input") && crate::form_build::input_type(e) == "radio"))
    })?;
    if radio { cx.get_named(item, "value").map(Some) } else { Ok(None) }
}

// Preserve registration order for each realm. Abstract interfaces have no
// tag, and several HTML tags can share one concrete interface.
macro_rules! element_interfaces {
    ($($lookup:ident($other:pat => $fallback:expr) {
        $($parent:literal { $($name:literal $(=> $tags:pat)? ,)+ })+
    })+) => {
        pub(crate) const ELEMENT_INTERFACES: &[(&str, &str)] = &[
            $($($(($name, $parent),)+)+)+
        ];

        $(fn $lookup(tag: &str) -> &'static str {
            match tag {
                $($($( $tags => $name, )?)+)+
                $other => $fallback,
            }
        })+

        fn element_parent(name: &str) -> Option<&'static str> {
            match name {
                $($($($name)|+ => Some($parent),)+)+
                _ => None,
            }
        }
    };
}

element_interfaces! {
    html_interface(tag => other_html_interface(tag)) {
        "HTMLElement" {
            "HTMLAnchorElement" => "a",
            "HTMLAreaElement" => "area",
            "HTMLMediaElement",
        }
        "HTMLMediaElement" {
            "HTMLAudioElement" => "audio",
            "HTMLVideoElement" => "video",
        }
        "HTMLElement" {
            "HTMLBaseElement" => "base",
            "HTMLBodyElement" => "body",
            "HTMLBRElement" => "br",
            "HTMLButtonElement" => "button",
            "HTMLDataElement" => "data",
            "HTMLDataListElement" => "datalist",
            "HTMLDetailsElement" => "details",
            "HTMLDialogElement" => "dialog",
            "HTMLDirectoryElement" => "dir",
            "HTMLDivElement" => "div",
            "HTMLDListElement" => "dl",
            "HTMLEmbedElement" => "embed",
            "HTMLFieldSetElement" => "fieldset",
            "HTMLFontElement" => "font",
            "HTMLFormElement" => "form",
            "HTMLFrameElement" => "frame",
            "HTMLFrameSetElement" => "frameset",
            "HTMLHeadingElement" => "h1" | "h2" | "h3" | "h4" | "h5" | "h6",
            "HTMLHeadElement" => "head",
            "HTMLHRElement" => "hr",
            "HTMLHtmlElement" => "html",
            "HTMLImageElement" => "img",
            "HTMLInputElement" => "input",
            "HTMLLabelElement" => "label",
            "HTMLLegendElement" => "legend",
            "HTMLLIElement" => "li",
            "HTMLLinkElement" => "link",
            "HTMLMapElement" => "map",
            "HTMLMetaElement" => "meta",
            "HTMLMeterElement" => "meter",
            "HTMLModElement" => "del" | "ins",
            "HTMLObjectElement" => "object",
            "HTMLOListElement" => "ol",
            "HTMLOptGroupElement" => "optgroup",
            "HTMLOptionElement" => "option",
            "HTMLOutputElement" => "output",
            "HTMLParagraphElement" => "p",
            "HTMLParamElement" => "param",
            "HTMLPreElement" => "pre" | "listing" | "xmp",
            "HTMLProgressElement" => "progress",
            "HTMLQuoteElement" => "q" | "blockquote",
            "HTMLSelectElement" => "select",
            "HTMLSourceElement" => "source",
            "HTMLSpanElement" => "span",
            "HTMLTableCaptionElement" => "caption",
            "HTMLTableCellElement" => "td" | "th",
            "HTMLTableColElement" => "col" | "colgroup",
            "HTMLTableElement" => "table",
            "HTMLTableRowElement" => "tr",
            "HTMLTableSectionElement" => "tbody" | "thead" | "tfoot",
            "HTMLTemplateElement" => "template",
            "HTMLTextAreaElement" => "textarea",
            "HTMLTimeElement" => "time",
            "HTMLTitleElement" => "title",
            "HTMLTrackElement" => "track",
            "HTMLMarqueeElement" => "marquee",
            "HTMLMenuElement" => "menu",
            "HTMLPictureElement" => "picture",
            "HTMLUListElement" => "ul",
            "HTMLUnknownElement",
        }
    }
    svg_interface(_ => "SVGElement") {
        "Element" {
            "SVGElement",
        }
        "SVGElement" {
            "SVGGraphicsElement",
        }
        "SVGGraphicsElement" {
            "SVGAElement" => "a",
            "SVGForeignObjectElement" => "foreignObject",
            "SVGGElement" => "g",
            "SVGImageElement" => "image",
            "SVGSVGElement" => "svg",
            "SVGUseElement" => "use",
            "SVGGeometryElement",
        }
        "SVGGeometryElement" {
            "SVGCircleElement" => "circle",
            "SVGEllipseElement" => "ellipse",
            "SVGLineElement" => "line",
            "SVGPathElement" => "path",
            "SVGPolygonElement" => "polygon",
            "SVGPolylineElement" => "polyline",
            "SVGRectElement" => "rect",
        }
        "SVGGraphicsElement" {
            "SVGTextContentElement",
        }
        "SVGTextContentElement" {
            "SVGTextPathElement" => "textPath",
            "SVGTextPositioningElement",
        }
        "SVGTextPositioningElement" {
            "SVGTextElement" => "text",
            "SVGTSpanElement" => "tspan",
        }
        "SVGElement" {
            "SVGScriptElement" => "script",
            "SVGStyleElement" => "style",
            "SVGClipPathElement" => "clipPath",
            "SVGMaskElement" => "mask",
            "SVGFilterElement" => "filter",
            "SVGFEBlendElement" => "feBlend",
            "SVGFEColorMatrixElement" => "feColorMatrix",
            "SVGFEComponentTransferElement" => "feComponentTransfer",
            "SVGFECompositeElement" => "feComposite",
            "SVGFEConvolveMatrixElement" => "feConvolveMatrix",
            "SVGFEDiffuseLightingElement" => "feDiffuseLighting",
            "SVGFEDistantLightElement" => "feDistantLight",
            "SVGFEPointLightElement" => "fePointLight",
            "SVGFESpotLightElement" => "feSpotLight",
            "SVGFEDisplacementMapElement" => "feDisplacementMap",
            "SVGFEDropShadowElement" => "feDropShadow",
            "SVGFEFloodElement" => "feFlood",
            "SVGFEGaussianBlurElement" => "feGaussianBlur",
            "SVGFEImageElement" => "feImage",
            "SVGFEMergeElement" => "feMerge",
            "SVGFEMergeNodeElement" => "feMergeNode",
            "SVGFEMorphologyElement" => "feMorphology",
            "SVGFEOffsetElement" => "feOffset",
            "SVGFESpecularLightingElement" => "feSpecularLighting",
            "SVGFETileElement" => "feTile",
            "SVGFETurbulenceElement" => "feTurbulence",
            "SVGComponentTransferFunctionElement",
        }
        "SVGComponentTransferFunctionElement" {
            "SVGFEFuncRElement" => "feFuncR",
            "SVGFEFuncGElement" => "feFuncG",
            "SVGFEFuncBElement" => "feFuncB",
            "SVGFEFuncAElement" => "feFuncA",
        }
    }
}

pub(crate) fn element_proto_name(h: &WebHost, n: NodeId, el: &ElementData) -> &'static str {
    if !h.known_namespace(n, el.ns) { return "Element"; }
    match el.ns {
        Namespace::Html => html_interface(&el.tag),
        Namespace::Svg => svg_interface(&el.tag),
        Namespace::MathMl => "MathMLElement",
    }
}

/// Web IDL brand checks follow the element's interface, even if script
/// replaces its JavaScript prototype or borrows an accessor across realms.
pub(crate) fn implements(h: &WebHost, node: NodeId, interface: &str) -> bool {
    let Some(el) = h.page.dom.element_data(node) else { return false };
    if interface == "HTMLElement" { return el.ns == Namespace::Html && h.known_namespace(node, el.ns); }
    let mut name = element_proto_name(h, node, el);
    loop {
        if name == interface { return true; }
        let Some(parent) = element_parent(name) else { return false };
        name = parent;
    }
}

// Interfaces installed with the core APIs, generic elements and unknown names.
fn other_html_interface(tag: &str) -> &'static str {
    match tag {
        "canvas" => "HTMLCanvasElement",
        "iframe" => "HTMLIFrameElement",
        "script" => "HTMLScriptElement",
        "slot" => "HTMLSlotElement",
        "style" => "HTMLStyleElement",
        "abbr" | "acronym" | "address" | "article" | "aside" | "b" | "basefont" | "bdi" | "bdo"
        | "big" | "center" | "cite" | "code" | "dd" | "dfn" | "dt" | "em"
        | "figcaption" | "figure" | "footer" | "header" | "hgroup" | "i" | "kbd"
        | "main" | "mark" | "nav" | "nobr" | "noembed" | "noframes" | "noscript"
        | "plaintext" | "rb" | "rp" | "rt" | "rtc" | "ruby" | "s" | "samp" | "search" | "section"
        | "small" | "strike" | "strong" | "sub" | "summary" | "sup" | "tt" | "u"
        | "var" | "wbr" => "HTMLElement",
        tag if is_valid_custom_element_name(tag) => "HTMLElement",
        _ => "HTMLUnknownElement",
    }
}

fn ordered_tokens(raw: &str) -> impl Iterator<Item = &str> {
    let mut seen = std::collections::HashSet::new();
    raw.split_ascii_whitespace().filter(move |&token| seen.insert(token))
}

fn token_attr_name(vm: &Vm, h: &WebHost, t: JsValue) -> String {
    let raw = h.unwrap_proxy_target(vm, t, HostClass::DomTokenList);
    let val = crate::js_host::internal(vm, raw, 0);
    val.as_str_id().map_or_else(|| "class".to_owned(), |id| vm.str_of(id).to_string())
}

pub(crate) fn wrap_token_list(vm: &mut Vm, h: &mut WebHost, n: NodeId, attr: &str) -> JsValue {
    if attr == "class" {
        if let Some(obj) = h.wrapper(n, WrapperKind::ClassList) {
            return JsValue::from_obj(obj);
        }
    }
    let internal = if attr == "class" { vec![] } else { vec![vm.new_string(attr)] };
    let id = u64::from(n.0.get()) | if attr == "class" { 0 } else { UNCACHED_TOKEN_LIST };
    let target = h.alloc(vm, HostClass::DomTokenList, id, internal);
    vm.temp_roots.push(target);
    let handler = h.realm_intrinsics(vm).tokenlist_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    if attr == "class" {
        h.cache_wrapper(n, WrapperKind::ClassList, proxy);
    }
    JsValue::from_obj(proxy)
}

fn token_index(cx: &mut JsContext, key: JsValue) -> JsResult<Option<usize>> {
    if key.is_symbol() { return Ok(None); }
    Ok(canonical_index(&cx.to_string(key)?))
}

fn token_raw<'a>(vm: &mut Vm, h: &'a WebHost, target: JsValue) -> JsResult<&'a str> {
    let n = h.node(vm, target, HostClass::DomTokenList)?;
    let attr = token_attr_name(vm, h, target);
    Ok(h.page.dom.get_attr(n, &attr).unwrap_or(""))
}

fn token_at(cx: &mut JsContext, target: JsValue, index: usize) -> JsResult<Option<JsValue>> {
    let (vm, h) = host_parts(cx)?;
    let raw = token_raw(vm, h, target)?;
    Ok(ordered_tokens(raw).nth(index).map(|s| vm.new_string(s)))
}

fn token_count(cx: &mut JsContext, target: JsValue) -> JsResult<usize> {
    with_host(cx, |vm, h| Ok(ordered_tokens(token_raw(vm, h, target)?).count()))
}

pub(crate) fn build_token_list_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    method(vm, handler, "get", 3, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if let Some(i) = token_index(cx, a[1])? {
            return Ok(token_at(cx, a[0], i)?.unwrap_or(JsValue::UNDEFINED));
        }
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if let Some(i) = token_index(cx, a[1])? {
            return Ok(JsValue::from_bool(i < token_count(cx, a[0])?));
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        if let Some(i) = token_index(cx, a[1])? {
            let Some(value) = token_at(cx, a[0], i)? else { return Ok(JsValue::UNDEFINED) };
            return Ok(readonly_descriptor(cx.vm, value, true));
        }
        reflect(cx, "getOwnPropertyDescriptor", a)
    });
    // Indexed properties have no setter: nothing defines or deletes one.
    method(vm, handler, "defineProperty", 3, |cx, _, a| {
        if index_key(cx, a[1])?.is_some() { return Ok(JsValue::FALSE); }
        reflect(cx, "defineProperty", a)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        if let Some(i) = index_key(cx, a[1])? {
            return Ok(JsValue::from_bool(i >= token_count(cx, a[0])?));
        }
        reflect(cx, "deleteProperty", a)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let own = cx.mop_own_keys(a[0].as_obj().unwrap())?;
        let len = token_count(cx, a[0])?;
        let mut keys: Vec<_> = (0..len).map(|i| cx.vm.new_string(&i.to_string())).collect();
        keys.extend(own.into_iter().map(|atom| cx.vm.atom_to_value(atom)));
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

/// `Reflect[name](...args)`: the ordinary internal method a legacy platform object's
/// proxy trap falls back to.
pub(crate) fn reflect(cx: &mut JsContext<'_>, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let reflect = crate::js_host::own(cx.vm, cx.vm.global, "Reflect");
    let Some(object) = reflect.as_obj() else { return Err(cx.vm.type_error("Reflect is unavailable")) };
    let function = crate::js_host::own(cx.vm, object, name);
    cx.call(function, reflect, args)
}

pub(crate) fn token_list_for(cx: &mut JsContext<'_>, t: JsValue, attr: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    Ok(wrap_token_list(vm, h, n, attr))
}

const IFRAME_SANDBOX_TOKENS: &[&str] = &[
    "allow-downloads",
    "allow-forms",
    "allow-modals",
    "allow-orientation-lock",
    "allow-pointer-lock",
    "allow-popups",
    "allow-popups-to-escape-sandbox",
    "allow-presentation",
    "allow-same-origin",
    "allow-scripts",
    "allow-storage-access-by-user-activation",
    "allow-top-navigation",
    "allow-top-navigation-by-user-activation",
    "allow-top-navigation-to-custom-protocols",
];

const LINK_REL_TOKENS: &[&str] = &[
    "alternate",
    "canonical",
    "dns-prefetch",
    "expect",
    "icon",
    "manifest",
    "modulepreload",
    "next",
    "pingback",
    "preconnect",
    "prefetch",
    "preload",
    "prev",
    "privacy-policy",
    "search",
    "stylesheet",
    "terms-of-service",
];

const ANCHOR_REL_TOKENS: &[&str] = &[
    "alternate",
    "author",
    "bookmark",
    "external",
    "help",
    "license",
    "next",
    "nofollow",
    "noopener",
    "noreferrer",
    "opener",
    "prev",
    "privacy-policy",
    "search",
    "tag",
    "terms-of-service",
];

const FORM_REL_TOKENS: &[&str] = &[
    "external",
    "help",
    "license",
    "next",
    "nofollow",
    "noopener",
    "noreferrer",
    "opener",
    "prev",
    "search",
];

const BLOCKING_TOKENS: &[&str] = &["render"];

fn supported_tokens(h: &WebHost, n: NodeId, attr: &str) -> Option<&'static [&'static str]> {
    let el = h.page.dom.element_data(n)?;
    if !h.known_namespace(n, el.ns) { return None; }
    let is_html = el.ns == Namespace::Html;
    let is_svg = el.ns == Namespace::Svg;
    match attr {
        "sandbox" if is_html && el.tag == "iframe" => Some(IFRAME_SANDBOX_TOKENS),
        "rel" if is_html && el.tag == "link" => Some(LINK_REL_TOKENS),
        "rel" if (is_html && matches!(el.tag.as_str(), "a" | "area")) || (is_svg && el.tag == "a") => {
            Some(ANCHOR_REL_TOKENS)
        }
        "rel" if is_html && el.tag == "form" => Some(FORM_REL_TOKENS),
        "blocking" if is_html && matches!(el.tag.as_str(), "link" | "script" | "style") => {
            Some(BLOCKING_TOKENS)
        }
        _ => None,
    }
}

fn token_list(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let (n, attr) = with_host(cx, |vm, h| {
        Ok((h.node(vm, t, HostClass::DomTokenList)?, token_attr_name(vm, h, t)))
    })?;
    let count = match op {
        "length" | "value" => 0, "replace" => 2, "add" | "remove" => a.len(), _ => 1,
    };
    if a.len() < count { return Err(cx.vm.type_error("Missing token list argument")); }
    let index = if op == "item" { cx.to_uint32(a[0])? as usize } else { 0 };
    let force = a.get(1).filter(|v| !v.is_undefined()).map(|&v| cx.vm.truthy(v));
    let tokens = if op == "item" { Vec::new() } else {
        a[..count].iter().map(|&v| cx.to_string(v)).collect::<JsResult<Vec<_>>>()?
    };
    let value = with_host(cx, |vm, h| {
        let raw = h.page.dom.get_attr(n, &attr);
        let text = raw.unwrap_or("");
        match op {
            "length" => return Ok(JsValue::number(ordered_tokens(text).count() as f64)),
            "value" => return Ok(vm.new_string(text)),
            "setValue" => { ce_attr(h, n, &attr, Some(&tokens[0])); return Ok(JsValue::UNDEFINED); }
            "item" => return Ok(ordered_tokens(text).nth(index).map_or(JsValue::NULL, |s| vm.new_string(s))),
            "contains" => return Ok(JsValue::from_bool(text.split_ascii_whitespace().any(|s| s == &*tokens[0]))),
            "supports" => {
                let Some(vocab) = supported_tokens(h, n, &attr) else {
                    return Err(vm.type_error("This attribute has no supported token vocabulary"));
                };
                return Ok(JsValue::from_bool(
                    vocab.iter().any(|&kw| tokens[0].eq_ignore_ascii_case(kw)),
                ));
            }
            _ => {}
        }
        if tokens.iter().any(|t| t.is_empty()) {
            return Err(h.dom_exception(vm, "SyntaxError", "A token cannot be empty"));
        }
        if tokens.iter().any(|t| t.bytes().any(|b| b.is_ascii_whitespace())) {
            return Err(h.dom_exception(vm, "InvalidCharacterError", "A token cannot contain ASCII whitespace"));
        }
        let mut list: Vec<&str> = ordered_tokens(text).collect();
        let mut result = JsValue::UNDEFINED;
        let mut changed = false;
        for token in &tokens {
            let at = list.iter().position(|&s| s == &**token);
            match op {
                "toggle" => {
                    let want = force.unwrap_or(at.is_none());
                    result = JsValue::from_bool(want);
                    if want == at.is_some() { return Ok(result); }
                    changed = true;
                    if let Some(i) = at { list.remove(i); } else { list.push(token); }
                }
                "add" if at.is_none() => { list.push(token); changed = true; }
                "remove" => if let Some(i) = at { list.remove(i); changed = true; },
                "replace" => {
                    let Some(old) = at else { return Ok(JsValue::FALSE); };
                    let new = list.iter().position(|&s| s == &*tokens[1]);
                    if let Some(other) = new.filter(|i| *i != old) {
                        list.remove(old.max(other));
                        list[old.min(other)] = &tokens[1];
                    } else { list[old] = &tokens[1]; }
                    changed = true;
                    result = JsValue::TRUE;
                    break;
                }
                _ => {}
            }
        }
        if changed || (matches!(op, "add" | "remove") && raw.is_some()) {
            ce_attr(h, n, &attr, Some(&list.join(" ")));
        }
        Ok(result)
    })?;
    if matches!(op, "length" | "value" | "contains" | "item" | "supports") { Ok(value) } else { mutated(cx, value) }
}

/// The SVG animated-value interfaces (`SVGAnimatedString`, ...) and `SVGAElement.href`.
pub(crate) fn install_svg_animated(vm: &mut Vm, h: &mut WebHost) {
    svg_fe_js::install_animated(vm, h);
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    if h.config.worker_scope.is_some() {
        // The SVG element interfaces are Window-only.
        for (name, _) in ELEMENT_INTERFACES.iter().filter(|(name, _)| name.starts_with("SVG")) {
            let key = vm.atoms.intern(name);
            let global = vm.global;
            vm.delete_own(global, key);
        }
    }
    svg_fe_js::install(vm, h);
    let tokens = h.bootstrap_root_proto("DOMTokenList");
    crate::js_host::named_methods!(vm, tokens, token_list,
        "toggle": 1, "contains": 1, "item": 1, "supports": 1,
        "add": 0, "remove": 0, "replace": 2,
    );
    method(vm, tokens, "toString", 0, |cx, t, _| token_list(cx, t, &[], "value"));
    accessor(vm, tokens, "length", Some(|cx, t, a| token_list(cx, t, a, "length")), None);
    accessor(vm, tokens, "value", Some(|cx, t, a| token_list(cx, t, a, "value")), Some(|cx, t, a| token_list(cx, t, a, "setValue")));
    let arr = vm.realm.array_proto;
    for name in ["keys", "values", "entries", "forEach"] {
        let f = crate::js_host::own(vm, arr, name);
        let key = vm.atoms.intern(name);
        // `iterable<DOMString>` members are enumerable (Web IDL §3.7.9).
        vm.define_value(tokens, key, f, PropFlags::DEFAULT);
    }
    vm.define_value(tokens, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);

    for iface in ["HTMLAnchorElement", "HTMLAreaElement", "HTMLLinkElement", "HTMLFormElement", "SVGAElement"] {
        accessor(vm, h.bootstrap_root_proto(iface), "relList",
            Some(|cx, t, _| token_list_for(cx, t, "rel")),
            Some(|cx, t, a| put_forwards(cx, t, "relList", "value", arg(a, 0))));
    }
    for iface in ["HTMLLinkElement", "HTMLScriptElement", "HTMLStyleElement"] {
        accessor(vm, h.bootstrap_root_proto(iface), "blocking",
            Some(|cx, t, _| token_list_for(cx, t, "blocking")),
            Some(|cx, t, a| put_forwards(cx, t, "blocking", "value", arg(a, 0))));
    }
    for iface in ["HTMLLinkElement", "HTMLStyleElement"] {
        accessor(vm, h.bootstrap_root_proto(iface), "media", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            Ok(vm.new_string(h.page.dom.get_attr(n, "media").unwrap_or("")))
        })), Some(|cx, t, a| set_attr_val(cx, t, "media", arg(a, 0))));
    }
    accessor(vm, h.bootstrap_root_proto("MathMLElement"), "relList",
        Some(|cx, t, _| {
            let is_a = with_dom_node(cx, t, |_, h, n| {
                Ok(h.page.dom.element_data(n).is_some_and(|e| e.tag == "a"))
            })?;
            if is_a { token_list_for(cx, t, "rel") } else { Ok(JsValue::UNDEFINED) }
        }),
        Some(|cx, t, a| set_attr_val(cx, t, "rel", arg(a, 0))));
    accessor(vm, h.bootstrap_root_proto("HTMLIFrameElement"), "sandbox",
        Some(|cx, t, _| token_list_for(cx, t, "sandbox")),
        Some(|cx, t, a| put_forwards(cx, t, "sandbox", "value", arg(a, 0))));
    accessor(vm, h.bootstrap_root_proto("HTMLLinkElement"), "sizes",
        Some(|cx, t, _| token_list_for(cx, t, "sizes")),
        Some(|cx, t, a| put_forwards(cx, t, "sizes", "value", arg(a, 0))));
    accessor(vm, h.bootstrap_root_proto("HTMLOutputElement"), "htmlFor",
        Some(|cx, t, _| token_list_for(cx, t, "for")),
        Some(|cx, t, a| put_forwards(cx, t, "htmlFor", "value", arg(a, 0))));
    accessor(vm, h.bootstrap_root_proto("HTMLLabelElement"), "htmlFor",
        Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            Ok(vm.new_string(h.page.dom.get_attr(n, "for").unwrap_or("")))
        })),
        Some(|cx, t, a| set_attr_val(cx, t, "for", arg(a, 0))));
    accessor(vm, h.bootstrap_root_proto("HTMLDetailsElement"), "open",
        Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
            Ok(JsValue::from_bool(h.page.dom.has_attr(n, "open")))
        })),
        Some(|cx, t, a| {
            let truth = cx.vm.truthy(arg(a, 0));
            with_dom_node(cx, t, |_, h, n| {
                ce_attr(h, n, "open", truth.then_some(""));
                crate::elem_bindings::changed(h, n, "open");
                Ok(JsValue::UNDEFINED)
            })?;
            mutated(cx, JsValue::UNDEFINED)
        }));
    accessor(vm, h.bootstrap_root_proto("HTMLSelectElement"), "options",
        Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            Ok(wrap_collection(vm, h, LiveCollection { root: n, kind: LiveCollectionKind::Options }))
        })),
        None);
    method(vm, h.bootstrap_root_proto("HTMLSelectElement"), "add", 1, select_add);
    method(vm, h.bootstrap_root_proto("HTMLSelectElement"), "remove", 0, select_remove);
    accessor(vm, h.bootstrap_root_proto("HTMLSelectElement"), "selectedIndex",
        Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
            let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
            let idx = opts.iter().position(|&opt| crate::html_controls::option_is_selected(h, opt));
            Ok(JsValue::from_i32(idx.map_or(-1, |i| i as i32)))
        })),
        Some(|cx, t, a| {
            let target_idx = cx.to_int32(arg(a, 0))?;
            let (_, h, n) = node_parts(cx, t)?;
            let opts = eval_collection(h, &LiveCollection { root: n, kind: LiveCollectionKind::Options });
            for (i, &opt) in opts.iter().enumerate() {
                h.attrs.option_selected.insert(opt, i as i32 == target_idx);
            }
            h.dirty.style = true;
            Ok(JsValue::UNDEFINED)
        }));

    crate::collections_js::install(vm, h);
    crate::html_controls::install(vm, h);
    install_radio_node_list(vm, h);
    install_window_properties(vm, h);
}

/// The elements of `doc` that hold its child windows, in the order the windows were made: every `iframe` and `frame`, and an
/// `object` or `embed` that shows a document.
pub(crate) fn child_iframes(h: &WebHost, doc: NodeId) -> Vec<NodeId> {
    let dom = &h.page.dom;
    let shown = |n: NodeId| h.frames.by_iframe.get(&n).is_some_and(|f| f.active) && !h.frames.failed_objects.contains_key(&n);
    let mut frames: Vec<NodeId> = dom.descendants(doc)
        .filter(|&n| n != doc && !h.frames.pending_setup.contains(&n) && dom.element_data(n).is_some_and(|e| {
            e.is_html("iframe") || e.is_html("frame") || (e.is_html("object") || e.is_html("embed")) && shown(n)
        }))
        .collect();
    frames.sort_by_key(|f| h.frames.by_iframe.get(f).filter(|f| f.active).map_or(u64::MAX, |f| f.order));
    frames
}

/// The child window `name` names in the window of `doc`: the first of that name, which hides any
/// later one. A child of another origin counts only where its container gives the name, not when
/// the document in it took the name itself.
pub(crate) fn named_child(h: &WebHost, doc: NodeId, name: &str) -> Option<NodeId> {
    if name.is_empty() { return None; }
    let attribute = |f: NodeId| h.page.dom.get_attr(f, "name") == Some(name);
    let shown = |f: NodeId| h.frames.by_iframe.get(&f).filter(|s| s.active);
    let child = child_iframes(h, doc).into_iter().find(|&f| shown(f).map_or_else(|| attribute(f), |s| s.name == name))?;
    let readable = attribute(child)
        || shown(child).is_some_and(|s| h.document_origin(s.doc).same_origin(&h.document_origin(doc)));
    readable.then_some(child)
}

fn window_doc_for(vm: &Vm, h: &WebHost, receiver: JsValue) -> Option<NodeId> {
    let ctx = crate::frame_proxy::resolve_window_ctx(vm, h, receiver)?;
    crate::frame_proxy::context_doc(h, ctx)
}

/// The document of the window the current realm belongs to, shown or not.
fn realm_document(vm: &Vm, h: &WebHost) -> NodeId {
    crate::frame_proxy::current_frame_realm(vm, h).map_or(h.page.doc, |realm| realm.doc)
}

/// The child browsing context or element(s) `name` names in the window of the current realm.
/// With `indexed`, a number names that child window first, as `window[0]` reads it.
fn window_named_value(cx: &mut JsContext<'_>, name: String, indexed: bool) -> JsResult<Option<JsValue>> {
    if name.is_empty() { return Ok(None); }
    let matched = with_host(cx, |vm, h| {
        let doc = realm_document(vm, h);
        let index = parse_col_index(&name).filter(|_| indexed);
        let frame = index.and_then(|i| child_iframes(h, doc).get(i).copied()).or_else(|| named_child(h, doc, &name));
        Ok(Some((doc, frame)))
    })?;
    let Some((doc, frame_match)) = matched else { return Ok(None); };
    if let Some(iframe) = frame_match {
        if crate::frames::ensure_frame(cx, iframe)?.is_some() {
            return with_host(cx, |vm, h| {
                let caller = crate::frame_proxy::caller_context(vm, h);
                Ok(crate::frame_proxy::window_ref_for(vm, h, Some(iframe), caller).map(JsValue::from_obj))
            });
        }
    }
    let (vm, h) = host_parts(cx)?;
    let elems = window_named_elements(&h.page.dom, doc, &name);
    Ok(match elems.len() {
        0 => None,
        1 => Some(h.wrap_node(vm, elems[0])),
        _ => Some(wrap_collection(vm, h, LiveCollection { root: doc, kind: LiveCollectionKind::WindowNamed(name) })),
    })
}

pub(crate) fn make_window_properties_proxy(vm: &mut Vm, event_target_proto: ObjId) -> ObjId {
    let mark = vm.temp_roots.len();
    let target = vm.alloc_ordinary(Some(event_target_proto));
    vm.temp_roots.push(JsValue::from_obj(target));
    vm.set_immutable_prototype(target);
    let handler = vm.new_object();
    vm.temp_roots.push(JsValue::from_obj(handler));
    method(vm, handler, "has", 2, |cx, _, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target_obj, key)? { return Ok(JsValue::TRUE); }
        if a[1].is_symbol() { return Ok(JsValue::FALSE); }
        let name = cx.to_string(a[1])?.to_string();
        if name.is_empty() { return Ok(JsValue::FALSE); }
        let (vm, h) = host_parts(cx)?;
        let doc = realm_document(vm, h);
        if let Some(i) = parse_col_index(&name) {
            if i < child_iframes(h, doc).len() { return Ok(JsValue::TRUE); }
        }
        Ok(JsValue::from_bool(named_child(h, doc, &name).is_some() || !window_named_elements(&h.page.dom, doc, &name).is_empty()))
    });
    method(vm, handler, "get", 3, |cx, _, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target_obj, key)? { return cx.get_prop(target_obj, key, a[2]); }
        if a[1].is_symbol() { return Ok(JsValue::UNDEFINED); }
        let name = cx.to_string(a[1])?.to_string();
        // The names are those of the window whose object this is, whatever the receiver.
        let indexed = with_host(cx, |vm, h| Ok(crate::frame_proxy::resolve_window_ctx(vm, h, a[2]).is_some()))?;
        Ok(window_named_value(cx, name, indexed)?.unwrap_or(JsValue::UNDEFINED))
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        let target_obj = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        let desc = |cx: &mut JsContext<'_>, value, writable, enumerable| {
            let desc = cx.vm.new_object();
            field(cx.vm, desc, "value", value);
            field(cx.vm, desc, "writable", JsValue::from_bool(writable));
            field(cx.vm, desc, "enumerable", JsValue::from_bool(enumerable));
            field(cx.vm, desc, "configurable", JsValue::TRUE);
            JsValue::from_obj(desc)
        };
        if let Some((SlotValue::Data(value), _)) = cx.vm.get_own(target_obj, key) {
            return Ok(desc(cx, value, false, false));
        }
        // The named property visibility algorithm: the prototype chain hides a name.
        if a[1].is_symbol() || cx.mop_has(target_obj, key)? { return Ok(JsValue::UNDEFINED); }
        let name = cx.to_string(a[1])?.to_string();
        Ok(match window_named_value(cx, name, false)? {
            Some(value) => desc(cx, value, true, false),
            None => JsValue::UNDEFINED,
        })
    });
    for name in ["defineProperty", "deleteProperty", "preventExtensions"] {
        method(vm, handler, name, 1, |_, _, _| Ok(JsValue::FALSE));
    }
    vm.set_object_proto(handler, None);
    vm.define_tag(target, "WindowProperties");
    let proxy = vm.alloc_proxy(Some(target), Some(handler), false, false);
    vm.temp_roots.truncate(mark);
    proxy
}

/// `window.length`: the number of child browsing contexts of `receiver`.
pub(crate) fn window_length(vm: &Vm, h: &WebHost, receiver: JsValue) -> usize {
    window_doc_for(vm, h, receiver).map_or(0, |doc| child_iframes(h, doc).len())
}

fn install_window_properties(vm: &mut Vm, h: &WebHost) {
    let win_proto = h.bootstrap_root_proto("Window");
    let proxy = make_window_properties_proxy(vm, h.bootstrap_root_proto("EventTarget"));
    vm.set_object_proto(win_proto, Some(proxy));
}

/// The setter of a `[PutForwards]` attribute (Web IDL §3.7.6): gets `attribute` of `t`
/// and sets `forwarded` of the object it answers.
pub(crate) fn put_forwards(cx: &mut JsContext<'_>, t: JsValue, attribute: &str, forwarded: &str, value: JsValue) -> JsResult<JsValue> {
    node_receiver(cx, t)?;
    let target = cx.get_named(t, attribute)?;
    let Some(object) = target.as_obj() else { return Err(cx.vm.type_error("Expected an object to forward to")) };
    let mark = cx.root_mark();
    cx.root(target);
    let key = cx.vm.atoms.intern(forwarded);
    let result = cx.set_prop(object, key, value, target);
    cx.root_reset(mark);
    result?;
    Ok(JsValue::UNDEFINED)
}

fn set_attr_val(cx: &mut JsContext<'_>, t: JsValue, attr: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?.to_string();
    with_dom_node(cx, t, |_, h, n| {
        ce_attr(h, n, attr, Some(&val));
        crate::elem_bindings::changed(h, n, attr);
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}
