#![forbid(unsafe_code)]
//! Pure-Rust SVG `<filter>` primitive graph evaluation consuming `makepad_svg::filter`.
//! - Single-parse `DataUrl` filters + `SvgBudget` cycle/recursion guard across `<feImage>` & `data:`.
//! - Delegates morphology (O(W*H) separable deque), Sobel lighting, and turbulence to `software_svg_filter_ops`.

use super::software_fx::{apply_ops, blur};
use super::software_svg_filter_ops::{
    blend_px, composite_px, convert_px, eval_lighting, eval_transfer, eval_turbulence,
    morphology_separable, svg_blend_to_web, union_bounds, FilterBuf,
};
use super::software_svg_geom::{color_from_f32, premul_f32};
use super::{intersect, pixel_bounds, scale, Clip, Layer, Px, Raster, Space};
use crate::effects::filter_ops;
use makepad_svg::document::SvgDocument;
use makepad_svg::filter::{
    decode_data_svg_url, ChanSel, ColorInterp, CompOp, CssFilterOp, EdgeMode, PrimKind,
    SvgFilterDef, SvgFilterStep,
};
use makepad_svg::parse::{parse_svg_with, SvgParseOptions};
use makepad_svg::resolve::{apply_svg_view_fragment, BboxCache, SvgBudget};
use makepad_svg::values::{LenContext, PreserveAspectRatio, SvgLen, SvgUnits};
use makepad_web_css::{mul_affine, Filter};
use makepad_web_types::{FilterOp, Rect, Size, TextMeasurer};
use std::collections::HashMap;

const MAX_FILTER_DIM: i32 = 2048;

pub(crate) fn css_filter_op_to_ops(op: CssFilterOp) -> Vec<FilterOp> {
    let f = match op {
        CssFilterOp::Blur(v) => Filter::Blur(v),
        CssFilterOp::Brightness(v) => Filter::Brightness(v),
        CssFilterOp::Contrast(v) => Filter::Contrast(v),
        CssFilterOp::Grayscale(v) => Filter::Grayscale(v),
        CssFilterOp::Invert(v) => Filter::Invert(v),
        CssFilterOp::Opacity(v) => Filter::Opacity(v),
        CssFilterOp::Saturate(v) => Filter::Saturate(v),
        CssFilterOp::Sepia(v) => Filter::Sepia(v),
        CssFilterOp::HueRotate(v) => Filter::HueRotate(v),
        CssFilterOp::DropShadow { x, y, blur, color } => {
            Filter::DropShadow { x, y, blur, color: color_from_f32(color) }
        }
    };
    filter_ops(&[f])
}

