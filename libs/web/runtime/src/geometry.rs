#![forbid(unsafe_code)]
//! Geometry Interfaces 1: `DOMPointReadOnly` / `DOMPoint`, `DOMRectReadOnly` / `DOMRect`,
//! `DOMQuad` and `DOMMatrixReadOnly` / `DOMMatrix` (with its legacy alias `WebKitCSSMatrix`).
//!
//! The interfaces are WebIDL wrappers written in script ([`PRELUDE`]), as Typed OM's are.
//! Each global name starts as an accessor that runs the prelude once; it redefines them all
//! as plain values. Native code that hands out rectangles (`getBoundingClientRect()`) makes
//! them through [`dom_rect`], which runs the prelude first when a page never touched it.
//! The native pieces are [`parse_transform`], a CSS `<transform-list>` (§6.1 "parse a string
//! into an abstract matrix") through the style engine's own parser, and [`box_fragments`],
//! the laid-out boxes behind CSSOM View's `GeometryUtils` (`getBoxQuads()` and the
//! `convert*FromNode()` methods), which the prelude also defines.

use crate::js_host::{accessor, arg, field, method, own, host_parts, with_host, HostClass, WebHost};
use crate::pseudo_element_js::PseudoName;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_css::{
    parse_inline_style, resolve_transform_matrix, resolve_transform_matrix3d, tokenize, ComputedStyle, LengthOrAuto,
    StyleEngine, Token, TransformOrigin, ViewportCtx,
};
use makepad_web_dom::{Dom, Namespace, NodeData, NodeId};
use makepad_web_layout::transform_3d::{
    context_parent, forces_flat_grouping, from_affine, mul4, node_transform_4x4, perspective_matrix, perspective_origin, Mat4, IDENTITY4,
};
use makepad_web_layout::{PaintContent, PaintableTree};
use makepad_web_types::{Point, Rect};
use crate::dom_adapter::DomElement;

/// Each document's prelude closes over its own constructors and private symbols.
const HOOKS: &str = "GeometryHooks";

/// The global interfaces the prelude defines, each an accessor until then.
macro_rules! lazy_globals {
    ($vm:expr, $obj:expr, $($name:literal),* $(,)?) => {
        $( accessor($vm, $obj, $name, Some(|cx, t, _| lazy_global(cx, t, $name)), None); )*
    };
}

/// The `GeometryUtils` methods (CSSOM View §7) on a prototype: the first call runs the
/// prelude, which replaces them, then calls the replacement.
macro_rules! lazy_methods {
    ($vm:expr, $obj:expr, $($name:literal),* $(,)?) => {
        $( method($vm, $obj, $name, 0, |cx, t, a| {
            hooks(cx)?;
            let replaced = crate::js_host::prop(cx, t, $name)?;
            cx.call(replaced, t, a)
        }); )*
    };
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let global = vm.global;
    lazy_globals!(vm, global, "DOMPointReadOnly", "DOMPoint", "DOMRectReadOnly", "DOMRect", "DOMQuad", "DOMMatrixReadOnly",
        "DOMMatrix");
    crate::dom_extra_js::lazy_interface(vm, "Path2D", |cx, t, _| lazy_global(cx, t, "Path2D"),
        |cx, _, a| crate::dom_extra_js::replace_global(cx, "Path2D", arg(a, 0)));
    if h.config.worker_scope.is_some() {
        // `DOMRectList` and the legacy aliases are Window-only.
        let key = vm.atoms.intern("DOMRectList");
        vm.delete_own(global, key);
    } else {
        lazy_globals!(vm, global, "WebKitCSSMatrix", "SVGPoint", "SVGRect", "SVGMatrix");
    }
    for name in ["Element", "Text", "Document"] { mix_in(vm, h.bootstrap_root_proto(name)); }
}

/// Gives the interface of `proto`, one of [`GEOMETRY_NODES`], the `GeometryUtils` mixin.
pub(crate) fn mix_in(vm: &mut Vm, proto: ObjId) {
    lazy_methods!(vm, proto, "getBoxQuads", "convertQuadFromNode", "convertRectFromNode", "convertPointFromNode");
}

/// The interfaces with the `GeometryUtils` mixin, where a realm has them.
const GEOMETRY_NODES: [&str; 4] = ["Element", "Text", "Document", "CSSPseudoElement"];

/// Runs `f` in the realm of the Window `t`, where the lazy prelude behind its getter belongs. An
/// object that is no window, such as one that inherits from it, reads the getter's own realm.
pub(crate) fn in_window_realm<'c, R>(
    cx: &mut JsContext<'c>, t: JsValue, f: impl FnOnce(&mut JsContext<'c>) -> JsResult<R>,
) -> JsResult<R> {
    let target = with_host(cx, |vm, h| {
        if crate::frame_proxy::resolve_window_ctx(vm, h, t).is_none() { return Ok(None); }
        let (ctx, _) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
        Ok(Some(ctx).filter(|&ctx| crate::frame_proxy::context_realm(h, ctx) != vm.current_realm()))
    })?;
    crate::frames::with_frame(cx, target, f)
}

/// A global interface's getter: runs the prelude, then answers the value it defined.
fn lazy_global(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    in_window_realm(cx, t, |cx| {
        hooks(cx)?;
        let global = cx.vm.global;
        Ok(own(cx.vm, global, name))
    })
}

/// The symbols the prelude keeps an object's values under, one set for all realms: an operation
/// takes a receiver made in another window (Web IDL §3.7.7).
const KEYS: &str = "geometry keys";

/// The prelude's hooks object, running the prelude the first time.
fn hooks(cx: &mut JsContext) -> JsResult<JsValue> {
    let (doc, cached) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, HOOKS)).copied()))
    })?;
    if let Some(h) = cached {
        return Ok(JsValue::from_obj(h));
    }
    let vm = &mut *cx.vm;
    let hooks = vm.alloc_ordinary(None);
    let parse = vm.new_native_fn("parseTransform", 1, parse_transform, false);
    field(vm, hooks, "parseTransform", JsValue::from_obj(parse));
    let boxes = vm.new_native_fn("boxes", 3, box_fragments, false);
    field(vm, hooks, "boxes", JsValue::from_obj(boxes));
    let document_of = vm.new_native_fn("documentOf", 1, geometry_document, false);
    field(vm, hooks, "documentOf", JsValue::from_obj(document_of));
    let (window, keys) = with_host(cx, |vm, h| {
        let keys = *h.frames.frame_protos.entry((h.page.doc, KEYS)).or_insert_with(|| vm.alloc_ordinary(None));
        Ok((h.config.worker_scope.is_none(), keys))
    })?;
    field(cx.vm, hooks, "keys", JsValue::from_obj(keys));
    field(cx.vm, hooks, "window", JsValue::from_bool(window));
    let mixed_in = with_host(cx, |vm, h| {
        let protos = GEOMETRY_NODES.iter().filter_map(|&name| h.try_proto(vm, name)).map(JsValue::from_obj).collect();
        Ok(vm.new_array(protos))
    })?;
    field(cx.vm, hooks, "mixedIn", JsValue::from_obj(mixed_in));
    // Path2D replays through the context's own methods, including offscreen in workers.
    let context = if window { "CanvasRenderingContext2D" } else { "OffscreenCanvasRenderingContext2D" };
    if let Some(context2d) = with_host(cx, |vm, h| Ok(h.try_proto(vm, context)))? {
        field(cx.vm, hooks, "context2d", JsValue::from_obj(context2d));
    }
    with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, HOOKS), hooks); Ok(()) })?;
    let install = crate::cache_js::compile_function(cx, PRELUDE, "geometry")?;
    cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[JsValue::from_obj(hooks)])?;
    let protos = own(cx.vm, hooks, "serializable");
    for (i, key) in SERIALIZABLE.into_iter().enumerate() {
        if let Some(proto) = cx.get_index(protos, i)?.as_obj() {
            with_host(cx, |vm, h| {
                h.frames.frame_protos.insert((doc, key), proto);
                h.frames.obj_realms.insert(proto, (doc, vm.global));
                Ok(())
            })?;
        }
    }
    Ok(JsValue::from_obj(hooks))
}

