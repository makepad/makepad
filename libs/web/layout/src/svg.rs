#![forbid(unsafe_code)]
//! Inner layout boxes of an inline SVG. The replaced root remains the sole source of ink.
//! Geometry and software painting share text placement and transform resolution.

use crate::{LayoutNodeId, PaintContent, PaintNode, PaintableTree};
use makepad_svg::document::{DominantBaseline, SvgDocument, SvgSceneKind, SvgSceneNode, SvgStyle, SvgTextSpan, TextAnchor};
use makepad_svg::resolve::{compose_node_transform, node_local_bbox, node_stroke_bbox, BboxCache, SvgBudget};
use makepad_svg::transform::{Transform2d, TransformBox};
use makepad_svg::values::{viewbox_matrix, LenContext};
use makepad_web_css::{mul_affine, Display, LengthPercentage, PointerEvents, TransformOp, TransformOrigin, Visibility};
use makepad_web_types::{FontSpec, Rect, TextMeasurer};
use std::sync::Arc;

const IDENTITY: [f32; 6] = [1., 0., 0., 1., 0., 0.];

/// Evaluates `node`'s CSS/SVG transform strictly under CSS Transforms 1: if `parse_transform_ops`
/// rejected an invalid transform list (`transform_ops.is_empty() && !transform.is_identity()`),
/// ignore the lenient `node.transform` fallback and keep only individual `translate`/`rotate`/`scale`.
pub fn node_web_transform(
    doc: &SvgDocument,
    node: &SvgSceneNode,
    basis: (f32, f32),
    budget: &mut SvgBudget,
    bbox_cache: &mut BboxCache,
) -> [f32; 6] {
    if !node.transform_ops.is_empty() || node.transform.is_identity() {
        return compose_node_transform(doc, node, basis, budget, bbox_cache).to_array();
    }
    let st = &node.style;
    if st.translate.is_none() && st.rotate.is_none() && st.scale.is_none() {
        return IDENTITY;
    }
    let default_box = [0.0, 0.0, basis.0, basis.1];
    let ref_box = match st.transform_box {
        TransformBox::ViewBox => default_box,
        TransformBox::FillBox => node_local_bbox(doc, node, basis, budget, bbox_cache).unwrap_or(default_box),
        TransformBox::StrokeBox => node_stroke_bbox(doc, node, basis, budget, bbox_cache).unwrap_or(default_box),
    };
    let (rw, rh) = ((ref_box[2] - ref_box[0]).max(0.0), (ref_box[3] - ref_box[1]).max(0.0));
    let ctx = |b: f32| LenContext { basis: b, font_size: st.font_size, root_font_size: 16.0 };
    let mut m = Transform2d::identity();
    if let Some((tx, ty)) = st.translate {
        m = Transform2d::translate(tx.resolve_ctx(ctx(rw)), ty.resolve_ctx(ctx(rh))).then(&m);
    }
    if let Some(deg) = st.rotate { m = Transform2d::rotate(deg.to_radians()).then(&m); }
    if let Some((sx, sy)) = st.scale { m = Transform2d::scale(sx, sy).then(&m); }
    let (ox, oy) = match (st.transform_origin, st.transform_box) {
        (Some((x, y)), TransformBox::ViewBox) => (x.resolve_ctx(ctx(rw)), y.resolve_ctx(ctx(rh))),
        (Some((x, y)), _) => (ref_box[0] + x.resolve_ctx(ctx(rw)), ref_box[1] + y.resolve_ctx(ctx(rh))),
        (None, TransformBox::ViewBox) => (0.0, 0.0),
        (None, _) => (ref_box[0], ref_box[1]),
    };
    let res = if ox == 0.0 && oy == 0.0 {
        m
    } else {
        Transform2d::translate(-ox, -oy).then(&m).then(&Transform2d::translate(ox, oy))
    };
    res.validate_or_identity().to_array()
}

