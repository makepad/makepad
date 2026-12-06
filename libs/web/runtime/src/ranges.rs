//! Live DOM ranges. Offsets count children or UTF-16 code units.
use crate::custom_elements_js::mutated;
use crate::dom_bindings::{detach, insert, reserve};
use crate::js_host::{accessor, arg, internal, method, own, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, NativeCallback, PropFlags};
use makepad_web_dom::{Dom, NodeData, NodeId};
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Point {
    pub node: NodeId,
    offset: usize,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveRange {
    pub start: Point,
    pub end: Point,
}
impl LiveRange {
    fn collapsed(p: Point) -> Self {
        Self { start: p, end: p }
    }
}
fn index(dom: &Dom, n: NodeId) -> usize {
    std::iter::successors(dom.prev_sibling(n), |&n| dom.prev_sibling(n)).count()
}
fn before(dom: &Dom, n: NodeId) -> Option<Point> {
    Some(Point {
        node: dom.parent(n)?,
        offset: index(dom, n),
    })
}
fn after(dom: &Dom, n: NodeId) -> Option<Point> {
    before(dom, n).map(|p| Point {
        offset: p.offset + 1,
        ..p
    })
}
fn length(dom: &Dom, n: NodeId) -> usize {
    dom.character_data(n)
        .map_or_else(|| dom.children(n).count(), |s| s.encode_utf16().count())
}
fn doctype(dom: &Dom, n: NodeId) -> bool {
    matches!(dom.node(n).map(|v| &v.data), Some(NodeData::Doctype(_)))
}
fn common(dom: &Dom, a: NodeId, b: NodeId) -> NodeId {
    std::iter::once(a)
        .chain(dom.ancestors(a))
        .find(|&n| dom.contains(n, b))
        .expect("range endpoints share a root")
}
fn branch(dom: &Dom, parent: NodeId, n: NodeId) -> NodeId {
    std::iter::once(n)
        .chain(dom.ancestors(n))
        .find(|&c| dom.parent(c) == Some(parent))
        .unwrap()
}
fn compare(dom: &Dom, a: Point, b: Point) -> Ordering {
    if a.node == b.node {
        return a.offset.cmp(&b.offset);
    }
    if dom.contains(a.node, b.node) {
        return if a.offset <= index(dom, branch(dom, a.node, b.node)) {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    if dom.contains(b.node, a.node) {
        return compare(dom, b, a).reverse();
    }
    if dom.precedes(a.node, b.node) {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}
fn same_tree(dom: &Dom, a: NodeId, b: NodeId) -> bool {
    dom.subtree_root(a) == dom.subtree_root(b)
}
fn validate(vm: &mut Vm, h: &WebHost, p: Point) -> JsResult<()> {
    if doctype(&h.page.dom, p.node) {
        return Err(h.dom_exception(vm, "InvalidNodeTypeError", "Boundary in a document type"));
    }
    if p.offset > length(&h.page.dom, p.node) {
        return Err(h.dom_exception(vm, "IndexSizeError", "Offset exceeds node length"));
    }
    Ok(())
}
fn move_boundary(dom: &Dom, r: &mut LiveRange, p: Point, start: bool) {
    if !same_tree(dom, p.node, r.start.node)
        || if start {
            compare(dom, p, r.end).is_gt()
        } else {
            compare(dom, r.start, p).is_gt()
        }
    {
        *r = LiveRange::collapsed(p);
    } else if start {
        r.start = p;
    } else {
        r.end = p;
    }
}
fn points(h: &mut WebHost, mut update: impl FnMut(&Dom, &mut Point)) {
    for r in h.ranges.values_mut() {
        update(&h.page.dom, &mut r.start);
        update(&h.page.dom, &mut r.end);
    }
}
pub(crate) fn removing(h: &mut WebHost, n: NodeId) {
    if h.ranges.is_empty() {
        return;
    }
    let Some(at) = before(&h.page.dom, n) else {
        return;
    };
    points(h, |dom, p| {
        if dom.contains(n, p.node) {
            *p = at;
        } else if p.node == at.node && p.offset > at.offset {
            p.offset -= 1;
        }
    });
}
pub(crate) fn inserted(h: &mut WebHost, parent: NodeId, first: NodeId, count: usize) {
    if h.ranges.is_empty() || h.page.dom.next_sibling(first).is_none() {
        return;
    }
    let at = index(&h.page.dom, first);
    points(h, |_, p| {
        if p.node == parent && p.offset > at {
            p.offset += count;
        }
    });
}
pub(crate) fn data_changed(
    h: &mut WebHost,
    n: NodeId,
    offset: usize,
    removed: usize,
    added: usize,
) {
    points(h, |_, p| {
        if p.node == n && p.offset > offset {
            p.offset = if p.offset <= offset + removed {
                offset
            } else {
                p.offset - removed + added
            };
        }
    });
}
pub(crate) fn set_data(h: &mut WebHost, n: NodeId, s: &str) {
    if !h.ranges.is_empty() {
        if let Some(old) = h.page.dom.character_data(n) {
            data_changed(
                h,
                n,
                0,
                old.encode_utf16().count(),
                s.encode_utf16().count(),
            );
        }
    }
    h.page.dom.set_character_data(n, s);
}
fn slice(data: &str, start: usize, end: usize) -> String {
    String::from_utf16_lossy(
        &data
            .encode_utf16()
            .skip(start)
            .take(end - start)
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    if name == "StaticRange" {
        return Some(static_range);
    }
    (name == "Range").then_some(|cx, _, _| {
        if cx.vm.native_new_target.is_undefined() {
            return Err(cx.vm.type_error("Range requires new"));
        }
        let default = with_host(cx, |_, h| Ok(h.protos["Range"]))?;
        let proto = cx.prototype_for_new(cx.vm.native_new_target, default)?;
        with_host(cx, |vm, h| {
            let p = Point {
                node: h.page.doc,
                offset: 0,
            };
            let v = alloc(vm, h, LiveRange::collapsed(p));
            vm.heap.obj_mut(v.as_obj().unwrap()).proto = Some(proto);
            Ok(v)
        })
    })
}
fn static_range(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a, 0);
    if cx.vm.native_new_target.is_undefined() || !init.is_object() {
        return Err(cx
            .vm
            .type_error("StaticRange requires new and a boundary dictionary"));
    }
    let default = with_host(cx, |_, h| Ok(h.protos["StaticRange"]))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, default)?;
    let mark = cx.root_mark();
    let result = (|| {
        let mut slots = Vec::with_capacity(4);
        for (container, offset) in [
            ("endContainer", "endOffset"),
            ("startContainer", "startOffset"),
        ] {
            let node = cx.get_named(init, container)?;
            with_host(cx, |vm, h| h.node(vm, node, HostClass::Node))?;
            slots.push(cx.root(node));
            let value = cx.get_named(init, offset)?;
            if value.is_undefined() {
                return Err(cx.vm.type_error("Missing StaticRange offset"));
            }
            slots.push(JsValue::number(cx.to_uint32(value)? as f64));
        }
        with_host(cx, |vm, h| {
            for &value in [slots[0], slots[2]].iter() {
                let n = h.node(vm, value, HostClass::Node)?;
                if doctype(&h.page.dom, n) || h.attrs.nodes.contains_key(&n) {
                    return Err(h.dom_exception(
                        vm,
                        "InvalidNodeTypeError",
                        "Invalid StaticRange container",
                    ));
                }
            }
            Ok(h.alloc_with_proto(vm, HostClass::StaticRange, proto, 0, slots))
        })
    })();
    cx.root_reset(mark);
    result
}
fn alloc(vm: &mut Vm, h: &mut WebHost, r: LiveRange) -> JsValue {
    let id = h.fresh_id();
    h.ranges.insert(id, r);
    h.alloc(vm, HostClass::Range, id, vec![])
}
pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let d = h.protos["Document"];
    let r = h.protos["Range"];
    method(vm, d, "createRange", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let p = Point {
                node: h.document_receiver(vm, t)?,
                offset: 0,
            };
            Ok(alloc(vm, h, LiveRange::collapsed(p)))
        })
    });
    macro_rules! props {($obj:expr, $($k:literal),+) => {$(accessor(vm,$obj,$k,Some(|cx,t,_|get(cx,t,$k)),None);)+};}
    props!(
        h.protos["AbstractRange"],
        "startContainer",
        "endContainer",
        "startOffset",
        "endOffset",
        "collapsed"
    );
    props!(r, "commonAncestorContainer");
    macro_rules! methods {($(($k:literal,$len:literal)),+) => {$(method(vm,r,$k,$len,|cx,t,a|operation(cx,t,a,$k));)+};}
    methods!(
        ("setStart", 2),
        ("setEnd", 2),
        ("setStartBefore", 1),
        ("setStartAfter", 1),
        ("setEndBefore", 1),
        ("setEndAfter", 1),
        ("selectNode", 1),
        ("selectNodeContents", 1),
        ("collapse", 0),
        ("cloneRange", 0),
        ("compareBoundaryPoints", 2),
        ("isPointInRange", 2),
        ("comparePoint", 2),
        ("intersectsNode", 1),
        ("toString", 0),
        ("detach", 0),
        ("cloneContents", 0),
        ("extractContents", 0),
        ("deleteContents", 0),
        ("insertNode", 1),
        ("surroundContents", 1)
    );
    let ctor = own(vm, r, "constructor").as_obj().unwrap();
    for (i, key) in [
        "START_TO_START",
        "START_TO_END",
        "END_TO_END",
        "END_TO_START",
    ]
    .iter()
    .enumerate()
    {
        let key = vm.atoms.intern(key);
        for o in [ctor, r] {
            vm.define_value(
                o,
                key,
                JsValue::from_i32(i as i32),
                PropFlags(PropFlags::ENUMERABLE),
            );
        }
    }
    method(vm, h.protos["Text"], "splitText", 1, |cx, t, a| {
        if a.is_empty() {
            return Err(cx.vm.type_error("Missing offset"));
        }
        let offset = cx.to_uint32(a[0])? as usize;
        let v = with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let new = split(vm, h, n, offset)?;
            Ok(h.wrap_node(vm, new))
        })?;
        mutated(cx, v)
    });
    method(vm, r, "createContextualFragment", 1, |cx, t, a| {
        if a.is_empty() {
            return Err(cx.vm.type_error("Missing fragment markup"));
        }
        let markup = cx.to_string(a[0])?;
        let result = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Range)?;
            let start = h.ranges[&id].start.node;
            let dom = &h.page.dom;
            let context = dom
                .element_data(start)
                .or_else(|| dom.parent(start).and_then(|p| dom.element_data(p)));
            let doc = h.owner_document(start);
            let (tag, ns) = context
                .filter(|e| !e.is_html("html"))
                .map_or(("body".into(), makepad_web_dom::Namespace::Html), |e| {
                    (e.tag.clone(), e.ns)
                });
            let frag = makepad_web_dom::HtmlParser::parse_fragment_bounded(
                &mut h.page.dom,
                &tag,
                ns,
                &markup,
                h.config.max_dom_nodes,
            )
            .ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
            h.set_owner(frag, doc);
            h.detached_roots.insert(frag);
            crate::custom_elements_js::upgrade_new(h, frag);
            Ok(h.wrap_node(vm, frag))
        })?;
        mutated(cx, result)
    });
    selection_install(vm, h);
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if key != "commonAncestorContainer" && h.try_id(vm, t, HostClass::StaticRange).is_some() {
            return Ok(match key {
                "endContainer" => internal(vm, t, 0),
                "endOffset" => internal(vm, t, 1),
                "startContainer" => internal(vm, t, 2),
                "startOffset" => internal(vm, t, 3),
                _ => JsValue::from_bool(
                    internal(vm, t, 0) == internal(vm, t, 2)
                        && internal(vm, t, 1) == internal(vm, t, 3),
                ),
            });
        }
        let id = h.receiver_id(vm, t, HostClass::Range)?;
        let r = h.ranges[&id];
        Ok(match key {
            "startContainer" => h.wrap_node(vm, r.start.node),
            "endContainer" => h.wrap_node(vm, r.end.node),
            "startOffset" => JsValue::number(r.start.offset as f64),
            "endOffset" => JsValue::number(r.end.offset as f64),
            "collapsed" => JsValue::from_bool(r.start == r.end),
            _ => h.wrap_node(vm, common(&h.page.dom, r.start.node, r.end.node)),
        })
    })
}
fn operation(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::Range))?;
    let has_point = matches!(
        op,
        "isPointInRange" | "comparePoint" | "setStart" | "setEnd"
    );
    let offset = if has_point {
        if a.len() < 2 {
            return Err(cx.vm.type_error("Missing boundary offset"));
        }
        cx.to_uint32(a[1])? as usize
    } else {
        0
    };
    let how = if op == "compareBoundaryPoints" {
        cx.to_uint32(arg(a, 0))? as u16
    } else {
        0
    };
    let result = with_host(cx, |vm, h| {
        let mut r = h.ranges[&id];
        let dom = &h.page.dom;
        match op {
            "detach" => return Ok(JsValue::UNDEFINED),
            "cloneRange" => return Ok(alloc(vm, h, r)),
            "collapse" => {
                r = LiveRange::collapsed(if vm.truthy(arg(a, 0)) { r.start } else { r.end })
            }
            "compareBoundaryPoints" => {
                let other = h.receiver_id(vm, arg(a, 1), HostClass::Range)?;
                let s = h.ranges[&other];
                let (p, q) = match how {
                    0 => (r.start, s.start),
                    1 => (r.end, s.start),
                    2 => (r.end, s.end),
                    3 => (r.start, s.end),
                    _ => {
                        return Err(h.dom_exception(
                            vm,
                            "NotSupportedError",
                            "Unknown comparison mode",
                        ))
                    }
                };
                if !same_tree(dom, p.node, q.node) {
                    return Err(h.dom_exception(vm, "WrongDocumentError", "Different range roots"));
                }
                return Ok(JsValue::from_i32(compare(dom, p, q) as i32));
            }
            "toString" => return Ok(vm.new_string(&stringify(dom, r))),
            "cloneContents" | "deleteContents" | "extractContents" => {
                let fragment = contents(vm, h, id, op)?;
                return Ok(fragment.map_or(JsValue::UNDEFINED, |n| h.wrap_node(vm, n)));
            }
            "insertNode" | "surroundContents" => {
                let n = h.node(vm, arg(a, 0), HostClass::Node)?;
                if op == "insertNode" {
                    insert_node(vm, h, id, n)?;
                } else {
                    surround(vm, h, id, n)?;
                }
                return Ok(JsValue::UNDEFINED);
            }
            _ => {
                let n = h.node(vm, arg(a, 0), HostClass::Node)?;
                let p = Point { node: n, offset };
                match op {
                    "setStart" | "setEnd" => {
                        validate(vm, h, p)?;
                        move_boundary(dom, &mut r, p, op == "setStart");
                    }
                    "comparePoint" | "isPointInRange" => {
                        if !same_tree(dom, n, r.start.node) {
                            return if op == "isPointInRange" {
                                Ok(JsValue::FALSE)
                            } else {
                                Err(h.dom_exception(vm, "WrongDocumentError", "Different roots"))
                            };
                        }
                        validate(vm, h, p)?;
                        let v = if compare(dom, p, r.start).is_lt() {
                            -1
                        } else if compare(dom, p, r.end).is_gt() {
                            1
                        } else {
                            0
                        };
                        return Ok(if op == "comparePoint" {
                            JsValue::from_i32(v)
                        } else {
                            JsValue::from_bool(v == 0)
                        });
                    }
                    "intersectsNode" => {
                        if !same_tree(dom, n, r.start.node) {
                            return Ok(JsValue::FALSE);
                        }
                        return Ok(JsValue::from_bool(before(dom, n).is_none_or(|p| {
                            compare(dom, p, r.end).is_lt()
                                && compare(
                                    dom,
                                    Point {
                                        offset: p.offset + 1,
                                        ..p
                                    },
                                    r.start,
                                )
                                .is_gt()
                        })));
                    }
                    "selectNodeContents" => {
                        if doctype(dom, n) {
                            return Err(h.dom_exception(
                                vm,
                                "InvalidNodeTypeError",
                                "Cannot select doctype contents",
                            ));
                        }
                        r = LiveRange {
                            start: Point { node: n, offset: 0 },
                            end: Point {
                                node: n,
                                offset: length(dom, n),
                            },
                        };
                    }
                    _ => {
                        let Some(p) = before(dom, n) else {
                            return Err(h.dom_exception(
                                vm,
                                "InvalidNodeTypeError",
                                "Node has no parent",
                            ));
                        };
                        let q = Point {
                            offset: p.offset + 1,
                            ..p
                        };
                        if op == "selectNode" {
                            r = LiveRange { start: p, end: q };
                        } else {
                            move_boundary(
                                dom,
                                &mut r,
                                if op.ends_with("After") { q } else { p },
                                op.starts_with("setStart"),
                            );
                        }
                    }
                }
            }
        }
        h.ranges.insert(id, r);
        Ok(JsValue::UNDEFINED)
    })?;
    if matches!(
        op,
        "insertNode" | "surroundContents" | "extractContents" | "deleteContents"
    ) {
        mutated(cx, result)
    } else {
        Ok(result)
    }
}
fn stringify(dom: &Dom, r: LiveRange) -> String {
    if r.start == r.end {
        return String::new();
    }
    let mut out = String::new();
    let root = common(dom, r.start.node, r.end.node);
    for n in std::iter::once(root).chain(dom.descendants(root)) {
        if let NodeData::Text(s) = &dom.node(n).unwrap().data {
            let end = s.encode_utf16().count();
            if compare(
                dom,
                Point {
                    node: n,
                    offset: end,
                },
                r.start,
            )
            .is_le()
                || compare(dom, Point { node: n, offset: 0 }, r.end).is_ge()
            {
                continue;
            }
            out += &slice(
                s,
                if n == r.start.node { r.start.offset } else { 0 },
                if n == r.end.node { r.end.offset } else { end },
            );
        }
    }
    out
}
fn split(vm: &mut Vm, h: &mut WebHost, n: NodeId, offset: usize) -> JsResult<NodeId> {
    if !matches!(h.page.dom.node(n).unwrap().data, NodeData::Text(_)) {
        return Err(vm.type_error("Expected Text"));
    }
    validate(vm, h, Point { node: n, offset })?;
    reserve(vm, h, 1)?;
    let data = h.page.dom.character_data(n).unwrap();
    let len = data.encode_utf16().count();
    let (a, b) = (slice(data, 0, offset), slice(data, offset, len));
    let new = h.page.dom.create_text(&b);
    if h.documents.cdata.contains(&n) {
        h.documents.cdata.insert(new);
    }
    h.set_owner(new, h.owner_document(n));
    h.detached_roots.insert(new);
    if let Some(at) = after(&h.page.dom, n) {
        insert(vm, h, at.node, new, h.page.dom.next_sibling(n))?;
        points(h, |_, p| {
            if p.node == n && p.offset > offset {
                *p = Point {
                    node: new,
                    offset: p.offset - offset,
                };
            } else if *p == at {
                p.offset += 1;
            }
        });
    }
    data_changed(h, n, offset, len - offset, 0);
    h.page.dom.set_character_data(n, &a);
    Ok(new)
}

