//! Filtered, live tree traversal. Script filters run between navigation steps.
use crate::js_host::{accessor, arg, method, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, PropFlags};
use makepad_web_dom::{Dom, NodeData, NodeId};

#[derive(Clone, Copy)]
struct Pointer {
    node: NodeId,
    before: bool,
}
pub(crate) struct Traversal {
    pub root: NodeId,
    current: Pointer,
    working: Option<Pointer>,
    filter: JsValue,
    mask: u32,
    iterator: bool,
    filtering: bool,
}
impl Traversal {
    pub fn nodes(&self) -> impl Iterator<Item = NodeId> {
        [
            Some(self.root),
            Some(self.current.node),
            self.working.map(|p| p.node),
        ]
        .into_iter()
        .flatten()
    }
}
fn following(dom: &Dom, root: NodeId, mut n: NodeId) -> Option<NodeId> {
    while n != root {
        if let Some(s) = dom.next_sibling(n) {
            return Some(s);
        }
        n = dom.parent(n)?;
    }
    None
}
fn previous(dom: &Dom, root: NodeId, n: NodeId) -> Option<NodeId> {
    if n == root {
        return None;
    }
    if let Some(mut p) = dom.prev_sibling(n) {
        while let Some(last) = dom.last_child(p) {
            p = last;
        }
        Some(p)
    } else {
        dom.parent(n)
    }
}
pub(crate) fn removing(h: &mut WebHost, n: NodeId) {
    let dom = &h.page.dom;
    for w in h
        .traversals
        .values_mut()
        .filter(|w| w.iterator && w.root != n && dom.contains(w.root, n))
    {
        for p in std::iter::once(&mut w.current).chain(w.working.as_mut()) {
            if !dom.contains(n, p.node) {
                continue;
            }
            if p.before {
                if let Some(next) = following(dom, w.root, n) {
                    p.node = next;
                    continue;
                }
                p.before = false;
            }
            p.node = previous(dom, w.root, n).unwrap();
        }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let d = h.bootstrap_root_proto("Document");
    for (name, iter) in [("TreeWalker", false), ("NodeIterator", true)] {
        let proto = h.bootstrap_root_proto(name);
        if iter {
            method(vm, d, "createNodeIterator", 1, |cx, t, a| {
                crate::js_host::in_receiver_realm(cx, t, |cx| new(cx, t, a, true))
            });
        } else {
            method(vm, d, "createTreeWalker", 1, |cx, t, a| {
                crate::js_host::in_receiver_realm(cx, t, |cx| new(cx, t, a, false))
            });
        }
        macro_rules! prop {($($k:literal),+) => {$(accessor(vm,proto,$k,Some(|cx,t,_|get(cx,t,$k)),None);)+};}
        macro_rules! ops {($($k:literal),+) => {$(method(vm,proto,$k,0,|cx,t,_|navigate(cx,t,$k));)+};}
        prop!("root", "whatToShow", "filter");
        ops!("nextNode", "previousNode");
        if iter {
            prop!("referenceNode", "pointerBeforeReferenceNode");
            method(vm, proto, "detach", 0, |cx, t, _| {
                with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Traversal))?;
                Ok(JsValue::UNDEFINED)
            });
        } else {
            accessor(
                vm,
                proto,
                "currentNode",
                Some(|cx, t, _| get(cx, t, "currentNode")),
                Some(|cx, t, a| {
                    let (vm, h) = host_parts(cx)?;
                    let id = h.receiver_id(vm, t, HostClass::Traversal)?;
                    let n = h.node(vm, arg(a, 0), HostClass::Node)?;
                    h.traversals.get_mut(&id).unwrap().current.node = n;
                    Ok(JsValue::UNDEFINED)
                }),
            );
            ops!(
                "parentNode",
                "firstChild",
                "lastChild",
                "nextSibling",
                "previousSibling"
            );
        }
    }
    // A callback interface object is a function that cannot be called (Web IDL §3.12).
    let obj = vm.new_native_fn("NodeFilter", 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), false);
    for (i, key) in [
        "SHOW_ELEMENT",
        "SHOW_ATTRIBUTE",
        "SHOW_TEXT",
        "SHOW_CDATA_SECTION",
        "SHOW_ENTITY_REFERENCE",
        "SHOW_ENTITY",
        "SHOW_PROCESSING_INSTRUCTION",
        "SHOW_COMMENT",
        "SHOW_DOCUMENT",
        "SHOW_DOCUMENT_TYPE",
        "SHOW_DOCUMENT_FRAGMENT",
        "SHOW_NOTATION",
    ]
    .iter()
    .enumerate()
    {
        let k = vm.atoms.intern(key);
        vm.define_value(
            obj,
            k,
            JsValue::from_i32(1 << i),
            PropFlags(PropFlags::ENUMERABLE),
        );
    }
    for (key, v) in [
        ("FILTER_ACCEPT", 1),
        ("FILTER_REJECT", 2),
        ("FILTER_SKIP", 3),
        ("SHOW_ALL", u32::MAX),
    ] {
        let k = vm.atoms.intern(key);
        vm.define_value(
            obj,
            k,
            JsValue::number(v as f64),
            PropFlags(PropFlags::ENUMERABLE),
        );
    }
    let nf_key = vm.atoms.intern("NodeFilter");
    vm.define_value(vm.global, nf_key, JsValue::from_obj(obj), PropFlags::HIDDEN);
}
fn new(cx: &mut JsContext, t: JsValue, a: &[JsValue], iterator: bool) -> JsResult<JsValue> {
    let root = with_host(cx, |vm, h| {
        h.document_receiver(vm, t)?;
        h.node(vm, arg(a, 0), HostClass::Node)
    })?;
    let mask = if arg(a, 1).is_undefined() {
        u32::MAX
    } else {
        cx.to_uint32(a[1])?
    };
    let filter = if arg(a, 2).is_nullish() {
        JsValue::NULL
    } else {
        a[2]
    };
    if !filter.is_null() && !filter.is_object() {
        return Err(cx.vm.type_error("Expected a NodeFilter"));
    }
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    h.traversals.insert(
        id,
        Traversal {
            root,
            current: Pointer {
                node: root,
                before: true,
            },
            working: None,
            mask,
            filter,
            iterator,
            filtering: false,
        },
    );
    Ok(h.alloc_with_proto(
        vm,
        HostClass::Traversal,
        h.proto(vm, if iterator {
            "NodeIterator"
        } else {
            "TreeWalker"
        }),
        id,
        vec![filter, a[0]],
    ))
}
fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::Traversal)?;
    let w = &h.traversals[&id];
    Ok(match key {
        "root" => h.wrap_node(vm, w.root),
        "filter" => w.filter,
        "whatToShow" => JsValue::number(w.mask as f64),
        "pointerBeforeReferenceNode" => JsValue::from_bool(w.current.before),
        _ => h.wrap_node(vm, w.current.node),
    })
}
fn accept(cx: &mut JsContext, id: u64, n: NodeId) -> JsResult<u16> {
    let (answer, filter, node) = with_host(cx, |vm, h| {
        let w = &h.traversals[&id];
        if w.filtering {
            return Err(h.dom_exception(vm, "InvalidStateError", "Filter is already active"));
        }
        let ty = match h.page.dom.node(n).unwrap().data {
            NodeData::Fragment { .. } if h.attrs.nodes.contains_key(&n) => 2,
            NodeData::Element(_) => 1,
            NodeData::Text(_) if h.documents.cdata.contains(&n) => 4,
            NodeData::Text(_) => 3,
            NodeData::Comment(_) if h.documents.instructions.contains_key(&n) => 7,
            NodeData::Comment(_) => 8,
            NodeData::Document { .. } => 9,
            NodeData::Doctype(_) => 10,
            _ => 11,
        };
        let answer = if w.mask & (1 << (ty - 1)) == 0 {
            3
        } else if w.filter.is_null() {
            1
        } else {
            0
        };
        let filter = w.filter;
        Ok((
            answer,
            filter,
            if answer == 0 {
                h.traversals.get_mut(&id).unwrap().filtering = true;
                h.wrap_node(vm, n)
            } else {
                JsValue::NULL
            },
        ))
    })?;
    if answer != 0 {
        return Ok(answer);
    }
    // Web IDL "call a user object's operation" runs in the realm of the filter
    // object, so a missing or uncallable `acceptNode` throws that realm's `TypeError`.
    let realm = with_host(cx, |vm, h| {
        Ok(filter.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm, h, o))
            .and_then(|(doc, _)| h.documents.realms.get(&doc).copied()))
    })?;
    let caller = cx.vm.current_realm();
    let mark = cx.root_mark();
    cx.root(node);
    let result = (|| {
        if let Some(realm) = realm {
            cx.vm.switch_realm(realm);
        }
        let (f, receiver) = if cx.vm.is_callable(filter) {
            (filter, JsValue::UNDEFINED)
        } else {
            (cx.get_named(filter, "acceptNode")?, filter)
        };
        let inactive = with_host(cx, |vm, h| {
            let realm = f.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm, h, o))
                .or_else(|| filter.as_obj().and_then(|o| crate::frames_nav::callback_realm(vm, h, o)));
            Ok(realm.is_some_and(|(doc, _)| !h.is_active_doc(doc)))
        })?;
        if inactive {
            cx.vm.switch_realm(caller);
            return Err(cx.vm.type_error("NodeFilter callback realm is not active"));
        }
        let value = cx.call(f, receiver, &[node])?;
        Ok(cx.to_uint32(value)? as u16)
    })();
    cx.vm.switch_realm(caller);
    cx.root_reset(mark);
    with_host(cx, |_, h| {
        h.traversals.get_mut(&id).unwrap().filtering = false;
        Ok(())
    })?;
    result
}
fn navigate(cx: &mut JsContext, t: JsValue, op: &str) -> JsResult<JsValue> {
    let (id, root, node, iter) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::Traversal)?;
        let w = &h.traversals[&id];
        if w.filtering {
            return Err(h.dom_exception(vm, "InvalidStateError", "Filter is already active"));
        }
        Ok((id, w.root, w.current.node, w.iterator))
    })?;
    let found = if iter {
        iterate(cx, id, op == "nextNode")?
    } else {
        walk(cx, id, root, node, op)?
    };
    let (vm, h) = host_parts(cx)?;
    Ok(found.map_or(JsValue::NULL, |n| {
        if !iter {
            h.traversals.get_mut(&id).unwrap().current.node = n;
        }
        h.wrap_node(vm, n)
    }))
}
fn iterate(cx: &mut JsContext, id: u64, next: bool) -> JsResult<Option<NodeId>> {
    with_host(cx, |_, h| {
        let w = h.traversals.get_mut(&id).unwrap();
        w.working = Some(w.current);
        Ok(())
    })?;
    let result = (|| loop {
        let n = with_host(cx, |_, h| {
            let w = h.traversals.get_mut(&id).unwrap();
            let p = w.working.as_mut().unwrap();
            if p.before == next {
                p.before = !next;
            } else if let Some(n) = if next {
                h.page.dom.next_in_tree_order(w.root, p.node)
            } else {
                previous(&h.page.dom, w.root, p.node)
            } {
                p.node = n;
            } else {
                return Ok(None);
            }
            Ok(Some(p.node))
        })?;
        let Some(n) = n else { return Ok(None) };
        if accept(cx, id, n)? == 1 {
            return Ok(Some(n));
        }
    })();
    with_host(cx, |_, h| {
        let w = h.traversals.get_mut(&id).unwrap();
        let working = w.working.take().unwrap();
        if matches!(result, Ok(Some(_))) {
            w.current = working;
        }
        Ok(())
    })?;
    result
}

