//! CSSOM View & Range/Selection geometry bindings:
//! - `Document`/`ShadowRoot` `elementFromPoint` and `elementsFromPoint`
//! - `Document.prototype.scrollingElement`
//! - `Element.prototype.scroll` / `scrollTo` / `scrollBy` and `checkVisibility`
//! - `CSSRule` constants & `window.visualViewport`
//! - `Range.prototype.getBoundingClientRect` / `getClientRects`
//! - `Selection.prototype` (`setBaseAndExtent`, `selectAllChildren`, `collapse*`, accessors, `toString`)
use crate::js_host::{accessor, arg, field, method, prop, with_host, HostClass, WebHost};
use crate::observers_js::{mapped_rect, rect_object};
use crate::ranges::{common, compare, length, same_tree, validate, LiveRange, Point as RangePoint};
use crate::tree_build::{dom_node, layout_id};
use crate::web_apis::smooth_scroll_requested;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, PropFlags};
use makepad_web_css::{Display, PointerEvents, Visibility};
use makepad_web_dom::{Dom, Namespace, NodeId, QuirksMode};
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::cmp::Ordering;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let doc = h.protos["Document"];
    let sr = h.protos["ShadowRoot"];
    for proto in [doc, sr] {
        method(vm, proto, "elementFromPoint", 2, element_from_point);
        method(vm, proto, "elementsFromPoint", 2, elements_from_point);
    }
    accessor(vm, doc, "scrollingElement", Some(|cx, t, _| with_host(cx, |vm, h| {
        let d = h.document_receiver(vm, t)?;
        Ok(scrolling_element_for(h, d).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })), None);

    let el = h.protos["Element"];
    method(vm, el, "scrollTo", 0, |cx, t, a| element_scroll(cx, t, a, false));
    method(vm, el, "scroll", 0, |cx, t, a| element_scroll(cx, t, a, false));
    method(vm, el, "scrollBy", 0, |cx, t, a| element_scroll(cx, t, a, true));
    method(vm, el, "checkVisibility", 0, check_visibility);

    install_css_rule(vm, h);
    install_visual_viewport(vm, h);
    install_range_geometry(vm, h);
    install_selection_extras(vm, h);
}

fn install_css_rule(vm: &mut Vm, h: &mut WebHost) {
    let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
    let tag = vm.new_string("CSSRule");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let ctor = vm.new_native_fn("CSSRule", 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    for (name, val) in [
        ("STYLE_RULE", 1.0), ("CHARSET_RULE", 2.0), ("IMPORT_RULE", 3.0), ("MEDIA_RULE", 4.0),
        ("FONT_FACE_RULE", 5.0), ("PAGE_RULE", 6.0), ("KEYFRAMES_RULE", 7.0), ("KEYFRAME_RULE", 8.0),
        ("NAMESPACE_RULE", 10.0), ("SUPPORTS_RULE", 12.0),
    ] {
        let key = vm.atoms.intern(name);
        vm.define_value(ctor, key, JsValue::number(val), PropFlags(PropFlags::ENUMERABLE));
        vm.define_value(proto, key, JsValue::number(val), PropFlags(PropFlags::ENUMERABLE));
    }
    if let Some(&rule_proto) = h.protos.get("CSSStyleRule") {
        vm.set_object_proto(rule_proto, Some(proto));
    }
    h.protos.insert("CSSRule", proto);
    field(vm, vm.global, "CSSRule", JsValue::from_obj(ctor));
}

fn install_visual_viewport(vm: &mut Vm, h: &mut WebHost) {
    let proto = vm.alloc_ordinary(Some(h.protos["EventTarget"]));
    let tag = vm.new_string("VisualViewport");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    for key in ["width", "height", "offsetLeft", "offsetTop", "pageLeft", "pageTop", "scale"] {
        let cb: makepad_js::NativeCallback = match key {
            "width" => |cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.viewport.width)))),
            "height" => |cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.viewport.height)))),
            "pageLeft" => |cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.paint_tree.viewport_scroll.x)))),
            "pageTop" => |cx, _, _| with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.paint_tree.viewport_scroll.y)))),
            "scale" => |_, _, _| Ok(JsValue::number(1.0)),
            _ => |_, _, _| Ok(JsValue::number(0.0)),
        };
        accessor(vm, proto, key, Some(cb), None);
    }
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let vv = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, Vec::new());
    h.protos.insert("VisualViewport", proto);
    field(vm, vm.global, "visualViewport", vv);
}