pub(crate) fn normalize(h: &mut WebHost, n: NodeId) {
    let texts: Vec<_> = h
        .page
        .dom
        .descendants(n)
        .filter(|c| {
            h.page.dom.node(*c).is_some_and(|v| v.is_text()) && !h.documents.cdata.contains(c)
        })
        .collect();
    for text in texts {
        let Some(parent) = h.page.dom.parent(text) else {
            continue;
        };
        if h.page.dom.character_data(text) == Some("") {
            detach(h, text);
            continue;
        }
        let mut len = length(&h.page.dom, text);
        while let Some(next) = h.page.dom.next_sibling(text).filter(|c| {
            h.page.dom.node(*c).is_some_and(|v| v.is_text()) && !h.documents.cdata.contains(c)
        }) {
            let idx = index(&h.page.dom, next);
            let data = h.page.dom.character_data(next).unwrap().to_string();
            points(h, |_, p| {
                if p.node == next {
                    *p = Point {
                        node: text,
                        offset: len + p.offset,
                    };
                } else if p.node == parent && p.offset == idx {
                    *p = Point {
                        node: text,
                        offset: len,
                    };
                }
            });
            len += data.encode_utf16().count();
            h.page.dom.append_character_data(text, &data);
            detach(h, next);
        }
    }
}

