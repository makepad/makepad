//! CSSOM View & Range/Selection geometry bindings:
//! - `Document`/`ShadowRoot` `elementFromPoint` and `elementsFromPoint`
//! - `Document.prototype.scrollingElement`
//! - `Element.prototype.scroll` / `scrollTo` / `scrollBy` and `checkVisibility`, `HTMLElement.prototype.scrollParent`
//! - `CSSRule` constants & `window.visualViewport`
//! - `Range.prototype.getBoundingClientRect` / `getClientRects`
//! - `Selection.prototype` (`setBaseAndExtent`, `selectAllChildren`, `collapse*`, accessors, `toString`)
use crate::cssom_runtime::ScrollAlign;
use crate::js_host::{accessor, arg, field, method, prop, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::observers_js::mapped_rect;
use crate::ranges::{common, LiveRange, Point as RangePoint};
use crate::tree_build::layout_id;
use crate::web_apis::smooth_scroll_requested;
use crate::fetch_js::Capability;
use makepad_js::error::{JsException, JsResult};
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, PropFlags};
use makepad_web_css::{Display, Overflow, Position, Visibility};
use makepad_web_dom::{Dom, Namespace, NodeId, QuirksMode};
use makepad_web_layout::{LineItem, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::collections::HashSet;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let doc = h.bootstrap_root_proto("Document");
    let sr = h.bootstrap_root_proto("ShadowRoot");
    for proto in [doc, sr] {
        method(vm, proto, "elementFromPoint", 2, element_from_point);
        method(vm, proto, "elementsFromPoint", 2, elements_from_point);
    }
    accessor(vm, doc, "scrollingElement", Some(|cx, t, _| with_host(cx, |vm, h| {
        let d = h.document_receiver(vm, t)?;
        h.ensure_layout_for_js();
        Ok(scrolling_element_for(h, d).map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })), None);

    let el = h.bootstrap_root_proto("Element");
    method(vm, el, "scrollTo", 0, |cx, t, a| ScrollReceiver::Element(t).scroll(cx, a, false));
    method(vm, el, "scroll", 0, |cx, t, a| ScrollReceiver::Element(t).scroll(cx, a, false));
    method(vm, el, "scrollBy", 0, |cx, t, a| ScrollReceiver::Element(t).scroll(cx, a, true));
    method(vm, el, "checkVisibility", 0, check_visibility);
    method(vm, el, "scrollIntoViewIfNeeded", 0, |cx, t, a| {
        let center = a.first().is_none_or(|v| v.is_undefined() || cx.vm.truthy(*v));
        let (_, h, n) = node_parts(cx, t)?;
        crate::cssom_runtime::scroll_node_into_view(h, n, ScrollAlign::Nearest, ScrollAlign::Nearest, false, Some(false), center);
        Ok(JsValue::UNDEFINED)
    });
    method(vm, h.bootstrap_root_proto("HTMLElement"), "scrollParent", 0, |cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        h.ensure_layout_for_js();
        Ok(scroll_parent(h, n).map_or(JsValue::NULL, |p| h.wrap_node(vm, p)))
    }));

    method(vm, doc, "caretPositionFromPoint", 2, |cx, t, a| {
        if a.len() < 2 { return Err(cx.vm.type_error("caretPositionFromPoint requires 2 arguments")); }
        let (x, y) = parse_point_args(cx, a)?;
        let roots = shadow_roots_option(cx, arg(a, 2))?;
        let (vm, h, scope) = node_parts(cx, t)?;
        let Some((node, offset)) = caret_from_point(h, scope, x, y, &roots) else { return Ok(JsValue::NULL) };
        Ok(caret_position(vm, h, node, offset))
    });
    method(vm, doc, "caretRangeFromPoint", 0, |cx, t, a| {
        let x = if a.is_empty() { 0.0 } else { cx.to_number(a[0])? };
        let y = if a.len() < 2 { 0.0 } else { cx.to_number(a[1])? };
        let (vm, h, scope) = node_parts(cx, t)?;
        let Some((node, offset)) = caret_from_point(h, scope, x, y, &[]) else { return Ok(JsValue::NULL) };
        let id = h.fresh_id();
        let p = RangePoint::new(node, offset);
        h.ranges.insert(id, LiveRange { start: p, end: p });
        Ok(h.alloc(vm, HostClass::Range, id, Vec::new()))
    });
    install_caret_position(vm, h);
    install_visual_viewport(vm, h);
    install_range_geometry(vm, h);
}

