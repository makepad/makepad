//! Live `HTMLCollection` and `NodeList` (both live `childNodes` and static `querySelectorAll`) wrappers.
use crate::js_host::{accessor, arg, field, method, with_host, HostClass, WebHost};
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_dom::NodeId;

#[derive(Clone)]
pub(crate) struct LiveCollection {
    pub root: NodeId,
    pub kind: LiveCollectionKind,
}

#[derive(Clone)]
pub(crate) enum LiveCollectionKind {
    Tag { query: String, html: bool },
    TagNs { ns: String, local: String },
    Class(Vec<String>),
    Forms,
    Elements,
    Children,
    ChildNodes,
    Options,
    WindowNamed(String),
    Name(String),
    TableBodies,
    TableRows,
    SectionRows,
    RowCells,
}

impl LiveCollectionKind {
    pub(crate) fn cache_slot(&self) -> Option<u8> {
        match self {
            Self::TableBodies => Some(0),
            Self::TableRows => Some(1),
            Self::SectionRows => Some(2),
            Self::RowCells => Some(3),
            _ => None,
        }
    }
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

pub(crate) fn eval_collection(h: &WebHost, col: &LiveCollection) -> Vec<NodeId> {
    let dom = &h.page.dom;
    if dom.node(col.root).is_none() { return Vec::new(); }
    match &col.kind {
        LiveCollectionKind::Children => {
            dom.children(col.root).filter(|&c| dom.element_data(c).is_some()).collect()
        }
        LiveCollectionKind::ChildNodes => dom.children(col.root).collect(),
        LiveCollectionKind::Options => {
            dom.descendants(col.root).filter(|&n| n != col.root)
                .filter(|&n| dom.element_data(n).is_some_and(|e| e.is_html("option")))
                .collect()
        }
        LiveCollectionKind::TagNs { ns, local } => {
            dom.descendants(col.root).filter(|&n| n != col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                let (uri, _) = h.element_namespace(n, e.ns);
                (ns == "*" || uri == ns) && (local == "*" || e.tag == *local)
            }).collect()
        }
        LiveCollectionKind::Tag { query, html } => {
            let html = *html;
            let lower = query.to_ascii_lowercase();
            dom.descendants(col.root).filter(|&n| n != col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                if query == "*" { return true; }
                let (uri, prefix) = h.element_namespace(n, e.ns);
                let is_html_el = html && uri == "http://www.w3.org/1999/xhtml";
                let needle = if is_html_el { lower.as_str() } else { query.as_str() };
                match prefix {
                    Some(p) => needle.strip_prefix(p).and_then(|s| s.strip_prefix(':')) == Some(e.tag.as_str()),
                    None => e.tag == needle,
                }
            }).collect()
        }
        LiveCollectionKind::Class(classes) => {
            if classes.is_empty() { return Vec::new(); }
            let quirks = dom.quirks_mode(h.owner_document(col.root)) == makepad_web_dom::QuirksMode::Quirks;
            dom.descendants(col.root).filter(|&n| n != col.root).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                e.attr("class").is_some_and(|c| {
                    let own: Vec<&str> = c.split(is_ascii_ws).filter(|s| !s.is_empty()).collect();
                    classes.iter().all(|k| {
                        if quirks { own.iter().any(|o| o.eq_ignore_ascii_case(k)) } else { own.contains(&k.as_str()) }
                    })
                })
            }).collect()
        }
        LiveCollectionKind::Forms => {
            dom.descendants(col.root).filter(|&n| n != col.root)
                .filter(|&n| dom.element_data(n).is_some_and(|e| e.is_html("form")))
                .collect()
        }
        LiveCollectionKind::Elements => {
            let scope = crate::js_host::arena_root(dom, col.root);
            let doc = h.owner_document(col.root);
            dom.descendants(scope).filter(|&n| n != scope).filter(|&n| {
                let Some(e) = dom.element_data(n) else { return false };
                let listed = e.ns == makepad_web_dom::Namespace::Html && matches!(
                    e.tag.as_str(), "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea"
                );
                listed && !(e.is_html("input") && crate::form_build::input_type(e) == "image")
                    && crate::interaction::form_owner(dom, doc, n) == Some(col.root)
            }).collect()
        }
        LiveCollectionKind::WindowNamed(name) => window_named_elements(dom, col.root, name),
        LiveCollectionKind::Name(name) => dom
            .descendants(col.root)
            .filter(|&n| n != col.root)
            .filter(|&n| dom.element_data(n).is_some_and(|e| e.attr("name") == Some(name.as_str())))
            .collect(),
        LiveCollectionKind::TableBodies
        | LiveCollectionKind::TableRows
        | LiveCollectionKind::SectionRows
        | LiveCollectionKind::RowCells => crate::html_controls::eval_table_collection(dom, col.root, &col.kind),
    }
}