/// Each visible or hidden text span's original index, local em box, collapsed text and font.
pub fn visit_text_runs(node: &SvgSceneNode, basis: (f32, f32), measurer: &mut dyn TextMeasurer,
    mut visit: impl FnMut(usize, Rect, &str, &FontSpec, &SvgStyle)) {
    let SvgSceneKind::Text { x, y, dx, dy, text, spans } = &node.kind else { return };
    let root_style = &node.style;
    let (vw, vh) = basis;
    let ctx = |st: &SvgStyle, b: f32| LenContext { basis: b, font_size: st.font_size, root_font_size: 16.0 };
    let base_x = x.resolve_ctx(ctx(root_style, vw)) + dx.map_or(0.0, |l| l.resolve_ctx(ctx(root_style, vw)));
    let base_y = y.resolve_ctx(ctx(root_style, vh)) + dy.map_or(0.0, |l| l.resolve_ctx(ctx(root_style, vh)));
    let fallback_span;
    let raw_spans: &[SvgTextSpan] = if !spans.is_empty() {
        spans
    } else if !text.is_empty() {
        fallback_span = [SvgTextSpan { text: text.to_owned(), x: None, y: None, dx: None, dy: None, style: root_style.clone() }];
        &fallback_span
    } else {
        return;
    };
    struct Run<'a> { index: usize, text: String, x: f32, y: f32, advance: f32, font: FontSpec, style: &'a SvgStyle, new_chunk: bool }
    let mut runs: Vec<Run<'_>> = Vec::with_capacity(raw_spans.len());
    let (mut cur_x, mut cur_y) = (base_x, base_y);
    for (idx, span) in raw_spans.iter().enumerate() {
        let cleaned = collapse_svg_ws(&span.text, idx == 0, idx + 1 == raw_spans.len());
        if cleaned.is_empty() { continue; }
        let new_chunk = runs.is_empty() || span.x.is_some() || span.y.is_some();
        if let Some(sx) = span.x { cur_x = sx.resolve_ctx(ctx(&span.style, vw)); }
        if let Some(sy) = span.y { cur_y = sy.resolve_ctx(ctx(&span.style, vh)); }
        if let Some(sdx) = span.dx { cur_x += sdx.resolve_ctx(ctx(&span.style, vw)); }
        if let Some(sdy) = span.dy { cur_y += sdy.resolve_ctx(ctx(&span.style, vh)); }
        let font = FontSpec { families: span.style.font_families.iter().map(|f| std::sync::Arc::from(f.as_str())).collect(), size_px: span.style.font_size.max(0.0), ..FontSpec::default() };
        let advance = measurer.measure_width(&font, &cleaned);
        runs.push(Run { index: idx, text: cleaned, x: cur_x, y: cur_y, advance, font, style: &span.style, new_chunk });
        cur_x += advance;
    }
    let mut i = 0;
    while i < runs.len() {
        let mut end = i + 1;
        while end < runs.len() && !runs[end].new_chunk { end += 1; }
        let chunk_w = (runs[end - 1].x + runs[end - 1].advance - runs[i].x).max(0.0);
        let anchor_shift = match runs[i].style.text_anchor {
            TextAnchor::Start => 0.0,
            TextAnchor::Middle => -chunk_w * 0.5,
            TextAnchor::End => -chunk_w,
        };
        for run in &runs[i..end] {
            let metrics = measurer.font_metrics(&run.font);
            let top_y = match run.style.dominant_baseline {
                DominantBaseline::Auto | DominantBaseline::Alphabetic => run.y - metrics.ascent,
                DominantBaseline::Central | DominantBaseline::Middle => run.y - metrics.ascent * 0.5,
                DominantBaseline::Hanging | DominantBaseline::TextTop => run.y,
                DominantBaseline::TextBottom | DominantBaseline::Ideographic => run.y - metrics.line_height,
                DominantBaseline::Mathematical => run.y - metrics.ascent * 0.6,
            };
            let rect = Rect::new(run.x + anchor_shift, top_y, run.advance, metrics.ascent + metrics.descent);
            visit(run.index, rect, &run.text, &run.font, run.style);
        }
        i = end;
    }
}