fn install_visual_viewport(vm: &mut Vm, h: &mut WebHost) {
    let proto = crate::js_host::nonconstructible(vm, h, "VisualViewport", "EventTarget");
    for key in ["offsetLeft", "offsetTop", "pageLeft", "pageTop", "width", "height", "scale"] {
        let cb: makepad_js::NativeCallback = match key {
            "width" => |cx, t, _| viewport_metric(cx, t, |h| h.viewport.width),
            "height" => |cx, t, _| viewport_metric(cx, t, |h| h.viewport.height),
            "pageLeft" => |cx, t, _| viewport_metric(cx, t, |h| h.paint_tree.viewport_scroll.x),
            "pageTop" => |cx, t, _| viewport_metric(cx, t, |h| h.paint_tree.viewport_scroll.y),
            "scale" => |cx, t, _| viewport_metric(cx, t, |_| 1.0),
            _ => |cx, t, _| viewport_metric(cx, t, |_| 0.0),
        };
        accessor(vm, proto, key, Some(cb), None);
    }
    crate::events_js::event_handlers!(vm, proto, viewport_handler; "resize", "scroll", "scrollend");
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    let vv = h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, Vec::new());
    field(vm, vm.global, "visualViewport", vv);
}

/// A `VisualViewport` attribute, read from the host for a visual viewport `this`.
fn viewport_metric(cx: &mut JsContext, t: JsValue, metric: fn(&WebHost) -> f32) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    Ok(JsValue::number(f64::from(metric(h))))
}

/// A `VisualViewport` event handler attribute.
fn viewport_handler(cx: &mut JsContext, t: JsValue, kind: &str, set: Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::EventTargetObj))?;
    crate::events_js::idl(cx, t, kind, set)
}

/// CSSOM View §5 `document.scrollingElement`.
pub(crate) fn scrolling_element_for(h: &WebHost, doc: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let html = dom.children(doc).find(|&n| dom.element_data(n).is_some())?;
    if dom.quirks_mode(doc) == QuirksMode::Quirks {
        if !dom.is_element(html, Namespace::Html, "html") { return None; }
        let body = dom.children(html).find(|&n| {
            dom.is_element(n, Namespace::Html, "body") || dom.is_element(n, Namespace::Html, "frameset")
        })?;
        // CSSOM View "potentially scrollable": the body scrolls on its own when neither it
        // nor the root passes its overflow to the viewport.
        let styles = h.holder_styles(body);
        // The root only has to clip its overflow (`clip` included); the body has to scroll it.
        let style = |n| styles.and_then(|s| s.elements.get(&n));
        let root_clips = style(html).is_some_and(|s| s.box_style.overflow_x != Overflow::Visible
            || s.box_style.overflow_y != Overflow::Visible);
        let body_scrolls = style(body).is_some_and(|s| s.box_style.is_scroll_container());
        return (!(root_clips && body_scrolls)).then_some(body);
    }
    Some(html)
}