/// The prototype keys of the prelude's serializable interfaces, by kind.
const SERIALIZABLE: [&str; 7] = ["geometry DOMPointReadOnly", "geometry DOMPoint", "geometry DOMRectReadOnly", "geometry DOMRect",
    "geometry DOMQuad", "geometry DOMMatrixReadOnly", "geometry DOMMatrix"];

/// Geometry Interfaces 1 §7: an object of a serializable interface as its kind and values,
/// `None` for any other object. A page that never touched the interfaces has none of them.
pub(crate) fn serialize(cx: &mut JsContext, obj: ObjId) -> JsResult<Option<(u8, Vec<f64>)>> {
    let Some(proto) = cx.vm.object_proto(obj) else { return Ok(None) };
    let source = with_host(cx, |_, h| {
        let Some(&(doc, _)) = h.frames.obj_realms.get(&proto) else { return Ok(None) };
        let kind = SERIALIZABLE.iter().position(|&k| h.frames.frame_protos.get(&(doc, k)) == Some(&proto));
        Ok(kind.zip(h.frames.frame_protos.get(&(doc, HOOKS)).copied()))
    })?;
    let Some((kind, hooks)) = source else { return Ok(None) };
    let serialize = own(cx.vm, hooks, "serialize");
    let values = cx.call(serialize, JsValue::UNDEFINED, &[JsValue::from_obj(obj)])?;
    if values.is_null() { return Ok(None) }
    let mut out = Vec::new();
    for i in 0..cx.length_of(values)? {
        let v = cx.get_index(values, i)?;
        out.push(cx.to_number(v)?);
    }
    Ok(Some((kind as u8, out)))
}

/// The object [`serialize`] described, made in this realm.
pub(crate) fn deserialize(cx: &mut JsContext, kind: u8, values: &[f64]) -> JsResult<JsValue> {
    let values = cx.vm.new_array(values.iter().map(|v| JsValue::number(*v)).collect());
    call_hook(cx, "deserialize", &[JsValue::number(kind.into()), JsValue::from_obj(values)])
}

/// A `DOMRect` with these coordinates, as `getBoundingClientRect()` answers.
pub(crate) fn dom_rect(cx: &mut JsContext, r: Rect) -> JsResult<JsValue> {
    call_hook(cx, "rect", &[r.x, r.y, r.width, r.height].map(|v| JsValue::number(v.into())))
}

/// Observer records expose immutable snapshots of the measured rectangles.
pub(crate) fn readonly_rect(cx: &mut JsContext, r: Rect) -> JsResult<JsValue> {
    call_hook(cx, "readonlyRect", &[r.x, r.y, r.width, r.height].map(|v| JsValue::number(v.into())))
}

/// Calls the prelude's hook `name` with `args`, running the prelude first when needed.
pub(crate) fn call_hook(cx: &mut JsContext, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let hooks = hooks(cx)?;
    let f = hooks.as_obj().map_or(JsValue::UNDEFINED, |o| own(cx.vm, o, name));
    cx.call(f, JsValue::UNDEFINED, args)
}

/// `(node)`: the document of an element, a text node, a pseudo-element or a document of any realm,
/// else `undefined`.
fn geometry_document(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let Some((n, _)) = geometry_node(vm, h, arg(a, 0)) else { return Ok(JsValue::UNDEFINED) };
    let doc = h.owner_document(n);
    Ok(h.wrap_node(vm, doc))
}

/// The node `v` is, or the element of the pseudo-element it is, with which one.
fn geometry_node(vm: &Vm, h: &WebHost, v: JsValue) -> Option<(NodeId, Option<PseudoName>)> {
    if let Some((element, pseudo)) = crate::pseudo_element_js::pseudo_of(vm, h, v) { return Some((element, Some(pseudo))); }
    let n = h.try_id(vm, v, HostClass::Node).map(crate::shadow_js::node_id)?;
    matches!(h.page.dom.node(n)?.data, NodeData::Element(_) | NodeData::Text(_) | NodeData::Document { .. }).then_some((n, None))
}

/// `(node, box, other)`: the `margin`, `border`, `padding` or `content` boxes of an element, or
/// the layout viewport of a document, each `[x, y, width, height]` in the node's local
/// coordinates (its document's, before transforms), then the nine column-major entries of the
/// projective map from those to the viewport of the innermost document around both nodes.
/// `null` for a node without a box, `false` when a document of another origin is in between.
fn box_fragments(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 1))?.to_string();
    let frags = with_host(cx, |vm, h| {
        let (Some((n, pseudo)), Some((other, _))) = (geometry_node(vm, h, arg(a, 0)), geometry_node(vm, h, arg(a, 2))) else { return Ok(None) };
        h.ensure_layout_for_js();
        let frags = match pseudo {
            Some(pseudo) => pseudo_fragments(h, n, &pseudo, &kind),
            None => fragments(h, n, &kind),
        };
        Ok(frags.map(|frags| Some((frags, out_of_frames(h, n, other)?))))
    })?;
    let Some(frags) = frags else { return Ok(JsValue::NULL) };
    let Some((frags, outward)) = frags else { return Ok(JsValue::FALSE) };
    let items = frags.iter().map(|(r, map)| {
        let map = outward.map_or(*map, |o| mul4(&o, map));
        let rect = [r.x, r.y, r.width, r.height].map(f64::from);
        let nums = rect.into_iter().chain(plane(&map)).map(JsValue::number).collect();
        JsValue::from_obj(cx.vm.new_array(nums))
    }).collect();
    Ok(JsValue::from_obj(cx.vm.new_array(items)))
}

/// The map from the viewport of the document of `n` to that of the innermost document that
/// also holds `other`, perhaps in a frame: `Some(None)` when it is the same one, `None` when a
/// frame of another origin than its parent is on the way.
fn out_of_frames(h: &WebHost, n: NodeId, other: NodeId) -> Option<Option<Mat4>> {
    let frame_of = |n: NodeId| h.frames.frame_of_doc(h.page.dom.composed_root(n));
    let around: Vec<NodeId> = std::iter::successors(frame_of(other), |&f| frame_of(f)).collect();
    let mut map = None;
    for frame in std::iter::successors(frame_of(n), |&f| frame_of(f)).take_while(|f| !around.contains(f)) {
        if h.frames.by_iframe.get(&frame)?.render.paint_tree.cross_origin_to_parent { return None; }
        let place = frame_to_parent(h, frame)?;
        map = Some(map.map_or(place, |inner| mul4(&place, &inner)));
    }
    Some(map)
}

/// The placement of a frame's content viewport in its parent's viewport.
pub(crate) fn frame_to_parent(h: &WebHost, frame: NodeId) -> Option<Mat4> {
    let tree = h.holder_tree(frame)?;
    let index = tree.index_of(crate::tree_build::layout_id(frame))?;
    let content = tree.nodes[index].content_box;
    Some(mul4(&to_viewport(tree, index), &from_affine([1., 0., 0., 1., content.x, content.y])))
}

pub(crate) fn fragments(h: &mut WebHost, n: NodeId, kind: &str) -> Option<Vec<(Rect, Mat4)>> {
    if let Some(svg) = crate::svg_geometry::placed(h, n) {
        let tree = h.holder_tree(n)?;
        return Some(vec![(svg.rect, mul4(&to_viewport(tree, svg.svg), &from_affine(svg.place.to_array())))]);
    }
    let dom = &h.page.dom;
    let tree = h.holder_tree(n).unwrap_or(&h.paint_tree);
    match &dom.node(n)?.data {
        NodeData::Document { .. } => return Some(vec![(Rect::new(0., 0., tree.viewport.width, tree.viewport.height), IDENTITY4)]),
        // A text node's boxes are its line fragments, as `Range.getClientRects()` measures them.
        NodeData::Text(text) => {
            let total = text.encode_utf16().count();
            let mut rects = Vec::new();
            crate::cssom_view_js::text_node_rects(tree, n, 0, total, total, &mut rects);
            return (!rects.is_empty()).then(|| rects.into_iter().map(|r| (r, IDENTITY4)).collect());
        }
        _ if dom.element_data(n).is_none() => return None,
        _ => {}
    }
    let mut boxes = Vec::new();
    crate::elem_bindings::each_box_fragment(tree, dom, n, |i, line| boxes.push((i, line)));
    place_boxes(tree, &boxes, kind)
}

