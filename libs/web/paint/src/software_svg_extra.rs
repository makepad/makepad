#![forbid(unsafe_code)]
//! Clip paths, `<pattern>` tiling, and `<text>`/`<tspan>` rendering for software SVG.

use super::software_svg::{rect_from_bbox4, vb_affine};
use super::software_svg_geom::{raster_subpaths_mask, solid_paint, PaintShader};
use super::{intersect, pixel_bounds, Clip, Layer, Raster, RoundedClip, Space, IDENTITY};
use makepad_svg::document::{
    DominantBaseline, SvgClipPath, SvgDocument, SvgPaint, SvgPattern, SvgSceneKind, SvgSceneNode,
    SvgStyle, SvgTextSpan, TextAnchor,
};
use makepad_svg::geometry::Polyline;
use makepad_svg::resolve::{compose_node_transform, node_local_bbox, node_stroke_bbox, BboxCache, SvgBudget};
use makepad_svg::transform::{Transform2d, TransformBox};
use makepad_svg::values::{LenContext, ShapeRadius, SvgBasicShape, SvgLen, SvgUnits};
use makepad_web_css::{invert_affine, map_point, mul_affine};
use makepad_web_types::{
    ellipse_mask, polygon_mask, BorderRadii, FontSpec, Point, Rect, Size, TextDecoration, TextMeasurer,
};