/// CSSOM View `scrollParent()`: the nearest scroll container on the box's containing block
/// chain (flat tree ancestors that contain it in flow, as positioned, or as fixed), the
/// scrolling element once the chain reaches the root, and `None` for a box fixed to the
/// viewport, the root, the scrolling element, or an element without a box.
fn scroll_parent(h: &WebHost, n: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let root = dom.children(h.page.doc).find(|&c| dom.element_data(c).is_some());
    let scrolling = scrolling_element_for(h, h.page.doc);
    if h.paint_tree.find(layout_id(n)).is_none() || Some(n) == root || Some(n) == scrolling {
        return None;
    }
    let mut position = h.styles.elements.get(&n)?.box_style.position;
    let mut at = n;
    while let Some(a) = crate::shadow_js::flat_tree_parent(dom, &h.shadow, at).filter(|&a| Some(a) != root) {
        at = a;
        let Some(s) = h.styles.elements.get(&a) else { continue };
        let b = &s.box_style;
        let contains = match position {
            Position::Absolute => s.is_positioned() || b.establishes_abs_cb(),
            Position::Fixed => b.establishes_abs_cb(),
            _ => true,
        };
        if b.display == Display::Contents || !contains {
            continue;
        }
        // A scroller inside a shadow tree the element is not in stays hidden from it.
        let root = dom.subtree_root(a);
        let visible = !dom.node(root).is_some_and(|r| r.is_shadow_root()) || dom.is_shadow_including_ancestor(root, n);
        if b.display != Display::Inline && b.is_scroll_container() && visible {
            return Some(a);
        }
        position = b.position;
    }
    if position == Position::Fixed { None } else { scrolling }
}

/// Whether `n` scrolls its own document's viewport (the page's, or a frame's).
pub(crate) fn is_document_scroller(h: &WebHost, n: NodeId) -> bool {
    scrolling_element_for(h, h.owner_document(n)) == Some(n)
}

fn scroll_coord(cx: &mut JsContext, value: JsValue) -> JsResult<f32> {
    let n = cx.to_number(value)?;
    Ok(if n.is_finite() { n.clamp(f32::MIN.into(), f32::MAX.into()) as f32 } else { 0.0 })
}