/// CSSOM View §5 `document.scrollingElement`.
pub(crate) fn scrolling_element_for(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let html = dom.children(doc).find(|&n| dom.element_data(n).is_some())?;
    if dom.quirks_mode(doc) == QuirksMode::Quirks {
        let body = dom.children(html).find(|&n| dom.is_element(n, Namespace::Html, "body"))?;
        let scrollable = h.styles.elements.get(&body).is_some_and(|s| s.box_style.is_scroll_container());
        return (!scrollable).then_some(body);
    }
    Some(html)
}

pub(crate) fn is_viewport_scroller(h: &WebHost, n: NodeId) -> bool {
    if scrolling_element_for(h, h.page.doc) != Some(n) {
        return false;
    }
    // If the scrolling element itself was styled as an independent scroll box (rare), let viewport still win.
    true
}

/// Whether `n` scrolls its own document's viewport (the page's, or a frame's).
pub(crate) fn is_document_scroller(h: &WebHost, n: NodeId) -> bool {
    scrolling_element_for(h, h.owner_document(n)) == Some(n)
}

fn scroll_coord(cx: &mut JsContext, value: JsValue) -> JsResult<f32> {
    let n = cx.to_number(value)?;
    Ok(if n.is_finite() { n.clamp(f32::MIN.into(), f32::MAX.into()) as f32 } else { 0.0 })
}

