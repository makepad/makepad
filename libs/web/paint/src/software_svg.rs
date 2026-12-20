#![forbid(unsafe_code)]
//! Pure-Rust software SVG 2 scene traversal over `makepad_svg::SvgDocument` with `SvgBudget`
//! cycle/Billion-Laughs protection carried through every sub-`Raster`.

use makepad_web_layout::svg::{node_web_transform, visit_text_runs};
use super::software_svg_filter::css_filter_op_to_ops;
use super::software_svg_geom::{
    build_gradient_shader, color_from_f32, premul_f32, raster_subpaths, resolve_rect_radii,
    sample_premul, solid_paint, subpaths_bbox_rect, PaintShader,
};
use super::software_svg_mask::{parse_svg_mask_ref, svg_mask_is_effective};
use super::{
    intersect, pixel_bounds, premul, scale, AhemTextMeasurer, Clip, Layer, Px, Raster,
    RgbaFramebuffer, RoundedClip, SoftwareResources, Space, IDENTITY, MAX_RASTER_DIM,
};
use makepad_svg::document::{
    PaintLayer, PaintOrder, SvgDocument, SvgPaint, SvgSceneKind, SvgSceneNode, SvgStyle, ViewBox,
};
use makepad_svg::geometry::{
    dash_subpaths, ellipse_to_path, expand_stroke_outline, flatten_path, rect_to_path, Polyline,
};
use makepad_svg::path::{FillRule, VectorPath};
use makepad_svg::resolve::{instantiate_use, node_local_bbox, BboxCache, SvgBudget};
use makepad_svg::values::{viewbox_matrix, LenContext, PreserveAspectRatio, SvgClipSpec, SvgLen};
use makepad_web_css::{map_point, mul_affine};
use makepad_web_types::{
    ellipse_mask, BorderRadii, FilterOp, Point, Rect, Size, SvgHandle, TextMeasurer,
};
use std::sync::Arc;

#[path = "software_svg_foreign.rs"]
mod foreign;

const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;
const MAX_FLATTEN_VERTS: usize = 262_144;

/// A parsed SVG 2 document ready for deterministic software rasterization (backed by `makepad_svg`).
#[derive(Clone, Debug, Default)]
pub struct SvgPicture {
    pub doc: Arc<SvgDocument>,
}

impl SvgPicture {
    /// Parses SVG XML markup into an [`SvgPicture`] using spec-conforming web defaults.
    pub fn parse(source: &str) -> Option<Self> {
        let doc = makepad_svg::parse_svg_with(source, &makepad_svg::SvgParseOptions::web()).ok()?;
        Some(Self { doc: Arc::new(doc) })
    }

    /// Wraps an already-parsed shared [`SvgDocument`] without re-parsing or cloning.
    pub fn from_doc(doc: Arc<SvgDocument>) -> Self {
        Self { doc }
    }
}

/// Rasterizes an `Arc<SvgDocument>` onto a transparent `width x height` RGBA8 framebuffer
/// using `AhemTextMeasurer` for deterministic standalone rendering.
pub fn rasterize_svg_document(doc: &Arc<SvgDocument>, width: u32, height: u32, is_inline: bool) -> RgbaFramebuffer {
    rasterize_svg_document_with_measurer(doc, width, height, is_inline, &mut AhemTextMeasurer)
}