fn parse_scroll_args(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(Option<f32>, Option<f32>, Option<bool>)> {
    if a.len() >= 2 {
        Ok((Some(scroll_coord(cx, a[0])?), Some(scroll_coord(cx, a[1])?), None))
    } else if arg(a, 0).is_nullish() {
        Ok((None, None, None))
    } else {
        let options = arg(a, 0);
        if !options.is_object() {
            return Err(cx.vm.type_error("Expected ScrollToOptions or two coordinates"));
        }
        let behavior = smooth_scroll_requested(cx, options)?;
        let mut coord = |key| -> JsResult<Option<f32>> {
            let v = prop(cx, options, key)?;
            if v.is_undefined() { Ok(None) } else { scroll_coord(cx, v).map(Some) }
        };
        Ok((coord("left")?, coord("top")?, behavior))
    }
}

pub(crate) enum ScrollReceiver {
    Window(JsValue),
    Element(JsValue),
}

impl ScrollReceiver {
    /// A scrollBy is relative, scrollTo and scroll are absolute. Convert the
    /// options before resolving the receiver, since getters can change layout.
    pub(crate) fn scroll(self, cx: &mut JsContext, a: &[JsValue], relative: bool) -> JsResult<JsValue> {
        let (x, y, behavior) = match parse_scroll_args(cx, a) {
            Ok(args) => args,
            Err(e @ JsException::Thrown(_)) => return Capability::from_result(cx, Err(e)),
            Err(e) => return Err(e),
        };
        let axis = |p: f32, v: Option<f32>| if relative { p + v.unwrap_or(0.0) } else { v.unwrap_or(p) };
        let next = |old: Point| Point::new(axis(old.x, x), axis(old.y, y));
        crate::scroll::scroll_promise(cx, |vm, h| {
            match self {
                Self::Window(t) => {
                    let (frame, _) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
                    h.ensure_layout_for_js();
                    h.scroll_document(frame, None, behavior, relative, next);
                }
                Self::Element(t) => {
                    let n = h.node(vm, t, HostClass::Node)?;
                    h.scroll_box(n, behavior, relative, next);
                }
            }
            Ok(())
        })
    }
}

/// The CSS zoom of `n`'s pixels: script counts its sizes and offsets without it.
pub(crate) fn css_zoom(h: &WebHost, n: NodeId) -> f32 {
    let zoom = h.holder_styles(n).and_then(|s| s.elements.get(&n)).map_or(1., |s| s.inherited.effective_zoom() as f32);
    if zoom > 0. { zoom } else { 1. }
}

fn check_visibility(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let opts = arg(a, 0);
    let skip_auto = if opts.is_object() {
        let v = prop(cx, opts, "contentVisibilityAuto")?;
        cx.vm.truthy(v)
    } else {
        false
    };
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
    let (_, h, n) = node_parts(cx, t)?;
    h.ensure_layout_for_js();
    if !h.is_in_active_doc(n) {
        return Ok(JsValue::FALSE);
    }
    let (Some(styles), Some(tree)) = (h.holder_styles(n), h.holder_tree(n)) else { return Ok(JsValue::FALSE) };
    let option = h.page.dom.element_data(n).is_some_and(|e| e.is_html("option") || e.is_html("optgroup"));
    // The style pass skips the options of a drop-down.
    let Some(style) = (if option { crate::cssom_js::element_style(h, n) } else { styles.elements.get(&n).cloned() }) else {
        return Ok(JsValue::FALSE);
    };
    if style.box_style.display == Display::None || option && h.page.dom.ancestors(n)
        .any(|a| crate::cssom_js::element_style(h, a).is_some_and(|s| s.box_style.display == Display::None)) {
        return Ok(JsValue::FALSE);
    }
    // Options stand or fall with the `<select>`.
    let boxed = std::iter::once(n).chain(h.page.dom.ancestors(n).filter(|_| option))
        .find(|&a| !option || h.page.dom.element_data(a).is_some_and(|e| e.is_html("select")));
    if boxed.is_none_or(|b| tree.find(layout_id(b)).is_none()) {
        return Ok(JsValue::FALSE);
    }
    // The contents of a `content-visibility: hidden` box are skipped, and of an `auto`
    // one while nobody needs them. The root element is never skipped itself.
    let visibility = makepad_web_css::PropId::ContentVisibility;
    let mut at = n;
    while let Some(a) = crate::shadow_js::flat_tree_parent(&h.page.dom, &h.shadow, at) {
        at = a;
        let skipped = match styles.elements.get(&a).and_then(|s| s.box_style.ext.as_ref()?.extra(visibility)) {
            Some("hidden") => true,
            Some("auto") if skip_auto => crate::content_visibility::skips_contents(h, a),
            _ => false,
        };
        if skipped {
            return Ok(JsValue::FALSE);
        }
    }
    if check_vis && style.inherited.visibility != Visibility::Visible {
        return Ok(JsValue::FALSE);
    }
    if check_opacity {
        for anc in std::iter::once(n).chain(h.page.dom.ancestors(n)) {
            if styles.elements.get(&anc).is_some_and(|s| s.box_style.fx.opacity == 0.0) {
                return Ok(JsValue::FALSE);
            }
        }
    }
    Ok(JsValue::TRUE)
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
    let style = h.holder_styles(root)?.elements.get(&root)?;
    if style.box_style.display == Display::None || !crate::hit_test_extra::takes_pointer(style) {
        return None;
    }
    Some(root)
}

/// Whether the tree `scope` is in is rendered: a document made by script has no viewport.
fn has_view(h: &WebHost, scope: NodeId) -> bool {
    let doc = h.page.dom.composed_root(scope);
    doc == h.page.doc || h.frames.by_doc.contains_key(&doc)
}

/// The frame whose document `scope` is in, `None` for the page's own.
fn scope_frame(h: &WebHost, scope: NodeId) -> Option<&crate::frames::FrameState> {
    h.frames.by_iframe.get(&h.frames.frame_of_doc(h.page.dom.composed_root(scope))?)
}

/// Whether the point is in the viewport of the document of `scope`.
fn in_view(h: &WebHost, scope: NodeId, x: f64, y: f64) -> bool {
    let view = scope_frame(h, scope).map_or(h.paint_tree.viewport, |f| f.render.paint_tree.viewport);
    has_view(h, scope) && x >= 0.0 && y >= 0.0 && x < f64::from(view.width) && y < f64::from(view.height)
}

fn parse_point_args(cx: &mut JsContext, a: &[JsValue]) -> JsResult<(f64, f64)> {
    let x = cx.to_number(arg(a, 0))?;
    let y = cx.to_number(arg(a, 1))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(cx.vm.type_error("Non-finite coordinate"));
    }
    Ok((x, y))
}