/// Evaluates `node`'s CSS/SVG transform strictly under CSS Transforms 1: if `parse_transform_ops`
/// rejected an invalid transform list (`transform_ops.is_empty() && !transform.is_identity()`),
/// ignore the lenient `node.transform` fallback and keep only individual `translate`/`rotate`/`scale`.
pub(super) fn node_web_transform(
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

impl Raster<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize_basic_clip(
        &self,
        doc: &SvgDocument,
        shape: &SvgBasicShape,
        box_kind: TransformBox,
        node: &SvgSceneNode,
        bbox: Rect,
        basis: (f32, f32),
        bounds: [i32; 4],
        budget: &mut SvgBudget,
        bbox_cache: &mut BboxCache,
    ) -> Vec<f32> {
        let [x0, y0, x1, y1] = bounds;
        let (w, h) = ((x1 - x0).max(0) as usize, (y1 - y0).max(0) as usize);
        let mut cov = vec![0.0f32; w * h];
        let Some(sp) = self.space() else { return cov };
        if w == 0 || h == 0 { return cov; }
        let ref_box = match box_kind {
            TransformBox::ViewBox => Rect::new(0.0, 0.0, basis.0, basis.1),
            TransformBox::FillBox => bbox,
            TransformBox::StrokeBox => node_stroke_bbox(doc, node, basis, budget, bbox_cache).map_or(bbox, rect_from_bbox4),
        };
        let rad = |r: ShapeRadius, near: f32, far: f32, b: f32| match r {
            ShapeRadius::ClosestSide => near,
            ShapeRadius::FarthestSide => far,
            ShapeRadius::Len(l) => l.resolve(b).max(0.0),
        };
        match shape {
            SvgBasicShape::Inset { edges, radii } => {
                let (t, ri, b, l) = (
                    edges[0].resolve(ref_box.height), edges[1].resolve(ref_box.width),
                    edges[2].resolve(ref_box.height), edges[3].resolve(ref_box.width),
                );
                let rect = Rect::new(ref_box.x + l, ref_box.y + t, (ref_box.width - l - ri).max(0.0), (ref_box.height - t - b).max(0.0));
                let br = BorderRadii {
                    tl: radii[0].resolve(rect.width).max(0.0), tr: radii[1].resolve(rect.width).max(0.0),
                    br: radii[2].resolve(rect.width).max(0.0), bl: radii[3].resolve(rect.width).max(0.0),
                };
                for y in y0..y1 {
                    for x in x0..x1 {
                        cov[(y - y0) as usize * w + (x - x0) as usize] = sp.coverage(rect, br, x as f32 + 0.5, y as f32 + 0.5);
                    }
                }
            }
            SvgBasicShape::Circle { r, cx, cy } => {
                let c = Point::new(ref_box.x + cx.resolve(ref_box.width), ref_box.y + cy.resolve(ref_box.height));
                let dists = [(c.x - ref_box.x).abs(), (ref_box.right() - c.x).abs(), (c.y - ref_box.y).abs(), (ref_box.bottom() - c.y).abs()];
                let near = dists.into_iter().fold(f32::INFINITY, f32::min);
                let far = dists.into_iter().fold(0.0, f32::max);
                let rr = rad(*r, near, far, ref_box.width.hypot(ref_box.height) * std::f32::consts::FRAC_1_SQRT_2);
                let (rect, br) = (Rect::new(c.x - rr, c.y - rr, 2.0 * rr, 2.0 * rr), BorderRadii::all(rr));
                for y in y0..y1 {
                    for x in x0..x1 {
                        cov[(y - y0) as usize * w + (x - x0) as usize] = sp.coverage(rect, br, x as f32 + 0.5, y as f32 + 0.5);
                    }
                }
            }
            SvgBasicShape::Ellipse { rx, ry, cx, cy } => {
                let c = Point::new(ref_box.x + cx.resolve(ref_box.width), ref_box.y + cy.resolve(ref_box.height));
                let (lx, rx_d) = ((c.x - ref_box.x).abs(), (ref_box.right() - c.x).abs());
                let (ty, by_d) = ((c.y - ref_box.y).abs(), (ref_box.bottom() - c.y).abs());
                let radii = Size::new(rad(*rx, lx.min(rx_d), lx.max(rx_d), ref_box.width), rad(*ry, ty.min(by_d), ty.max(by_d), ref_box.height));
                let mask = ellipse_mask(bounds, sp.m, c, radii);
                for y in y0..y1 {
                    for x in x0..x1 {
                        cov[(y - y0) as usize * w + (x - x0) as usize] = mask.coverage(x as f32 + 0.5, y as f32 + 0.5);
                    }
                }
            }
            SvgBasicShape::Polygon { .. } | SvgBasicShape::Path { .. } => {
                let (verts, even_odd): (Vec<Point>, bool) = match shape {
                    SvgBasicShape::Polygon { even_odd, points } => (points.iter()
                        .map(|(px, py)| Point::new(ref_box.x + px.resolve(ref_box.width), ref_box.y + py.resolve(ref_box.height)))
                        .collect(), *even_odd),
                    SvgBasicShape::Path { even_odd, d } => (crate::clip_path_fn::path_polygon(d, Point::new(ref_box.x, ref_box.y)), *even_odd),
                    _ => unreachable!("polygon or path"),
                };
                let verts: Vec<Point> = verts.into_iter().map(|p| map_point(sp.m, p)).collect();
                let mask = polygon_mask(bounds, &verts, even_odd);
                for y in y0..y1 {
                    for x in x0..x1 {
                        cov[(y - y0) as usize * w + (x - x0) as usize] = mask.coverage(x as f32 + 0.5, y as f32 + 0.5);
                    }
                }
            }
        }
        cov
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize_svg_clip(
        &self,
        doc: &SvgDocument,
        cp: &SvgClipPath,
        bbox: Rect,
        basis: (f32, f32),
        bounds: [i32; 4],
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) -> Vec<f32> {
        let [x0, y0, x1, y1] = bounds;
        let (w, h) = ((x1 - x0).max(0) as usize, (y1 - y0).max(0) as usize);
        let mut cov = vec![0.0f32; w * h];
        if w == 0 || h == 0 { return cov; }
        let key = format!("clip:{}", cp.id);
        if !budget.push_ref(&key) { return cov; }
        let base_xf = match cp.units {
            SvgUnits::ObjectBoundingBox => mul_affine(self.transform, [bbox.width, 0.0, 0.0, bbox.height, bbox.x, bbox.y]),
            SvgUnits::UserSpaceOnUse => self.transform,
        };
        let cp_xf = mul_affine(base_xf, cp.transform.to_array());
        let cp_basis = if cp.units == SvgUnits::ObjectBoundingBox { (1.0, 1.0) } else { basis };
        let mut sub = Raster {
            layers: vec![Layer::new(bounds, [0.0; 4], 1.0)],
            backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: cp_xf,
            clip: Clip { bounds, shapes: Vec::new() },
            frames: Vec::new(),
            hidden: 0,
            res: self.res, pixelated: self.pixelated,
        };
        let mut sub_cache = BboxCache::default();
        for child in &cp.children {
            let mut white = child.clone();
            apply_clip_fill(&mut white);
            sub.render_svg_node(doc, &white, cp_basis, budget, &mut sub_cache, measurer);
        }
        let layer = sub.layers.pop().unwrap();
        for y in y0..y1 {
            for x in x0..x1 {
                cov[(y - y0) as usize * w + (x - x0) as usize] = layer.pixel(x, y)[3].clamp(0.0, 1.0);
            }
        }
        if let Some(ref nested_id) = cp.clip_path {
            if let Some(nested) = doc.defs.clip_paths.get(nested_id) {
                let nc = self.rasterize_svg_clip(doc, nested, bbox, basis, bounds, budget, measurer);
                for (a, b) in cov.iter_mut().zip(nc) { *a *= b; }
            }
        }
        budget.pop_ref();
        cov
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_svg_text(
        &mut self,
        x: SvgLen,
        y: SvgLen,
        dx: Option<SvgLen>,
        dy: Option<SvgLen>,
        text: &str,
        spans: &[SvgTextSpan],
        root_style: &SvgStyle,
        basis: (f32, f32),
        measurer: &mut dyn TextMeasurer,
    ) {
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
        struct Run<'a> { text: String, x: f32, y: f32, advance: f32, font: FontSpec, style: &'a SvgStyle, new_chunk: bool }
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
            let font = FontSpec { families: span.style.font_families.clone(), size_px: span.style.font_size.max(0.0), ..FontSpec::default() };
            let advance = measurer.measure_width(&font, &cleaned);
            runs.push(Run { text: cleaned, x: cur_x, y: cur_y, advance, font, style: &span.style, new_chunk });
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
                if !run.style.visible { continue; }
                if let Some(color) = solid_paint(&run.style.fill, run.style.color, run.style.fill_opacity) {
                    let metrics = measurer.font_metrics(&run.font);
                    let top_y = match run.style.dominant_baseline {
                        DominantBaseline::Auto | DominantBaseline::Alphabetic => run.y - metrics.ascent,
                        DominantBaseline::Central | DominantBaseline::Middle => run.y - metrics.ascent * 0.5,
                        DominantBaseline::Hanging | DominantBaseline::TextTop => run.y,
                        DominantBaseline::TextBottom | DominantBaseline::Ideographic => run.y - metrics.line_height,
                        DominantBaseline::Mathematical => run.y - metrics.ascent * 0.6,
                    };
                    self.text(Point::new(run.x + anchor_shift, top_y), f32::INFINITY, &run.text, &run.font, color, TextDecoration::default());
                }
            }
            i = end;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn fill_pattern_direct(
        &mut self,
        doc: &SvgDocument,
        pat: &SvgPattern,
        subpaths: &[Polyline],
        even_odd: bool,
        opacity: f32,
        bbox: Rect,
        basis: (f32, f32),
        geom_sp: Space,
        paint_sp: Space,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) -> bool {
        let (px0, py0, tw, th) = pattern_tile_rect(pat, bbox, basis);
        if !(tw > 0.0 && th > 0.0) { return false; }
        let pat_xf = pat.transform.map_or(IDENTITY, |t| t.to_array());
        let pat_to_local = mul_affine(pat_xf, [1.0, 0.0, 0.0, 1.0, px0, py0]);
        let Some(local_to_pat) = invert_affine(pat_to_local) else { return false };
        let corners = [
            map_point(local_to_pat, Point::new(bbox.x, bbox.y)),
            map_point(local_to_pat, Point::new(bbox.right(), bbox.y)),
            map_point(local_to_pat, Point::new(bbox.x, bbox.bottom())),
            map_point(local_to_pat, Point::new(bbox.right(), bbox.bottom())),
        ];
        let (ux0, ux1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.x), b.max(p.x)));
        let (uy0, uy1) = corners.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.y), b.max(p.y)));
        let (ix0, ix1) = ((ux0 / tw).floor() as i32, (ux1 / tw).ceil() as i32);
        let (iy0, iy1) = ((uy0 / th).floor() as i32, (uy1 / th).ceil() as i32);
        let count = i64::from(ix1 - ix0).max(0) * i64::from(iy1 - iy0).max(0);
        if count == 0 || count > 64 { return false; }
        let key = format!("pattern:{}", pat.id);
        if !budget.push_ref(&key) { return true; }
        let domain = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
        let (bounds, cov_mask) = raster_subpaths_mask(subpaths, even_odd, geom_sp, domain);
        if cov_mask.is_empty() {
            budget.pop_ref();
            return true;
        }
        let Some((content_xf, sub_basis)) = pattern_content_space(pat, tw, th, bbox, basis) else {
            budget.pop_ref();
            return true;
        };
        let mut sub = Raster {
            layers: vec![Layer::new(bounds, [0.0; 4], 1.0)],
            backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: IDENTITY,
            clip: Clip { bounds, shapes: Vec::new() },
            frames: Vec::new(),
            hidden: 0,
            res: self.res, pixelated: self.pixelated,
        };
        let pat_to_dev = mul_affine(paint_sp.m, pat_to_local);
        let mut sub_cache = BboxCache::default();
        for iy in iy0..iy1 {
            for ix in ix0..ix1 {
                let tile_xf = mul_affine(pat_to_dev, [1.0, 0.0, 0.0, 1.0, ix as f32 * tw, iy as f32 * th]);
                let saved_clip = sub.clip.clone();
                if let Some(tsp) = Space::new(tile_xf) {
                    let tile_r = Rect::new(0.0, 0.0, tw, th);
                    let tb = pixel_bounds(tsp.snapped(tile_r).unwrap_or_else(|| tsp.device_rect(tile_r)), 0.0);
                    sub.clip.bounds = intersect(sub.clip.bounds, tb);
                    if !tsp.axis {
                        sub.clip.shapes.push(RoundedClip { space: tsp, rect: tile_r, radii: BorderRadii::ZERO });
                    }
                }
                sub.transform = mul_affine(tile_xf, content_xf);
                for c in &pat.children {
                    sub.render_svg_node(doc, c, sub_basis, budget, &mut sub_cache, measurer);
                }
                sub.clip = saved_clip;
            }
        }
        budget.pop_ref();
        let tile_layer = sub.layers.pop().unwrap();
        let [lx, ly, lr, _] = bounds;
        let stride = (lr - lx) as usize;
        self.blit(bounds, &|x, y| {
            let (ix, iy) = (x.floor() as i32, y.floor() as i32);
            let cov = cov_mask[(iy - ly) as usize * stride + (ix - lx) as usize] * opacity;
            if cov <= 0.0 { [0.0; 4] } else { super::scale(tile_layer.pixel(ix, iy), cov) }
        });
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_pattern_shader(
        &self,
        doc: &SvgDocument,
        pat: &SvgPattern,
        opacity: f32,
        bbox: Rect,
        basis: (f32, f32),
        paint_sp: Space,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) -> Option<PaintShader> {
        let (x, y, tw, th) = pattern_tile_rect(pat, bbox, basis);
        if !(tw > 0.0 && th > 0.0) { return None; }
        let key = format!("pattern:{}", pat.id);
        if !budget.push_ref(&key) { return None; }
        let pat_xf = pat.transform.map_or(IDENTITY, |t| t.to_array());
        let pat_to_dev = mul_affine(paint_sp.m, mul_affine(pat_xf, [1.0, 0.0, 0.0, 1.0, x, y]));
        let (sx, sy) = (pat_to_dev[0].hypot(pat_to_dev[1]).max(0.01), pat_to_dev[2].hypot(pat_to_dev[3]).max(0.01));
        let (pw, ph) = ((tw * sx).round().clamp(1.0, 512.0) as i32, (th * sy).round().clamp(1.0, 512.0) as i32);
        let bounds = [0, 0, pw, ph];
        let Some((content_xf, sub_basis)) = pattern_content_space(pat, tw, th, bbox, basis) else {
            budget.pop_ref();
            return None;
        };
        let mut sub = Raster {
            layers: vec![Layer::new(bounds, [0.0; 4], 1.0)],
            backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: mul_affine([pw as f32 / tw, 0.0, 0.0, ph as f32 / th, 0.0, 0.0], content_xf),
            clip: Clip { bounds, shapes: Vec::new() },
            frames: Vec::new(),
            hidden: 0,
            res: self.res, pixelated: self.pixelated,
        };
        let mut sub_cache = BboxCache::default();
        for c in &pat.children {
            sub.render_svg_node(doc, c, sub_basis, budget, &mut sub_cache, measurer);
        }
        budget.pop_ref();
        Some(PaintShader::Pattern {
            to_pat: invert_affine(pat_to_dev)?,
            tile_w: tw, tile_h: th,
            px: sub.layers.pop()?.px,
            pw: pw as u32, ph: ph as u32,
            opacity,
        })
    }
}