/// The boxes of the `::before` or `::after` of `n`; `None` for any other pseudo-element, and one that
/// is not generated.
fn pseudo_fragments(h: &WebHost, n: NodeId, pseudo: &PseudoName, kind: &str) -> Option<Vec<(Rect, Mat4)>> {
    let id = h.pseudo_box(n, pseudo)?;
    let tree = h.holder_tree(n)?;
    let mut boxes = Vec::new();
    crate::elem_bindings::each_fragment_of(tree, id, |_| false, |i, line| boxes.push((i, line)));
    place_boxes(tree, &boxes, kind)
}

/// Each box of `tree`, or line fragment of one, as [`fragments`] answers it.
fn place_boxes(tree: &PaintableTree, boxes: &[(usize, Option<Rect>)], kind: &str) -> Option<Vec<(Rect, Mat4)>> {
    let last = boxes.len().checked_sub(1)?;
    Some(boxes.iter().enumerate().map(|(k, &(i, line))| {
        let node = &tree.nodes[i];
        let parent = node.parent.map(|p| &tree.nodes[p]);
        let cb_width = parent.map_or(tree.viewport.width, |p| p.content_box.width);
        let r = match (line, kind) {
            (Some(r), _) => fragment_box(&node.style, r, kind, cb_width, (k == 0, k == last)),
            (None, "content") => node.content_box,
            (None, "padding") => node.padding_box,
            (None, "margin") => {
                let margin = |s: usize, key: &str| match node.style.box_style.margin.side(s) {
                    LengthOrAuto::Length(l) => l.resolve(cb_width),
                    _ => crate::cssom_runtime::used_auto_margin(&node.style, node, parent, tree.viewport, key)
                        .and_then(|v| v.strip_suffix("px")?.parse().ok())
                        .unwrap_or(0.0),
                };
                let (t, r, b, l) = (margin(0, "margin-top"), margin(1, "margin-right"), margin(2, "margin-bottom"), margin(3, "margin-left"));
                let bb = node.border_box;
                Rect::new(bb.x - l, bb.y - t, bb.width + l + r, bb.height + t + b)
            }
            (None, _) => node.border_box,
        };
        (r, to_viewport(tree, i))
    }).collect())
}

/// One line fragment of an inline box from its border rect: the inline-start edges belong
/// to the first fragment, the inline-end ones to the last (CSS Fragmentation 3 §5.4).
fn fragment_box(style: &ComputedStyle, border: Rect, kind: &str, cb_width: f32, (first, last): (bool, bool)) -> Rect {
    let b = &style.box_style;
    let edges = |f: &dyn Fn(usize) -> f32| {
        let side = |s: usize, keep: bool| if keep { f(s) } else { 0.0 };
        [f(0), side(1, last), f(2), side(3, first)]
    };
    let w = b.border_width;
    let border_w = edges(&|s| [w.top, w.right, w.bottom, w.left][s]);
    let padding = edges(&|s| b.padding.side(s).resolve(cb_width));
    let margin = edges(&|s| match b.margin.side(s) { LengthOrAuto::Length(l) => l.resolve(cb_width), _ => 0.0 });
    let grow = |r: Rect, e: [f32; 4], sign: f32| {
        Rect::new(r.x - sign * e[3], r.y - sign * e[0], r.width + sign * (e[1] + e[3]), r.height + sign * (e[0] + e[2]))
    };
    match kind {
        "margin" => grow(border, margin, 1.0),
        "padding" => grow(border, border_w, -1.0),
        "content" => grow(grow(border, border_w, -1.0), padding, -1.0),
        _ => border,
    }
}

/// The map from a box's document coordinates to the viewport: the scroll offsets, transforms,
/// perspectives and sticky offsets along its containing chain, then the viewport's scroll
/// unless the box is fixed, as `getBoundingClientRect()` applies them. A box lies in the plane
/// `z = 0` of its parent unless that keeps a 3D rendering context (CSS Transforms 2 §6).
pub(crate) fn to_viewport(tree: &PaintableTree, index: usize) -> Mat4 {
    let moved = |m: Mat4, by: Point| if by == Point::ZERO { m } else { mul4(&from_affine([1., 0., 0., 1., by.x, by.y]), &m) };
    let mut m = IDENTITY4;
    let mut fixed = false;
    let mut cur = Some(index);
    while let Some(i) = cur {
        let n = &tree.nodes[i];
        if i != index && i != 0 {
            let scroll = n.effective_scroll_offset();
            m = moved(m, Point::new(-scroll.x, -scroll.y));
        }
        if let Some(t) = node_transform_4x4(n) { m = mul4(&t, &m); }
        m = moved(m, tree.sticky_offset(i));
        if n.id.is_some() {
            let parent = context_parent(tree, n).map(|p| &tree.nodes[p]).filter(|p| p.content != PaintContent::Inline);
            if let Some((d, p)) = parent.and_then(|p| Some((p.style.box_style.perspective()?, p))) {
                m = mul4(&perspective_matrix(d, perspective_origin(p)), &m);
            }
            if !parent.is_some_and(|p| p.style.box_style.transform_style_preserve_3d() && !forces_flat_grouping(&p.style.box_style)) {
                for column in m.chunks_exact_mut(4) { column[2] = 0.0; }
            }
        }
        fixed |= tree.is_viewport_fixed(i);
        cur = n.parent;
    }
    if fixed { m } else { moved(m, Point::new(-tree.viewport_scroll.x, -tree.viewport_scroll.y)) }
}

/// What `m` does to the plane `z = 0`, column-major.
fn plane(m: &Mat4) -> [f64; 9] {
    [m[0], m[1], m[3], m[4], m[5], m[7], m[12], m[13], m[15]]
}

/// Whether the viewport shows the back of the box `index`.
pub(crate) fn turned_away(tree: &PaintableTree, index: usize) -> bool {
    let m = plane(&to_viewport(tree, index));
    m[0] * (m[4] * m[8] - m[7] * m[5]) - m[3] * (m[1] * m[8] - m[7] * m[2]) + m[6] * (m[1] * m[5] - m[4] * m[2]) < 0.0
}

/// The axis-aligned bounds of `r` mapped by `m`.
pub(crate) fn bounds(m: &Mat4, r: Rect) -> Rect {
    let m = plane(m);
    let (x0, y0) = (f64::from(r.x), f64::from(r.y));
    let (x1, y1) = (x0 + f64::from(r.width), y0 + f64::from(r.height));
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x, y)| {
        let w = m[2] * x + m[5] * y + m[8];
        let scale = if w == 0.0 { 1.0 } else { w.recip() };
        ((m[0] * x + m[3] * y + m[6]) * scale, (m[1] * x + m[4] * y + m[7]) * scale)
    });
    let (mut least, mut most) = (corners[0], corners[0]);
    for (x, y) in corners {
        least = (least.0.min(x), least.1.min(y));
        most = (most.0.max(x), most.1.max(y));
    }
    Rect::new(least.0 as f32, least.1 as f32, (most.0 - least.0) as f32, (most.1 - least.1) as f32)
}

/// The point of the plane of the box `index`, in its document coordinates, that shows at `p` of
/// the viewport. `None` for a box seen edge-on or scaled to nothing.
pub(crate) fn from_viewport(tree: &PaintableTree, index: usize, p: Point) -> Option<Point> {
    let m = plane(&to_viewport(tree, index));
    let (x, y) = (f64::from(p.x), f64::from(p.y));
    let (a, b, c, d) = (m[0] - x * m[2], m[3] - x * m[5], m[1] - y * m[2], m[4] - y * m[5]);
    let (e, f) = (x * m[8] - m[6], y * m[8] - m[7]);
    let det = a * d - b * c;
    (det != 0.0 && det.is_finite()).then(|| Point::new(((e * d - b * f) / det) as f32, ((a * f - e * c) / det) as f32))
}