/// The shadow roots `caretPositionFromPoint` may answer inside.
fn shadow_roots_option(cx: &mut JsContext, options: JsValue) -> JsResult<Vec<NodeId>> {
    if !options.is_object() { return Ok(Vec::new()); }
    let list = prop(cx, options, "shadowRoots")?;
    if list.is_undefined() { return Ok(Vec::new()); }
    let mark = cx.root_mark();
    cx.root(list);
    let mut roots = Vec::new();
    for i in 0..cx.length_of(list)? {
        let item = cx.get_index(list, i as usize)?;
        roots.push(node_receiver(cx, item)?);
    }
    cx.root_reset(mark);
    Ok(roots)
}

/// CSSOM View `caretPositionFromPoint`: the text position nearest the point inside the
/// element hit, the element itself at offset 0 when it has no text there (replaced elements,
/// form controls, SVG shapes). A position inside a shadow tree not named in `roots` is the
/// position before its host.
fn caret_from_point(h: &mut WebHost, scope: NodeId, x: f64, y: f64, roots: &[NodeId]) -> Option<(NodeId, usize)> {
    h.ensure_layout_for_js();
    if !in_view(h, scope, x, y) { return None; }
    let hit = crate::hit_test_extra::hit_test_dom(h, scope, Point::new(x as f32, y as f32))
        .or_else(|| doc_element_fallback(h, scope))?;
    let control = h.page.dom.element_data(hit)
        .is_some_and(|e| e.is_html("input") || e.is_html("textarea") || e.is_html("select") || e.is_html("canvas"));
    let text = (!control).then(|| crate::editable::caret_at(h, hit, x as f32, y as f32)).flatten();
    let (mut node, mut offset) = text.map_or((hit, 0), |p| (p.node, p.offset));
    let dom = &h.page.dom;
    loop {
        let root = dom.subtree_root(node);
        let Some(host) = dom.shadow_host(root) else { break };
        if roots.iter().any(|&r| r == root || dom.is_shadow_including_ancestor(root, r)) { break; }
        offset = std::iter::successors(dom.prev_sibling(host), |&s| dom.prev_sibling(s)).count();
        node = dom.parent(host)?;
    }
    (dom.composed_root(node) == dom.composed_root(scope)).then_some((node, offset))
}