fn clamp_bounds(b: [i32; 4], center: [i32; 4]) -> [i32; 4] {
    let mut out = b;
    if out[2] - out[0] > MAX_FILTER_DIM {
        out[0] = out[0].max(center[0] - MAX_FILTER_DIM / 2);
        out[2] = (out[0] + MAX_FILTER_DIM).min(out[2]);
    }
    if out[3] - out[1] > MAX_FILTER_DIM {
        out[1] = out[1].max(center[1] - MAX_FILTER_DIM / 2);
        out[3] = (out[1] + MAX_FILTER_DIM).min(out[3]);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn rect_in_units(
    units: SvgUnits, x: Option<SvgLen>, y: Option<SvgLen>, w: Option<SvgLen>, h: Option<SvgLen>,
    default: Rect, bbox: Rect, basis: (f32, f32), font_size: f32,
) -> Rect {
    // `em`/`ex` resolve against the `<filter>`'s font size, also as bounding-box fractions.
    let len = |v: SvgLen, b: f32| v.resolve_ctx(LenContext { basis: b, font_size, root_font_size: 16.0 });
    let rx = |l: Option<SvgLen>, def: f32, off: f32, dim: f32, b: f32| match (l, units) {
        (Some(v), SvgUnits::ObjectBoundingBox) => off + len(v, 1.0) * dim,
        (Some(v), SvgUnits::UserSpaceOnUse) => len(v, b),
        (None, _) => def,
    };
    let rs = |l: Option<SvgLen>, def: f32, dim: f32, b: f32| match (l, units) {
        (Some(v), SvgUnits::ObjectBoundingBox) => len(v, 1.0) * dim,
        (Some(v), SvgUnits::UserSpaceOnUse) => len(v, b),
        (None, _) => def,
    };
    Rect::new(
        rx(x, default.x, bbox.x, bbox.width, basis.0),
        rx(y, default.y, bbox.y, bbox.height, basis.1),
        rs(w, default.width, bbox.width, basis.0).max(0.0),
        rs(h, default.height, bbox.height, basis.1).max(0.0),
    )
}

enum ResolvedStep<'a> {
    Css { op: CssFilterOp, tainted: bool },
    Local(&'a SvgFilterDef),
    External { doc: SvgDocument, id: String },
}

impl Raster<'_> {
    /// Computes expanded capture bounds needed so filter inputs outside the clip still feed into the filter.
    pub(super) fn svg_filter_capture_domain(
        &self, doc: &SvgDocument, steps: &[SvgFilterStep], bbox: Rect, basis: (f32, f32), clip_domain: [i32; 4],
    ) -> [i32; 4] {
        let Some(sp) = self.space() else { return clip_domain };
        let mut domain = union_bounds(clip_domain, pixel_bounds(sp.device_rect(bbox), 2.0));
        for step in steps {
            if let SvgFilterStep::Url(id) = step {
                if let Some(def) = doc.defs.filter_defs.get(id) {
                    let fr = rect_in_units(def.units, Some(def.x), Some(def.y), Some(def.width), Some(def.height), bbox, bbox, basis, def.font_size);
                    domain = union_bounds(domain, pixel_bounds(sp.device_rect(fr), 2.0));
                }
            }
        }
        clamp_bounds(domain, clip_domain)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_svg_filters(
        &self,
        doc: &SvgDocument,
        steps: &[SvgFilterStep],
        bbox: Rect,
        basis: (f32, f32),
        current_color: (f32, f32, f32, f32),
        mut layer: Layer,
        source_tainted: bool,
        target: [i32; 4],
        budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer,
    ) -> Layer {
        let Some(sp) = self.space() else { return layer };
        // Filter Effects 1 §2: parse DataUrls ONCE; treat entire filter list as `none` if any url() fails.
        let mut resolved = Vec::with_capacity(steps.len());
        for step in steps {
            match step {
                SvgFilterStep::Css { op, tainted } => resolved.push(ResolvedStep::Css { op: *op, tainted: *tainted }),
                SvgFilterStep::Url(id) => {
                    let Some(def) = doc.defs.filter_defs.get(id) else { return layer };
                    resolved.push(ResolvedStep::Local(def));
                }
                SvgFilterStep::DataUrl { svg_src, id } => {
                    if budget.active_ids.len() >= budget.max_depth || budget.is_exhausted() { return layer; }
                    let Ok(ext) = parse_svg_with(svg_src, &SvgParseOptions::web()) else { return layer };
                    if !ext.defs.filter_defs.contains_key(id) { return layer; }
                    resolved.push(ResolvedStep::External { doc: ext, id: id.clone() });
                }
            }
        }
        // A backdrop read as `SourceGraphic` may hold pixels the page cannot see (Filter
        // Effects 2 §3.2), so it starts tainted.
        let mut tainted = source_tainted;
        for step in resolved {
            match step {
                ResolvedStep::Css { op, tainted: step_tainted } => {
                    tainted |= step_tainted;
                    let ops = css_filter_op_to_ops(op);
                    apply_ops(&mut layer, &ops, sp, target);
                }
                ResolvedStep::Local(def) => {
                    let (next, out_t) = self.eval_svg_filter_def(doc, def, bbox, basis, current_color, &layer, tainted, sp, target, budget, measurer);
                    (layer, tainted) = (next, out_t);
                }
                ResolvedStep::External { doc: ext, id } => {
                    let key = format!("data-filter:{}:{}", budget.active_ids.len(), id);
                    if !budget.push_ref(&key) { continue; }
                    if let Some(def) = ext.defs.filter_defs.get(&id) {
                        let (next, out_t) = self.eval_svg_filter_def(&ext, def, bbox, basis, current_color, &layer, tainted, sp, target, budget, measurer);
                        (layer, tainted) = (next, out_t);
                    }
                    budget.pop_ref();
                }
            }
        }
        layer
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_svg_filter_def(
        &self, doc: &SvgDocument, def: &SvgFilterDef, bbox: Rect, basis: (f32, f32),
        current_color: (f32, f32, f32, f32), src_layer: &Layer, src_tainted: bool,
        sp: Space, target: [i32; 4], budget: &mut SvgBudget, measurer: &mut dyn TextMeasurer,
    ) -> (Layer, bool) {
        let key = format!("filter:{}", def.id);
        if !budget.push_ref(&key) { return (Layer::new([0; 4], [0.0; 4], 1.0), src_tainted); }
        let res = self.eval_svg_filter_def_inner(doc, def, bbox, basis, current_color, src_layer, src_tainted, sp, target, budget, measurer);
        budget.pop_ref();
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_svg_filter_def_inner(
        &self, doc: &SvgDocument, def: &SvgFilterDef, bbox: Rect, basis: (f32, f32),
        current_color: (f32, f32, f32, f32), src_layer: &Layer, src_tainted: bool,
        sp: Space, target: [i32; 4], budget: &mut SvgBudget, measurer: &mut dyn TextMeasurer,
    ) -> (Layer, bool) {
        let filter_rect = rect_in_units(def.units, Some(def.x), Some(def.y), Some(def.width), Some(def.height), bbox, bbox, basis, def.font_size);
        if filter_rect.width <= 0.0 || filter_rect.height <= 0.0 || def.prims.is_empty() {
            return (Layer::new([0; 4], [0.0; 4], 1.0), src_tainted);
        }
        let f_bounds = clamp_bounds(pixel_bounds(sp.snapped(filter_rect).unwrap_or_else(|| sp.device_rect(filter_rect)), 0.0), target);
        if f_bounds[0] >= f_bounds[2] || f_bounds[1] >= f_bounds[3] {
            return (Layer::new([0; 4], [0.0; 4], 1.0), src_tainted);
        }
        let copy_src = |bounds: [i32; 4]| {
            let mut b = FilterBuf::new(bounds, f_bounds, ColorInterp::Srgb);
            b.tainted = src_tainted;
            let [x0, y0, x1, _] = bounds;
            let w = (x1 - x0) as usize;
            let [l, t, r, bottom] = intersect(bounds, src_layer.bounds);
            if r > l {
                let count = (r - l) as usize;
                for y in t..bottom {
                    let dst = (y - y0) as usize * w + (l - x0) as usize;
                    let src = src_layer.index(l, y);
                    b.px[dst..dst + count].copy_from_slice(&src_layer.px[src..src + count]);
                }
            }
            b
        };
        let src_graphic = copy_src(f_bounds);
        let src_unclipped = std::cell::LazyCell::new(|| copy_src(clamp_bounds(union_bounds(f_bounds, src_layer.bounds), f_bounds)));
        let src_alpha = std::cell::LazyCell::new(|| {
            let mut alpha = src_graphic.clone();
            for p in &mut alpha.px { *p = [0.0, 0.0, 0.0, p[3]]; }
            alpha
        });

        let mut named: HashMap<String, FilterBuf> = HashMap::new();
        let mut last: Option<FilterBuf> = None;
        let mut last_region = filter_rect;
        let mut regions = HashMap::new();
        let prim_scale = if def.prim_units == SvgUnits::ObjectBoundingBox { (bbox.width, bbox.height) } else { (1.0, 1.0) };
        let (sx_dev, sy_dev) = (sp.m[0].hypot(sp.m[1]).max(1e-4), sp.m[2].hypot(sp.m[3]).max(1e-4));
        let resolve_in = |name: Option<&str>, named: &HashMap<String, FilterBuf>, last: Option<&FilterBuf>, unclipped: bool| -> FilterBuf {
            let fallback = || if unclipped { src_unclipped.clone() } else { src_graphic.clone() };
            match name {
                Some("SourceGraphic") => fallback(),
                Some("SourceAlpha") => src_alpha.clone(),
                Some(k) => named.get(k).cloned().or_else(|| last.cloned()).unwrap_or_else(fallback),
                None => last.cloned().unwrap_or_else(fallback),
            }
        };

        for prim in &def.prims {
            let interp = prim.interp.unwrap_or(def.interp);
            let input_region = |name: Option<&str>| match name {
                Some("SourceGraphic" | "SourceAlpha" | "BackgroundImage" | "BackgroundAlpha" | "FillPaint" | "StrokePaint") => filter_rect,
                Some(name) => regions.get(name).copied().unwrap_or(last_region),
                None => last_region,
            };
            let join = |a: Rect, b: Rect| {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
            };
            let default = match &prim.kind {
                PrimKind::Flood { .. } | PrimKind::Turbulence { .. } | PrimKind::Image { .. } | PrimKind::Tile => filter_rect,
                PrimKind::Offset { dx, dy } if !matches!(prim.in1.as_deref(), Some("SourceGraphic" | "SourceAlpha")) && last.is_some() => {
                    let mut region = input_region(prim.in1.as_deref());
                    region.x += dx * prim_scale.0;
                    region.y += dy * prim_scale.1;
                    region
                }
                PrimKind::Merge { inputs } => inputs.iter().map(|n| input_region(n.as_deref())).reduce(join).unwrap_or(filter_rect),
                PrimKind::Composite { .. } | PrimKind::Blend { .. } | PrimKind::DisplacementMap { .. } =>
                    join(input_region(prim.in1.as_deref()), input_region(prim.in2.as_deref())),
                _ => input_region(prim.in1.as_deref()),
            };
            let sub_rect = rect_in_units(def.prim_units, prim.x, prim.y, prim.width, prim.height, default, bbox, basis, def.font_size);
            let sub_bounds = intersect(f_bounds, pixel_bounds(sp.snapped(sub_rect).unwrap_or_else(|| sp.device_rect(sub_rect)), 0.0));
            let mut out = FilterBuf::new(f_bounds, sub_bounds, interp);
            let [fx0, fy0, fx1, _] = f_bounds;
            let fw = (fx1 - fx0) as usize;
            let [sx0, sy0, sx1, sy1] = sub_bounds;

            match &prim.kind {
                PrimKind::Flood { color, current_color: use_cc, local_color, tainted, opacity } => {
                    out.tainted = *tainted;
                    let c = if *use_cc { Some(local_color.unwrap_or(current_color)) } else { *color };
                    if let Some(base) = c {
                        let px = convert_px(premul_f32(base, *opacity), ColorInterp::Srgb, interp);
                        for y in sy0..sy1 {
                            for x in sx0..sx1 { out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = px; }
                        }
                    }
                }
                PrimKind::Offset { dx, dy } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), true).into_interp(interp);
                    out.tainted = inp.tainted;
                    let (ldx, ldy) = (dx * prim_scale.0, dy * prim_scale.1);
                    let (ddx, ddy) = (sp.m[0] * ldx + sp.m[2] * ldy, sp.m[1] * ldx + sp.m[3] * ldy);
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = inp.sample_bilinear(x as f32 + 0.5 - ddx, y as f32 + 0.5 - ddy);
                        }
                    }
                }
                PrimKind::ColorMatrix(mat) => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            let p = inp.get(x, y);
                            let a = p[3];
                            let st = if a > 0.0 { [p[0] / a, p[1] / a, p[2] / a, a] } else { [0.0; 4] };
                            let q: Px = std::array::from_fn(|i| {
                                let r = &mat[i * 5..i * 5 + 5];
                                (r[0] * st[0] + r[1] * st[1] + r[2] * st[2] + r[3] * st[3] + r[4]).clamp(0.0, 1.0)
                            });
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = [q[0] * q[3], q[1] * q[3], q[2] * q[3], q[3]];
                        }
                    }
                }
                PrimKind::GaussianBlur { sx, sy, .. } => {
                    let mut inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    let (iw, ih) = inp.size();
                    blur(&mut inp.px, iw, ih, Size::new(sx * prim_scale.0 * sx_dev, sy * prim_scale.1 * sy_dev));
                    for y in sy0..sy1 {
                        for x in sx0..sx1 { out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = inp.get(x, y); }
                    }
                }
                PrimKind::DropShadow { dx, dy, sx, sy, color, current_color: use_cc, local_color, tainted, opacity } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = *tainted || inp.tainted;
                    let (iw, ih) = inp.size();
                    let mut alphas: Vec<[f32; 1]> = inp.px.iter().map(|p| [p[3]]).collect();
                    blur(&mut alphas, iw, ih, Size::new(sx * prim_scale.0 * sx_dev, sy * prim_scale.1 * sy_dev));
                    let (ldx, ldy) = (dx * prim_scale.0, dy * prim_scale.1);
                    let (ddx, ddy) = ((sp.m[0] * ldx + sp.m[2] * ldy).round() as i32, (sp.m[1] * ldx + sp.m[3] * ldy).round() as i32);
                    let base = if *use_cc { Some(local_color.unwrap_or(current_color)) } else { *color }.unwrap_or((0.0, 0.0, 0.0, 1.0));
                    let sc = convert_px(premul_f32(base, *opacity), ColorInterp::Srgb, interp);
                    let [ix0, iy0, ix1, iy1] = inp.bounds;
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            let (sx_i, sy_i) = (x - ddx, y - ddy);
                            let sa = if sx_i >= ix0 && sx_i < ix1 && sy_i >= iy0 && sy_i < iy1 {
                                alphas[(sy_i - iy0) as usize * iw + (sx_i - ix0) as usize][0]
                            } else { 0.0 };
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = composite_px(CompOp::Over, inp.get(x, y), scale(sc, sa));
                        }
                    }
                }
                PrimKind::Composite { op } => {
                    let in1 = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    let in2 = resolve_in(prim.in2.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = in1.tainted || in2.tainted;
                    for y in sy0..sy1 {
                        for x in sx0..sx1 { out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = composite_px(*op, in1.get(x, y), in2.get(x, y)); }
                    }
                }
                PrimKind::Blend { mode } => {
                    let in1 = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    let in2 = resolve_in(prim.in2.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    let web_mode = svg_blend_to_web(*mode);
                    out.tainted = in1.tainted || in2.tainted;
                    for y in sy0..sy1 {
                        for x in sx0..sx1 { out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = blend_px(web_mode, in1.get(x, y), in2.get(x, y)); }
                    }
                }
                PrimKind::Merge { inputs } => {
                    let bufs: Vec<FilterBuf> = inputs.iter().map(|n| resolve_in(n.as_deref(), &named, last.as_ref(), false).into_interp(interp)).collect();
                    out.tainted = bufs.iter().any(|b| b.tainted);
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            let mut acc = [0.0; 4];
                            for b in &bufs { acc = composite_px(CompOp::Over, b.get(x, y), acc); }
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = acc;
                        }
                    }
                }
                PrimKind::ComponentTransfer { funcs } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            let p = inp.get(x, y);
                            let a = p[3];
                            let st = if a > 0.0 { [p[0] / a, p[1] / a, p[2] / a, a] } else { [0.0; 4] };
                            let na = eval_transfer(&funcs[3], st[3]);
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = [
                                eval_transfer(&funcs[0], st[0]) * na, eval_transfer(&funcs[1], st[1]) * na,
                                eval_transfer(&funcs[2], st[2]) * na, na,
                            ];
                        }
                    }
                }
                PrimKind::Tile => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    let [tx0, ty0, tx1, ty1] = inp.subregion;
                    let (tw, th) = (tx1 - tx0, ty1 - ty0);
                    if tw > 0 && th > 0 {
                        for y in sy0..sy1 {
                            let iy = ty0 + (y - ty0).rem_euclid(th);
                            for x in sx0..sx1 {
                                out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = inp.get(tx0 + (x - tx0).rem_euclid(tw), iy);
                            }
                        }
                    }
                }
                PrimKind::Image { href, par } => {
                    self.eval_fe_image(doc, href, *par, sub_rect, sub_bounds, basis, sp, interp, budget, measurer, &mut out);
                }
                PrimKind::DisplacementMap { scale: sc, x_sel, y_sel } => {
                    let in1 = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), true).into_interp(interp);
                    let in2 = resolve_in(prim.in2.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = in1.tainted || in2.tainted;
                    if in2.tainted {
                        for y in sy0..sy1 {
                            for x in sx0..sx1 { out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = in1.get(x, y); }
                        }
                    } else {
                        let pick = |p: Px, sel: ChanSel| match sel {
                            ChanSel::A => p[3],
                            ChanSel::R => if p[3] > 0.0 { p[0] / p[3] } else { 0.0 },
                            ChanSel::G => if p[3] > 0.0 { p[1] / p[3] } else { 0.0 },
                            ChanSel::B => if p[3] > 0.0 { p[2] / p[3] } else { 0.0 },
                        };
                        let (lsx, lsy) = (*sc * prim_scale.0, *sc * prim_scale.1);
                        for y in sy0..sy1 {
                            for x in sx0..sx1 {
                                let m = in2.get(x, y);
                                let (dx_l, dy_l) = (lsx * (pick(m, *x_sel) - 0.5), lsy * (pick(m, *y_sel) - 0.5));
                                let (ddx, ddy) = (sp.m[0] * dx_l + sp.m[2] * dy_l, sp.m[1] * dx_l + sp.m[3] * dy_l);
                                out.px[(y - fy0) as usize * fw + (x - fx0) as usize] =
                                    in1.get((x as f32 + 0.5 + ddx).floor() as i32, (y as f32 + 0.5 + ddy).floor() as i32);
                            }
                        }
                    }
                }
                PrimKind::Morphology { dilate, rx, ry } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    let krx = (rx * prim_scale.0 * sx_dev).round().max(0.0) as usize;
                    let kry = (ry * prim_scale.1 * sy_dev).round().max(0.0) as usize;
                    morphology_separable(&inp, sub_bounds, krx, kry, *dilate, &mut out);
                }
                PrimKind::ConvolveMatrix { ox, oy, kernel, divisor, bias, tx, ty, edge, preserve_alpha } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false).into_interp(interp);
                    out.tainted = inp.tainted;
                    let [bx0, by0, bx1, by1] = inp.bounds;
                    let (bw, bh) = ((bx1 - bx0).max(1), (by1 - by0).max(1));
                    let fetch = |x: i32, y: i32| match edge {
                        EdgeMode::None => inp.get(x, y),
                        EdgeMode::Duplicate => inp.get(x.clamp(bx0, bx1 - 1), y.clamp(by0, by1 - 1)),
                        EdgeMode::Wrap => inp.get(bx0 + (x - bx0).rem_euclid(bw), by0 + (y - by0).rem_euclid(bh)),
                    };
                    for y in sy0..sy1 {
                        for x in sx0..sx1 {
                            let mut acc = [0.0f32; 4];
                            for j in 0..*oy {
                                for i in 0..*ox {
                                    // Convolution reflects the kernel about both axes.
                                    let weight = kernel[(oy - j - 1) * ox + (ox - i - 1)];
                                    let p = fetch(x + i as i32 - *tx as i32, y + j as i32 - *ty as i32);
                                    for k in 0..4 {
                                        let v = if *preserve_alpha && k < 3 && p[3] > 0.0 { p[k] / p[3] } else { p[k] };
                                        acc[k] += v * weight;
                                    }
                                }
                            }
                            let a = if *preserve_alpha { inp.get(x, y)[3] } else { (acc[3] / *divisor + *bias).clamp(0.0, 1.0) };
                            let channel = |k: usize| {
                                if *preserve_alpha { (acc[k] / *divisor + *bias).clamp(0., 1.) * a }
                                else { (acc[k] / *divisor + *bias).clamp(0., a) }
                            };
                            let px = [channel(0), channel(1), channel(2), a];
                            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = px;
                        }
                    }
                }
                PrimKind::Lighting { specular, color, current_color: use_cc, local_color, tainted, surface_scale, k, exp, light } => {
                    let inp = resolve_in(prim.in1.as_deref(), &named, last.as_ref(), false);
                    out.tainted = *tainted || inp.tainted;
                    let base = if *use_cc { Some(local_color.unwrap_or(current_color)) } else { *color }.unwrap_or((1.0, 1.0, 1.0, 1.0));
                    let lc = convert_px(premul_f32(base, 1.0), ColorInterp::Srgb, interp);
                    // Without a light source the result stays transparent black.
                    if let Some(light) = light {
                        eval_lighting(&inp, sub_bounds, *specular, lc, *surface_scale, *k, *exp, *light, prim_scale, sp, &mut out);
                    }
                }
                PrimKind::Turbulence { base_freq_x, base_freq_y, num_octaves, seed, kind, .. } => {
                    eval_turbulence(sub_bounds, *base_freq_x, *base_freq_y, *num_octaves, *seed, *kind, sp, &mut out);
                }
            }
            last_region = sub_rect;
            if let Some(name) = &prim.result {
                regions.insert(name.clone(), sub_rect);
                named.insert(name.clone(), out.clone());
            }
            last = Some(out);
        }
        last.map_or_else(|| (Layer::new([0; 4], [0.0; 4], 1.0), src_tainted), |b| { let tainted = b.tainted; (b.into_layer(target), tainted) })
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_fe_image(
        &self, doc: &SvgDocument, href: &str, par: PreserveAspectRatio, sub_rect: Rect, sub_bounds: [i32; 4],
        basis: (f32, f32), sp: Space, interp: ColorInterp, budget: &mut SvgBudget,
        measurer: &mut dyn TextMeasurer, out: &mut FilterBuf,
    ) {
        if sub_bounds[0] >= sub_bounds[2] || sub_bounds[1] >= sub_bounds[3] { return; }
        let mut sub = Raster {
            layers: vec![Layer::new(sub_bounds, [0.0; 4], 1.0)],
            backdrop_hosts: Vec::new(), inline_svg: self.inline_svg,
            transform: sp.m,
            clip: Clip { bounds: sub_bounds, shapes: Vec::new() },
            frames: Vec::new(),
            hidden: 0,
            res: self.res, pixelated: self.pixelated,
        };
        if let Some(fb) = href.strip_prefix("makepad-image-handle:").and_then(|n| n.parse().ok())
            .and_then(|n| self.res.images.get(&makepad_web_types::ImageHandle(n))) {
            // A picture the page fetched for this `<feImage>`, fitted into its subregion.
            let (iw, ih) = (fb.width as f32, fb.height as f32);
            let dst = match par {
                PreserveAspectRatio::None => sub_rect,
                PreserveAspectRatio::Align { x, y, slice } => {
                    let s = if slice { (sub_rect.width / iw).max(sub_rect.height / ih) } else { (sub_rect.width / iw).min(sub_rect.height / ih) };
                    let (dw, dh) = (iw * s, ih * s);
                    Rect::new(sub_rect.x + x.factor() * (sub_rect.width - dw), sub_rect.y + y.factor() * (sub_rect.height - dh), dw, dh)
                }
            };
            sub.picture(dst, Some(fb));
        } else if let Some(id) = href.strip_prefix('#') {
            if let Some(def) = doc.defs.nodes_by_id.get(id) {
                let key = format!("feimage:{id}");
                if budget.push_ref(&key) {
                    // Drawn like `<use>` placed at the subregion's origin, as browsers do.
                    sub.transform = mul_affine(sp.m, [1.0, 0.0, 0.0, 1.0, sub_rect.x, sub_rect.y]);
                    let mut sub_cache = BboxCache::default();
                    sub.render_svg_node(doc, &def.scene, basis, budget, &mut sub_cache, measurer);
                    budget.pop_ref();
                }
            }
        } else if let Some((svg_src, frag)) = decode_data_svg_url(href) {
            let key = format!("data-feimage:{}", budget.active_ids.len());
            if budget.push_ref(&key) {
                if let Ok(mut ext) = parse_svg_with(&svg_src, &SvgParseOptions::web()) {
                    let mut drew_node = false;
                    if let Some(f) = frag.as_deref() {
                        if !apply_svg_view_fragment(&mut ext, f) {
                            if let Some(def) = ext.defs.nodes_by_id.get(f) {
                                sub.transform = mul_affine(sp.m, [1.0, 0.0, 0.0, 1.0, sub_rect.x, sub_rect.y]);
                                let mut sub_cache = BboxCache::default();
                                sub.render_svg_node(&ext, &def.scene, (sub_rect.width, sub_rect.height), budget, &mut sub_cache, measurer);
                                drew_node = true;
                            }
                        }
                    }
                    if !drew_node {
                        if let (Some(SvgLen::Px(iw)), Some(SvgLen::Px(ih))) = (ext.width_len, ext.height_len) {
                            if iw > 0.0 && ih > 0.0 {
                                let dst = match par {
                                    PreserveAspectRatio::None => sub_rect,
                                    PreserveAspectRatio::Align { x, y, slice } => {
                                        let s = if slice { (sub_rect.width / iw).max(sub_rect.height / ih) } else { (sub_rect.width / iw).min(sub_rect.height / ih) };
                                        let (dw, dh) = (iw * s, ih * s);
                                        Rect::new(sub_rect.x + x.factor() * (sub_rect.width - dw), sub_rect.y + y.factor() * (sub_rect.height - dh), dw, dh)
                                    }
                                };
                                ext.preserve_aspect_ratio = PreserveAspectRatio::None;
                                sub.render_svg_viewport(&ext, dst, false, budget, measurer);
                            }
                        } else {
                            ext.preserve_aspect_ratio = par;
                            sub.render_svg_viewport(&ext, sub_rect, false, budget, measurer);
                        }
                    }
                }
                budget.pop_ref();
            }
        }
        let layer = sub.layers.pop().unwrap();
        let [fx0, fy0, fx1, _] = out.bounds;
        let fw = (fx1 - fx0) as usize;
        let [sx0, sy0, sx1, sy1] = sub_bounds;
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = convert_px(layer.pixel(x, y), ColorInterp::Srgb, interp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};
    use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, ImageHandle, Rect, Size, SvgHandle};

    /// An `<feImage>` whose `href` the page rewrote to a fetched picture's handle draws that
    /// picture into its subregion, fitted by `preserveAspectRatio`; a handle with no picture
    /// draws nothing.
    #[test]
    fn feimage_external_raster_and_backdrop_svg_url_filter() {
        let (blue, red) = (Color::rgb(0, 0, 255), Color::rgb(255, 0, 0));
        let mut res = SoftwareResources::default();
        res.images.insert(ImageHandle(7), RgbaFramebuffer::new(2, 2, blue));
        let filter = |id: &str, href: &str, par: &str| format!(
            r#"<filter id="{id}" x="0" y="0" width="1" height="1"><feImage href="{href}" preserveAspectRatio="{par}"/></filter>"#);
        res.put_svg(SvgHandle(1), &format!(r#"<svg xmlns="http://www.w3.org/2000/svg">{}{}{}</svg>"#,
            filter("fill", "makepad-image-handle:7", "none"),
            filter("meet", "makepad-image-handle:7", "xMinYMin meet"),
            filter("missing", "makepad-image-handle:99", "none")));
        let bbox = Rect::new(10.0, 10.0, 20.0, 10.0);
        let draw = |id: &str| {
            let items = vec![
                DisplayItem::PushSvgFilter { bounds: bbox, bbox, svg: SvgHandle(1), filter: format!("url(\"#{id}\")"), current_color: Color::BLACK },
                DisplayItem::FillRect { rect: bbox, color: red, radii: BorderRadii::ZERO },
                DisplayItem::PopFilter,
            ];
            rasterize_display_list(&DisplayList { viewport: Size::new(40.0, 30.0), content_size: Size::ZERO, background: Color::WHITE, items }, &res)
        };
        let fb = draw("fill");
        assert_eq!([fb.pixel(12, 12), fb.pixel(28, 18), fb.pixel(5, 5)], [blue, blue, Color::WHITE],
            "preserveAspectRatio none stretches the picture over the subregion, replacing the content");
        let fb = draw("meet");
        assert_eq!([fb.pixel(14, 15), fb.pixel(25, 15)], [blue, Color::WHITE],
            "xMinYMin meet fits the square picture at the left of the wide subregion");
        let fb = draw("missing");
        assert_eq!(fb.pixel(20, 15), Color::WHITE, "a handle with no picture draws a transparent image");

        // `backdrop-filter: url(#move)` as the box painter emits it: the backdrop becomes the
        // filter's SourceGraphic, which is tainted, so a displacement map it drives does nothing.
        res.put_svg(SvgHandle(2), r#"<svg xmlns="http://www.w3.org/2000/svg"><filter id="move" x="0" y="0" width="1" height="1">
            <feDisplacementMap in="SourceGraphic" in2="SourceGraphic" scale="40" xChannelSelector="R" yChannelSelector="A"/></filter></svg>"#);
        let whole = Rect::new(0.0, 0.0, 40.0, 30.0);
        let items = vec![
            DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 20.0, 30.0), color: red, radii: BorderRadii::ZERO },
            DisplayItem::FillRect { rect: Rect::new(20.0, 0.0, 20.0, 30.0), color: blue, radii: BorderRadii::ZERO },
            DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false },
            DisplayItem::PushClip { rect: whole, radii: BorderRadii::ZERO },
            DisplayItem::PushSvgFilter { bounds: whole, bbox: whole, svg: SvgHandle(2), filter: "url(\"#move\")".into(), current_color: Color::BLACK },
            DisplayItem::BackdropFilter { rect: whole, radii: BorderRadii::ZERO, ops: vec![makepad_web_types::FilterOp::Blur(0.0)] },
            DisplayItem::PopFilter,
            DisplayItem::PopClip,
            DisplayItem::PopGroup,
        ];
        let fb = rasterize_display_list(&DisplayList { viewport: Size::new(40.0, 30.0), content_size: Size::ZERO, background: Color::WHITE, items }, &res);
        assert_eq!([fb.pixel(10, 15), fb.pixel(30, 15)], [red, blue], "a tainted backdrop is not displaced");
    }
}