fn collapse_svg_ws(s: &str, trim_start: bool, trim_end: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = trim_start;
    for ch in s.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws { out.push(' '); prev_ws = true; }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if trim_end && out.ends_with(' ') { out.pop(); }
    out
}

fn viewport(rect: Rect, view: Option<makepad_svg::document::ViewBox>, aspect: makepad_svg::values::PreserveAspectRatio)
    -> Option<([f32; 6], (f32, f32))> {
    if !(rect.width > 0. && rect.height > 0.) { return None; }
    let place = [1., 0., 0., 1., rect.x, rect.y];
    let Some(vb) = view else { return Some((place, (rect.width, rect.height))) };
    if !(vb.width > 0. && vb.height > 0.) { return None; }
    let matrix = viewbox_matrix(&vb, rect.width, rect.height, aspect).to_array();
    Some((mul_affine(place, matrix), (vb.width, vb.height)))
}

impl PaintableTree {
    /// Attach the inner boxes of an inline SVG once, after layout and before building
    /// the paint index. The document maps scene nodes (and text span indices) to
    /// their element ids and pointer-event policies. A group can be anonymous.
    pub fn attach_svg_boxes(&mut self, root: usize, doc: &SvgDocument, measurer: &mut dyn TextMeasurer,
        mut resolve: impl FnMut(&SvgSceneNode, Option<usize>) -> Option<(LayoutNodeId, PointerEvents)>) {
        let Some(outer) = self.nodes.get(root) else { return };
        if !matches!(outer.content, PaintContent::Svg(_)) || !outer.children.is_empty() { return; }
        let rect = outer.content_rect();
        let z = outer.style.inherited.effective_zoom() as f32;
        let local = Rect::new(0., 0., rect.width / z, rect.height / z);
        let Some((view, basis)) = viewport(local, doc.viewbox, doc.preserve_aspect_ratio) else { return };
        let place = [z, 0., 0., z, rect.x, rect.y];
        let xf = mul_affine(place, mul_affine(view, doc.root_transform.to_array()));
        let mut budget = SvgBudget::default();
        let mut cache = BboxCache::default();
        let mut pending: Vec<_> = doc.nodes.iter().rev().map(|n| (root, n, xf, basis)).collect();
        let first = self.nodes.len();
        let mut children = vec![Vec::new()];
        while let Some((parent, node, placement, basis)) = pending.pop() {
            if node.style.display_none { continue; }
            let transform = mul_affine(placement, node_web_transform(doc, node, basis, &mut budget, &mut cache));
            let owner = resolve(node, None);
            let mut spans = Vec::new();
            let rect = if matches!(node.kind, SvgSceneKind::Text { .. }) {
                let mut bounds: Option<Rect> = None;
                visit_text_runs(node, basis, measurer, |i, rect, _, _, style| {
                    let r = bounds.unwrap_or(rect);
                    let (x, y) = (r.x.min(rect.x), r.y.min(rect.y));
                    bounds = Some(Rect::new(x, y, r.right().max(rect.right()) - x, r.bottom().max(rect.bottom()) - y));
                    if let Some(span) = resolve(node, Some(i)).filter(|s| Some(s.0) != owner.map(|o| o.0)) {
                        spans.push((span, rect, style.visible));
                    }
                });
                let Some(rect) = bounds else { continue };
                rect
            } else {
                let Some([x, y, right, bottom]) = node_local_bbox(doc, node, basis, &mut budget, &mut cache) else { continue };
                Rect::new(x, y, right - x, bottom - y)
            };
            let hit = node.style.visible && !matches!(node.kind, SvgSceneKind::Group(_) | SvgSceneKind::NestedSvg { .. });
            let index = self.push_svg_box(parent, owner, rect, transform, hit);
            children[if parent == root { 0 } else { parent - first + 1 }].push(index);
            children.push(Vec::new());
            for (span, rect, visible) in spans {
                let child = self.push_svg_box(index, Some(span), rect, IDENTITY, visible);
                children[index - first + 1].push(child);
                children.push(Vec::new());
            }
            match &node.kind {
                SvgSceneKind::Group(nodes) => {
                    pending.extend(nodes.iter().rev().map(|n| (index, n, IDENTITY, basis)));
                }
                SvgSceneKind::NestedSvg { viewbox, preserve_aspect_ratio, children, .. } => {
                    if let Some((xf, sub)) = viewport(rect, *viewbox, *preserve_aspect_ratio) {
                        pending.extend(children.iter().rev().map(|n| (index, n, xf, sub)));
                    }
                }
                _ => {}
            }
        }
        for (i, list) in std::iter::once(root).chain(first..self.nodes.len()).zip(children) {
            self.nodes[i].children = list.into_boxed_slice();
        }
    }