fn parse_scroll_args(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(Option<f32>, Option<f32>, bool)> {
    if a.len() >= 2 {
        Ok((Some(scroll_coord(cx, a[0])?), Some(scroll_coord(cx, a[1])?), false))
    } else if arg(a, 0).is_nullish() {
        Ok((None, None, false))
    } else {
        let options = arg(a, 0);
        if !options.is_object() {
            return Err(cx.vm.type_error("Expected ScrollToOptions or two coordinates"));
        }
        let smooth = smooth_scroll_requested(cx, options)?;
        let mut coord = |key| -> JsResult<Option<f32>> {
            let v = prop(cx, options, key)?;
            if v.is_undefined() { Ok(None) } else { scroll_coord(cx, v).map(Some) }
        };
        Ok((coord("left")?, coord("top")?, smooth))
    }
}

fn element_scroll(cx: &mut JsContext, t: JsValue, a: &[JsValue], relative: bool) -> JsResult<JsValue> {
    let (x, y, smooth) = parse_scroll_args(cx, a)?;
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        h.ensure_layout_for_js();
        let axis = |p: f32, v: Option<f32>| if relative { p + v.unwrap_or(0.0) } else { v.unwrap_or(p) };
        if is_viewport_scroller(h, n) {
            let old = h.paint_tree.viewport_scroll;
            let next = Point::new(axis(old.x, x), axis(old.y, y));
            h.scroll_to(None, next, smooth);
        } else {
            let id = layout_id(n);
            if let Some(i) = h.paint_tree.index_of(id) {
                let old = h.paint_tree.nodes[i].scroll_offset;
                let next = Point::new(axis(old.x, x), axis(old.y, y));
                h.scroll_to(Some(id), next, smooth);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn check_visibility(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opts = arg(a, 0);
    let (check_opacity, check_vis) = if opts.is_object() {
        let op1 = prop(cx, opts, "checkOpacity")?;
        let op2 = prop(cx, opts, "opacityProperty")?;
        let v1 = prop(cx, opts, "checkVisibilityCSS")?;
        let v2 = prop(cx, opts, "visibilityProperty")?;
        (
            cx.vm.truthy(op1) || cx.vm.truthy(op2),
            cx.vm.truthy(v1) || cx.vm.truthy(v2),
        )
    } else {
        (false, false)
    };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        h.ensure_layout_for_js();
        if !h.page.dom.is_connected(h.page.doc, n) {
            return Ok(JsValue::FALSE);
        }
        let Some(style) = h.styles.elements.get(&n) else {
            return Ok(JsValue::FALSE);
        };
        if style.box_style.display == Display::None {
            return Ok(JsValue::FALSE);
        }
        if style.box_style.display != Display::Contents && h.paint_tree.find(layout_id(n)).is_none() {
            return Ok(JsValue::FALSE);
        }
        if check_vis && style.inherited.visibility != Visibility::Visible {
            return Ok(JsValue::FALSE);
        }
        if check_opacity {
            for anc in std::iter::once(n).chain(h.page.dom.ancestors(n)) {
                if h.styles.elements.get(&anc).is_some_and(|s| s.box_style.opacity == 0.0) {
                    return Ok(JsValue::FALSE);
                }
            }
        }
        Ok(JsValue::TRUE)
    })
}

fn layout_to_dom(h: &WebHost, id: LayoutNodeId) -> Option<NodeId> {
    dom_node(id, &h.owners)
}

fn retarget_for_scope(dom: &Dom, node: NodeId, scope: NodeId) -> Option<NodeId> {
    if dom.node(scope).is_some_and(|n| n.is_document()) {
        let target = dom.retarget(node, scope);
        return dom.element_data(target).map(|_| target);
    }
    // ShadowRoot scope: climb out of nested shadows until inside `scope`.
    let mut cur = node;
    for _ in 0..makepad_web_dom::MAX_TREE_DEPTH {
        let root = dom.subtree_root(cur);
        if root == scope {
            return dom.element_data(cur).map(|_| cur);
        }
        let Some(host) = dom.shadow_host(root) else {
            return None;
        };
        cur = host;
    }
    None
}

fn doc_element_fallback(h: &WebHost, scope: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    if !dom.node(scope).is_some_and(|n| n.is_document()) {
        return None;
    }
    let root = dom.children(scope).find(|&n| dom.element_data(n).is_some())?;
    let style = h.styles.elements.get(&root)?;
    if style.box_style.display == Display::None || style.inherited.pointer_events == PointerEvents::None {
        return None;
    }
    Some(root)
}

fn parse_point_args(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(f64, f64)> {
    let x = cx.to_number(arg(a, 0))?;
    let y = cx.to_number(arg(a, 1))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(cx.vm.type_error("Non-finite coordinate"));
    }
    Ok((x, y))
}

fn element_from_point(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (x, y) = parse_point_args(cx, a)?;
    with_host(cx, |vm, h| {
        let scope = h.node(vm, t, HostClass::Node)?;
        h.ensure_layout_for_js();
        let vp = h.paint_tree.viewport;
        if x < 0.0 || y < 0.0 || x >= f64::from(vp.width) || y >= f64::from(vp.height) {
            return Ok(JsValue::NULL);
        }
        let hit = crate::hit_test_extra::hit_test_dom(h, Point::new(x as f32, y as f32))
            .and_then(|n| retarget_for_scope(&h.page.dom, n, scope))
            .or_else(|| doc_element_fallback(h, scope));
        Ok(hit.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })
}

fn elements_from_point(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (x, y) = parse_point_args(cx, a)?;
    with_host(cx, |vm, h| {
        let scope = h.node(vm, t, HostClass::Node)?;
        h.ensure_layout_for_js();
        let vp = h.paint_tree.viewport;
        if x < 0.0 || y < 0.0 || x >= f64::from(vp.width) || y >= f64::from(vp.height) {
            return Ok(JsValue::from_obj(vm.new_array(Vec::new())));
        }
        let pt = Point::new(x as f32, y as f32);
        let mut nodes: Vec<NodeId> = Vec::new();
        let mut push_unique = |n: NodeId| {
            if let Some(target) = retarget_for_scope(&h.page.dom, n, scope) {
                if !nodes.contains(&target) {
                    nodes.push(target);
                }
            }
        };
        if let Some(n) = crate::hit_test_extra::hit_test_dom(h, pt) {
            push_unique(n);
        }
        // Walk remaining paint boxes in reverse order (topmost painted first).
        for i in (0..h.paint_tree.nodes.len()).rev() {
            let box_node = &h.paint_tree.nodes[i];
            if box_node.style.inherited.pointer_events == PointerEvents::None
                || box_node.style.inherited.visibility != Visibility::Visible
            {
                continue;
            }
            let Some(lid) = box_node.id else { continue };
            let Some(dom_n) = layout_to_dom(h, lid) else { continue };
            let mut hits = false;
            crate::elem_bindings::each_client_rect(&h.paint_tree, &h.page.dom, dom_n, |r| {
                if r.contains(pt) {
                    hits = true;
                }
            });
            if hits {
                push_unique(dom_n);
            }
        }
        crate::hit_test_extra::insert_block_in_inline_ancestors(h, &mut nodes);
        if let Some(root) = doc_element_fallback(h, scope) {
            if !nodes.contains(&root) {
                nodes.push(root);
            }
        }
        let mark = vm.temp_roots.len();
        let mut items = Vec::with_capacity(nodes.len());
        for n in nodes {
            let w = h.wrap_node(vm, n);
            vm.temp_roots.push(w);
            items.push(w);
        }
        let arr = JsValue::from_obj(vm.new_array(items));
        vm.temp_roots.truncate(mark);
        Ok(arr)
    })
}

// ----- Range.getClientRects / getBoundingClientRect -----

fn install_range_geometry(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["Range"];
    method(vm, proto, "getClientRects", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Range)?;
            h.ensure_layout_for_js();
            let rects = range_client_rects(&h.page.dom, &h.paint_tree, h.ranges[&id]);
            let list = h.alloc(vm, HostClass::DomRectList, rects.len() as u64, Vec::new());
            let mark = vm.temp_roots.len();
            vm.temp_roots.push(list);
            for (i, r) in rects.into_iter().enumerate() {
                vm.tick()?;
                let key = vm.atoms.intern(&i.to_string());
                let rect = rect_object(vm, r);
                vm.temp_roots.push(rect);
                vm.define_value(list.as_obj().unwrap(), key, rect, PropFlags(PropFlags::ENUMERABLE));
            }
            vm.temp_roots.truncate(mark);
            Ok(list)
        })
    });
    method(vm, proto, "getBoundingClientRect", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Range)?;
            h.ensure_layout_for_js();
            let rects = range_client_rects(&h.page.dom, &h.paint_tree, h.ranges[&id]);
            let mut bounds: Option<Rect> = None;
            for r in &rects {
                if r.width == 0.0 && r.height == 0.0 { continue; }
                bounds = Some(match bounds {
                    Some(prev) => {
                        let (x, y) = (prev.x.min(r.x), prev.y.min(r.y));
                        Rect::new(x, y, prev.right().max(r.right()) - x, prev.bottom().max(r.bottom()) - y)
                    }
                    None => *r,
                });
            }
            let rect = bounds.or_else(|| rects.first().copied()).unwrap_or_default();
            Ok(rect_object(vm, rect))
        })
    });
}

