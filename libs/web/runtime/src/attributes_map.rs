#![forbid(unsafe_code)]
//! `NamedNodeMap` (`element.attributes`) and `Node` namespace lookups (WHATWG DOM §4.4).
use super::*;
use crate::collections_js::{canonical_index, readonly_descriptor};
use crate::js_host::WrapperKind;

fn supported_name(h: &WebHost, el: NodeId, key: &str) -> bool {
    if key.bytes().any(|b| b.is_ascii_uppercase()) && h.is_html_element_in_html_doc(el) { return false; }
    h.attrs.iter(&h.page.dom, el).any(|a| a.named(key))
}

fn named_map_indexed(vm: &mut Vm, h: &mut WebHost, el: NodeId, i: usize) -> JsResult<Option<JsValue>> {
    let Some(a) = h.attrs.iter(&h.page.dom, el).nth(i) else { return Ok(None) };
    let doc = h.owner_document(el);
    h.attr_node_ns(vm, doc, Some(el), a.ns.map(str::to_owned), a.prefix.map(str::to_owned), a.local.to_owned()).map(Some)
}

/// Ordinary properties take precedence over names. An indexed get may fall through
/// when out of range, but a descriptor for that index is always absent.
fn map_property(cx: &mut JsContext, target: JsValue, key: JsValue, descriptor: bool) -> JsResult<Option<JsValue>> {
    if key.is_symbol() { return Ok(None); }
    let name = cx.to_string(key)?;
    if let Some(i) = canonical_index(&name) {
        let value = with_host(cx, |vm, h| {
            let el = map_element(vm, h, target)?;
            named_map_indexed(vm, h, el, i)
        })?;
        if descriptor {
            return Ok(Some(value.map_or(JsValue::UNDEFINED, |v| readonly_descriptor(cx.vm, v, true))));
        }
        if value.is_some() { return Ok(value); }
    }
    let atom = cx.to_property_key(key)?;
    if cx.mop_has(target.as_obj().unwrap(), atom)? { return Ok(None); }
    let (vm, h) = host_parts(cx)?;
    let el = map_element(vm, h, target)?;
    if supported_name(h, el, &name) {
        let value = get_attr_node_qualified(vm, h, el, &name)?;
        if !value.is_null() {
            return Ok(Some(if descriptor { readonly_descriptor(vm, value, false) } else { value }));
        }
    }
    Ok(Some(JsValue::UNDEFINED))
}