fn install_caret_position(vm: &mut Vm, h: &mut WebHost) {
    let proto = vm.alloc_ordinary(Some(vm.realm.object_proto));
    vm.define_tag(proto, "CaretPosition");
    let ctor = vm.new_native_fn("CaretPosition", 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    accessor(vm, proto, "offsetNode", Some(|cx, t, _| caret_field(cx, t, 0)), None);
    accessor(vm, proto, "offset", Some(|cx, t, _| caret_field(cx, t, 1)), None);
    method(vm, proto, "getClientRect", 0, |cx, t, _| {
        let node = caret_field(cx, t, 0)?;
        let offset = caret_field(cx, t, 1)?;
        let offset = cx.to_uint32(offset)? as usize;
        let rect = with_dom_node(cx, node, |_, h, node| {
            h.ensure_layout_for_js();
            let p = RangePoint::new(node, offset);
            Ok(range_client_rects(h, LiveRange { start: p, end: p }).first().copied())
        })?;
        match rect {
            Some(rect) => crate::cssom_extra::geometry::dom_rect(cx, rect),
            None => Ok(JsValue::NULL),
        }
    });
    field(vm, vm.global, "CaretPosition", JsValue::from_obj(ctor));
    h.install_proto("CaretPosition", proto);
}

fn caret_position(vm: &mut Vm, h: &mut WebHost, node: NodeId, offset: usize) -> JsValue {
    let node = h.wrap_node(vm, node);
    vm.temp_roots.push(node);
    let proto = h.proto(vm, "CaretPosition");
    let position = h.alloc_with_proto(vm, HostClass::CaretPosition, proto, 0,
        vec![node, JsValue::number(offset as f64)]);
    vm.temp_roots.pop();
    position
}

/// The `offsetNode` (0) or `offset` (1) of a `CaretPosition` receiver.
fn caret_field(cx: &mut JsContext, t: JsValue, index: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::CaretPosition)?;
    Ok(crate::js_host::internal(vm, t, index))
}

fn element_from_point(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (x, y) = parse_point_args(cx, a)?;
    let (vm, h, scope) = node_parts(cx, t)?;
    h.ensure_layout_for_js();
    if !in_view(h, scope, x, y) {
        return Ok(JsValue::NULL);
    }
    let hit = crate::hit_test_extra::hit_test_dom(h, scope, Point::new(x as f32, y as f32))
        .and_then(|n| retarget_for_scope(&h.page.dom, n, scope))
        .or_else(|| doc_element_fallback(h, scope));
    Ok(hit.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
}

fn elements_from_point(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (x, y) = parse_point_args(cx, a)?;
    let (vm, h, scope) = node_parts(cx, t)?;
    h.ensure_layout_for_js();
    if !in_view(h, scope, x, y) {
        return Ok(JsValue::from_obj(vm.new_array(Vec::new())));
    }
    let pt = Point::new(x as f32, y as f32);
    let found = crate::hit_test_extra::elements_boxed_at(h, scope, pt, usize::MAX);
    // One entry for neighbours that show the same element, such as a box over its parent
    // that a pseudo-element generates (CSSOM View "elementsFromPoint").
    let mut nodes: Vec<NodeId> = Vec::new();
    for n in found {
        for n in crate::svg_geometry::elements_at(h, n, pt).into_iter().chain([n]) {
            if let Some(target) = retarget_for_scope(&h.page.dom, n, scope).filter(|t| nodes.last() != Some(t)) {
                nodes.push(target);
            }
        }
    }
    crate::hit_test_extra::insert_block_in_inline_ancestors(h, &mut nodes);
    // Table rows and row groups paint backgrounds but are not hit themselves.
    let styles = h.holder_styles(scope).unwrap_or(&h.styles);
    nodes.retain(|n| !styles.elements.get(n).is_some_and(|s| matches!(s.box_style.display,
        Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)));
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
}

// ----- Range.getClientRects / getBoundingClientRect -----

fn install_range_geometry(vm: &mut Vm, h: &WebHost) {
    let proto = h.bootstrap_root_proto("Range");
    method(vm, proto, "getClientRects", 0, |cx, t, _| {
        let rects = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Range)?;
            h.ensure_layout_for_js();
            let range = h.ranges[&id];
            Ok(range_client_rects(h, range))
        })?;
        rect_list(cx, rects)
    });
    method(vm, proto, "getBoundingClientRect", 0, |cx, t, _| {
        let rect = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::Range)?;
            h.ensure_layout_for_js();
            let range = h.ranges[&id];
            Ok(bounding_rect(&range_client_rects(h, range)))
        })?;
        crate::cssom_extra::geometry::dom_rect(cx, rect)
    });
}