fn text_node_rects(tree: &PaintableTree, node: NodeId, sel_start: usize, sel_end: usize, total_utf16: usize, out: &mut Vec<Rect>) {
    let lid = layout_id(node);
    let mut seen_utf16 = 0usize;
    let mut matching: Vec<(usize, Rect, usize)> = Vec::new();
    for (bi, b) in tree.nodes.iter().enumerate() {
        for line in &b.lines {
            for item in &line.items {
                if let LineItem::Text(tf) = item {
                    if tf.node == Some(lid) {
                        let len = tf.text.encode_utf16().count();
                        matching.push((bi, tf.rect, len));
                    }
                }
            }
        }
    }
    if matching.is_empty() {
        return;
    }
    let full_selection = sel_start == 0 && sel_end >= total_utf16;
    if full_selection {
        for (bi, r, _) in matching {
            out.push(mapped_rect(tree, bi, r, None));
        }
        return;
    }
    let sum_frag_utf16: usize = matching.iter().map(|(_, _, l)| *l).sum();
    let scale = if sum_frag_utf16 > 0 && total_utf16 > 0 {
        sum_frag_utf16 as f32 / total_utf16 as f32
    } else {
        1.0
    };
    let s_scaled = (sel_start as f32 * scale).clamp(0.0, sum_frag_utf16 as f32);
    let e_scaled = (sel_end as f32 * scale).clamp(s_scaled, sum_frag_utf16 as f32);
    for (bi, r, frag_len) in matching {
        let f_start = seen_utf16 as f32;
        let f_end = (seen_utf16 + frag_len) as f32;
        seen_utf16 += frag_len;
        if e_scaled <= f_start || s_scaled >= f_end || frag_len == 0 {
            continue;
        }
        let lo = (s_scaled - f_start).clamp(0.0, frag_len as f32) / frag_len as f32;
        let hi = (e_scaled - f_start).clamp(0.0, frag_len as f32) / frag_len as f32;
        let sub = Rect::new(r.x + r.width * lo, r.y, r.width * (hi - lo), r.height);
        out.push(mapped_rect(tree, bi, sub, None));
    }
}