fn pattern_content_space(pat: &SvgPattern, tw: f32, th: f32, bbox: Rect, basis: (f32, f32)) -> Option<([f32; 6], (f32, f32))> {
    let xf = if let Some(ref vb) = pat.viewbox {
        vb_affine(vb, tw, th, pat.preserve_aspect_ratio.unwrap_or_default())?
    } else if pat.content_units == SvgUnits::ObjectBoundingBox {
        [bbox.width, 0.0, 0.0, bbox.height, 0.0, 0.0]
    } else {
        IDENTITY
    };
    let sub_basis = pat.viewbox.map_or(
        if pat.content_units == SvgUnits::ObjectBoundingBox { (1.0, 1.0) } else { basis },
        |vb| (vb.width, vb.height),
    );
    Some((xf, sub_basis))
}

fn pattern_tile_rect(pat: &SvgPattern, bbox: Rect, basis: (f32, f32)) -> (f32, f32, f32, f32) {
    let (x, y) = (pat.x.unwrap_or(SvgLen::Px(0.0)), pat.y.unwrap_or(SvgLen::Px(0.0)));
    let (w, h) = (pat.width.unwrap_or(SvgLen::Px(0.0)), pat.height.unwrap_or(SvgLen::Px(0.0)));
    match pat.units {
        SvgUnits::ObjectBoundingBox => (
            bbox.x + x.resolve(1.0) * bbox.width, bbox.y + y.resolve(1.0) * bbox.height,
            w.resolve(1.0) * bbox.width, h.resolve(1.0) * bbox.height,
        ),
        SvgUnits::UserSpaceOnUse => (x.resolve(basis.0), y.resolve(basis.1), w.resolve(basis.0), h.resolve(basis.1)),
    }
}

fn apply_clip_style(style: &mut SvgStyle) {
    style.fill = Some(SvgPaint::Color(1.0, 1.0, 1.0, 1.0));
    style.fill_opacity = 1.0;
    style.fill_rule = style.clip_rule;
    style.stroke = Some(SvgPaint::None);
    style.opacity = 1.0;
}

fn apply_clip_fill(node: &mut SvgSceneNode) {
    apply_clip_style(&mut node.style);
    match &mut node.kind {
        SvgSceneKind::Group(kids) => for k in kids { apply_clip_fill(k); },
        SvgSceneKind::Text { spans, .. } => for s in spans { apply_clip_style(&mut s.style); },
        _ => {}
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