/// A `DOMRectList` of `rects`.
pub(crate) fn rect_list(cx: &mut JsContext, rects: Vec<Rect>) -> JsResult<JsValue> {
    let list = with_host(cx, |vm, h| Ok(h.alloc(vm, HostClass::DomRectList, rects.len() as u64, Vec::new())))?;
    cx.vm.temp_roots.push(list);
    for (i, r) in rects.into_iter().enumerate() {
        cx.vm.tick()?;
        let rect = crate::cssom_extra::geometry::dom_rect(cx, r)?;
        let key = cx.vm.atoms.intern(&i.to_string());
        cx.vm.define_value(list.as_obj().unwrap(), key, rect, PropFlags(PropFlags::ENUMERABLE));
    }
    cx.vm.temp_roots.pop();
    Ok(list)
}

/// The union of `rects` but the empty ones, else the first.
pub(crate) fn bounding_rect(rects: &[Rect]) -> Rect {
    let mut bounds: Option<Rect> = None;
    for r in rects {
        if r.width == 0.0 && r.height == 0.0 { continue; }
        bounds = Some(match bounds {
            Some(prev) => {
                let (x, y) = (prev.x.min(r.x), prev.y.min(r.y));
                Rect::new(x, y, prev.right().max(r.right()) - x, prev.bottom().max(r.bottom()) - y)
            }
            None => *r,
        });
    }
    bounds.or_else(|| rects.first().copied()).unwrap_or_default()
}

/// Where a rectangle on a line of the box `index` shows: a box scrolls its own lines too.
pub(crate) fn line_rect(tree: &PaintableTree, index: usize, r: Rect) -> Rect {
    let scroll = if index == 0 { Default::default() } else { tree.nodes[index].scroll_offset };
    mapped_rect(tree, index, Rect::new(r.x - scroll.x, r.y - scroll.y, r.width, r.height))
}

/// The boxes of units `start..end` of a text node, or the caret when they are equal. Text in
/// an `<svg>` has no lines in the tree.
fn text_part_rects(h: &mut WebHost, node: NodeId, start: usize, end: usize) -> Vec<Rect> {
    let total = h.page.dom.character_data(node).map_or(0, |s| s.encode_utf16().count());
    let end = end.min(total);
    let in_svg = crate::svg_geometry::text_rects(h, node, start, end);
    if !in_svg.is_empty() { return in_svg; }
    if start > 0 || end < total {
        if let Some(parts) = h.text_selection(node, start, end) {
            return parts.into_iter().map(|(index, rect)| line_rect(&h.paint_tree, index, rect)).collect();
        }
    }
    let mut rects = Vec::new();
    text_node_rects(&h.paint_tree, node, start, end, total, &mut rects);
    rects
}

/// The boxes of units `sel_start..sel_end` of a text node as a share of the units it shows,
/// which is exact only for the whole node.
pub(crate) fn text_node_rects(tree: &PaintableTree, node: NodeId, sel_start: usize, sel_end: usize, total_utf16: usize, out: &mut Vec<Rect>) {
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
            out.push(line_rect(tree, bi, r));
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
        out.push(line_rect(tree, bi, sub));
    }
}