/// `(text)`: the 16 column-major entries of the matrix a `<transform-list>` (or `none`, or
/// the empty string) describes, then whether it is 2D; `null` when the text is no valid
/// list or uses relative lengths or percentages, which have no meaning without an element.
fn parse_transform(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a, 0))?.to_string();
    let Some((m, is_2d)) = transform_matrix(&text) else { return Ok(JsValue::NULL) };
    let mut items: Vec<JsValue> = m.iter().map(|&v| JsValue::number(v)).collect();
    items.push(JsValue::from_bool(is_2d));
    Ok(JsValue::from_obj(cx.vm.new_array(items)))
}

pub(crate) fn transform_matrix(text: &str) -> Option<(Mat4, bool)> {
    // An engine starts with a copy of the user-agent sheet.
    thread_local!(static ENGINE: StyleEngine = StyleEngine::new());
    // §6.1: the empty string is the identity; anything else parses as `transform`'s value.
    if text.is_empty() {
        return Some((IDENTITY4, true));
    }
    let tokens = tokenize(text);
    let mut is_2d = true;
    for t in &tokens {
        match t {
            Token::Function(f) => {
                let f = f.to_ascii_lowercase();
                // Tree-counting functions need an element.
                if matches!(f.as_str(), "sibling-index" | "sibling-count") {
                    return None;
                }
                if f.ends_with("3d") || matches!(f.as_str(), "translatez" | "scalez" | "rotatex" | "rotatey" | "perspective") {
                    is_2d = false;
                }
            }
            Token::Percentage(_) => return None,
            Token::Dimension { unit, .. } => {
                let unit = unit.to_ascii_lowercase();
                if !matches!(unit.as_str(), "px" | "cm" | "mm" | "q" | "in" | "pt" | "pc" | "deg" | "grad" | "rad" | "turn") {
                    return None;
                }
            }
            _ => {}
        }
    }
    let mut words = tokens.iter().filter(|t| !matches!(t, Token::Whitespace));
    if let (Some(Token::Ident(i)), None) = (words.next(), words.next()) {
        return i.eq_ignore_ascii_case("none").then_some((IDENTITY4, true));
    }
    let (mut dom, root) = Dom::new_document();
    let el = dom.create_element(Namespace::Html, "div");
    let _ = dom.append_child(root, el);
    let inline = parse_inline_style(&format!("transform: {text}"));
    let style = ENGINE.with(|engine| engine.compute_style(DomElement::new(&dom, el), None, &inline, ViewportCtx::default()));
    if style.box_style.fx.transform.is_empty() {
        return None;
    }
    let ops = &style.box_style.fx.transform;
    if let Some(m) = resolve_transform_matrix3d(ops, &TransformOrigin::default(), Rect::ZERO) {
        return Some((m.map(f64::from), is_2d));
    }
    let m = resolve_transform_matrix(ops, &TransformOrigin::default(), Rect::ZERO)?;
    Some((from_affine(m), is_2d))
}

/// The WebIDL wrappers (Geometry Interfaces 1 §2–§6). Points, rectangles and matrices keep
/// their values in a private array; `KEY` lets `DOMQuad` own points callers cannot replace.
const PRELUDE: &str = r##"(function (hooks) {
"use strict";
const V = hooks.keys.values ??= Symbol("values"), D2 = hooks.keys.is2D ??= Symbol("is2D"), P = hooks.keys.points ??= Symbol("points");
const def = (o, n, v) => Object.defineProperty(o, n, { value: v, writable: true, configurable: true, enumerable: false });
const tag = (C, name) => Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
const num = v => Number(v);
// The receiver of an operation, which holds `key`.
const brand = (o, key = V) => { if (!own(o, key)) throw new TypeError("Illegal invocation"); return o; };
const dict = (o, what) => {
  if (o === undefined || o === null) return {};
  if (typeof o !== "object" && typeof o !== "function") throw new TypeError(what + " must be an object");
  return o;
};
const member = (o, k, dflt) => { const v = o[k]; return v === undefined ? dflt : num(v); };

class DOMPointReadOnly {
  constructor(x = 0, y = 0, z = 0, w = 1) { this[V] = [num(x), num(y), num(z), num(w)]; }
  static fromPoint(other = undefined) { return pointFrom(this === DOMPoint ? DOMPoint : DOMPointReadOnly, other); }
  get x() { return this[V][0]; }
  get y() { return this[V][1]; }
  get z() { return this[V][2]; }
  get w() { return this[V][3]; }
  matrixTransform(matrix = undefined) { brand(this); return DOMMatrixReadOnly.fromMatrix(matrix).transformPoint(this); }
  toJSON() { brand(this); return { x: this.x, y: this.y, z: this.z, w: this.w }; }
}
class DOMPoint extends DOMPointReadOnly {
  static fromPoint(other = undefined) { return pointFrom(DOMPoint, other); }
  get x() { return this[V][0]; } set x(v) { this[V][0] = num(v); }
  get y() { return this[V][1]; } set y(v) { this[V][1] = num(v); }
  get z() { return this[V][2]; } set z(v) { this[V][2] = num(v); }
  get w() { return this[V][3]; } set w(v) { this[V][3] = num(v); }
}
const pointFrom = (C, other) => {
  const o = dict(other, "DOMPointInit");
  return new C(member(o, "x", 0), member(o, "y", 0), member(o, "z", 0), member(o, "w", 1));
};

const nanMin = (a, b) => Number.isNaN(a) || Number.isNaN(b) ? NaN : Math.min(a, b);
const nanMax = (a, b) => Number.isNaN(a) || Number.isNaN(b) ? NaN : Math.max(a, b);
class DOMRectReadOnly {
  constructor(x = 0, y = 0, width = 0, height = 0) { this[V] = [num(x), num(y), num(width), num(height)]; }
  static fromRect(other = undefined) { return rectFrom(this === DOMRect ? DOMRect : DOMRectReadOnly, other); }
  get x() { return this[V][0]; }
  get y() { return this[V][1]; }
  get width() { return this[V][2]; }
  get height() { return this[V][3]; }
  get top() { return nanMin(this[V][1], this[V][1] + this[V][3]); }
  get right() { return nanMax(this[V][0], this[V][0] + this[V][2]); }
  get bottom() { return nanMax(this[V][1], this[V][1] + this[V][3]); }
  get left() { return nanMin(this[V][0], this[V][0] + this[V][2]); }
  toJSON() { brand(this); const r = {}; for (const k of ["x", "y", "width", "height", "top", "right", "bottom", "left"]) r[k] = this[k]; return r; }
}
class DOMRect extends DOMRectReadOnly {
  static fromRect(other = undefined) { return rectFrom(DOMRect, other); }
  get x() { return this[V][0]; } set x(v) { this[V][0] = num(v); }
  get y() { return this[V][1]; } set y(v) { this[V][1] = num(v); }
  get width() { return this[V][2]; } set width(v) { this[V][2] = num(v); }
  get height() { return this[V][3]; } set height(v) { this[V][3] = num(v); }
}
const rectFrom = (C, other) => {
  const o = dict(other, "DOMRectInit");
  const h = member(o, "height", 0), w = member(o, "width", 0);
  return new C(member(o, "x", 0), member(o, "y", 0), w, h);
};

class DOMQuad {
  constructor(p1 = undefined, p2 = undefined, p3 = undefined, p4 = undefined) { this[P] = [p1, p2, p3, p4].map(p => DOMPoint.fromPoint(p)); }
  static fromRect(other = undefined) {
    const o = dict(other, "DOMRectInit");
    const [x, y, w, h] = [member(o, "x", 0), member(o, "y", 0), member(o, "width", 0), member(o, "height", 0)];
    return new DOMQuad({ x, y }, { x: x + w, y }, { x: x + w, y: y + h }, { x, y: y + h });
  }
  static fromQuad(other = undefined) { const o = dict(other, "DOMQuadInit"); return new DOMQuad(o.p1, o.p2, o.p3, o.p4); }
  get p1() { return this[P][0]; }
  get p2() { return this[P][1]; }
  get p3() { return this[P][2]; }
  get p4() { return this[P][3]; }
  getBounds() {
    const xs = this[P].map(p => p.x), ys = this[P].map(p => p.y);
    const left = xs.reduce(nanMin), top = ys.reduce(nanMin);
    return new DOMRect(left, top, xs.reduce(nanMax) - left, ys.reduce(nanMax) - top);
  }
  toJSON() { brand(this, P); return { p1: this.p1, p2: this.p2, p3: this.p3, p4: this.p4 }; }
}