/// Snapshot the selected forest before moving any nodes. A boundary inside a
/// child (even at offset zero or length) makes that child partially selected.
enum Part {
    Whole(NodeId),
    Data(NodeId, usize, usize),
    Partial(NodeId, Vec<Part>),
}
fn parts(dom: &Dom, root: NodeId, r: LiveRange) -> Vec<Part> {
    if dom.character_data(root).is_some() {
        return vec![Part::Data(
            root,
            if root == r.start.node {
                r.start.offset
            } else {
                0
            },
            if root == r.end.node {
                r.end.offset
            } else {
                length(dom, root)
            },
        )];
    }
    let mut list = Vec::new();
    for (i, n) in dom.children(root).enumerate() {
        let left = Point {
            node: root,
            offset: i,
        };
        let right = Point {
            offset: i + 1,
            ..left
        };
        if compare(dom, right, r.start).is_le() {
            continue;
        }
        if compare(dom, left, r.end).is_ge() {
            break;
        }
        if !compare(dom, left, r.start).is_lt() && !compare(dom, right, r.end).is_gt() {
            list.push(Part::Whole(n));
        } else if dom.character_data(n).is_some() {
            list.extend(parts(dom, n, r));
        } else {
            list.push(Part::Partial(n, parts(dom, n, r)));
        }
    }
    list
}
fn clone_node(vm: &mut Vm, h: &mut WebHost, n: NodeId, deep: bool) -> JsResult<NodeId> {
    let copy = h
        .page
        .dom
        .clone_node(n, deep, h.config.max_dom_nodes)
        .map_err(|_| vm.range_error("DOM node limit exceeded"))?;
    h.copy_node_info(n, copy);
    h.set_owner(copy, h.owner_document(n));
    h.detached_roots.insert(copy);
    Ok(copy)
}
fn apply(
    vm: &mut Vm,
    h: &mut WebHost,
    parts: Vec<Part>,
    out: Option<NodeId>,
    edit: bool,
) -> JsResult<()> {
    for part in parts {
        match part {
            Part::Whole(n) => {
                if let Some(out) = out {
                    let copy = if edit { n } else { clone_node(vm, h, n, true)? };
                    insert(vm, h, out, copy, None)?;
                } else {
                    detach(h, n);
                }
            }
            Part::Partial(n, list) => {
                let dst = if let Some(out) = out {
                    let copy = clone_node(vm, h, n, false)?;
                    insert(vm, h, out, copy, None)?;
                    Some(copy)
                } else {
                    None
                };
                apply(vm, h, list, dst, edit)?;
            }
            Part::Data(n, begin, end) => {
                let s = h.page.dom.character_data(n).unwrap().to_string();
                if let Some(out) = out {
                    let copy = clone_node(vm, h, n, false)?;
                    h.page.dom.set_character_data(copy, &slice(&s, begin, end));
                    insert(vm, h, out, copy, None)?;
                }
                if edit {
                    let data = slice(&s, 0, begin) + &slice(&s, end, s.encode_utf16().count());
                    data_changed(h, n, begin, end - begin, 0);
                    h.page.dom.set_character_data(n, &data);
                }
            }
        }
    }
    Ok(())
}
fn contents(vm: &mut Vm, h: &mut WebHost, id: u64, mode: &str) -> JsResult<Option<NodeId>> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let root = common(dom, r.start.node, r.end.node);
    let list = if r.start == r.end {
        vec![]
    } else {
        parts(dom, root, r)
    };
    let out = if mode == "deleteContents" {
        None
    } else {
        if list
            .iter()
            .any(|p| matches!(p,Part::Whole(n) if doctype(dom,*n)))
        {
            return Err(h.dom_exception(
                vm,
                "HierarchyRequestError",
                "Cannot put a document type in a fragment",
            ));
        }
        reserve(vm, h, 1)?;
        let n = h.page.dom.create_fragment();
        h.set_owner(n, h.owner_document(r.start.node));
        h.detached_roots.insert(n);
        Some(n)
    };
    let edit = mode != "cloneContents";
    let at = if root == r.start.node {
        r.start
    } else {
        after(&h.page.dom, branch(&h.page.dom, root, r.start.node)).unwrap()
    };
    apply(vm, h, list, out, edit)?;
    if edit {
        h.ranges.insert(id, LiveRange::collapsed(at));
    }
    Ok(out)
}