pub(crate) fn build_named_node_map_handler(vm: &mut Vm) -> makepad_js::ObjId {
    let handler = vm.new_object();
    method(vm, handler, "get", 3, |cx, _, a| {
        if let Some(value) = map_property(cx, a[0], a[1], false)? { return Ok(value); }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(a[0].as_obj().unwrap(), key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(a[0].as_obj().unwrap(), key)? { return Ok(JsValue::TRUE); }
        if a[1].is_symbol() { return Ok(JsValue::FALSE); }
        let name = cx.to_string(a[1])?;
        let (vm, h) = host_parts(cx)?;
        let el = map_element(vm, h, a[0])?;
        let indexed = canonical_index(&name).is_some_and(|i| i < h.attrs.iter(&h.page.dom, el).len());
        Ok(JsValue::from_bool(indexed || supported_name(h, el, &name)))
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        if let Some(desc) = map_property(cx, a[0], a[1], true)? { return Ok(desc); }
        crate::html_interfaces::reflect(cx, "getOwnPropertyDescriptor", a)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (len, names) = with_host(cx, |vm, h| {
            let el = map_element(vm, h, a[0])?;
            let html = h.is_html_element_in_html_doc(el);
            let attrs = h.attrs.iter(&h.page.dom, el);
            let len = attrs.len();
            let mut seen = HashSet::new();
            let names = attrs.map(|a| a.qualified_name())
                .filter(|s| !html || !s.bytes().any(|b| b.is_ascii_uppercase()))
                .filter(|s| canonical_index(s).is_none())
                .map(|s| vm.atoms.intern(&s)).filter(|&key| seen.insert(key)).collect::<Vec<_>>();
            Ok((len, names))
        })?;
        let mut keys = Vec::with_capacity(len + names.len());
        for i in 0..len { keys.push(cx.vm.new_string(&i.to_string())); }
        for atom in names {
            if !cx.mop_has(target, atom)? { keys.push(cx.vm.atom_to_value(atom)); }
        }
        // The object's own properties follow the supported ones.
        keys.extend(cx.mop_own_keys(target)?.into_iter().map(|atom| cx.vm.atom_to_value(atom)));
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

/// Returns the live `NamedNodeMap` Proxy for `element.attributes`.
pub(crate) fn build_named_node_map(vm: &mut Vm, h: &mut WebHost, el: NodeId) -> JsResult<JsValue> {
    if let Some(obj) = h.wrapper(el, WrapperKind::Attributes) {
        return Ok(JsValue::from_obj(obj));
    }
    let target = h.alloc(vm, HostClass::NamedNodeMap, u64::from(el.0.get()), vec![]);
    vm.temp_roots.push(target);
    let handler = h.realm_intrinsics(vm).namednodemap_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    h.cache_wrapper(el, WrapperKind::Attributes, proxy);
    Ok(JsValue::from_obj(proxy))
}

pub(crate) fn install_named_node_map(vm: &mut Vm, h: &WebHost) {
    let p = h.bootstrap_root_proto("NamedNodeMap");
    accessor(vm, p, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let el = map_element(vm, h, t)?;
        Ok(JsValue::number(h.attrs.iter(&h.page.dom, el).len() as f64))
    })), None);
    vm.define_value(p, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    method(vm, p, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        let (vm, h) = host_parts(cx)?;
        let el = map_element(vm, h, t)?;
        Ok(named_map_indexed(vm, h, el, i)?.unwrap_or(JsValue::NULL))
    });
    method(vm, p, "getNamedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        let (vm, h) = host_parts(cx)?;
        let el = map_element(vm, h, t)?;
        get_attr_node_qualified(vm, h, el, &key)
    });
    method(vm, p, "getNamedItemNS", 2, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        let local = cx.to_string(arg(a, 1))?.to_string();
        let (vm, h) = host_parts(cx)?;
        let el = map_element(vm, h, t)?;
        get_attr_node_ns(vm, h, el, ns.as_deref(), &local)
    });
    for name in ["setNamedItem", "setNamedItemNS"] {
        method(vm, p, name, 1, |cx, t, a| {
            let el = with_host(cx, |vm, h| { let el = map_element(vm, h, t)?; Ok(h.wrap_node(vm, el)) })?;
            crate::attributes::verify_attr_node(cx, el, arg(a, 0))?;
            let v = with_host(cx, |vm, h| {
                let el = map_element(vm, h, t)?;
                let attr_n = h.node(vm, arg(a, 0), HostClass::Node)?;
                set_attr_node(vm, h, el, attr_n)
            })?;
            mutated(cx, v)
        });
    }
    method(vm, p, "removeNamedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        let v = with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            let node_v = get_attr_node_qualified(vm, h, el, &key)?;
            if node_v.is_null() { return Err(h.dom_exception(vm, "NotFoundError", "Attribute not found")); }
            let attr_n = h.node(vm, node_v, HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, v)
    });
    method(vm, p, "removeNamedItemNS", 2, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        let local = cx.to_string(arg(a, 1))?.to_string();
        let v = with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            let node_v = get_attr_node_ns(vm, h, el, ns.as_deref(), &local)?;
            if node_v.is_null() { return Err(h.dom_exception(vm, "NotFoundError", "Attribute not found")); }
            let attr_n = h.node(vm, node_v, HostClass::Node)?;
            remove_attr_node(vm, h, el, attr_n)
        })?;
        mutated(cx, v)
    });
}

fn map_element(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<NodeId> {
    h.node(vm, t, HostClass::NamedNodeMap)
}

/// The context element for DOM namespace lookup and its element ancestors.
fn namespace_context(h: &WebHost, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    let dom = &h.page.dom;
    let first = if let Some(attr) = h.attrs.nodes.get(&node) {
        attr.element
    } else {
        match dom.node(node).map(|n| &n.data) {
            Some(NodeData::Element(_)) => Some(node),
            Some(NodeData::Document { .. }) => dom.document_element(node),
            Some(NodeData::Text(_) | NodeData::Comment(_)) => dom.parent(node),
            _ => None,
        }
    };
    std::iter::successors(first, |&n| dom.parent(n)).take_while(|&n| dom.element_data(n).is_some())
}

/// WHATWG DOM §4.4 "locate a namespace".
pub(super) fn locate_namespace<'a>(h: &'a WebHost, node: NodeId, prefix: Option<&str>) -> Option<&'a str> {
    let dom = &h.page.dom;
    for n in namespace_context(h, node) {
        if prefix == Some("xml") { return Some(XML); }
        if prefix == Some("xmlns") { return Some(XMLNS); }
        let (uri, el_prefix) = h.element_namespace(n, dom.element_data(n)?.ns);
        if !uri.is_empty() && el_prefix == prefix { return Some(uri); }
        for a in h.attrs.iter(dom, n).filter(|a| a.ns == Some(XMLNS)) {
            let declares = a.prefix == Some("xmlns") && Some(a.local) == prefix;
            let default = prefix.is_none() && a.prefix.is_none() && a.local == "xmlns";
            if declares || default { return (!a.value.is_empty()).then_some(a.value); }
        }
    }
    None
}

/// WHATWG DOM §4.4 "locate a namespace prefix".
pub(super) fn locate_prefix<'a>(h: &'a WebHost, node: NodeId, ns: &str) -> Option<&'a str> {
    let dom = &h.page.dom;
    for n in namespace_context(h, node) {
        let (uri, prefix) = h.element_namespace(n, dom.element_data(n)?.ns);
        if uri == ns && prefix.is_some() { return prefix; }
        for a in h.attrs.iter(dom, n) {
            if a.ns == Some(XMLNS) && a.prefix == Some("xmlns") && a.value == ns {
                return Some(a.local);
            }
        }
    }
    None
}
