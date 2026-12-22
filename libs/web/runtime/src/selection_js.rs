//! `Selection`, one per document that has a window.
//!
//! The editing code works on one selection at a time, `WebHost::selected_range` with its
//! direction. That is the page's, except while [`enter`] puts another document's there: for a
//! member of its `Selection`, for a command of that document, or for the user's typing in it.
#![forbid(unsafe_code)]

use super::{common, compare, same_tree, validate, Point};
use crate::dom_bindings::require_args;
use crate::editable::{self, anchor_focus, editing_host, select};
use crate::js_host::{accessor, arg, method, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, ObjId};
use makepad_web_css::FastSet;
use makepad_web_dom::NodeId;
use std::collections::HashMap;

/// A document's `Selection` object, and its selection while another's is the one worked on.
#[derive(Default)]
pub(crate) struct DocSelection {
    object: Option<ObjId>,
    range: Option<(u64, ObjId)>,
    backward: bool,
    /// The range `backward` speaks of.
    directed: u64,
}

impl DocSelection {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        for obj in self.object.into_iter().chain(self.range.map(|r| r.1)) { tr.mark_obj(obj); }
    }

    fn swap(&mut self, h: &mut WebHost) {
        std::mem::swap(&mut self.range, &mut h.selected_range);
        std::mem::swap(&mut self.backward, &mut h.sub.edit.st.anchor_is_end);
        std::mem::swap(&mut self.directed, &mut h.sub.edit.dir_range);
    }
}

#[derive(Default)]
pub(crate) struct Selections {
    class: Option<HostClassId>,
    by_doc: HashMap<NodeId, DocSelection>,
    /// Whose selection `WebHost::selected_range` is; the page's when `None`.
    current: Option<NodeId>,
}

impl Selections {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) { for s in self.by_doc.values() { s.trace(tr); } }

    pub(crate) fn prune(&mut self, freed: &FastSet<NodeId>) { self.by_doc.retain(|doc, _| !freed.contains(doc)); }

    /// Takes the selection of a document whose window shows it no more.
    pub(crate) fn take(&mut self, doc: NodeId) -> Option<DocSelection> { self.by_doc.remove(&doc) }

    pub(crate) fn put_back(&mut self, doc: NodeId, selection: DocSelection) { self.by_doc.insert(doc, selection); }
}

/// The document whose selection `WebHost::selected_range` is.
pub(crate) fn selection_doc(h: &WebHost) -> NodeId { h.frames.selections.current.unwrap_or(h.page.doc) }

/// The selection of each document that has one, of nothing where it is a caret.
pub(crate) fn selected(h: &WebHost) -> impl Iterator<Item = (NodeId, super::LiveRange)> + '_ {
    let others = h.frames.selections.by_doc.iter().map(|(&doc, s)| (doc, s.range));
    std::iter::once((selection_doc(h), h.selected_range)).chain(others)
        .filter_map(|(doc, range)| Some((doc, *h.ranges.get(&range?.0)?)))
}

/// Makes `WebHost::selected_range` the selection of `doc`. Answers whose it was: who enters
/// one goes back to that when done.
pub(crate) fn enter(h: &mut WebHost, doc: NodeId) -> NodeId {
    let was = selection_doc(h);
    if was != doc {
        for doc in [was, doc] {
            let mut selection = h.frames.selections.by_doc.remove(&doc).unwrap_or_default();
            selection.swap(h);
            h.frames.selections.by_doc.insert(doc, selection);
        }
        h.frames.selections.current = (doc != h.page.doc).then_some(doc);
    }
    was
}

/// Runs `f` with the selection of `doc` as `WebHost::selected_range`.
pub(crate) fn within<R>(cx: &mut JsContext<'_>, doc: NodeId, f: impl FnOnce(&mut JsContext<'_>) -> JsResult<R>) -> JsResult<R> {
    let was = with_host(cx, |_, h| Ok(enter(h, doc)))?;
    let result = f(cx);
    with_host(cx, |_, h| { enter(h, was); Ok(()) })?;
    result
}