pub(crate) fn window_named_elements(dom: &makepad_web_dom::Dom, doc: NodeId, key: &str) -> Vec<NodeId> {
    if key.is_empty() { return Vec::new(); }
    dom.descendants(doc).filter(|&n| n != doc).filter(|&n| {
        let Some(e) = dom.element_data(n) else { return false };
        if e.attr("id") == Some(key) { return true; }
        e.ns == makepad_web_dom::Namespace::Html
            && matches!(e.tag.as_str(), "a" | "area" | "embed" | "form" | "frameset" | "img" | "object")
            && e.attr("name") == Some(key)
    }).collect()
}

fn collection_supported_names(h: &WebHost, nodes: &[NodeId]) -> Vec<String> {
    let dom = &h.page.dom;
    let mut names = Vec::new();
    for &n in nodes {
        if let Some(id) = dom.get_attr(n, "id").filter(|s| !s.is_empty()) {
            if !names.iter().any(|s: &String| s == id) { names.push(id.to_owned()); }
        }
        if dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html) {
            if let Some(name) = dom.get_attr(n, "name").filter(|s| !s.is_empty()) {
                if !names.iter().any(|s: &String| s == name) { names.push(name.to_owned()); }
            }
        }
    }
    names
}

fn collection_named_item(h: &WebHost, nodes: &[NodeId], key: &str) -> Option<NodeId> {
    if key.is_empty() { return None; }
    let dom = &h.page.dom;
    nodes.iter().copied().find(|&n| {
        dom.get_attr(n, "id") == Some(key)
            || (dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html) && dom.get_attr(n, "name") == Some(key))
    })
}

pub(crate) fn parse_col_index(name: &str) -> Option<usize> {
    let i = name.parse::<u32>().ok()?;
    (i < u32::MAX && name == i.to_string()).then_some(i as usize)
}

pub(crate) fn wrap_children(vm: &mut Vm, h: &mut WebHost, root: NodeId) -> JsValue {
    if let Some(&obj) = h.children_to_obj.get(&root) {
        return JsValue::from_obj(obj);
    }
    let v = wrap_collection(vm, h, LiveCollection { root, kind: LiveCollectionKind::Children });
    if let Some(obj) = v.as_obj() { h.children_to_obj.insert(root, obj); }
    v
}