fn range_client_rects(dom: &Dom, tree: &PaintableTree, r: LiveRange) -> Vec<Rect> {
    let mut rects = Vec::new();
    if r.start == r.end {
        if let Some(text) = dom.character_data(r.start.node) {
            if dom.node(r.start.node).is_some_and(|n| n.is_text()) {
                let total = text.encode_utf16().count();
                text_node_rects(tree, r.start.node, r.start.offset, r.start.offset, total, &mut rects);
            }
        }
        return rects;
    }
    if r.start.node == r.end.node && dom.node(r.start.node).is_some_and(|n| n.is_text()) {
        let total = dom.character_data(r.start.node).map_or(0, |s| s.encode_utf16().count());
        text_node_rects(tree, r.start.node, r.start.offset, r.end.offset, total, &mut rects);
        return rects;
    }
    let root = common(dom, r.start.node, r.end.node);
    for n in std::iter::once(root).chain(dom.descendants(root)) {
        if n == root && !dom.node(n).is_some_and(|v| v.is_text()) {
            continue;
        }
        let Some(node_data) = dom.node(n) else { continue };
        let Some(parent) = dom.parent(n) else { continue };
        let idx = std::iter::successors(dom.prev_sibling(n), |&s| dom.prev_sibling(s)).count();
        let before_n = RangePoint::new(parent, idx);
        let after_n = RangePoint::new(parent, idx + 1);
        let fully_in = compare(dom, r.start, before_n) != Ordering::Greater
            && compare(dom, after_n, r.end) != Ordering::Greater;
        if node_data.is_text() {
            let total = dom.character_data(n).map_or(0, |s| s.encode_utf16().count());
            if fully_in {
                text_node_rects(tree, n, 0, total, total, &mut rects);
            } else if n == r.start.node {
                text_node_rects(tree, n, r.start.offset, total, total, &mut rects);
            } else if n == r.end.node {
                text_node_rects(tree, n, 0, r.end.offset, total, &mut rects);
            }
        } else if fully_in && dom.element_data(n).is_some() && dom.first_child(n).is_none() {
            crate::elem_bindings::each_client_rect(tree, dom, n, |rect| rects.push(rect));
        }
    }
    rects
}