/// The document whose `Selection` `t` is.
fn receiver(cx: &mut JsContext<'_>, t: JsValue) -> JsResult<NodeId> {
    let (vm, h) = host_parts(cx)?;
    let class = h.frames.selections.class;
    t.as_obj().and_then(|o| vm.host_data(o)).filter(|d| Some(d.0) == class).map(|d| crate::shadow_js::node_id(d.1))
        .ok_or_else(|| vm.type_error("Illegal invocation"))
}

/// Runs `f` on the selection that `t` is.
fn on<R>(cx: &mut JsContext<'_>, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, NodeId) -> JsResult<R>) -> JsResult<R> {
    let doc = receiver(cx, t)?;
    within(cx, doc, |cx| with_host(cx, |vm, h| f(vm, h, doc)))
}

/// `getSelection()` of a document, or of the window it is in: `null` for one without a window.
fn get_selection(vm: &mut Vm, h: &mut WebHost, doc: NodeId) -> JsResult<JsValue> {
    if doc != h.page.doc && h.frames.frame_of_doc(doc).is_none() { return Ok(JsValue::NULL); }
    if let Some(object) = h.frames.selections.by_doc.get(&doc).and_then(|s| s.object) { return Ok(JsValue::from_obj(object)); }
    let realm = h.doc_realm_id(doc);
    let proto = h.proto_for_realm(realm, "Selection");
    let class = *h.frames.selections.class.get_or_insert_with(|| vm.register_host_class("Selection"));
    let object = vm.alloc_host_object(Some(proto), class, u64::from(doc.0.get()), vec![]);
    h.frames.selections.by_doc.entry(doc).or_default().object = Some(object);
    crate::frames::anchor_realm(vm, h, object, realm);
    Ok(JsValue::from_obj(object))
}

/// Selects from `anchor` to `focus` with a range of its own, as each change by a member does.
fn choose(vm: &mut Vm, h: &mut WebHost, anchor: Point, focus: Point) {
    h.selected_range = None;
    select(vm, h, anchor, focus);
}

/// Whether `doc` is a shadow-including inclusive ancestor of `n`.
fn holds(h: &WebHost, doc: NodeId, n: NodeId) -> bool { h.page.dom.composed_root(n) == doc }

fn end(cx: &mut JsContext<'_>, t: JsValue, focus: bool) -> JsResult<Option<Point>> {
    on(cx, t, |_, h, _| Ok(anchor_focus(h).map(|(a, f)| if focus { f } else { a })))
}

fn end_node(cx: &mut JsContext<'_>, t: JsValue, focus: bool) -> JsResult<JsValue> {
    let end = end(cx, t, focus)?;
    with_host(cx, |vm, h| Ok(end.map_or(JsValue::NULL, |p| h.wrap_node(vm, p.node))))
}

fn end_offset(cx: &mut JsContext<'_>, t: JsValue, focus: bool) -> JsResult<JsValue> {
    Ok(JsValue::number(end(cx, t, focus)?.map_or(0.0, |p| p.offset as f64)))
}

fn collapse_to(cx: &mut JsContext<'_>, t: JsValue, end: bool) -> JsResult<JsValue> {
    on(cx, t, |vm, h, _| {
        let Some((_, r)) = editable::selected(h) else {
            return Err(h.dom_exception(vm, "InvalidStateError", "There is no selection to collapse"));
        };
        let p = if end { r.end } else { r.start };
        choose(vm, h, p, p);
        Ok(JsValue::UNDEFINED)
    })
}

fn contains_node(h: &WebHost, n: NodeId, partial: bool) -> bool {
    let dom = &h.page.dom;
    let Some((_, r)) = editable::selected(h).filter(|(_, r)| same_tree(dom, n, r.start.node)) else { return false };
    let Some(before) = super::before(dom, n) else { return false };
    let after = Point::new(before.node, before.offset + 1);
    if partial { compare(dom, r.start, after).is_lt() && compare(dom, before, r.end).is_lt() }
    else { compare(dom, r.start, before).is_le() && compare(dom, after, r.end).is_le() }
}