// Matrices: 16 entries in column-major order (m11 m12 m13 m14 m21 ... m44).
const IDENTITY = [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1];
const NAMES = ["m11", "m12", "m13", "m14", "m21", "m22", "m23", "m24", "m31", "m32", "m33", "m34", "m41", "m42", "m43", "m44"];
const ALIAS = { a: 0, b: 1, c: 4, d: 5, e: 12, f: 13 };
const multiply = (a, b) => {
  const out = new Array(16);
  for (let i = 0; i < 4; i++) for (let j = 0; j < 4; j++) {
    let s = 0;
    for (let k = 0; k < 4; k++) s += a[k * 4 + j] * b[i * 4 + k];
    out[i * 4 + j] = s;
  }
  return out;
};
const translation = (x, y, z) => [1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, x, y, z, 1];
const scaling = (x, y, z) => [x, 0, 0, 0, 0, y, 0, 0, 0, 0, z, 0, 0, 0, 0, 1];
const RAD = Math.PI / 180;
// CSS Transforms 2 §13: rotate3d(x, y, z, angle), the identity for a zero axis.
const rotation = (x, y, z, deg) => {
  const len = Math.hypot(x, y, z);
  if (len === 0 || !Number.isFinite(len)) return IDENTITY.slice();
  [x, y, z] = [x / len, y / len, z / len];
  const half = deg * RAD / 2, sc = Math.sin(half) * Math.cos(half), sq = Math.sin(half) ** 2;
  return [
    1 - 2 * (y * y + z * z) * sq, 2 * (x * y * sq + z * sc), 2 * (x * z * sq - y * sc), 0,
    2 * (x * y * sq - z * sc), 1 - 2 * (x * x + z * z) * sq, 2 * (y * z * sq + x * sc), 0,
    2 * (x * z * sq + y * sc), 2 * (y * z * sq - x * sc), 1 - 2 * (x * x + y * y) * sq, 0,
    0, 0, 0, 1];
};
const zero = v => v === 0;
const parseMatrix = text => {
  if (!hooks.window) throw new TypeError("A matrix is not made from a string in a worker");
  const r = hooks.parseTransform(String(text));
  if (!r) throw new DOMException("Failed to parse '" + text + "' as a transform list", "SyntaxError");
  return [r.slice(0, 16), r[16]];
};
// §6.2 "validate and fixup" a DOMMatrixInit: the 16 entries and whether it is 2D.
const fixup = (other, only2D) => {
  const o = dict(other, "DOMMatrixInit");
  const read = {};
  for (const k of ["a", "b", "c", "d", "e", "f", "m11", "m12", "m21", "m22", "m41", "m42"]) read[k] = o[k] === undefined ? undefined : num(o[k]);
  if (!only2D) {
    const is2D = o.is2D;
    read.is2D = is2D === undefined ? undefined : !!is2D;
    for (const k of ["m13", "m14", "m23", "m24", "m31", "m32", "m33", "m34", "m43", "m44"]) read[k] = o[k] === undefined ? (k === "m33" || k === "m44" ? 1 : 0) : num(o[k]);
  }
  const m = IDENTITY.slice();
  for (const [alias, name] of [["a", "m11"], ["b", "m12"], ["c", "m21"], ["d", "m22"], ["e", "m41"], ["f", "m42"]]) {
    if (read[alias] !== undefined && read[name] !== undefined && !Object.is(read[alias], read[name]) && !(read[alias] === 0 && read[name] === 0))
      throw new TypeError(`${alias} and ${name} differ`);
    const v = read[name] ?? read[alias];
    if (v !== undefined) m[NAMES.indexOf(name)] = v;
  }
  if (only2D) return [m, true];
  let threeD = false;
  for (const k of ["m13", "m14", "m23", "m24", "m31", "m32", "m34", "m43"]) { m[NAMES.indexOf(k)] = read[k]; if (!zero(read[k])) threeD = true; }
  for (const k of ["m33", "m44"]) { m[NAMES.indexOf(k)] = read[k]; if (read[k] !== 1) threeD = true; }
  if (read.is2D === true && threeD) throw new TypeError("is2D is true but the matrix is 3D");
  return [m, read.is2D ?? !threeD];
};
const fromArray = (C, array) => {
  const v = Array.from(array, num);
  if (v.length === 6) return make(C, [v[0], v[1], 0, 0, v[2], v[3], 0, 0, 0, 0, 1, 0, v[4], v[5], 0, 1], true);
  if (v.length === 16) return make(C, v, false);
  throw new TypeError("A matrix takes 6 or 16 values");
};
const make = (C, m, is2D) => { const r = Object.create(C.prototype); r[V] = m; r[D2] = is2D; return r; };
const fmtNum = v => String(v);