    fn push_svg_box(&mut self, parent: usize, owner: Option<(LayoutNodeId, PointerEvents)>, rect: Rect,
        matrix: [f32; 6], hit: bool) -> usize {
        let mut n = PaintNode::blank();
        let i = self.nodes.len();
        n.id = owner.map(|o| o.0);
        if let Some(id) = n.id { self.record_fragment(id, i); }
        n.parent = Some(parent);
        n.tree_order = self.nodes[parent].tree_order;
        n.border_box = rect;
        n.padding_box = rect;
        n.content_box = rect;
        n.overflow_rect = rect;
        let style = Arc::make_mut(&mut n.style);
        style.box_style.display = Display::Block;
        let inherited = Arc::make_mut(&mut style.inherited);
        inherited.pointer_events = owner.filter(|_| hit).map_or(PointerEvents::None, |o| o.1);
        if !hit { inherited.visibility = Visibility::Hidden; }
        if matrix != IDENTITY {
            // The scene transform acts around user-space (0,0), independently of the shape's bounds.
            let fx = style.box_style.fx_mut();
            fx.transform_origin = TransformOrigin { x: LengthPercentage::Px(-rect.x), y: LengthPercentage::Px(-rect.y) };
            fx.transform.push(TransformOp::Matrix(matrix));
        }
        self.nodes.push(n);
        i
    }
}

#[cfg(test)]
#[test]
fn inner_boxes_share_viewport_group_and_text_placement() {
    use crate::{compute_layout, LayoutInputNode};
    use makepad_web_css::{ComputedStyle, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size, SvgHandle};
    let mut style = ComputedStyle::default().anonymous_block();
    style.box_style.width = LengthOrAuto::px(200.);
    style.box_style.height = LengthOrAuto::px(100.);
    let mut root = LayoutInputNode::element(1, "svg", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut root { replaced.content = Some(crate::PaintContent::Svg(SvgHandle(1 << 63))); }
    let mut tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
    let doc = makepad_svg::parse_svg_with(r#"<svg viewBox="0 0 100 50"><g transform="translate(5 4)">
        <rect x="2" y="1" width="12" height="9"/><circle cx="30" cy="12" r="5"/>
        <text x="0" y="30">A<tspan>B</tspan></text></g></svg>"#, &makepad_svg::SvgParseOptions::web()).unwrap();
    tree.attach_svg_boxes(0, &doc, &mut FixedTextMeasurer, |node, span| {
        let id = match (&node.kind, span) {
            (SvgSceneKind::Group(_), _) => 2,
            (SvgSceneKind::Rect { .. }, _) => 3,
            (SvgSceneKind::Circle { .. }, _) => 4,
            (SvgSceneKind::Text { .. }, None) => 5,
            (SvgSceneKind::Text { .. }, Some(1)) => 6,
            _ => return None,
        };
        Some((LayoutNodeId(id), PointerEvents::Auto))
    });
    let bounds = |id| tree.bounding_client_rect(LayoutNodeId(id)).unwrap();
    assert_eq!(bounds(3), Rect::new(14., 10., 24., 18.));
    assert_eq!(bounds(4), Rect::new(60., 22., 20., 20.));
    assert!(bounds(6).x > bounds(5).x);
    assert_eq!(bounds(6).right(), bounds(5).right());
    assert_eq!(tree.find(LayoutNodeId(3)).unwrap().parent, tree.index_of(LayoutNodeId(2)));
}
