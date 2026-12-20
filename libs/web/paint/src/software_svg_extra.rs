#![forbid(unsafe_code)]
//! Clip paths, `<pattern>` tiling, and masks for software SVG.

use super::software_svg::{rect_from_bbox4, vb_affine};
use super::software_svg_geom::{raster_subpaths_mask, PaintShader};
use super::{intersect, pixel_bounds, Clip, Layer, Raster, RoundedClip, Space, IDENTITY};
use makepad_svg::document::{
    SvgClipPath, SvgDocument, SvgPaint, SvgPattern, SvgSceneKind, SvgSceneNode,
    SvgStyle,
};
use makepad_svg::geometry::Polyline;
use makepad_svg::resolve::{instantiate_use, node_stroke_bbox, BboxCache, SvgBudget};
use makepad_svg::transform::{SvgTransformOp, TransformBox};
use makepad_svg::values::{LenContext, ShapeRadius, SvgBasicShape, SvgLen, SvgUnits};
use makepad_web_css::{invert_affine, map_point, mul_affine};
use makepad_web_types::{
    ellipse_mask, polygon_mask, BorderRadii, Point, Rect, Size, TextMeasurer,
};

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
        if !budget.push_ref(&key) {
            // A circular clip reference is invalid, so it leaves its caller's
            // silhouette intact. Resource exhaustion still produces no coverage.
            if budget.active_ids.contains(&key) { cov.fill(1.0); }
            return cov;
        }
        let user_xf = mul_affine(self.transform, cp.transform.to_array());
        // SVG 2 §8.11 changes the coordinate system, but percentages inside
        // the clip still resolve against the current SVG viewport.
        let cp_xf = match cp.units {
            SvgUnits::ObjectBoundingBox => mul_affine(user_xf, [bbox.width, 0.0, 0.0, bbox.height, bbox.x, bbox.y]),
            SvgUnits::UserSpaceOnUse => user_xf,
        };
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
            // CSS Masking §6.1 only admits silhouettes of shapes and text,
            // either directly or through one use reference.
            let mut white = match &child.kind {
                SvgSceneKind::Use { href, x, y, .. } => {
                    if !doc.defs.nodes_by_id.get(href).is_some_and(|n| clip_graphic(&n.scene.kind)) { continue; }
                    let Some(nodes) = instantiate_use(doc, href, &child.style, basis, budget) else { continue };
                    let mut group = child.clone();
                    group.kind = SvgSceneKind::Group(nodes);
                    let offset = |v: SvgLen, basis| SvgLen::Px(v.resolve_ctx(LenContext {
                        basis, font_size: child.style.font_size, root_font_size: 16.0,
                    }));
                    group.transform_ops.push(SvgTransformOp::Translate(offset(*x, basis.0), offset(*y, basis.1)));
                    group
                }
                kind if clip_graphic(kind) => child.clone(),
                _ => continue,
            };
            apply_clip_fill(&mut white);
            // The cache keys by address, which the temporary node reuses.
            sub_cache.clear();
            sub.render_svg_node(doc, &white, basis, budget, &mut sub_cache, measurer);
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

fn clip_graphic(kind: &SvgSceneKind) -> bool {
    use SvgSceneKind::*;
    matches!(kind, Path { .. } | Rect { .. } | Circle { .. } | Ellipse { .. } | Line { .. }
        | Polygon { .. } | Polyline { .. } | Text { .. })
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

#[test]
fn clip_paths_resolve_percentages_and_use_only_direct_graphics() {
    let row = |units: &str, content: &str| {
        let svg = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
            <defs><rect id="s" width="2" height="8" fill="none" clip-path="url(#c)"/>
            <clipPath id="c" clipPathUnits="{units}">{content}</clipPath></defs>
            <rect width="8" height="8" clip-path="url(#c)"/></svg>"##);
        let pic = super::SvgPicture::parse(&svg).unwrap();
        let fb = super::rasterize_svg_document(&pic.doc, 8, 8, true);
        (0..8).filter(|x| fb.pixel(*x, 4).a != 0).collect::<Vec<_>>()
    };
    assert_eq!(row("objectBoundingBox", r#"<rect x="3.125%" width="6.25%" height="1"/>"#), [2, 3, 4, 5]);
    assert!(row("userSpaceOnUse", r#"<g><rect width="8" height="8"/></g>"#).is_empty());
    assert_eq!(row("userSpaceOnUse", r##"<use href="#s" x="3"/>"##), [3, 4]);
}