class DOMMatrixReadOnly {
  constructor(init = undefined) {
    let m = IDENTITY.slice(), is2D = true;
    if (init !== null && (typeof init === "object" || typeof init === "function") && typeof init[Symbol.iterator] === "function") {
      const r = fromArray(DOMMatrixReadOnly, init);
      [m, is2D] = [r[V], r[D2]];
    } else if (init !== undefined) [m, is2D] = parseMatrix(init);
    this[V] = m; this[D2] = is2D;
  }
  static fromMatrix(other = undefined) { const [m, is2D] = fixup(other); return make(this === DOMMatrix ? DOMMatrix : DOMMatrixReadOnly, m, is2D); }
  static fromFloat32Array(a) { if (!(a instanceof Float32Array)) throw new TypeError("Expected a Float32Array"); return fromArray(this === DOMMatrix ? DOMMatrix : DOMMatrixReadOnly, a); }
  static fromFloat64Array(a) { if (!(a instanceof Float64Array)) throw new TypeError("Expected a Float64Array"); return fromArray(this === DOMMatrix ? DOMMatrix : DOMMatrixReadOnly, a); }
  get is2D() { return brand(this, D2)[D2]; }
  get isIdentity() { return this[V].every((v, i) => v === IDENTITY[i]); }
  translate(...a) { return copy(this).translateSelf(...a); }
  scale(...a) { return copy(this).scaleSelf(...a); }
  scaleNonUniform(sx = 1, sy = 1) { return copy(this).scaleSelf(sx, sy, 1, 0, 0, 0); }
  scale3d(...a) { return copy(this).scale3dSelf(...a); }
  rotate(...a) { return copy(this).rotateSelf(...a); }
  rotateFromVector(...a) { return copy(this).rotateFromVectorSelf(...a); }
  rotateAxisAngle(...a) { return copy(this).rotateAxisAngleSelf(...a); }
  skewX(...a) { return copy(this).skewXSelf(...a); }
  skewY(...a) { return copy(this).skewYSelf(...a); }
  multiply(...a) { return copy(this).multiplySelf(...a); }
  flipX() { return copy(this).multiplySelf({ a: -1 }); }
  flipY() { return copy(this).multiplySelf({ d: -1 }); }
  inverse() { return copy(this).invertSelf(); }
  transformPoint(point = undefined) {
    const p = DOMPoint.fromPoint(point), m = this[V], v = [p.x, p.y, p.z, p.w];
    const out = [0, 1, 2, 3].map(j => m[j] * v[0] + m[4 + j] * v[1] + m[8 + j] * v[2] + m[12 + j] * v[3]);
    return new DOMPoint(...out);
  }
  toFloat32Array() { return new Float32Array(brand(this)[V]); }
  toFloat64Array() { return new Float64Array(brand(this)[V]); }
  toJSON() {
    brand(this);
    const r = {};
    for (const k of ["a", "b", "c", "d", "e", "f", ...NAMES, "is2D", "isIdentity"]) r[k] = this[k];
    return r;
  }
  toString() {
    const m = this[V];
    if (!m.every(Number.isFinite)) throw new DOMException("The matrix has non-finite values", "InvalidStateError");
    return this[D2] ? `matrix(${[0, 1, 4, 5, 12, 13].map(i => fmtNum(m[i])).join(", ")})` : `matrix3d(${m.map(fmtNum).join(", ")})`;
  }
}
const copy = src => make(DOMMatrix, src[V].slice(), src[D2]);
class DOMMatrix extends DOMMatrixReadOnly {
  multiplySelf(other = undefined) { const [m, is2D] = fixup(other); this[V] = multiply(this[V], m); this[D2] = this[D2] && is2D; return this; }
  preMultiplySelf(other = undefined) { const [m, is2D] = fixup(other); this[V] = multiply(m, this[V]); this[D2] = this[D2] && is2D; return this; }
  translateSelf(tx = 0, ty = 0, tz = 0) {
    [tx, ty, tz] = [tx, ty, tz].map(num);
    this[V] = multiply(this[V], translation(tx, ty, tz));
    if (!zero(tz)) this[D2] = false;
    return this;
  }
  scaleSelf(sx = 1, sy, sz = 1, ox = 0, oy = 0, oz = 0) {
    sx = num(sx); sy = sy === undefined ? sx : num(sy);
    [sz, ox, oy, oz] = [sz, ox, oy, oz].map(num);
    this.translateSelf(ox, oy, oz);
    this[V] = multiply(this[V], scaling(sx, sy, sz));
    this.translateSelf(-ox, -oy, -oz);
    if (sz !== 1 || !zero(oz)) this[D2] = false;
    return this;
  }
  scale3dSelf(s = 1, ox = 0, oy = 0, oz = 0) {
    [s, ox, oy, oz] = [s, ox, oy, oz].map(num);
    this.translateSelf(ox, oy, oz);
    this[V] = multiply(this[V], scaling(s, s, s));
    this.translateSelf(-ox, -oy, -oz);
    if (s !== 1) this[D2] = false;
    return this;
  }
  rotateSelf(rx = 0, ry, rz) {
    rx = num(rx);
    if (ry === undefined && rz === undefined) { rz = rx; rx = 0; ry = 0; }
    ry = ry === undefined ? 0 : num(ry); rz = rz === undefined ? 0 : num(rz);
    if (!zero(rx) || !zero(ry)) this[D2] = false;
    this[V] = multiply(multiply(multiply(this[V], rotation(0, 0, 1, rz)), rotation(0, 1, 0, ry)), rotation(1, 0, 0, rx));
    return this;
  }
  rotateFromVectorSelf(x = 0, y = 0) {
    [x, y] = [x, y].map(num);
    const angle = x === 0 && y === 0 ? 0 : Math.atan2(y, x) / RAD;
    this[V] = multiply(this[V], rotation(0, 0, 1, angle));
    return this;
  }
  rotateAxisAngleSelf(x = 0, y = 0, z = 0, angle = 0) {
    [x, y, z, angle] = [x, y, z, angle].map(num);
    this[V] = multiply(this[V], rotation(x, y, z, angle));
    if (!zero(x) || !zero(y)) this[D2] = false;
    return this;
  }
  skewXSelf(sx = 0) { const m = IDENTITY.slice(); m[4] = Math.tan(num(sx) * RAD); this[V] = multiply(this[V], m); return this; }
  skewYSelf(sy = 0) { const m = IDENTITY.slice(); m[1] = Math.tan(num(sy) * RAD); this[V] = multiply(this[V], m); return this; }
  invertSelf() {
    const inv = invert(this[V]);
    if (!inv) { this[V] = new Array(16).fill(NaN); this[D2] = false; } else this[V] = inv;
    return this;
  }
  setMatrixValue(text) {
    brand(this);
    if (!arguments.length) throw new TypeError("setMatrixValue requires 1 argument.");
    [this[V], this[D2]] = parseMatrix(text);
    return this;
  }
}
// The inverse of a 4×4 matrix by cofactors, or null when it is singular.
const invert = m => {
  if (!m.every(Number.isFinite)) return null;
  const inv = new Array(16);
  inv[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15] + m[9] * m[7] * m[14] + m[13] * m[6] * m[11] - m[13] * m[7] * m[10];
  inv[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15] - m[8] * m[7] * m[14] - m[12] * m[6] * m[11] + m[12] * m[7] * m[10];
  inv[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15] + m[8] * m[7] * m[13] + m[12] * m[5] * m[11] - m[12] * m[7] * m[9];
  inv[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14] - m[8] * m[6] * m[13] - m[12] * m[5] * m[10] + m[12] * m[6] * m[9];
  inv[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15] - m[9] * m[3] * m[14] - m[13] * m[2] * m[11] + m[13] * m[3] * m[10];
  inv[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15] + m[8] * m[3] * m[14] + m[12] * m[2] * m[11] - m[12] * m[3] * m[10];
  inv[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15] - m[8] * m[3] * m[13] - m[12] * m[1] * m[11] + m[12] * m[3] * m[9];
  inv[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14] + m[8] * m[2] * m[13] + m[12] * m[1] * m[10] - m[12] * m[2] * m[9];
  inv[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15] + m[5] * m[3] * m[14] + m[13] * m[2] * m[7] - m[13] * m[3] * m[6];
  inv[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15] - m[4] * m[3] * m[14] - m[12] * m[2] * m[7] + m[12] * m[3] * m[6];
  inv[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15] + m[4] * m[3] * m[13] + m[12] * m[1] * m[7] - m[12] * m[3] * m[5];
  inv[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14] - m[4] * m[2] * m[13] - m[12] * m[1] * m[6] + m[12] * m[2] * m[5];
  inv[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11] - m[5] * m[3] * m[10] - m[9] * m[2] * m[7] + m[9] * m[3] * m[6];
  inv[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11] + m[4] * m[3] * m[10] + m[8] * m[2] * m[7] - m[8] * m[3] * m[6];
  inv[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11] - m[4] * m[3] * m[9] - m[8] * m[1] * m[7] + m[8] * m[3] * m[5];
  inv[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10] + m[4] * m[2] * m[9] + m[8] * m[1] * m[6] - m[8] * m[2] * m[5];
  const det = m[0] * inv[0] + m[1] * inv[4] + m[2] * inv[8] + m[3] * inv[12];
  if (det === 0 || !Number.isFinite(det)) return null;
  return inv.map(v => v / det + 0);
};
// A matrix entry's accessors, named `get m11` / `set m11` as WebIDL names them.
function attribute(C, name, i, set) {
  const d = Object.getOwnPropertyDescriptor({ get [name]() { return this[V][i]; }, set [name](v) { set.call(this, v); } }, name);
  if (!set) delete d.set;
  Object.defineProperty(C.prototype, name, d);
}
for (const [i, name] of NAMES.entries()) {
  attribute(DOMMatrixReadOnly, name, i);
  const threeD = !["m11", "m12", "m21", "m22", "m41", "m42"].includes(name);
  attribute(DOMMatrix, name, i, function (v) {
    v = num(v); this[V][i] = v;
    if (threeD && v !== ((name === "m33" || name === "m44") ? 1 : 0)) this[D2] = false;
  });
}
for (const [name, i] of Object.entries(ALIAS)) {
  attribute(DOMMatrixReadOnly, name, i);
  attribute(DOMMatrix, name, i, function (v) { this[V][i] = num(v); });
}

// Canvas 2D (HTML §4.12.5.1): a context's transform as a DOMMatrix, and a DOMMatrix2DInit
// validated and fixed up into its six entries [a, b, c, d, e, f].
hooks.matrix2D = (a, b, c, d, e, f) => make(DOMMatrix, [a, b, 0, 0, c, d, 0, 0, 0, 0, 1, 0, e, f, 0, 1], true);
// A 2D matrix over the entries of `owner`, which `read` answers as [a, b, c, d, e, f] and
// `write` replaces, or throws.
hooks.boundMatrix = (owner, read, write) => {
  const store = m => { write.call(owner, m[0], m[1], m[4], m[5], m[12], m[13]); };
  const entries = {
    get() {
      const [a, b, c, d, e, f] = read.call(owner);
      return new Proxy([a, b, 0, 0, c, d, 0, 0, 0, 0, 1, 0, e, f, 0, 1], { set(m, i, v) { m[i] = v; store(m); return true; } });
    },
    set: store,
  };
  const matrix = Object.defineProperty(Object.create(DOMMatrix.prototype), V, entries);
  matrix[D2] = true;
  return matrix;
};
const entries2D = init => { const [m] = fixup(init, true); return [m[0], m[1], m[4], m[5], m[12], m[13]]; };
hooks.fixup2D = entries2D;