// ----- Selection extras -----

fn set_selection_range(vm: &mut Vm, h: &mut WebHost, range: LiveRange) {
    let id = h.fresh_id();
    h.ranges.insert(id, range);
    let obj = h.alloc(vm, HostClass::Range, id, Vec::new()).as_obj().unwrap();
    h.selected_range = Some((id, obj));
}

fn install_selection_extras(vm: &mut Vm, h: &WebHost) {
    let select = h.protos["Selection"];
    accessor(vm, select, "anchorNode", Some(|cx, _, _| with_host(cx, |vm, h| {
        let node = h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).map(|r| r.start.node);
        Ok(node.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })), None);
    accessor(vm, select, "anchorOffset", Some(|cx, _, _| with_host(cx, |_, h| {
        Ok(JsValue::number(h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).map_or(0.0, |r| r.start.offset as f64)))
    })), None);
    accessor(vm, select, "focusNode", Some(|cx, _, _| with_host(cx, |vm, h| {
        let node = h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).map(|r| r.end.node);
        Ok(node.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })), None);
    accessor(vm, select, "focusOffset", Some(|cx, _, _| with_host(cx, |_, h| {
        Ok(JsValue::number(h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).map_or(0.0, |r| r.end.offset as f64)))
    })), None);
    accessor(vm, select, "isCollapsed", Some(|cx, _, _| with_host(cx, |_, h| {
        Ok(JsValue::from_bool(h.selected_range.and_then(|(id, _)| h.ranges.get(&id)).is_none_or(|r| r.start == r.end)))
    })), None);
    accessor(vm, select, "type", Some(|cx, _, _| with_host(cx, |vm, h| {
        let s = match h.selected_range.and_then(|(id, _)| h.ranges.get(&id)) {
            None => "None",
            Some(r) if r.start == r.end => "Caret",
            Some(_) => "Range",
        };
        Ok(vm.new_string(s))
    })), None);
    method(vm, select, "setBaseAndExtent", 4, |cx, _, a| {
        if a.len() < 4 { return Err(cx.vm.type_error("setBaseAndExtent requires 4 arguments")); }
        let ao = cx.to_uint32(a[1])? as usize;
        let fo = cx.to_uint32(a[3])? as usize;
        with_host(cx, |vm, h| {
            let anchor = h.node(vm, a[0], HostClass::Node)?;
            let focus = h.node(vm, a[2], HostClass::Node)?;
            let p1 = RangePoint::new(anchor, ao);
            let p2 = RangePoint::new(focus, fo);
            validate(vm, h, p1)?;
            validate(vm, h, p2)?;
            if !same_tree(&h.page.dom, anchor, focus) {
                if h.page.dom.composed_root(anchor) == h.page.dom.composed_root(focus) {
                    set_selection_range(vm, h, LiveRange { start: p1, end: p1 });
                }
                return Ok(JsValue::UNDEFINED);
            }
            let (start, end) = if compare(&h.page.dom, p1, p2) == Ordering::Greater { (p2, p1) } else { (p1, p2) };
            set_selection_range(vm, h, LiveRange { start, end });
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, select, "selectAllChildren", 1, |cx, _, a| {
        with_host(cx, |vm, h| {
            let n = h.node(vm, arg(a, 0), HostClass::Node)?;
            let end = length(&h.page.dom, n);
            let p1 = RangePoint::new(n, 0);
            let p2 = RangePoint::new(n, end);
            validate(vm, h, p1)?;
            set_selection_range(vm, h, LiveRange { start: p1, end: p2 });
            Ok(JsValue::UNDEFINED)
        })
    });
    for name in ["collapse", "setPosition"] {
        method(vm, select, name, 1, |cx, _, a| {
            let offset = if a.len() > 1 { cx.to_uint32(a[1])? as usize } else { 0 };
            with_host(cx, |vm, h| {
                if arg(a, 0).is_null() {
                    h.selected_range = None;
                    return Ok(JsValue::UNDEFINED);
                }
                let n = h.node(vm, arg(a, 0), HostClass::Node)?;
                let p = RangePoint::new(n, offset);
                validate(vm, h, p)?;
                set_selection_range(vm, h, LiveRange { start: p, end: p });
                Ok(JsValue::UNDEFINED)
            })
        });
    }
    method(vm, select, "collapseToStart", 0, |cx, _, _| with_host(cx, |vm, h| {
        let Some((id, _)) = h.selected_range else {
            return Err(h.dom_exception(vm, "InvalidStateError", "There is no selection to collapse"));
        };
        let p = h.ranges[&id].start;
        set_selection_range(vm, h, LiveRange { start: p, end: p });
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, select, "collapseToEnd", 0, |cx, _, _| with_host(cx, |vm, h| {
        let Some((id, _)) = h.selected_range else {
            return Err(h.dom_exception(vm, "InvalidStateError", "There is no selection to collapse"));
        };
        let p = h.ranges[&id].end;
        set_selection_range(vm, h, LiveRange { start: p, end: p });
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, select, "removeRange", 1, |cx, _, a| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, arg(a, 0), HostClass::Range)?;
        if h.selected_range.is_some_and(|(cur, _)| cur == id) {
            h.selected_range = None;
            Ok(JsValue::UNDEFINED)
        } else {
            Err(h.dom_exception(vm, "NotFoundError", "Range is not in selection"))
        }
    }));
    method(vm, select, "containsNode", 1, |cx, _, a| {
        let partial = cx.vm.truthy(arg(a, 1));
        with_host(cx, |vm, h| {
            let n = h.node(vm, arg(a, 0), HostClass::Node)?;
            let Some((id, _)) = h.selected_range else { return Ok(JsValue::FALSE); };
            let r = h.ranges[&id];
            let dom = &h.page.dom;
            if !same_tree(dom, n, r.start.node) { return Ok(JsValue::FALSE); }
            let Some(parent) = dom.parent(n) else { return Ok(JsValue::FALSE); };
            let idx = std::iter::successors(dom.prev_sibling(n), |&s| dom.prev_sibling(s)).count();
            let before_n = RangePoint::new(parent, idx);
            let after_n = RangePoint::new(parent, idx + 1);
            let start_ok = compare(dom, r.start, before_n) != Ordering::Greater;
            let end_ok = compare(dom, after_n, r.end) != Ordering::Greater;
            let hit = if partial {
                compare(dom, r.start, after_n) == Ordering::Less && compare(dom, before_n, r.end) == Ordering::Less
            } else {
                start_ok && end_ok
            };
            Ok(JsValue::from_bool(hit))
        })
    });
    method(vm, select, "toString", 0, |cx, _, _| {
        with_host(cx, |vm, h| {
            let Some((id, _)) = h.selected_range else {
                return Ok(vm.new_string(""));
            };
            let Some(&range) = h.ranges.get(&id) else {
                return Ok(vm.new_string(""));
            };
            h.ensure_layout_for_js();
            Ok(vm.new_string(&crate::cssom_extra::selection_to_string_transformed(h, range)))
        })
    });
}

pub(crate) fn inner_text(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !h.page.dom.is_connected(h.page.doc, n) {
            return Ok(vm.new_string(&h.page.dom.text_content(n)));
        }
        h.ensure_layout_for_js();
        if h.styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::None) {
            return Ok(vm.new_string(&h.page.dom.text_content(n)));
        }
        Ok(vm.new_string(&crate::cssom_extra::inner_text_transformed(h, n)))
    })
}