pub(crate) fn wrap_live_nodelist(vm: &mut Vm, h: &mut WebHost, col: LiveCollection) -> JsValue {
    let id = h.fresh_id();
    h.collections.insert(id, col);
    let proto = h.protos["NodeList"];
    let target = h.alloc_with_proto(vm, HostClass::HtmlCollection, proto, id, vec![]);
    vm.temp_roots.push(target);
    vm.has_proxies = true;
    let handler = h.intrinsics.unwrap().collection_handler;
    let proxy = vm.alloc_object(None, ObjectKind::Proxy {
        target: target.as_obj(), handler: Some(handler), callable: false, constructable: false,
    });
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

pub(crate) fn wrap_child_nodes(vm: &mut Vm, h: &mut WebHost, root: NodeId) -> JsValue {
    if let Some(&obj) = h.child_nodes_to_obj.get(&root) {
        return JsValue::from_obj(obj);
    }
    let id = h.fresh_id();
    h.collections.insert(id, LiveCollection { root, kind: LiveCollectionKind::ChildNodes });
    let proto = h.protos["NodeList"];
    let target = h.alloc_with_proto(vm, HostClass::HtmlCollection, proto, id, vec![]);
    vm.temp_roots.push(target);
    vm.has_proxies = true;
    let handler = h.intrinsics.unwrap().collection_handler;
    let proxy = vm.alloc_object(None, ObjectKind::Proxy {
        target: target.as_obj(), handler: Some(handler), callable: false, constructable: false,
    });
    vm.temp_roots.pop();
    h.child_nodes_to_obj.insert(root, proxy);
    JsValue::from_obj(proxy)
}

pub(crate) fn wrap_node_list(vm: &mut Vm, h: &mut WebHost, nodes: Vec<NodeId>) -> JsValue {
    let proto = h.protos["NodeList"];
    let obj = vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    let mark = vm.temp_roots.len();
    vm.temp_roots.push(JsValue::from_obj(obj));
    let len = nodes.len();
    for (i, n) in nodes.into_iter().enumerate() {
        let w = h.wrap_node(vm, n);
        vm.temp_roots.push(w);
        vm.define_value(obj, Atom::from_index(i as u32).unwrap(), w, PropFlags::DEFAULT);
    }
    let len_key = vm.atoms.intern("length");
    vm.define_value(obj, len_key, JsValue::number(len as f64), PropFlags(PropFlags::CONFIGURABLE));
    vm.temp_roots.truncate(mark);
    JsValue::from_obj(obj)
}

pub(crate) fn wrap_collection(vm: &mut Vm, h: &mut WebHost, col: LiveCollection) -> JsValue {
    let id = h.fresh_id();
    h.collections.insert(id, col);
    let target = h.alloc(vm, HostClass::HtmlCollection, id, vec![]);
    vm.temp_roots.push(target);
    vm.has_proxies = true;
    let handler = h.intrinsics.unwrap().collection_handler;
    let proxy = vm.alloc_object(None, ObjectKind::Proxy {
        target: target.as_obj(), handler: Some(handler), callable: false, constructable: false,
    });
    vm.temp_roots.pop();
    JsValue::from_obj(proxy)
}

pub(crate) fn build_collection_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.new_object();
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_col_index(&name) {
                return with_host(cx, |vm, h| {
                    let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                    let nodes = eval_collection(h, &h.collections[&id]);
                    Ok(nodes.get(i).map_or(JsValue::UNDEFINED, |&n| h.wrap_node(vm, n)))
                });
            }
            let key = cx.to_property_key(a[1])?;
            if cx.mop_has(target, key)? {
                return cx.get_prop(target, key, a[2]);
            }
            return with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                    return Ok(JsValue::UNDEFINED);
                }
                let nodes = eval_collection(h, &h.collections[&id]);
                Ok(collection_named_item(h, &nodes, &name).map_or(JsValue::UNDEFINED, |n| h.wrap_node(vm, n)))
            });
        }
        let key = cx.to_property_key(a[1])?;
        cx.get_prop(target, key, a[2])
    });
    method(vm, handler, "set", 4, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let on_self = with_host(cx, |vm, h| {
            Ok(h.try_id(vm, a[0], HostClass::HtmlCollection) == h.try_id(vm, a[3], HostClass::HtmlCollection))
        })?;
        if on_self && !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if parse_col_index(&name).is_some() {
                return Ok(JsValue::FALSE);
            }
            let key = cx.to_property_key(a[1])?;
            if !cx.mop_has(target, key)? {
                let is_named = with_host(cx, |vm, h| {
                    let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                    if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                        return Ok(false);
                    }
                    let nodes = eval_collection(h, &h.collections[&id]);
                    Ok(collection_named_item(h, &nodes, &name).is_some())
                })?;
                if is_named { return Ok(JsValue::FALSE); }
            }
        }
        let key = cx.to_property_key(a[1])?;
        cx.set_prop(target, key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "defineProperty", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if parse_col_index(&name).is_some() {
                return Ok(JsValue::FALSE);
            }
            let key = cx.to_property_key(a[1])?;
            if !cx.mop_has(target, key)? {
                let is_named = with_host(cx, |vm, h| {
                    let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                    if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                        return Ok(false);
                    }
                    let nodes = eval_collection(h, &h.collections[&id]);
                    Ok(collection_named_item(h, &nodes, &name).is_some())
                })?;
                if is_named { return Ok(JsValue::FALSE); }
            }
        }
        let reflect = crate::js_host::own(cx.vm, cx.vm.global, "Reflect");
        if let Some(ro) = reflect.as_obj() {
            let def = crate::js_host::own(cx.vm, ro, "defineProperty");
            return cx.call(def, reflect, &[a[0], a[1], a[2]]);
        }
        let _ = target;
        Ok(JsValue::FALSE)
    });
    method(vm, handler, "deleteProperty", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            let blocked = with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                let nodes = eval_collection(h, &h.collections[&id]);
                if let Some(i) = parse_col_index(&name) {
                    return Ok(i < nodes.len());
                }
                if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                    return Ok(false);
                }
                Ok(collection_named_item(h, &nodes, &name).is_some())
            })?;
            if blocked {
                let key = cx.to_property_key(a[1])?;
                if cx.vm.get_own(target, key).is_none() {
                    return Ok(JsValue::FALSE);
                }
            }
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_delete(target, key).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if cx.mop_has(target, key)? { return Ok(JsValue::TRUE); }
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            return with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                let nodes = eval_collection(h, &h.collections[&id]);
                if let Some(i) = parse_col_index(&name) {
                    return Ok(JsValue::from_bool(i < nodes.len()));
                }
                if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                    return Ok(JsValue::FALSE);
                }
                Ok(JsValue::from_bool(collection_named_item(h, &nodes, &name).is_some()))
            });
        }
        Ok(JsValue::FALSE)
    });
    method(vm, handler, "getOwnPropertyDescriptor", 2, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?.to_string();
            if let Some(i) = parse_col_index(&name) {
                return with_host(cx, |vm, h| {
                    let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                    let nodes = eval_collection(h, &h.collections[&id]);
                    let Some(&n) = nodes.get(i) else { return Ok(JsValue::UNDEFINED); };
                    let val = h.wrap_node(vm, n);
                    let desc = vm.new_object();
                    field(vm, desc, "value", val);
                    field(vm, desc, "enumerable", JsValue::TRUE);
                    field(vm, desc, "configurable", JsValue::TRUE);
                    field(vm, desc, "writable", JsValue::FALSE);
                    Ok(JsValue::from_obj(desc))
                });
            }
            let key = cx.to_property_key(a[1])?;
            if cx.vm.get_own(target, key).is_some() {
                let obj_ctor = crate::js_host::own(cx.vm, cx.vm.global, "Object");
                if let Some(oo) = obj_ctor.as_obj() {
                    let gopd = crate::js_host::own(cx.vm, oo, "getOwnPropertyDescriptor");
                    return cx.call(gopd, obj_ctor, &[a[0], a[1]]);
                }
            }
            if !cx.mop_has(target, key)? {
                return with_host(cx, |vm, h| {
                    let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
                    if matches!(h.collections[&id].kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                        return Ok(JsValue::UNDEFINED);
                    }
                    let nodes = eval_collection(h, &h.collections[&id]);
                    let Some(n) = collection_named_item(h, &nodes, &name) else { return Ok(JsValue::UNDEFINED); };
                    let val = h.wrap_node(vm, n);
                    let desc = vm.new_object();
                    field(vm, desc, "value", val);
                    field(vm, desc, "enumerable", JsValue::FALSE);
                    field(vm, desc, "configurable", JsValue::TRUE);
                    field(vm, desc, "writable", JsValue::FALSE);
                    Ok(JsValue::from_obj(desc))
                });
            }
        }
        let obj_ctor = crate::js_host::own(cx.vm, cx.vm.global, "Object");
        if let Some(oo) = obj_ctor.as_obj() {
            let gopd = crate::js_host::own(cx.vm, oo, "getOwnPropertyDescriptor");
            return cx.call(gopd, obj_ctor, &[a[0], a[1]]);
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, handler, "ownKeys", 1, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let (len, names) = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, a[0], HostClass::HtmlCollection)?;
            let col = &h.collections[&id];
            let nodes = eval_collection(h, col);
            let names = if matches!(col.kind, LiveCollectionKind::ChildNodes | LiveCollectionKind::Name(_)) {
                Vec::new()
            } else {
                collection_supported_names(h, &nodes)
            };
            Ok((nodes.len(), names))
        })?;
        let mut seen = Vec::new();
        let mut keys = Vec::with_capacity(len + names.len());
        for i in 0..len {
            let s = i.to_string();
            seen.push(cx.vm.atoms.intern(&s));
            keys.push(cx.vm.new_string(&s));
        }
        for name in names {
            if parse_col_index(&name).is_some() { continue; }
            let atom = cx.vm.atoms.intern(&name);
            if !seen.contains(&atom) && !cx.mop_has(target, atom)? {
                seen.push(atom);
                keys.push(cx.vm.new_string(&name));
            }
        }
        for atom in cx.mop_own_keys(target)? {
            if !seen.contains(&atom) {
                seen.push(atom);
                let val = if cx.vm.atoms.is_symbol(atom) {
                    JsValue::from_sym(makepad_js::SymId(atom.0))
                } else {
                    let s = cx.vm.atoms.to_rc(atom);
                    cx.vm.new_string(&s)
                };
                keys.push(val);
            }
        }
        Ok(JsValue::from_obj(cx.vm.new_array(keys)))
    });
    handler
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let p = h.protos["HTMLCollection"];
    accessor(vm, p, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
        Ok(JsValue::number(eval_collection(h, &h.collections[&id]).len() as f64))
    })), None);
    method(vm, p, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
            let nodes = eval_collection(h, &h.collections[&id]);
            Ok(nodes.get(i).map_or(JsValue::NULL, |&n| h.wrap_node(vm, n)))
        })
    });
    method(vm, p, "namedItem", 1, |cx, t, a| {
        let key = cx.to_string(arg(a, 0))?.to_string();
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::HtmlCollection)?;
            let nodes = eval_collection(h, &h.collections[&id]);
            Ok(collection_named_item(h, &nodes, &key).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
        })
    });
    vm.define_value(p, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);

    let nl = h.protos["NodeList"];
    accessor(vm, nl, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        if let Some(id) = h.try_id(vm, t, HostClass::HtmlCollection) {
            return Ok(JsValue::number(eval_collection(h, &h.collections[&id]).len() as f64));
        }
        Err(vm.type_error("Illegal invocation"))
    })), None);
    method(vm, nl, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))? as usize;
        let v = cx.get_index(t, i)?;
        Ok(if v.is_undefined() { JsValue::NULL } else { v })
    });
    let ap = vm.realm.array_proto;
    for name in ["forEach", "values", "keys", "entries"] {
        let f = crate::js_host::own(vm, ap, name);
        let atom = vm.atoms.intern(name);
        vm.define_value(nl, atom, f, PropFlags::DEFAULT);
    }
    vm.define_value(nl, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
}