// Path2D (HTML §4.12.5.1.6) records its segments; a context replays them, each added path
// under its transform, in place of its current default path.
const OPS = Symbol("segments");
const SEGMENTS = { closePath: 0, moveTo: 2, lineTo: 2, quadraticCurveTo: 4, bezierCurveTo: 6, arcTo: 5, rect: 4, roundRect: 4, arc: 5, ellipse: 7 };
const RADII = { arc: [2], arcTo: [4], ellipse: [2, 3] };
const radiiList = r => {
  const list = r !== null && typeof r === "object" ? Array.from(r) : [r === undefined ? 0 : r];
  if (list.length < 1 || list.length > 4) throw new RangeError(list.length + " radii provided. Between one and four radii are necessary.");
  for (const v of list) if (typeof v !== "object" && num(v) < 0) throw new RangeError("Radius value " + v + " is negative.");
  return r;
};
class Path2D {
  constructor(path = undefined) {
    this[OPS] = [];
    if (path instanceof Path2D) this[OPS] = path[OPS].slice();
    else if (path !== undefined) parsePathData(String(path), (name, v) => this[OPS].push([name, v]));
  }
  addPath(path, transform = undefined) {
    if (!this[OPS]) throw new TypeError("Illegal invocation");
    if (!(path instanceof Path2D)) throw new TypeError("Failed to execute 'addPath' on 'Path2D': parameter 1 is not of type 'Path2D'.");
    const m = entries2D(transform);
    if (m.every(Number.isFinite)) this[OPS].push(["addPath", m, path[OPS].slice()]);
  }
}
for (const [name, count] of Object.entries(SEGMENTS)) {
  def(Path2D.prototype, name, { [name](...args) {
    if (!this[OPS]) throw new TypeError("Illegal invocation");
    if (args.length < count) throw new TypeError(`Failed to execute '${name}' on 'Path2D': ${count} arguments required, but only ${args.length} present.`);
    const v = args.slice(0, count).map(num);
    if (name === "roundRect") v.push(radiiList(args[4]));
    else if (name === "arc" || name === "ellipse") v.push(!!args[count]);
    if (!v.slice(0, count).every(Number.isFinite)) return;
    const negative = (RADII[name] || []).find(k => v[k] < 0);
    if (negative !== undefined) throw new DOMException(`The radius provided (${v[negative]}) is negative.`, "IndexSizeError");
    this[OPS].push([name, v]);
  } }[name]);
  Object.defineProperty(Path2D.prototype[name], "length", { value: count });
}
hooks.replayPath = (ctx, path) => {
  if (!(path instanceof Path2D)) throw new TypeError("The provided value is not of type 'Path2D'.");
  const C = hooks.context2d;
  const run = ops => {
    for (const [name, v, inner] of ops) {
      if (name !== "addPath") { C[name].apply(ctx, v); continue; }
      C.save.call(ctx); C.transform.apply(ctx, v); run(inner); C.restore.call(ctx);
    }
  };
  run(path[OPS]);
};

// SVG 2 §9.3.9 path data, as Path2D segments up to the first error. Arcs take the endpoint
// to center conversion of SVG 2 §B.2.4.
const ARGS = { m: 2, l: 2, h: 1, v: 1, c: 6, s: 4, q: 4, t: 2, a: 7, z: 0 };
const parsePathData = (d, emit) => {
  let i = 0, x = 0, y = 0, sx = 0, sy = 0, cx = 0, cy = 0, cmd = "", prev = "";
  const digit = () => d[i] >= "0" && d[i] <= "9";
  const skip = () => { while (i < d.length && " \t\n\r\f,".includes(d[i])) i++; };
  const number = () => {
    skip();
    const start = i;
    if (d[i] === "+" || d[i] === "-") i++;
    let digits = 0;
    while (digit()) { i++; digits++; }
    if (d[i] === ".") { i++; while (digit()) { i++; digits++; } }
    if (!digits) { i = start; return NaN; }
    if (d[i] === "e" || d[i] === "E") {
      const e = i++;
      if (d[i] === "+" || d[i] === "-") i++;
      const exp = i;
      while (digit()) i++;
      if (i === exp) i = e;
    }
    return Number(d.slice(start, i));
  };
  const flag = () => { skip(); const f = d[i]; if (f !== "0" && f !== "1") return NaN; i++; return +f; };
  for (;;) {
    skip();
    if (i >= d.length) return;
    if (ARGS[d[i].toLowerCase()] !== undefined) cmd = d[i++];
    else if (cmd === "" || cmd === "z" || cmd === "Z") return;
    else if (cmd === "M") cmd = "L";
    else if (cmd === "m") cmd = "l";
    const lower = cmd.toLowerCase();
    if (prev === "" && lower !== "m") return;
    if (lower === "z") { emit("closePath", []); x = sx; y = sy; prev = lower; continue; }
    const a = [];
    for (let k = 0; k < ARGS[lower]; k++) {
      const v = lower === "a" && (k === 3 || k === 4) ? flag() : number();
      if (Number.isNaN(v)) return;
      a.push(v);
    }
    const [ox, oy] = cmd === lower ? [x, y] : [0, 0];
    const [x0, y0] = [x, y];
    switch (lower) {
      case "m": x = a[0] + ox; y = a[1] + oy; sx = x; sy = y; emit("moveTo", [x, y]); break;
      case "l": x = a[0] + ox; y = a[1] + oy; emit("lineTo", [x, y]); break;
      case "h": x = a[0] + ox; emit("lineTo", [x, y]); break;
      case "v": y = a[0] + oy; emit("lineTo", [x, y]); break;
      case "c": case "s": {
        const [x1, y1] = lower === "c" ? [a.shift() + ox, a.shift() + oy] : prev === "c" || prev === "s" ? [2 * x - cx, 2 * y - cy] : [x, y];
        cx = a[0] + ox; cy = a[1] + oy; x = a[2] + ox; y = a[3] + oy;
        emit("bezierCurveTo", [x1, y1, cx, cy, x, y]);
        break;
      }
      case "q": case "t": {
        if (lower === "q") { cx = a.shift() + ox; cy = a.shift() + oy; }
        else if (prev === "q" || prev === "t") { cx = 2 * x - cx; cy = 2 * y - cy; }
        else { cx = x; cy = y; }
        x = a[0] + ox; y = a[1] + oy;
        emit("quadraticCurveTo", [cx, cy, x, y]);
        break;
      }
      case "a": {
        x = a[5] + ox; y = a[6] + oy;
        let [rx, ry] = [Math.abs(a[0]), Math.abs(a[1])];
        if (x === x0 && y === y0) break;
        if (!rx || !ry) { emit("lineTo", [x, y]); break; }
        const phi = a[2] * Math.PI / 180, cos = Math.cos(phi), sin = Math.sin(phi);
        const dx = (x0 - x) / 2, dy = (y0 - y) / 2;
        const px = cos * dx + sin * dy, py = cos * dy - sin * dx;
        const scale = Math.sqrt(px * px / (rx * rx) + py * py / (ry * ry));
        if (scale > 1) { rx *= scale; ry *= scale; }
        const den = rx * rx * py * py + ry * ry * px * px;
        let k = Math.sqrt(Math.max(0, (rx * rx * ry * ry - den) / den));
        if (a[3] === a[4]) k = -k;
        const qx = k * rx * py / ry, qy = -k * ry * px / rx;
        const angle = (ux, uy, vx, vy) => Math.atan2(ux * vy - uy * vx, ux * vx + uy * vy);
        const [ux, uy, vx, vy] = [(px - qx) / rx, (py - qy) / ry, (-px - qx) / rx, (-py - qy) / ry];
        const start = angle(1, 0, ux, uy);
        let sweep = angle(ux, uy, vx, vy);
        if (!a[4] && sweep > 0) sweep -= 2 * Math.PI;
        else if (a[4] && sweep < 0) sweep += 2 * Math.PI;
        emit("ellipse", [cos * qx - sin * qy + (x0 + x) / 2, sin * qx + cos * qy + (y0 + y) / 2, rx, ry, phi, start, start + sweep, !a[4]]);
        break;
      }
    }
    prev = lower;
  }
};