/// CSSOM View `Range.getClientRects`: in tree order the boxes of the elements `r` selects whole
/// that lie in no box it selects, and the lines of the text it holds.
fn range_client_rects(h: &mut WebHost, r: LiveRange) -> Vec<Rect> {
    let (start, end) = (r.start, r.end);
    let is_text = |dom: &Dom, n: NodeId| dom.node(n).is_some_and(|v| v.is_text());
    if start.node == end.node && is_text(&h.page.dom, start.node) {
        return text_part_rects(h, start.node, start.offset, end.offset);
    }
    let mut rects = Vec::new();
    if start == end { return rects; }
    let dom = &h.page.dom;
    let past = |n| std::iter::successors(Some(n), |&a| dom.parent(a)).find_map(|a| dom.next_sibling(a));
    let at = |p: RangePoint| dom.character_data(p.node).is_none().then(|| dom.children(p.node).nth(p.offset)).flatten();
    let first = at(start).or_else(|| if start.offset == 0 || dom.character_data(start.node).is_some() { Some(start.node) } else { past(start.node) });
    let stop = at(end).or_else(|| past(end.node));
    // The elements an end of the range lies in are not selected.
    let cut: HashSet<NodeId> = [start.node, end.node].into_iter().flat_map(|n| std::iter::once(n).chain(dom.ancestors(n))).collect();
    let nodes: Vec<NodeId> = dom.descendants(common(dom, start.node, end.node))
        .skip_while(|&n| Some(n) != first).take_while(|&n| Some(n) != stop).collect();
    let mut covered = HashSet::new();
    for n in nodes {
        let (dom, tree) = (&h.page.dom, &h.paint_tree);
        let before = rects.len();
        if is_text(dom, n) {
            let from = if n == start.node { start.offset } else { 0 };
            rects.extend(text_part_rects(h, n, from, if n == end.node { end.offset } else { usize::MAX }));
        } else if dom.element_data(n).is_some() && !cut.contains(&n) {
            if dom.parent(n).is_some_and(|p| covered.contains(&p)) { covered.insert(n); continue; }
            crate::elem_bindings::each_client_rect(tree, dom, n, |rect| rects.push(rect));
            if rects.len() == before { rects.extend(crate::svg_geometry::client_rect(h, n)); }
            // An element without a box (`display: contents`) leaves it to those in it.
            if rects.len() > before { covered.insert(n); }
        }
    }
    rects
}

pub(crate) fn has_text_transform_pseudo(style: &makepad_web_css::ComputedStyle) -> bool {
    let b = &style.box_style;
    [b.first_letter.as_deref(), b.ext.as_ref().and_then(|e| e.first_line.as_deref())]
        .into_iter().flatten().any(|p| p.inherited.text_transform != style.inherited.text_transform)
}

pub(crate) fn inner_text(cx: &mut JsContext, n: NodeId) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if !h.is_in_active_doc(n) {
        return Ok(vm.new_string(&h.page.dom.text_content(n)));
    }
    // Container queries, skipped contents and text transforms that depend
    // on the first formatted line need measured boxes in this branch.
    // A frame or slot can take those inputs from outside the DOM branch.
    if h.has_rendered_once && h.page.dom.subtree_root(n) == h.page.doc {
        h.prepare_style_only();
        let dom = &h.page.dom;
        if h.dirty.layout_pending() && std::iter::once(n).chain(dom.ancestors(n)).chain(dom.descendants(n)).any(|a| {
            dom.shadow_root(a).is_some() || h.styles.containers.contains_key(&a)
                || h.styles.elements.get(&a).is_some_and(|s| crate::tree_build::auto_boundary(s)
                    || crate::tree_build::skips_children(s) || has_text_transform_pseudo(s))
        }) {
            h.ensure_layout_for_js();
        }
    } else {
        h.ensure_layout_for_js();
    }
    let dom = &h.page.dom;
    let styles = h.holder_styles(n).unwrap_or(&h.styles);
    for a in std::iter::once(n).chain(crate::shadow_js::flat_ancestors(dom, n)) {
        if styles.elements.get(&a).is_some_and(|s| s.box_style.display == Display::None) {
            return Ok(vm.new_string(&dom.text_content(n)));
        }
        if crate::cssom_extra::skips_text(h, a) { return Ok(vm.new_string("")); }
    }
    // Outside the flat tree and inside a replaced element's fallback
    // content there are no rendered text boxes. Options are an exception.
    if !styles.elements.contains_key(&n) && !dom.element_data(n).is_some_and(|e| e.is_html("option") || e.is_html("optgroup")) {
        return Ok(vm.new_string(&dom.text_content(n)));
    }
    Ok(vm.new_string(&crate::cssom_extra::inner_text_transformed(h, n)))
}
