#![forbid(unsafe_code)]
//! Node operations split out of `dom_bindings.rs`: `moveBefore` and the
//! `isEqualNode` comparison.

use crate::custom_elements_js::mutated;
use crate::dom_bindings::{check_insert_depth, validate_insert};
use crate::js_host::{with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_dom::{NodeData, NodeId};

/// WHATWG DOM §4.2.6 `ParentNode.prototype.moveBefore(node, child)`.
pub(crate) fn move_before(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 { return Err(cx.vm.type_error("moveBefore requires 2 arguments")); }
    with_host(cx, |vm, h| {
        let parent = h.node(vm, t, HostClass::Node)?;
        let node = h.node(vm, a[0], HostClass::Node)?;
        let child = if a[1].is_nullish() { None } else { Some(h.node(vm, a[1], HostClass::Node)?) };
        let dom = &h.page.dom;
        let invalid = |vm: &mut Vm| h.dom_exception(vm, "HierarchyRequestError", "Invalid moveBefore operation");
        if h.attrs.nodes.contains_key(&parent) || h.attrs.nodes.contains_key(&node) { return Err(invalid(vm)); }
        let p_node = dom.node(parent).ok_or_else(|| invalid(vm))?;
        if !(p_node.is_document() || p_node.is_element() || p_node.is_fragment() || p_node.is_shadow_root()) {
            return Err(invalid(vm));
        }
        let n_node = dom.node(node).ok_or_else(|| invalid(vm))?;
        if !(n_node.is_element() || matches!(n_node.data, NodeData::Text(_) | NodeData::Comment(_))) {
            return Err(invalid(vm));
        }
        if dom.composed_root(parent) != dom.composed_root(node) {
            return Err(invalid(vm));
        }
        if dom.is_shadow_including_ancestor(node, parent) {
            return Err(invalid(vm));
        }
        if child.is_some_and(|c| dom.parent(c) != Some(parent)) {
            return Err(h.dom_exception(vm, "NotFoundError", "Reference child is not a child of parent"));
        }
        let old_self = (dom.parent(node) == Some(parent)).then_some(node);
        validate_insert(vm, h, parent, node, child, old_self)?;
        check_insert_depth(vm, &h.page.dom, parent, node, child)?;
        let old_parent = h.page.dom.parent(node);
        crate::html_controls::sync_select_before_move(h, old_parent, node);
        if !h.ranges.is_empty() || !h.traversals.is_empty() {
            crate::traversal::removing(h, node);
            crate::ranges::removing(h, node);
        }
        crate::shadow_js::signal_for(h, node);
        crate::shadow_js::signal_slots_in(h, node);
        if let Some(op) = old_parent {
            crate::shadow_js::signal_slot_if_empty(h, op);
            h.page.dom.attach_transient_observers(node, op);
            h.transient_mutations_pending = true;
        }
        if let Err(err) = h.page.dom.move_before(parent, node, child) {
            return Err(h.dom_exception(vm, &err.to_string(), "Invalid moveBefore operation"));
        }
        crate::hover_fast::refresh_focus_within(h);
        crate::shadow_js::signal_slot_if_empty(h, parent);
        crate::ranges::inserted(h, parent, node, 1);
        crate::html_controls::sync_select_after_change(h, old_parent, parent, node);
        crate::custom_elements_js::moved(h, node);
        h.dirty.style = true;
        h.dirty.layout = true;
        Ok(JsValue::UNDEFINED)
    })?;
    mutated(cx, JsValue::UNDEFINED)
}

/// True when two nodes are equal as `Node.isEqualNode` compares them.
pub(crate) fn equal_nodes(h: &WebHost, a: NodeId, b: NodeId) -> bool {
    let dom = &h.page.dom;
    let mut stack = vec![(a,b)];
    while let Some((a,b)) = stack.pop() {
        let (Some(x),Some(y)) = (dom.node(a),dom.node(b)) else { return false };
        if h.attrs.nodes.get(&a).map(|v|(&v.name,h.attr_value(v))) != h.attrs.nodes.get(&b).map(|v|(&v.name,h.attr_value(v))){return false;}
        if h.documents.cdata.contains(&a) != h.documents.cdata.contains(&b) || h.documents.instructions.get(&a) != h.documents.instructions.get(&b) { return false; }
        let same = match (&x.data,&y.data) {
            (NodeData::Element(p),NodeData::Element(q)) => {
                let aa = h.attrs.snapshot(dom, a);
                let bb = h.attrs.snapshot(dom, b);
                h.element_namespace(a,p.ns) == h.element_namespace(b,q.ns) && p.tag == q.tag
                    && aa.len() == bb.len()
                    && aa.iter().all(|(ns, _, loc, _, val)| bb.iter().any(|(ns2, _, loc2, _, val2)| ns == ns2 && loc == loc2 && val == val2))
            }
            (NodeData::Text(p),NodeData::Text(q)) | (NodeData::Comment(p),NodeData::Comment(q)) => p == q,
            (NodeData::Doctype(p),NodeData::Doctype(q)) => p.name == q.name && p.public_id == q.public_id && p.system_id == q.system_id,
            (NodeData::Document {..},NodeData::Document {..}) | (NodeData::Fragment {..},NodeData::Fragment {..})
                | (NodeData::ShadowRoot {..},NodeData::ShadowRoot {..}) => true,
            _ => false,
        };
        let (ca,cb): (Vec<_>,Vec<_>) = (dom.children(a).collect(),dom.children(b).collect());
        if !same || ca.len() != cb.len() { return false; }
        stack.extend(ca.into_iter().zip(cb));
    }
    true
}