// Geometry Interfaces 1 §7 serialization, by kind (an index into SERIALIZABLE): a point's or
// rectangle's four values, a quad's four points, or a matrix's is2D flag, then its 6 or 16
// entries. Null for an object without the internal values.
const SERIALIZABLE = [DOMPointReadOnly, DOMPoint, DOMRectReadOnly, DOMRect, DOMQuad, DOMMatrixReadOnly, DOMMatrix];
hooks.serializable = SERIALIZABLE.map(C => C.prototype);
const own = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
hooks.serialize = o => {
  if (own(o, P)) return o[P].flatMap(p => p[V]);
  if (!own(o, V)) return null;
  const m = o[V];
  if (!own(o, D2)) return m.slice();
  return o[D2] ? [1, m[0], m[1], m[4], m[5], m[12], m[13]] : [0, ...m];
};
hooks.deserialize = (kind, v) => {
  const C = SERIALIZABLE[kind], o = Object.create(C.prototype);
  if (C === DOMQuad) o[P] = [0, 4, 8, 12].map(i => new DOMPoint(v[i], v[i + 1], v[i + 2], v[i + 3]));
  else if (C === DOMMatrix || C === DOMMatrixReadOnly) {
    o[D2] = v[0] === 1;
    o[V] = o[D2] ? [v[1], v[2], 0, 0, v[3], v[4], 0, 0, 0, 0, 1, 0, v[5], v[6], 0, 1] : v.slice(1, 17);
  } else o[V] = v.slice(0, 4);
  return o;
};

// WebIDL's members are enumerable, and a static operation that answers the derived class is
// its own property there too.
const statics = {
  fromMatrix(other = undefined) { return DOMMatrixReadOnly.fromMatrix.call(DOMMatrix, other); },
  fromFloat32Array(array32) { return DOMMatrixReadOnly.fromFloat32Array.call(DOMMatrix, array32); },
  fromFloat64Array(array64) { return DOMMatrixReadOnly.fromFloat64Array.call(DOMMatrix, array64); },
};
for (const name of Object.keys(statics)) def(DOMMatrix, name, statics[name]);
const all = { DOMPointReadOnly, DOMPoint, DOMRectReadOnly, DOMRect, DOMQuad, DOMMatrixReadOnly, DOMMatrix, Path2D };
for (const C of Object.values(all)) for (const o of [C, C.prototype]) for (const key of Object.getOwnPropertyNames(o)) {
  if (key !== "constructor" && key !== "prototype" && key !== "length" && key !== "name") Object.defineProperty(o, key, { enumerable: true });
}

for (const [name, C] of Object.entries(all)) { tag(C, name); def(globalThis, name, C); }
if (hooks.window) {
  def(globalThis, "WebKitCSSMatrix", DOMMatrix);
  def(globalThis, "SVGMatrix", DOMMatrix);
  def(globalThis, "SVGPoint", DOMPoint);
  def(globalThis, "SVGRect", DOMRect);
} else {
  // The string forms of a matrix need CSS, which a worker does not have.
  delete DOMMatrix.prototype.setMatrixValue;
  delete DOMMatrixReadOnly.prototype.toString;
}
hooks.rect = (x, y, w, h) => new DOMRect(x, y, w, h);
hooks.readonlyRect = (x, y, w, h) => new DOMRectReadOnly(x, y, w, h);
hooks.readonlyRectFrom = other => rectFrom(DOMRectReadOnly, other);

// GeometryUtils (CSSOM View §7) on Element, Text, Document and CSSPseudoElement. A node's boxes come from
// hooks.boxes as [x, y, width, height, ...map]: the box rect in the node's local coordinates
// and the projective map from those to a viewport that also shows the other node. A point in a
// box's own coordinates is relative to that rect's origin.
const BOXES = ["margin", "border", "padding", "content"];
const boxType = v => {
  if (v === undefined) return "border";
  const s = String(v);
  if (!BOXES.includes(s)) throw new TypeError(`The provided value '${s}' is not a valid enum value of type CSSBoxType.`);
  return s;
};
const geometryNode = (n, what) => {
  if (!hooks.documentOf(n)) {
    throw new TypeError(`${what} is not of type '(Text or Element or CSSPseudoElement or Document)'.`);
  }
  return n;
};
const boxesOf = (node, box, other) => {
  const f = hooks.boxes(node, box, other);
  if (f === false) throw new DOMException("A document of another origin is between the nodes.", "SecurityError");
  return f;
};
const firstBox = (node, box, other) => {
  const f = boxesOf(node, box, other);
  if (!f || !f.length) throw new DOMException("The node has no box.", "NotFoundError");
  return f[0];
};
const toViewport = (f, x, y) => {
  const w = f[6] * x + f[9] * y + f[12] || 1;
  return { x: (f[4] * x + f[7] * y + f[10]) / w, y: (f[5] * x + f[8] * y + f[11]) / w };
};
const toLocal = (f, p) => {
  const a = f[4] - p.x * f[6], b = f[7] - p.x * f[9], c = f[5] - p.y * f[6], d = f[8] - p.y * f[9];
  const x = p.x * f[12] - f[10], y = p.y * f[12] - f[11], det = a * d - b * c;
  return { x: (d * x - b * y) / det - f[0], y: (a * y - c * x) / det - f[1] };
};
const converter = (from, to) => p => {
  const v = toLocal(to, toViewport(from, from[0] + p.x, from[1] + p.y));
  return new DOMPoint(v.x, v.y, p.z, p.w);
};
const needs = (args, n, name) => {
  if (args.length < n) throw new TypeError(`${name} requires at least ${n} arguments.`);
};
const geometryUtils = {
  getBoxQuads(options = undefined) {
    const o = dict(options, "BoxQuadOptions");
    const box = boxType(o.box);
    const node = geometryNode(this, "this");
    const relativeTo = o.relativeTo === undefined ? hooks.documentOf(node) : geometryNode(o.relativeTo, "relativeTo");
    const boxes = boxesOf(node, box, relativeTo);
    if (!boxes) return [];
    const origin = firstBox(relativeTo, "border", node);
    return boxes.map(f => {
      const corner = (x, y) => { const p = toLocal(origin, toViewport(f, x, y)); return new DOMPoint(p.x, p.y); };
      const [x, y, w, h] = f;
      return new DOMQuad(corner(x, y), corner(x + w, y), corner(x + w, y + h), corner(x, y + h));
    });
  },
  convertQuadFromNode(quad, from, options = undefined) {
    needs(arguments, 2, "convertQuadFromNode");
    const q = DOMQuad.fromQuad(quad);
    const map = this[CONVERT](from, options);
    return new DOMQuad(map(q.p1), map(q.p2), map(q.p3), map(q.p4));
  },
  convertRectFromNode(rect, from, options = undefined) {
    needs(arguments, 2, "convertRectFromNode");
    if (!(rect instanceof DOMRectReadOnly)) throw new TypeError("rect is not of type 'DOMRectReadOnly'.");
    const q = DOMQuad.fromRect(rect);
    const map = this[CONVERT](from, options);
    return new DOMQuad(map(q.p1), map(q.p2), map(q.p3), map(q.p4));
  },
  convertPointFromNode(point, from, options = undefined) {
    needs(arguments, 2, "convertPointFromNode");
    const p = DOMPoint.fromPoint(point);
    return this[CONVERT](from, options)(p);
  },
};
const CONVERT = Symbol("convert");
function convert(from, options) {
  geometryNode(from, "from");
  const o = dict(options, "ConvertCoordinateOptions");
  const fromBox = boxType(o.fromBox), toBox = boxType(o.toBox);
  const to = geometryNode(this, "this");
  return converter(firstBox(from, fromBox, to), firstBox(to, toBox, from));
}
for (const proto of hooks.mixedIn) {
  for (const name of Object.keys(geometryUtils)) {
    Object.defineProperty(proto, name, { value: geometryUtils[name], writable: true, enumerable: true, configurable: true });
  }
  Object.defineProperty(proto, CONVERT, { value: convert, configurable: true });
}
});
"##;