fn modify(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let doc = receiver(cx, t)?;
    let mut words = Vec::with_capacity(3);
    for i in 0..3 { words.push(cx.to_string(arg(a, i))?.to_ascii_lowercase()); }
    let forward = matches!(&*words[1], "forward" | "right");
    let key = match &*words[2] {
        "lineboundary" | "paragraphboundary" => if forward { "End" } else { "Home" },
        "line" | "paragraph" => if forward { "ArrowDown" } else { "ArrowUp" },
        _ => if forward { "ArrowRight" } else { "ArrowLeft" },
    };
    within(cx, doc, |cx| {
        let host = with_host(cx, |_, h| {
            let dom = &h.page.dom;
            let body = dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body")));
            Ok(anchor_focus(h).and_then(|(_, f)| editing_host(h, f.node).map(|(n, _)| n).or(body)))
        })?;
        if let Some(host) = host { crate::editable_cmd::navigate(cx, host, key, words[0] == "extend", words[2] == "word")?; }
        Ok(JsValue::UNDEFINED)
    })
}

fn delete_from_document(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let doc = receiver(cx, t)?;
    within(cx, doc, |cx| {
        let target = with_host(cx, |vm, h| {
            let Some((a, f)) = anchor_focus(h).filter(|(a, f)| a != f) else { return Ok(None) };
            if let Some((host, mode)) = editing_host(h, a.node).filter(|(x, _)| h.page.dom.contains(*x, f.node)) {
                return Ok(Some((host, mode)));
            }
            let root = common(&h.page.dom, a.node, f.node);
            let p = editable::delete_range(h, root, a, f)?;
            select(vm, h, p, p);
            Ok(None)
        })?;
        match target {
            Some((host, mode)) => { editable::run_op(cx, host, mode, editable::EditOp::DeleteSelection, None)?; }
            None => { crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)?; }
        }
        Ok(JsValue::UNDEFINED)
    })
}

pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    method(vm, vm.global, "getSelection", 0, |cx, t, _| {
        let (vm, h) = host_parts(cx)?;
        let (frame, _) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
        let Some(doc) = crate::frame_proxy::context_doc(h, frame) else { return Ok(JsValue::NULL) };
        get_selection(vm, h, doc)
    });
    method(vm, h.bootstrap_root_proto("Document"), "getSelection", 0, |cx, t, _| {
        let (vm, h) = host_parts(cx)?;
        let doc = h.document_receiver(vm, t)?;
        get_selection(vm, h, doc)
    });
    let s = h.bootstrap_root_proto("Selection");
    accessor(vm, s, "anchorNode", Some(|cx, t, _| end_node(cx, t, false)), None);
    accessor(vm, s, "anchorOffset", Some(|cx, t, _| end_offset(cx, t, false)), None);
    accessor(vm, s, "focusNode", Some(|cx, t, _| end_node(cx, t, true)), None);
    accessor(vm, s, "focusOffset", Some(|cx, t, _| end_offset(cx, t, true)), None);
    accessor(vm, s, "isCollapsed", Some(|cx, t, _| on(cx, t, |_, h, _| {
        Ok(JsValue::from_bool(editable::selected(h).is_none_or(|(_, r)| r.start == r.end)))
    })), None);
    accessor(vm, s, "rangeCount", Some(|cx, t, _| on(cx, t, |_, h, _| Ok(JsValue::from_i32(i32::from(h.selected_range.is_some()))))), None);
    accessor(vm, s, "type", Some(|cx, t, _| on(cx, t, |vm, h, _| {
        Ok(vm.new_string(match editable::selected(h) {
            None => "None",
            Some((_, r)) if r.start == r.end => "Caret",
            Some(_) => "Range",
        }))
    })), None);
    method(vm, s, "getRangeAt", 1, |cx, t, a| {
        require_args(cx, a, 1)?;
        let index = cx.to_uint32(a[0])?;
        on(cx, t, |vm, h, _| {
            h.selected_range.filter(|_| index == 0).map(|(_, obj)| JsValue::from_obj(obj))
                .ok_or_else(|| h.dom_exception(vm, "IndexSizeError", "No range at index"))
        })
    });
    method(vm, s, "addRange", 1, |cx, t, a| on(cx, t, |vm, h, doc| {
        let range = arg(a, 0);
        let id = h.receiver_id(vm, range, HostClass::Range)?;
        if h.selected_range.is_none() && h.page.dom.subtree_root(h.ranges[&id].start.node) == doc {
            h.selected_range = Some((id, range.as_obj().unwrap()));
            h.sub.edit.st.anchor_is_end = false;
        }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, s, "removeRange", 1, |cx, t, a| on(cx, t, |vm, h, _| {
        let id = h.receiver_id(vm, arg(a, 0), HostClass::Range)?;
        if !h.selected_range.is_some_and(|(selected, _)| selected == id) {
            return Err(h.dom_exception(vm, "NotFoundError", "Range is not in selection"));
        }
        h.selected_range = None;
        Ok(JsValue::UNDEFINED)
    }));
    for name in ["empty", "removeAllRanges"] {
        method(vm, s, name, 0, |cx, t, _| on(cx, t, |_, h, _| { h.selected_range = None; Ok(JsValue::UNDEFINED) }));
    }
    for name in ["collapse", "setPosition"] {
        method(vm, s, name, 1, |cx, t, a| {
            require_args(cx, a, 1)?;
            let offset = cx.to_uint32(arg(a, 1))? as usize;
            on(cx, t, |vm, h, doc| {
                if a[0].is_nullish() { h.selected_range = None; return Ok(JsValue::UNDEFINED); }
                let p = Point::new(h.node(vm, a[0], HostClass::Node)?, offset);
                validate(vm, h, p)?;
                if holds(h, doc, p.node) { choose(vm, h, p, p); }
                Ok(JsValue::UNDEFINED)
            })
        });
    }
    method(vm, s, "collapseToStart", 0, |cx, t, _| collapse_to(cx, t, false));
    method(vm, s, "collapseToEnd", 0, |cx, t, _| collapse_to(cx, t, true));
    method(vm, s, "extend", 1, |cx, t, a| {
        require_args(cx, a, 1)?;
        let offset = cx.to_uint32(arg(a, 1))? as usize;
        on(cx, t, |vm, h, doc| {
            let focus = Point::new(h.node(vm, a[0], HostClass::Node)?, offset);
            if !holds(h, doc, focus.node) { return Ok(JsValue::UNDEFINED); }
            let Some((anchor, _)) = anchor_focus(h) else {
                return Err(h.dom_exception(vm, "InvalidStateError", "There is no selection to extend"));
            };
            validate(vm, h, focus)?;
            let anchor = if same_tree(&h.page.dom, anchor.node, focus.node) { anchor } else { focus };
            choose(vm, h, anchor, focus);
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, s, "setBaseAndExtent", 4, |cx, t, a| {
        require_args(cx, a, 4)?;
        let (from, to) = (cx.to_uint32(a[1])? as usize, cx.to_uint32(a[3])? as usize);
        on(cx, t, |vm, h, doc| {
            let anchor = Point::new(h.node(vm, a[0], HostClass::Node)?, from);
            let focus = Point::new(h.node(vm, a[2], HostClass::Node)?, to);
            validate(vm, h, anchor)?;
            validate(vm, h, focus)?;
            if !holds(h, doc, anchor.node) || !holds(h, doc, focus.node) { return Ok(JsValue::UNDEFINED); }
            let focus = if same_tree(&h.page.dom, anchor.node, focus.node) { focus } else { anchor };
            choose(vm, h, anchor, focus);
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, s, "selectAllChildren", 1, |cx, t, a| on(cx, t, |vm, h, doc| {
        let n = h.node(vm, arg(a, 0), HostClass::Node)?;
        validate(vm, h, Point::new(n, 0))?;
        let children = h.page.dom.children(n).count();
        if holds(h, doc, n) { choose(vm, h, Point::new(n, 0), Point::new(n, children)); }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, s, "containsNode", 1, |cx, t, a| {
        let partial = cx.vm.truthy(arg(a, 1));
        on(cx, t, |vm, h, _| {
            let n = h.node(vm, arg(a, 0), HostClass::Node)?;
            Ok(JsValue::from_bool(contains_node(h, n, partial)))
        })
    });
    method(vm, s, "toString", 0, |cx, t, _| on(cx, t, |vm, h, _| {
        let Some((_, range)) = editable::selected(h) else { return Ok(vm.new_string("")) };
        h.ensure_layout_for_js();
        Ok(vm.new_string(&crate::cssom_extra::selection_to_string_transformed(h, range)))
    }));
    method(vm, s, "modify", 3, modify);
    method(vm, s, "deleteFromDocument", 0, delete_from_document);
}