fn walk(
    cx: &mut JsContext,
    id: u64,
    root: NodeId,
    mut n: NodeId,
    op: &str,
) -> JsResult<Option<NodeId>> {
    macro_rules! nav {
        ($f:ident,$n:expr) => {
            with_host(cx, |_, h| Ok(h.page.dom.$f($n)))?
        };
    }
    if op == "parentNode" {
        while n != root {
            let Some(p) = nav!(parent, n) else { break };
            n = p;
            if accept(cx, id, n)? == 1 {
                return Ok(Some(n));
            }
        }
        return Ok(None);
    }
    if op == "nextNode" {
        let mut descend = true;
        loop {
            let next = with_host(cx, |_, h| {
                let dom = &h.page.dom;
                Ok(if descend { dom.first_child(n) } else { None }
                    .or_else(|| following(dom, root, n)))
            })?;
            let Some(p) = next else { return Ok(None) };
            n = p;
            let v = accept(cx, id, n)?;
            if v == 1 {
                return Ok(Some(n));
            }
            descend = v != 2;
        }
    }
    if op == "previousNode" {
        while n != root {
            if let Some(s) = nav!(prev_sibling, n) {
                n = s;
                let mut v = accept(cx, id, n)?;
                while v != 2 {
                    let Some(c) = nav!(last_child, n) else { break };
                    n = c;
                    v = accept(cx, id, n)?;
                }
                if v == 1 {
                    return Ok(Some(n));
                }
            } else {
                let Some(p) = nav!(parent, n) else { break };
                n = p;
                if accept(cx, id, n)? == 1 {
                    return Ok(Some(n));
                }
            }
        }
        return Ok(None);
    }
    let forward = matches!(op, "firstChild" | "nextSibling");
    let child = matches!(op, "firstChild" | "lastChild");
    let start = n;
    let mut descend = child;
    loop {
        let mut candidate = if descend {
            if forward {
                nav!(first_child, n)
            } else {
                nav!(last_child, n)
            }
        } else {
            None
        };
        while candidate.is_none() {
            if n == root || child && n == start {
                return Ok(None);
            }
            candidate = if forward {
                nav!(next_sibling, n)
            } else {
                nav!(prev_sibling, n)
            };
            if candidate.is_none() {
                let Some(p) = nav!(parent, n) else {
                    return Ok(None);
                };
                n = p;
                if !child && (n == root || accept(cx, id, n)? == 1) {
                    return Ok(None);
                }
            }
        }
        n = candidate.unwrap();
        let v = accept(cx, id, n)?;
        if v == 1 {
            return Ok(Some(n));
        }
        descend = if child { v == 3 } else { v != 2 };
    }
}