/// Like [`rasterize_svg_document`], measuring `<text>`/`<tspan>` runs with `measurer`.
pub fn rasterize_svg_document_with_measurer(
    doc: &Arc<SvgDocument>,
    width: u32,
    height: u32,
    is_inline: bool,
    measurer: &mut dyn TextMeasurer,
) -> RgbaFramebuffer {
    let w = width.clamp(1, MAX_RASTER_DIM) as i32;
    let h = height.clamp(1, MAX_RASTER_DIM) as i32;
    let bounds = [0, 0, w, h];
    let res = SoftwareResources::default();
    let mut r = Raster {
        layers: vec![Layer::new(bounds, [0.0; 4], 1.0)],
        backdrop_hosts: Vec::new(), inline_svg: None,
        transform: IDENTITY,
        clip: Clip { bounds, shapes: Vec::new() },
        frames: Vec::new(),
        hidden: 0,
        res: &res,
        pixelated: false,
    };
    let mut budget = SvgBudget::default();
    r.render_svg_viewport(doc, Rect::new(0.0, 0.0, w as f32, h as f32), is_inline, &mut budget, measurer);
    let mut fb = RgbaFramebuffer {
        width: w as u32,
        height: h as u32,
        rgba: Vec::with_capacity(w as usize * h as usize * 4),
    };
    for p in &r.layers[0].px {
        let a = p[3].clamp(0.0, 1.0);
        let to8 = |v: f32| if a > 0.0 { ((v / a).clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
        fb.rgba.extend_from_slice(&[to8(p[0]), to8(p[1]), to8(p[2]), (a * 255.0).round() as u8]);
    }
    fb
}

pub(super) fn vb_affine(vb: &ViewBox, dst_w: f32, dst_h: f32, par: PreserveAspectRatio) -> Option<[f32; 6]> {
    if !(vb.width > 0.0 && vb.height > 0.0 && vb.width.is_finite() && vb.height.is_finite()) {
        return None;
    }
    Some(viewbox_matrix(vb, dst_w, dst_h, par).to_array())
}

pub(super) fn rect_from_bbox4(b: [f32; 4]) -> Rect {
    Rect::new(b[0], b[1], (b[2] - b[0]).max(0.0), (b[3] - b[1]).max(0.0))
}

impl Raster<'_> {
    pub(super) fn draw_svg(&mut self, rect: Rect, handle: SvgHandle) {
        if self.hidden > 0 || rect.width <= 0.0 || rect.height <= 0.0 { return; }
        let Some(pic) = self.res.svgs.get(&handle).cloned() else { return };
        let is_inline = (handle.0 & INLINE_SVG_HANDLE_BIT) != 0;
        let (mut budget, mut measurer) = (SvgBudget::default(), self.res.text_measurer());
        let saved = std::mem::replace(&mut self.inline_svg, is_inline.then_some(handle));
        self.render_svg_viewport(&pic.doc, rect, is_inline, &mut budget, &mut measurer);
        self.inline_svg = saved;
    }

    pub(super) fn fill_svg(&mut self, rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, handle: SvgHandle) {
        if self.hidden > 0 || rect.width <= 0.0 || rect.height <= 0.0 || tile.width <= 0.0 || tile.height <= 0.0 {
            return;
        }
        let Some(pic) = self.res.svgs.get(&handle).cloned() else { return };
        let (mut budget, mut measurer) = (SvgBudget::default(), self.res.text_measurer());
        self.fill_svg_document(rect, radii, tile, pitch, &pic.doc, &mut budget, &mut measurer);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn fill_svg_document(&mut self, rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size,
        doc: &SvgDocument, budget: &mut SvgBudget, measurer: &mut dyn TextMeasurer) {
        let Some(sp) = self.space() else { return };
        if pitch.width <= 0.0 && pitch.height <= 0.0 {
            let saved_clip = self.clip.clone();
            let bounds = pixel_bounds(sp.snapped(rect).unwrap_or_else(|| sp.device_rect(rect)), 0.0);
            self.clip.bounds = intersect(self.clip.bounds, bounds);
            if !sp.axis || radii != BorderRadii::ZERO {
                self.clip.shapes.push(RoundedClip { space: sp, rect, radii });
            }
            self.render_svg_viewport(doc, tile, false, budget, measurer);
            self.clip = saved_clip;
            return;
        }
        let tw = (tile.width * sp.scale).round().clamp(1.0, MAX_RASTER_DIM as f32) as i32;
        let th = (tile.height * sp.scale).round().clamp(1.0, MAX_RASTER_DIM as f32) as i32;
        let tile_px = self.rasterize_svg_tile(doc, tile.width, tile.height, tw, th, budget, measurer);
        self.fill_tiled(rect, radii, tile, pitch, |u, size| {
            sample_premul(&tile_px, tw as u32, th as u32, u, size)
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_svg_tile(
        &self,
        doc: &SvgDocument,
        w: f32,
        h: f32,
        pw: i32,
        ph: i32,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) -> Vec<Px> {
        let bounds = [0, 0, pw, ph];
        let mut sub = Raster {
            layers: vec![Layer::new(bounds, [0.0; 4], 1.0)],
            backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: [pw as f32 / w, 0.0, 0.0, ph as f32 / h, 0.0, 0.0],
            clip: Clip { bounds, shapes: Vec::new() },
            frames: Vec::new(),
            hidden: 0,
            res: self.res, pixelated: self.pixelated,
        };
        sub.render_svg_viewport(doc, Rect::new(0.0, 0.0, w, h), false, budget, measurer);
        sub.layers.pop().map_or_else(Vec::new, |l| l.px)
    }

    pub(super) fn render_svg_viewport(
        &mut self,
        doc: &SvgDocument,
        rect: Rect,
        is_inline: bool,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) {
        let Some(sp) = self.space() else { return };
        let rect = sp.snapped_local(rect);
        if rect.width <= 0.0 || rect.height <= 0.0 { return; }
        let (saved_clip, saved_xf) = (self.clip.clone(), self.transform);
        let (clip_x, clip_y) = if !is_inline { (true, true) } else { (!doc.overflow_x_visible, !doc.overflow_y_visible) };
        if clip_x || clip_y {
            let mut cr = rect;
            if !clip_x { (cr.x, cr.width) = (rect.x.min(0.0) - 65536.0, rect.width + 131072.0); }
            if !clip_y { (cr.y, cr.height) = (rect.y.min(0.0) - 65536.0, rect.height + 131072.0); }
            let bounds = pixel_bounds(sp.snapped(cr).unwrap_or_else(|| sp.device_rect(cr)), 0.0);
            self.clip.bounds = intersect(self.clip.bounds, bounds);
            if !sp.axis {
                self.clip.shapes.push(RoundedClip { space: sp, rect: cr, radii: BorderRadii::ZERO });
            }
        }
        let root_outer_clip = if !doc.root_filter.is_empty() && !is_inline {
            let domain = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
            Some(self.open_layer(domain))
        } else {
            None
        };
        if !is_inline {
            if let Some(bg) = doc.root_background {
                self.fill(rect, BorderRadii::ZERO, color_from_f32(bg));
            }
        }
        let place = [1.0, 0.0, 0.0, 1.0, rect.x, rect.y];
        let implicit_vb = if !is_inline && doc.viewbox.is_none() {
            match (doc.width_len, doc.height_len) {
                (Some(SvgLen::Px(w)), Some(SvgLen::Px(h))) if w > 0.0 && h > 0.0 => {
                    Some((ViewBox { x: 0.0, y: 0.0, width: w, height: h }, PreserveAspectRatio::None))
                }
                _ => None,
            }
        } else {
            None
        };
        let (vb_xf, basis) = match doc.viewbox.map(|vb| (vb, doc.preserve_aspect_ratio)).or(implicit_vb) {
            Some((vb, par)) => match vb_affine(&vb, rect.width, rect.height, par) {
                Some(m) => (m, (vb.width, vb.height)),
                None => {
                    if let Some(oc) = root_outer_clip { self.layers.pop(); self.clip = oc; }
                    (self.clip, self.transform) = (saved_clip, saved_xf);
                    return;
                }
            },
            None => (IDENTITY, (rect.width, rect.height)),
        };
        self.transform = mul_affine(saved_xf, mul_affine(mul_affine(place, vb_xf), doc.root_transform.to_array()));
        let mut bbox_cache = BboxCache::default();
        for node in &doc.nodes {
            self.render_svg_node(doc, node, basis, budget, &mut bbox_cache, measurer);
        }
        if let Some(oc) = root_outer_clip {
            let content = self.layers.pop().expect("svg root filter layer");
            self.clip = oc;
            let target = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
            let filtered = self.apply_svg_filters(
                doc, &doc.root_filter, Rect::new(0.0, 0.0, basis.0, basis.1), basis,
                (0.0, 0.0, 0.0, 1.0), content, false, target, budget, measurer,
            );
            self.composite_svg_layer(filtered, 1., None, None);
        }
        (self.transform, self.clip) = (saved_xf, saved_clip);
    }

    fn composite_svg_layer(&mut self, mut content: Layer, alpha: f32, clip: Option<&[f32]>, mask: Option<&[f32]>) {
        if self.hidden > 0 || content.px.is_empty() { return; }
        if clip.is_none() && mask.is_none() && self.clip.shapes.is_empty()
            && intersect(self.clip.bounds, content.bounds) == content.bounds {
            // The layer is already in device pixels. An opaque replacement
            // can transfer its storage. Other layers use integer compositing.
            let dst = self.layers.last_mut().expect("svg parent");
            if alpha == 1. && dst.bounds == content.bounds && content.px.iter().all(|p| p[3] == 1.) {
                dst.px = content.px;
            } else {
                content.alpha = alpha;
                self.layers.push(content);
                self.composite_top();
            }
            return;
        }
        let [lx, ly, lr, _] = content.bounds;
        let stride = (lr - lx) as usize;
        self.blit(content.bounds, &|x, y| {
            let idx = (y.floor() as i32 - ly) as usize * stride + (x.floor() as i32 - lx) as usize;
            let mut p = scale(content.px[idx], alpha);
            if let Some(cm) = clip { p = scale(p, cm[idx]); }
            if let Some(mc) = mask { p = scale(p, mc.get(idx).copied().unwrap_or(0.0).clamp(0.0, 1.0)); }
            p
        });
    }

    pub(super) fn render_svg_node(
        &mut self,
        doc: &SvgDocument,
        node: &SvgSceneNode,
        basis: (f32, f32),
        budget: &mut SvgBudget,
        bbox_cache: &mut BboxCache,
        measurer: &mut dyn TextMeasurer,
    ) {
        if !budget.enter_node()
            || node.style.display_none
            || node.style.opacity <= 0.0
            || is_empty_svg_shape(node, basis)
        {
            return;
        }
        let saved_xf = self.transform;
        let node_xf = node_web_transform(doc, node, basis, budget, bbox_cache);
        self.transform = mul_affine(self.transform, node_xf);

        let has_filter = !node.style.filter_steps.is_empty();
        let needs_opacity = node.style.opacity < 1.0;
        let has_clip = node.style.clip_path.is_some();
        let has_backdrop = !node.style.backdrop_filter_steps.is_empty();
        let mask_spec = node.style.mask.as_ref().and_then(parse_svg_mask_ref);
        // Fragment URLs of inline elements share the HTML document's SVG definitions.
        // Look up that table only for this exact inline source, including across nested draws.
        let page_defs = self.inline_svg.filter(|_| has_filter || has_clip || mask_spec.is_some())
            .and_then(|id| self.res.svgs.get(&id))
            .filter(|p| std::ptr::eq(p.doc.as_ref(), doc))
            .and_then(|_| self.res.svgs.get(&SvgHandle::DOC_DEFS));
        let effect_doc = page_defs.map_or(doc, |p| p.doc.as_ref());
        let has_mask = mask_spec.as_ref().is_some_and(|spec| svg_mask_is_effective(effect_doc, spec));
        let needs_layer = needs_opacity || has_clip || has_filter || has_mask;
        let bbox = if needs_layer || has_backdrop {
            node_local_bbox(doc, node, basis, budget, bbox_cache)
                .map_or(Rect::new(0.0, 0.0, basis.0, basis.1), rect_from_bbox4)
        } else {
            Rect::ZERO
        };

        if has_backdrop && node.style.visible {
            let ops: Vec<FilterOp> = node.style.backdrop_filter_steps.iter().filter_map(|s| match s {
                makepad_svg::filter::SvgFilterStep::Css { op, .. } => Some(css_filter_op_to_ops(*op)),
                _ => None,
            }).flatten().collect();
            if !ops.is_empty() {
                if needs_opacity {
                    let d = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
                    self.backdrop_hosts.push(Some(self.layers.len() - 1));
                    let oc = self.open_layer(d);
                    self.backdrop(bbox, BorderRadii::ZERO, &ops);
                    self.backdrop_hosts.pop();
                    let b_layer = self.layers.pop().expect("svg backdrop layer");
                    self.clip = oc;
                    self.composite_svg_layer(b_layer, node.style.opacity, None, None);
                } else {
                    self.backdrop(bbox, BorderRadii::ZERO, &ops);
                }
            }
        }

        let saved_clip = if needs_layer {
            let clip_domain = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
            let domain = if has_filter {
                self.svg_filter_capture_domain(effect_doc, &node.style.filter_steps, bbox, basis, clip_domain)
            } else {
                clip_domain
            };
            Some(self.open_layer(domain))
        } else {
            None
        };

        self.render_svg_kind(doc, node, basis, budget, bbox_cache, measurer);

        if let Some(outer_clip) = saved_clip {
            let mut content = self.layers.pop().expect("svg effect layer");
            self.clip = outer_clip;
            if has_filter {
                let target = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
                content = self.apply_svg_filters(
                    effect_doc, &node.style.filter_steps, bbox, basis, node.style.color,
                    content, false, target, budget, measurer,
                );
            }
            if !content.px.is_empty() {
                let clip_mask = node.style.clip_path.as_ref().and_then(|spec| match spec {
                    SvgClipSpec::Url(id) => effect_doc.defs.clip_paths.get(id).or_else(|| doc.defs.clip_paths.get(id))
                        .map(|cp| self.rasterize_svg_clip(effect_doc, cp, bbox, basis, content.bounds, budget, measurer)),
                    SvgClipSpec::Shape { shape, box_kind } => {
                        Some(self.rasterize_basic_clip(doc, shape, *box_kind, node, bbox, basis, content.bounds, budget, bbox_cache))
                    }
                });
                let mask_cov = if has_mask {
                    mask_spec.as_ref().map(|spec| {
                        self.rasterize_svg_mask_spec(effect_doc, spec, node, bbox, basis, content.bounds, budget, bbox_cache, measurer)
                    })
                } else {
                    None
                };
                self.composite_svg_layer(content, node.style.opacity, clip_mask.as_deref(), mask_cov.as_deref());
            }
        }
        self.transform = saved_xf;
    }

    fn render_svg_kind(
        &mut self,
        doc: &SvgDocument,
        node: &SvgSceneNode,
        basis: (f32, f32),
        budget: &mut SvgBudget,
        bbox_cache: &mut BboxCache,
        measurer: &mut dyn TextMeasurer,
    ) {
        let (vw, vh) = basis;
        let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
        let ctx = |b: f32| LenContext { basis: b, font_size: node.style.font_size, root_font_size: 16.0 };
        match &node.kind {
            SvgSceneKind::Group(children) => {
                for c in children { self.render_svg_node(doc, c, basis, budget, bbox_cache, measurer); }
            }
            SvgSceneKind::NestedSvg {
                x, y, width, height, viewbox, preserve_aspect_ratio,
                overflow_x_visible, overflow_y_visible, children,
            } => {
                let r = Rect::new(
                    x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)),
                    width.map_or(vw, |l| l.resolve_ctx(ctx(vw))), height.map_or(vh, |l| l.resolve_ctx(ctx(vh))),
                );
                if r.width <= 0.0 || r.height <= 0.0 { return; }
                let (saved_clip, saved_xf) = (self.clip.clone(), self.transform);
                if !*overflow_x_visible || !*overflow_y_visible {
                    if let Some(sp) = self.space() {
                        let mut cr = r;
                        if *overflow_x_visible { (cr.x, cr.width) = (r.x.min(0.0) - 65536.0, r.width + 131072.0); }
                        if *overflow_y_visible { (cr.y, cr.height) = (r.y.min(0.0) - 65536.0, r.height + 131072.0); }
                        let b = pixel_bounds(sp.snapped(cr).unwrap_or_else(|| sp.device_rect(cr)), 0.0);
                        self.clip.bounds = intersect(self.clip.bounds, b);
                        if !sp.axis {
                            self.clip.shapes.push(RoundedClip { space: sp, rect: cr, radii: BorderRadii::ZERO });
                        }
                    }
                }
                let place = [1.0, 0.0, 0.0, 1.0, r.x, r.y];
                let (vb_xf, sub_basis) = match viewbox {
                    Some(vb) => match vb_affine(vb, r.width, r.height, *preserve_aspect_ratio) {
                        Some(m) => (m, (vb.width, vb.height)),
                        None => { (self.clip, self.transform) = (saved_clip, saved_xf); return; }
                    },
                    None => (IDENTITY, (r.width, r.height)),
                };
                self.transform = mul_affine(saved_xf, mul_affine(place, vb_xf));
                for c in children { self.render_svg_node(doc, c, sub_basis, budget, bbox_cache, measurer); }
                (self.transform, self.clip) = (saved_xf, saved_clip);
            }
            SvgSceneKind::Use { href, x, y, width, height } => {
                if href.is_empty() || budget.active_ids.iter().any(|s| s == href) { return; }
                let (tx, ty) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
                let saved_xf = self.transform;
                self.transform = mul_affine(self.transform, [1.0, 0.0, 0.0, 1.0, tx, ty]);
                let mut child_basis = basis;
                if let Some(sym) = doc.defs.symbols.get(href) {
                    let (w, h) = (width.map_or(vw, |l| l.resolve_ctx(ctx(vw))), height.map_or(vh, |l| l.resolve_ctx(ctx(vh))));
                    if !(w > 0.0 && h > 0.0) { self.transform = saved_xf; return; }
                    if let Some(ref vb) = sym.viewbox {
                        let Some(m) = vb_affine(vb, w, h, sym.preserve_aspect_ratio) else {
                            self.transform = saved_xf;
                            return;
                        };
                        self.transform = mul_affine(self.transform, m);
                        child_basis = (vb.width, vb.height);
                    } else {
                        child_basis = (w, h);
                    }
                }
                if let Some(inst) = instantiate_use(doc, href, &node.style, child_basis, budget) {
                    if budget.push_ref(href) {
                        let mut sub_cache = BboxCache::default();
                        for c in &inst { self.render_svg_node(doc, c, child_basis, budget, &mut sub_cache, measurer); }
                        budget.pop_ref();
                    }
                }
                self.transform = saved_xf;
            }
            SvgSceneKind::Rect { x, y, width, height, rx, ry } => {
                if !node.style.visible { return; }
                let (rx0, ry0) = (x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)));
                let (rw, rh) = (width.resolve_ctx(ctx(vw)), height.resolve_ctx(ctx(vh)));
                if rw <= 0.0 || rh <= 0.0 { return; }
                let (crx, cry) = resolve_rect_radii(*rx, *ry, rw, rh, ctx(vw), ctx(vh));
                if !has_visible_stroke(&node.style, ctx(diag)) && (crx - cry).abs() <= 1e-4 {
                    if let Some(c) = solid_paint(&node.style.fill, node.style.color, node.style.fill_opacity) {
                        self.fill(Rect::new(rx0, ry0, rw, rh), BorderRadii::all(crx), c);
                        return;
                    }
                }
                let path = rect_to_path(rx0, ry0, rw, rh, crx, cry);
                self.paint_svg_path(doc, &path, &node.style, basis, true, budget, measurer);
            }
            SvgSceneKind::Circle { cx, cy, r } => {
                if !node.style.visible { return; }
                let (cx, cy, r) = (cx.resolve_ctx(ctx(vw)), cy.resolve_ctx(ctx(vh)), r.resolve_ctx(ctx(diag)));
                if r <= 0.0 { return; }
                if !has_visible_stroke(&node.style, ctx(diag)) {
                    if let Some(c) = solid_paint(&node.style.fill, node.style.color, node.style.fill_opacity) {
                        self.fill(Rect::new(cx - r, cy - r, 2.0 * r, 2.0 * r), BorderRadii::all(r), c);
                        return;
                    }
                }
                let path = ellipse_to_path(cx, cy, r, r);
                self.paint_svg_path(doc, &path, &node.style, basis, true, budget, measurer);
            }
            SvgSceneKind::Ellipse { cx, cy, rx, ry } => {
                if !node.style.visible { return; }
                let (cx, cy) = (cx.resolve_ctx(ctx(vw)), cy.resolve_ctx(ctx(vh)));
                let (rx, ry) = (rx.resolve_ctx(ctx(vw)), ry.resolve_ctx(ctx(vh)));
                if rx <= 0.0 || ry <= 0.0 { return; }
                if !has_visible_stroke(&node.style, ctx(diag)) {
                    if let Some(c) = solid_paint(&node.style.fill, node.style.color, node.style.fill_opacity) {
                        if (rx - ry).abs() <= 1e-4 {
                            self.fill(Rect::new(cx - rx, cy - ry, 2.0 * rx, 2.0 * ry), BorderRadii::all(rx), c);
                            return;
                        }
                        if let Some(sp) = self.space() {
                            let bounds = intersect(self.clip.bounds, self.layers.last().expect("layer").domain);
                            let mask = ellipse_mask(bounds, sp.m, Point::new(cx, cy), Size::new(rx, ry));
                            let px = premul(c);
                            self.blit(mask.bounds, &|x, y| scale(px, mask.coverage(x, y)));
                            return;
                        }
                    }
                }
                let path = ellipse_to_path(cx, cy, rx, ry);
                self.paint_svg_path(doc, &path, &node.style, basis, true, budget, measurer);
            }
            SvgSceneKind::Line { x1, y1, x2, y2 } => {
                if !node.style.visible { return; }
                let mut p = VectorPath::new();
                p.move_to(x1.resolve_ctx(ctx(vw)), y1.resolve_ctx(ctx(vh)));
                p.line_to(x2.resolve_ctx(ctx(vw)), y2.resolve_ctx(ctx(vh)));
                self.paint_svg_path(doc, &p, &node.style, basis, false, budget, measurer);
            }
            SvgSceneKind::Polyline { points } | SvgSceneKind::Polygon { points } => {
                if !node.style.visible || points.is_empty() { return; }
                let mut p = VectorPath::new();
                p.move_to(points[0].0, points[0].1);
                for &(px, py) in &points[1..] { p.line_to(px, py); }
                if matches!(node.kind, SvgSceneKind::Polygon { .. }) { p.close(); }
                self.paint_svg_path(doc, &p, &node.style, basis, true, budget, measurer);
            }
            SvgSceneKind::Path { path } => {
                if !node.style.visible || path.cmds.is_empty() { return; }
                self.paint_svg_path(doc, path, &node.style, basis, true, budget, measurer);
            }
            SvgSceneKind::Text { spans, .. } if node.style.visible => {
                // Both run measurement and outline lookup use the same default family.
                let mut text = std::borrow::Cow::Borrowed(node);
                if !self.res.fonts.is_empty() && (node.style.font_families.is_empty()
                    || spans.iter().any(|span| span.style.font_families.is_empty())) {
                    let text = text.to_mut();
                    if text.style.font_families.is_empty() { text.style.font_families.push("sans-serif".into()); }
                    if let SvgSceneKind::Text { spans, .. } = &mut text.kind {
                        for span in spans {
                            if span.style.font_families.is_empty() { span.style.font_families.push("sans-serif".into()); }
                        }
                    }
                }
                visit_text_runs(&text, basis, measurer, |_, rect, text, font, style| {
                    if !style.visible { return; }
                    if let Some(color) = solid_paint(&style.fill, style.color, style.fill_opacity) {
                        self.text(Point::new(rect.x, rect.y), f32::INFINITY, text, font, color, Default::default());
                    }
                });
            }
            SvgSceneKind::Text { .. } => {}
            SvgSceneKind::ForeignObject { x, y, width, height, markup, overflow_visible } => {
                if node.style.visible {
                    let r = Rect::new(x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)), width.resolve_ctx(ctx(vw)), height.resolve_ctx(ctx(vh)));
                    self.draw_foreign_object(r, markup, &doc.style_css, !*overflow_visible, measurer);
                }
            }
            SvgSceneKind::Image { href, x, y, width, height, preserve_aspect_ratio } => {
                if node.style.visible {
                    let r = Rect::new(x.resolve_ctx(ctx(vw)), y.resolve_ctx(ctx(vh)), width.resolve_ctx(ctx(vw)), height.resolve_ctx(ctx(vh)));
                    self.draw_svg_image(r, href, *preserve_aspect_ratio, budget, measurer);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_svg_path(
        &mut self,
        doc: &SvgDocument,
        path: &VectorPath,
        style: &SvgStyle,
        basis: (f32, f32),
        can_fill: bool,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) {
        let Some(sp) = self.space() else { return };
        let tol = (0.15 / sp.scale.max(0.01)).clamp(0.01, 1.0);
        let subpaths = flatten_path(path, tol, MAX_FLATTEN_VERTS);
        if subpaths.is_empty() { return; }
        let bbox = subpaths_bbox_rect(&subpaths);
        let diag = basis.0.hypot(basis.1) * std::f32::consts::FRAC_1_SQRT_2;
        let len_ctx = LenContext { basis: diag, font_size: style.font_size, root_font_size: 16.0 };
        let layers = match style.paint_order {
            PaintOrder::Normal => [PaintLayer::Fill, PaintLayer::Stroke, PaintLayer::Markers],
            PaintOrder::Custom(order) => order,
        };
        for layer in layers {
            match layer {
                PaintLayer::Fill if can_fill && style.fill_opacity > 0.0 => {
                    if let Some(ref fill) = style.fill {
                        if !matches!(fill, SvgPaint::None) {
                            let even_odd = matches!(style.fill_rule, FillRule::EvenOdd);
                            self.fill_with_paint(
                                doc, &subpaths, even_odd, fill, style.fill_fallback,
                                style.color, style.fill_opacity, bbox, basis, sp, sp, budget, measurer,
                            );
                        }
                    }
                }
                PaintLayer::Stroke => {
                    let sw = style.stroke_width_len.resolve_ctx(len_ctx);
                    if sw > 0.0 && style.stroke_opacity > 0.0 {
                        if let Some(ref stroke) = style.stroke {
                            if !matches!(stroke, SvgPaint::None) {
                                let dash_lens: Vec<f32> = style.stroke_dasharray_lens.iter().map(|l| l.resolve_ctx(len_ctx).max(0.0)).collect();
                                let has_dash = dash_lens.iter().sum::<f32>() > 0.0;
                                let dash_off = style.stroke_dashoffset_len.resolve_ctx(len_ctx);
                                let dev_subs;
                                let (src_base, geom_sp) = if style.non_scaling_stroke {
                                    dev_subs = subpaths.iter().map(|s| Polyline {
                                        pts: s.pts.iter().map(|&p| { let q = map_point(sp.m, Point::new(p[0], p[1])); [q.x, q.y] }).collect(),
                                        closed: s.closed,
                                    }).collect::<Vec<_>>();
                                    let Some(id_sp) = Space::new(IDENTITY) else { continue };
                                    (&dev_subs[..], id_sp)
                                } else {
                                    (&subpaths[..], sp)
                                };
                                let dashed = has_dash.then(|| dash_subpaths(src_base, &dash_lens, dash_off));
                                let outline = expand_stroke_outline(
                                    dashed.as_deref().unwrap_or(src_base), sw * 0.5,
                                    style.stroke_linecap, style.stroke_linejoin, style.stroke_miterlimit,
                                );
                                if !outline.is_empty() {
                                    // `geom_sp` is device space for non-scaling-stroke, while `sp` stays local for gradients/patterns.
                                    self.fill_with_paint(
                                        doc, &outline, false, stroke, style.stroke_fallback,
                                        style.color, style.stroke_opacity, bbox, basis, geom_sp, sp, budget, measurer,
                                    );
                                }
                            }
                        }
                    }
                }
                PaintLayer::Fill | PaintLayer::Markers => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_with_paint(
        &mut self,
        doc: &SvgDocument,
        subpaths: &[Polyline],
        even_odd: bool,
        paint: &SvgPaint,
        fallback: Option<(f32, f32, f32, f32)>,
        current_color: (f32, f32, f32, f32),
        opacity: f32,
        bbox: Rect,
        basis: (f32, f32),
        geom_sp: Space,
        paint_sp: Space,
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) {
        if let SvgPaint::GradientRef(id) = paint {
            if let Some(pat) = doc.defs.patterns.get(id) {
                if self.fill_pattern_direct(doc, pat, subpaths, even_odd, opacity, bbox, basis, geom_sp, paint_sp, budget, measurer) {
                    return;
                }
                if let Some(sh) = self.build_pattern_shader(doc, pat, opacity, bbox, basis, paint_sp, budget, measurer) {
                    raster_subpaths(self, subpaths, even_odd, &sh, geom_sp);
                    return;
                }
            }
            if let Some(g) = doc.defs.gradients.get(id) {
                if let Some(sh) = build_gradient_shader(g, opacity, bbox, basis, paint_sp) {
                    raster_subpaths(self, subpaths, even_odd, &sh, geom_sp);
                    return;
                }
            }
            if let Some(c) = fallback {
                raster_subpaths(self, subpaths, even_odd, &PaintShader::Solid(premul_f32(c, opacity)), geom_sp);
            }
            return;
        }
        let shader = match paint {
            SvgPaint::Color(r, g, b, a) => PaintShader::Solid(premul_f32((*r, *g, *b, *a), opacity)),
            SvgPaint::CurrentColor => PaintShader::Solid(premul_f32(current_color, opacity)),
            _ => return,
        };
        raster_subpaths(self, subpaths, even_odd, &shader, geom_sp);
    }
}

fn has_visible_stroke(style: &SvgStyle, ctx: LenContext) -> bool {
    style.stroke.as_ref().is_some_and(|p| !matches!(p, SvgPaint::None))
        && style.stroke_width_len.resolve_ctx(ctx) > 0.0
        && style.stroke_opacity > 0.0
}

fn is_empty_svg_shape(node: &SvgSceneNode, basis: (f32, f32)) -> bool {
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;
    let ctx = |b: f32| LenContext { basis: b, font_size: node.style.font_size, root_font_size: 16.0 };
    match &node.kind {
        SvgSceneKind::Rect { width, height, .. } | SvgSceneKind::Image { width, height, .. } => {
            width.resolve_ctx(ctx(vw)) <= 0.0 || height.resolve_ctx(ctx(vh)) <= 0.0
        }
        SvgSceneKind::Circle { r, .. } => r.resolve_ctx(ctx(diag)) <= 0.0,
        SvgSceneKind::Ellipse { rx, ry, .. } => rx.resolve_ctx(ctx(vw)) <= 0.0 || ry.resolve_ctx(ctx(vh)) <= 0.0,
        SvgSceneKind::Path { path } => path.cmds.is_empty(),
        SvgSceneKind::Polyline { points } | SvgSceneKind::Polygon { points } => points.is_empty(),
        _ => false,
    }
}