fn insert_node(vm: &mut Vm, h: &mut WebHost, id: u64, n: NodeId) -> JsResult<()> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let start = r.start.node;
    let is_text = dom.node(start).unwrap().is_text();
    if dom.character_data(start).is_some() && (!is_text || dom.parent(start).is_none())
        || start == n
    {
        return Err(h.dom_exception(vm, "HierarchyRequestError", "Invalid range insertion point"));
    }
    let parent = if is_text {
        dom.parent(start).unwrap()
    } else {
        start
    };
    let mut reference = if is_text {
        Some(start)
    } else {
        dom.children(parent).nth(r.start.offset)
    };
    if is_text {
        crate::dom_bindings::validate_insert(vm, h, parent, n, reference, None)?;
        reference = Some(split(vm, h, start, r.start.offset)?);
    }
    if reference == Some(n) {
        reference = h.page.dom.next_sibling(n);
    }
    insert(vm, h, parent, n, reference)?;
    if r.start == r.end {
        let offset =
            reference.map_or_else(|| length(&h.page.dom, parent), |c| index(&h.page.dom, c));
        h.ranges.get_mut(&id).unwrap().end = Point {
            node: parent,
            offset,
        };
    }
    Ok(())
}
fn surround(vm: &mut Vm, h: &mut WebHost, id: u64, n: NodeId) -> JsResult<()> {
    let r = h.ranges[&id];
    let dom = &h.page.dom;
    let root = common(dom, r.start.node, r.end.node);
    for p in [r.start, r.end] {
        if std::iter::once(p.node)
            .chain(dom.ancestors(p.node))
            .take_while(|c| *c != root)
            .any(|c| !dom.node(c).unwrap().is_text())
        {
            return Err(h.dom_exception(
                vm,
                "InvalidStateError",
                "Partially selected non-Text node",
            ));
        }
    }
    let node = dom.node(n).unwrap();
    if node.is_fragment() && !h.attrs.nodes.contains_key(&n)
        || node.is_shadow_root()
        || node.is_document()
        || doctype(dom, n)
    {
        return Err(h.dom_exception(vm, "InvalidNodeTypeError", "Invalid surrounding node"));
    }
    let fragment = contents(vm, h, id, "extractContents")?.unwrap();
    while let Some(c) = h.page.dom.first_child(n) {
        detach(h, c);
    }
    insert_node(vm, h, id, n)?;
    insert(vm, h, n, fragment, None)?;
    h.ranges.insert(
        id,
        LiveRange {
            start: before(&h.page.dom, n).unwrap(),
            end: after(&h.page.dom, n).unwrap(),
        },
    );
    Ok(())
}
fn selection_install(vm: &mut Vm, h: &WebHost) {
    let select = h.protos["Selection"];
    for proto in [h.protos["Window"], h.protos["Document"]] {
        method(vm, proto, "getSelection", 0, |cx, t, _| {
            with_host(cx, |vm, h| {
                if h.try_id(vm, t, HostClass::Node)
                    .is_some_and(|id| crate::shadow_js::node_id(id) != h.page.doc)
                {
                    return Ok(JsValue::NULL);
                }
                let obj = *h.selection.get_or_insert_with(|| {
                    vm.alloc_object(
                        Some(h.protos["Selection"]),
                        makepad_js::object::ObjectKind::Ordinary,
                    )
                });
                Ok(JsValue::from_obj(obj))
            })
        });
    }
    accessor(
        vm,
        select,
        "rangeCount",
        Some(|cx, _, _| {
            with_host(cx, |_, h| {
                Ok(JsValue::from_i32(i32::from(h.selected_range.is_some())))
            })
        }),
        None,
    );
    for name in ["empty", "removeAllRanges"] {
        method(vm, select, name, 0, |cx, _, _| {
            with_host(cx, |_, h| {
                h.selected_range = None;
                Ok(JsValue::UNDEFINED)
            })
        });
    }
    method(vm, select, "addRange", 1, |cx, _, a| {
        with_host(cx, |vm, h| {
            let v = arg(a, 0);
            let id = h.receiver_id(vm, v, HostClass::Range)?;
            if h.selected_range.is_none()
                && h.page.dom.subtree_root(h.ranges[&id].start.node) == h.page.doc
            {
                h.selected_range = Some((id, v.as_obj().unwrap()));
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, select, "getRangeAt", 1, |cx, _, a| {
        let index = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |vm, h| {
            h.selected_range
                .filter(|_| index == 0)
                .map(|(_, obj)| JsValue::from_obj(obj))
                .ok_or_else(|| h.dom_exception(vm, "IndexSizeError", "No range at index"))
        })
    });
}
