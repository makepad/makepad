#![forbid(unsafe_code)]
//! `NamedNodeMap` (`element.attributes`) and `Node` namespace lookups (WHATWG DOM §4.4).
use super::*;

fn named_map_supported_names(h: &WebHost, el: NodeId) -> Vec<String> {
    let html_in_html = h.is_html_element_in_html_doc(el);
    let mut names = Vec::new();
    for (_, _, _, qname, _) in h.attrs.snapshot(&h.page.dom, el) {
        if html_in_html && qname.bytes().any(|b| b.is_ascii_uppercase()) { continue; }
        if !names.contains(&qname) { names.push(qname); }
    }
    names
}

fn named_map_indexed(vm: &mut Vm, h: &mut WebHost, el: NodeId, i: usize) -> JsResult<Option<JsValue>> {
    let snap = h.attrs.snapshot(&h.page.dom, el);
    let Some((ns, prefix, local, _, _)) = snap.into_iter().nth(i) else { return Ok(None); };
    let doc = h.owner_document(el);
    h.attr_node_ns(vm, doc, Some(el), ns, prefix, local).map(Some)
}

fn parse_array_index(name: &str) -> Option<usize> {
    let i = name.parse::<usize>().ok()?;
    (name == i.to_string()).then_some(i)
}

pub(crate) fn build_named_node_map_handler(vm: &mut Vm) -> makepad_js::ObjId {
    let handler = vm.new_object();
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_array_index(&name) {
                if let Some(v) = with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    named_map_indexed(vm, h, el, i)
                })? {
                    return Ok(v);
                }
            }
            let key = cx.to_property_key(a[1])?;
            if cx.mop_has(target, key)? {
                return cx.get_prop(target, key, a[2]);
            }
            return with_host(cx, |vm, h| {
                let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                if named_map_supported_names(h, el).iter().any(|s| s == &name) {
                    let v = get_attr_node_qualified(vm, h, el, &name)?;
                    return Ok(if v.is_null() { JsValue::UNDEFINED } else { v });
                }
                Ok(JsValue::UNDEFINED)
            });
        }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target, key)? { return Ok(JsValue::TRUE); }
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            return with_host(cx, |vm, h| {
                let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                if let Some(i) = parse_array_index(&name) {
                    if i < h.attrs.snapshot(&h.page.dom, el).len() { return Ok(JsValue::TRUE); }
                }
                Ok(JsValue::from_bool(named_map_supported_names(h, el).iter().any(|s| s == &name)))
            });
        }
        Ok(JsValue::FALSE)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_array_index(&name) {
                return with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    let Some(val) = named_map_indexed(vm, h, el, i)? else { return Ok(JsValue::UNDEFINED); };
                    let desc = vm.new_object();
                    field(vm, desc, "value", val);
                    field(vm, desc, "enumerable", JsValue::TRUE);
                    field(vm, desc, "configurable", JsValue::TRUE);
                    field(vm, desc, "writable", JsValue::FALSE);
                    Ok(JsValue::from_obj(desc))
                });
            }
            let key = cx.to_property_key(a[1])?;
            if !cx.mop_has(target, key)? {
                return with_host(cx, |vm, h| {
                    let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
                    if named_map_supported_names(h, el).iter().any(|s| s == &name) {
                        let val = get_attr_node_qualified(vm, h, el, &name)?;
                        if !val.is_null() {
                            let desc = vm.new_object();
                            field(vm, desc, "value", val);
                            field(vm, desc, "enumerable", JsValue::FALSE);
                            field(vm, desc, "configurable", JsValue::TRUE);
                            field(vm, desc, "writable", JsValue::FALSE);
                            return Ok(JsValue::from_obj(desc));
                        }
                    }
                    Ok(JsValue::UNDEFINED)
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (len, names) = with_host(cx, |vm, h| {
            let el = h.node(vm, a[0], HostClass::NamedNodeMap)?;
            Ok((h.attrs.snapshot(&h.page.dom, el).len(), named_map_supported_names(h, el)))
        })?;
        let mut keys = Vec::with_capacity(len + names.len());
        for i in 0..len { keys.push(cx.vm.new_string(&i.to_string())); }
        for name in names {
            if parse_array_index(&name).is_some() { continue; }
            let atom = cx.vm.atoms.intern(&name);
            if !cx.mop_has(target, atom)? {
                keys.push(cx.vm.new_string(&name));
            }
        }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

/// Returns the live `NamedNodeMap` Proxy for `element.attributes`.
pub(crate) fn build_named_node_map(vm: &mut Vm, h: &mut WebHost, el: NodeId) -> JsResult<JsValue> {
    if let Some(&obj) = h.namednodemap_to_obj.get(&el) {
        return Ok(JsValue::from_obj(obj));
    }
    let target = h.alloc(vm, HostClass::NamedNodeMap, u64::from(el.0.get()), vec![]);
    vm.temp_roots.push(target);
    let handler = h.intrinsics.unwrap().namednodemap_handler;
    let proxy = vm.alloc_proxy(target.as_obj(), Some(handler), false, false);
    vm.temp_roots.pop();
    h.namednodemap_to_obj.insert(el, proxy);
    Ok(JsValue::from_obj(proxy))
}

pub(crate) fn install_named_node_map(vm: &mut Vm, h: &WebHost) {
    let p = h.protos["NamedNodeMap"];
    accessor(vm, p, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let el = map_element(vm, h, t)?;
        Ok(JsValue::number(h.attrs.snapshot(&h.page.dom, el).len() as f64))
    })), None);
    vm.define_value(p, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    method(vm, p, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            Ok(named_map_indexed(vm, h, el, i)?.unwrap_or(JsValue::NULL))
        })
    });
    method(vm, p, "getNamedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            get_attr_node_qualified(vm, h, el, &key)
        })
    });
    method(vm, p, "getNamedItemNS", 2, |cx, t, a| {
        let ns = opt_ns(cx, arg(a, 0))?;
        let local = cx.to_string(arg(a, 1))?.to_string();
        with_host(cx, |vm, h| {
            let el = map_element(vm, h, t)?;
            get_attr_node_ns(vm, h, el, ns.as_deref(), &local)
        })
    });
    for name in ["setNamedItem", "setNamedItemNS"] {
        method(vm, p, name, 1, |cx, t, a| {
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

/// WHATWG DOM §4.4 "locate a namespace".
pub(super) fn locate_namespace(h: &WebHost, n: NodeId, prefix: Option<&str>) -> Option<String> {
    if h.attrs.nodes.contains_key(&n) {
        let el = h.attrs.nodes[&n].element?;
        return locate_namespace(h, el, prefix);
    }
    let dom = &h.page.dom;
    let node = dom.node(n)?;
    match &node.data {
        NodeData::Element(e) => {
            if prefix == Some("xml") { return Some(XML.into()); }
            if prefix == Some("xmlns") { return Some(XMLNS.into()); }
            let (uri, el_prefix) = h.element_namespace(n, e.ns);
            if !uri.is_empty() && el_prefix == prefix {
                return Some(uri.to_owned());
            }
            for (a_ns, a_prefix, a_local, _, a_val) in h.attrs.snapshot(dom, n) {
                if a_ns.as_deref() == Some(XMLNS) {
                    if a_prefix.as_deref() == Some("xmlns") && Some(a_local.as_str()) == prefix {
                        return (!a_val.is_empty()).then_some(a_val);
                    }
                    if prefix.is_none() && a_prefix.is_none() && a_local == "xmlns" {
                        return (!a_val.is_empty()).then_some(a_val);
                    }
                }
            }
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_namespace(h, p, prefix))
        }
        NodeData::Document { .. } => dom.document_element(n).and_then(|el| locate_namespace(h, el, prefix)),
        NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => None,
        NodeData::Text(_) | NodeData::Comment(_) => {
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_namespace(h, p, prefix))
        }
    }
}

/// WHATWG DOM §4.4 "locate a namespace prefix".
pub(super) fn locate_prefix(h: &WebHost, n: NodeId, ns: &str) -> Option<String> {
    if h.attrs.nodes.contains_key(&n) {
        let el = h.attrs.nodes[&n].element?;
        return locate_prefix(h, el, ns);
    }
    let dom = &h.page.dom;
    let node = dom.node(n)?;
    match &node.data {
        NodeData::Element(e) => {
            let (uri, el_prefix) = h.element_namespace(n, e.ns);
            if uri == ns {
                if let Some(p) = el_prefix { return Some(p.to_owned()); }
            }
            for (a_ns, a_prefix, a_local, _, a_val) in h.attrs.snapshot(dom, n) {
                if a_ns.as_deref() == Some(XMLNS) && a_prefix.as_deref() == Some("xmlns") && a_val == ns {
                    return Some(a_local);
                }
            }
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_prefix(h, p, ns))
        }
        NodeData::Document { .. } => dom.document_element(n).and_then(|el| locate_prefix(h, el, ns)),
        NodeData::Doctype(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => None,
        NodeData::Text(_) | NodeData::Comment(_) => {
            dom.parent(n).filter(|p| dom.element_data(*p).is_some()).and_then(|p| locate_prefix(h, p, ns))
        }
    }
}
