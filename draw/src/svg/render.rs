//! GPU SVG 2 vector renderer: walks `makepad_svg` Core v2 scene trees with `SvgBudget`
//! cycle/Billion-Laughs protection and emits batched `DrawVector` geometry + lazy `RGBA32F`
//! gradient rows.

use crate::shader::draw_vector::{DrawVector, FeatherSide};
use crate::svg::helpers::{
    doc_base_transform, is_transform_anisotropic, polylines_to_path, transform_path_into,
    walk_svg_scene, ResolvedLeaf,
};
use crate::vector::gradient::{clamp_gradient_preview_param, GpuGradientMeta};
use makepad_svg::document::*;
use makepad_svg::geometry::{
    dash_subpaths, ellipse_to_path, expand_stroke_outline, flatten_path, rect_to_path, Polyline,
};
use makepad_svg::path::{FillRule, LineCap, VectorPath};
use makepad_svg::resolve::SvgBudget;
use makepad_svg::values::LenContext;
use makepad_svg::VectorPaint;
use std::collections::HashMap;

/// Deduplicating lazy gradient uploader: only gradients actually referenced by rendered shapes
/// produce rows in `DrawVector::gradient_texture`.
#[derive(Default)]
struct LazyGradientCache {
    rows: HashMap<(String, [u32; 16]), f32>,
}

impl LazyGradientCache {
    fn get_or_add(
        &mut self,
        dv: &mut DrawVector,
        id: &str,
        grad: &SvgGradient,
        meta: GpuGradientMeta,
    ) -> f32 {
        let key = (id.to_owned(), meta.dedup_bits());
        if let Some(&row) = self.rows.get(&key) {
            return row;
        }
        let row = dv.add_gradient_entry(&grad.stops, meta);
        self.rows.insert(key, row);
        row
    }
}

/// Renders `doc` into `dv` within `(offset_x, offset_y, target_w, target_h)` at animation `time`.
pub fn render_svg(
    dv: &mut DrawVector,
    doc: &SvgDocument,
    offset_x: f32,
    offset_y: f32,
    target_w: f32,
    target_h: f32,
    time: f32,
) {
    let mut budget = SvgBudget::default();
    render_svg_with_budget(dv, doc, offset_x, offset_y, target_w, target_h, time, &mut budget);
}

/// Renders `doc` into `dv` using an explicit `SvgBudget` (cycle & expanded-node DoS guard).
#[allow(clippy::too_many_arguments)]
pub fn render_svg_with_budget(
    dv: &mut DrawVector,
    doc: &SvgDocument,
    offset_x: f32,
    offset_y: f32,
    target_w: f32,
    target_h: f32,
    time: f32,
    budget: &mut SvgBudget,
) {
    let base_xf = doc_base_transform(doc, offset_x, offset_y, target_w, target_h);
    let mut grad_cache = LazyGradientCache::default();
    walk_svg_scene(doc, &base_xf, time, budget, &mut |leaf| {
        emit_leaf(dv, &leaf, &doc.defs, doc.default_fill_black, &mut grad_cache);
    });
}

fn emit_leaf(
    dv: &mut DrawVector,
    leaf: &ResolvedLeaf<'_>,
    defs: &SvgDefs,
    default_fill_black: bool,
    grad_cache: &mut LazyGradientCache,
) {
    let style = &leaf.style;
    let xf = &leaf.transform;
    let bbox = leaf.local_bbox;
    let eff_opacity = (leaf.parent_opacity * style.opacity).clamp(0.0, 1.0);
    if eff_opacity <= 0.0 {
        return;
    }

    // Legacy drop-shadow filter (emitted behind the shape).
    emit_drop_shadows(dv, &leaf.path, style, defs, xf, eff_opacity);

    dv.set_shape_id(style.shader_id);
    if style.shader_id > 0.0 {
        dv.cur_effect_bbox = Some(transformed_bbox(bbox, xf));
    } else {
        dv.cur_effect_bbox = None;
    }

    let resolved_cc = SvgPaint::Color(
        leaf.current_color.0,
        leaf.current_color.1,
        leaf.current_color.2,
        leaf.current_color.3,
    );

    let default_fill = if default_fill_black {
        SvgPaint::Color(0.0, 0.0, 0.0, 1.0)
    } else {
        SvgPaint::Color(1.0, 1.0, 1.0, 1.0)
    };
    let fill_paint = match style.fill.as_ref().unwrap_or(&default_fill) {
        SvgPaint::CurrentColor => &resolved_cc,
        other => other,
    };
    let has_fill = !matches!(fill_paint, SvgPaint::None) && style.fill_opacity * eff_opacity > 0.0;

    let stroke_paint = style.stroke.as_ref().map(|p| match p {
        SvgPaint::CurrentColor => &resolved_cc,
        other => other,
    });
    let diag = leaf.basis.0.hypot(leaf.basis.1) * std::f32::consts::FRAC_1_SQRT_2;
    let len_ctx = LenContext { basis: diag, font_size: style.font_size, root_font_size: 16.0 };
    let stroke_width = resolve_stroke_width(style, len_ctx);
    let has_stroke = stroke_paint.is_some_and(|p| !matches!(p, SvgPaint::None))
        && stroke_width > 0.0
        && style.stroke_opacity * eff_opacity > 0.0;

    if !has_fill && !has_stroke {
        dv.cur_effect_bbox = None;
        return;
    }

    let dashes = resolve_dasharray(style, len_ctx);
    let has_dashes = !dashes.is_empty();
    let anisotropic = has_stroke && !style.non_scaling_stroke && is_transform_anisotropic(xf);
    let stroke_reuses_flattened = has_stroke && !has_dashes && !anisotropic;

    // Build & flatten the transformed path ONCE when fill or standard stroke uses it.
    let mut flattened_once = false;
    if has_fill || stroke_reuses_flattened {
        transform_path_into(&leaf.path, xf, &mut dv.path);
        dv.path.set_fill_rule(style.fill_rule);
        dv.flatten_path();
        dv.path.clear();
        flattened_once = true;
    }

    let layers = match style.paint_order {
        PaintOrder::Normal => [PaintLayer::Fill, PaintLayer::Stroke, PaintLayer::Markers],
        PaintOrder::Custom(order) => order,
    };

    for layer in layers {
        match layer {
            PaintLayer::Fill if has_fill => {
                // If an earlier stroke pass overwrote `dv.tess`, re-flatten from the local path.
                if !flattened_once {
                    transform_path_into(&leaf.path, xf, &mut dv.path);
                    dv.path.set_fill_rule(style.fill_rule);
                    dv.flatten_path();
                    dv.path.clear();
                    flattened_once = true;
                }
                let fill_alpha = (style.fill_opacity * eff_opacity).clamp(0.0, 1.0);
                if set_paint(dv, fill_paint, style.fill_fallback, defs, fill_alpha, xf, bbox, leaf.basis, grad_cache) {
                    dv.fill_flattened();
                }
                dv.cur_gradient_row_v = -1.0;
            }
            PaintLayer::Stroke if has_stroke => {
                let Some(sp) = stroke_paint else { continue };
                let stroke_alpha = (style.stroke_opacity * eff_opacity).clamp(0.0, 1.0);
                if !set_paint(dv, sp, style.stroke_fallback, defs, stroke_alpha, xf, bbox, leaf.basis, grad_cache) {
                    dv.cur_gradient_row_v = -1.0;
                    continue;
                }
                if stroke_reuses_flattened {
                    let w = if style.non_scaling_stroke {
                        stroke_width
                    } else {
                        stroke_width * xf.scale_factor()
                    };
                    let aa = if dv.cur_stroke_aa > 0.0 { dv.cur_stroke_aa } else { w.min(1.0) };
                    dv.stroke_flattened(
                        w,
                        style.stroke_linecap,
                        style.stroke_linejoin,
                        style.stroke_miterlimit,
                        aa,
                    );
                } else {
                    let dash_offset = resolve_dashoffset(style, len_ctx);
                    emit_complex_stroke(
                        dv,
                        &leaf.path,
                        style,
                        stroke_width,
                        &dashes,
                        dash_offset,
                        anisotropic,
                        xf,
                    );
                    // Complex strokes rebuild `dv.tess`; mark dirty if fill runs afterwards.
                    flattened_once = false;
                }
                dv.cur_gradient_row_v = -1.0;
            }
            _ => {}
        }
    }

    dv.cur_effect_bbox = None;
}

fn emit_drop_shadows(
    dv: &mut DrawVector,
    local_path: &VectorPath,
    style: &SvgStyle,
    defs: &SvgDefs,
    xf: &Transform2d,
    eff_opacity: f32,
) {
    let Some(ref filter_id) = style.filter else { return };
    let Some(filter) = defs.filters.get(filter_id) else { return };
    for effect in &filter.effects {
        match effect {
            SvgFilterEffect::DropShadow { dx, dy, std_dev, color } => {
                let scale = xf.scale_factor();
                let sdx = dx * scale;
                let sdy = dy * scale;
                let sblur = std_dev * scale;
                let shadow_xf = xf.then(&Transform2d::translate(sdx, sdy));

                let saved_paint = dv.cur_paint.clone();
                let saved_feather = dv.cur_feather;
                let saved_shape_id = dv.cur_shape_id;
                let saved_effect_bbox = dv.cur_effect_bbox;
                let saved_gradient_row = dv.cur_gradient_row_v;

                dv.set_shape_id(0.0);
                dv.cur_effect_bbox = None;
                dv.cur_gradient_row_v = -1.0;
                dv.set_color(color.0, color.1, color.2, (color.3 * eff_opacity).clamp(0.0, 1.0));
                transform_path_into(local_path, &shadow_xf, &mut dv.path);
                dv.path.set_fill_rule(style.fill_rule);
                dv.set_feather(sblur, FeatherSide::Both);
                dv.fill();
                dv.clear_feather();

                dv.cur_feather = saved_feather;
                dv.cur_shape_id = saved_shape_id;
                dv.cur_effect_bbox = saved_effect_bbox;
                dv.cur_gradient_row_v = saved_gradient_row;
                dv.cur_paint = saved_paint;
            }
        }
    }
}

/// Emits dashed strokes (including zero-length round/square dots) and anisotropic strokes
/// (expanded in local space and transformed by `xf` so non-uniform scale/skew shapes the stroke).
#[allow(clippy::too_many_arguments)]
fn emit_complex_stroke(
    dv: &mut DrawVector,
    local_path: &VectorPath,
    style: &SvgStyle,
    stroke_width: f32,
    dashes: &[f32],
    dash_offset: f32,
    anisotropic: bool,
    xf: &Transform2d,
) {
    let base_tol = if dv.cur_tolerance > 0.0 { dv.cur_tolerance } else { 0.25 };
    let max_verts = dv.tess.max_path_vertices();

    if anisotropic {
        // Expand stroke outline in local space, then transform by `xf` and fill with NonZero.
        let max_scale = xf.a.hypot(xf.b).max(xf.c.hypot(xf.d)).max(1e-3);
        let local_tol = (base_tol / max_scale).clamp(1e-3, 0.25);
        let subs = flatten_path(local_path, local_tol, max_verts);
        let dashed = if dashes.is_empty() {
            subs
        } else {
            dash_subpaths(&subs, dashes, dash_offset)
        };
        let outline = expand_stroke_outline(
            &dashed,
            stroke_width * 0.5,
            style.stroke_linecap,
            style.stroke_linejoin,
            style.stroke_miterlimit,
        );
        if outline.is_empty() {
            return;
        }
        dv.path.clear();
        dv.path.set_fill_rule(FillRule::NonZero);
        polylines_to_path(&outline, Some(xf), &mut dv.path);
        dv.fill();
        return;
    }

    // Dashed stroke (either isotropic user-space or `non-scaling-stroke` in content space).
    let (dashed, emit_xf, w): (Vec<Polyline>, Option<&Transform2d>, f32) =
        if style.non_scaling_stroke {
            let mut xf_path = VectorPath::new();
            transform_path_into(local_path, xf, &mut xf_path);
            let subs = flatten_path(&xf_path, base_tol, max_verts);
            (dash_subpaths(&subs, dashes, dash_offset), None, stroke_width)
        } else {
            let scale = xf.scale_factor().max(1e-3);
            let local_tol = (base_tol / scale).clamp(1e-3, 0.25);
            let subs = flatten_path(local_path, local_tol, max_verts);
            (
                dash_subpaths(&subs, dashes, dash_offset),
                Some(xf),
                stroke_width * scale,
            )
        };

    let mut line_dashes: Vec<Polyline> = Vec::new();
    let mut dot_centers: Vec<[f32; 2]> = Vec::new();
    for poly in dashed {
        if is_zero_length_polyline(&poly) {
            if let Some(&p) = poly.pts.first() {
                dot_centers.push(p);
            }
        } else {
            line_dashes.push(poly);
        }
    }

    if !line_dashes.is_empty() {
        dv.path.clear();
        polylines_to_path(&line_dashes, emit_xf, &mut dv.path);
        let aa = if dv.cur_stroke_aa > 0.0 { dv.cur_stroke_aa } else { w.min(1.0) };
        dv.stroke_opts(
            w,
            style.stroke_linecap,
            style.stroke_linejoin,
            style.stroke_miterlimit,
            aa,
        );
    }

    // Emit zero-length dashes (e.g. `stroke-dasharray="0 10" stroke-linecap="round"`) as filled caps.
    if !dot_centers.is_empty() && !matches!(style.stroke_linecap, LineCap::Butt) {
        let hw = w * 0.5;
        dv.path.clear();
        dv.path.set_fill_rule(FillRule::NonZero);
        for pt in dot_centers {
            let (cx, cy) = match emit_xf {
                Some(m) => m.apply(pt[0], pt[1]),
                None => (pt[0], pt[1]),
            };
            let dot = match style.stroke_linecap {
                LineCap::Round => ellipse_to_path(cx, cy, hw, hw),
                LineCap::Square => rect_to_path(cx - hw, cy - hw, w, w, 0.0, 0.0),
                LineCap::Butt => continue,
            };
            dv.path.cmds.extend(dot.cmds);
        }
        dv.fill();
    }
}

fn is_zero_length_polyline(poly: &Polyline) -> bool {
    if poly.pts.len() < 2 {
        return true;
    }
    let first = poly.pts[0];
    poly.pts[1..]
        .iter()
        .all(|p| (p[0] - first[0]).hypot(p[1] - first[1]) <= 1e-4)
}

fn resolve_stroke_width(style: &SvgStyle, ctx: LenContext) -> f32 {
    let v = style.stroke_width_len.resolve_ctx(ctx);
    if v.is_finite() && v >= 0.0 {
        // Legacy callers that directly mutated `style.stroke_width` without updating `stroke_width_len`.
        if matches!(style.stroke_width_len, makepad_svg::values::SvgLen::Px(px) if (px - 1.0).abs() < 1e-6)
            && (style.stroke_width - 1.0).abs() > 1e-6
        {
            style.stroke_width.max(0.0)
        } else {
            v
        }
    } else {
        style.stroke_width.max(0.0)
    }
}

fn resolve_dasharray(style: &SvgStyle, ctx: LenContext) -> Vec<f32> {
    if !style.stroke_dasharray_lens.is_empty() {
        style
            .stroke_dasharray_lens
            .iter()
            .map(|l| l.resolve_ctx(ctx).max(0.0))
            .collect()
    } else if let Some(ref arr) = style.stroke_dasharray {
        arr.iter().map(|&v| if v.is_finite() { v.max(0.0) } else { 0.0 }).collect()
    } else {
        Vec::new()
    }
}

fn resolve_dashoffset(style: &SvgStyle, ctx: LenContext) -> f32 {
    if style.stroke_dashoffset_len != makepad_svg::values::SvgLen::Px(0.0) {
        style.stroke_dashoffset_len.resolve_ctx(ctx)
    } else if style.stroke_dashoffset.is_finite() {
        style.stroke_dashoffset
    } else {
        0.0
    }
}

#[allow(clippy::too_many_arguments)]
fn set_paint(
    dv: &mut DrawVector,
    paint: &SvgPaint,
    fallback: Option<(f32, f32, f32, f32)>,
    defs: &SvgDefs,
    alpha: f32,
    xf: &Transform2d,
    bbox: [f32; 4],
    basis: (f32, f32),
    grad_cache: &mut LazyGradientCache,
) -> bool {
    match paint {
        SvgPaint::None => false,
        SvgPaint::Color(r, g, b, a) => {
            dv.set_color(*r, *g, *b, (*a * alpha).clamp(0.0, 1.0));
            dv.cur_gradient_row_v = -1.0;
            true
        }
        SvgPaint::GradientRef(id) => {
            if let Some(grad) = defs.gradients.get(id) {
                if grad.stops.is_empty() {
                    if let Some((r, g, b, a)) = fallback {
                        dv.set_color(r, g, b, (a * alpha).clamp(0.0, 1.0));
                        dv.cur_gradient_row_v = -1.0;
                        return true;
                    }
                    return false;
                }
                let Some((vp, meta)) = resolve_gradient(grad, xf, bbox, basis, alpha) else {
                    // Degenerate zero-area OBB paint server: nothing to paint unless fallback exists.
                    if let Some((r, g, b, a)) = fallback {
                        dv.set_color(r, g, b, (a * alpha).clamp(0.0, 1.0));
                        dv.cur_gradient_row_v = -1.0;
                        return true;
                    }
                    return false;
                };
                let row = grad_cache.get_or_add(dv, id, grad, meta);
                dv.cur_gradient_row_v = row;
                dv.set_paint(vp);
                true
            } else {
                let (r, g, b, a) = fallback.unwrap_or((0.0, 0.0, 0.0, 1.0));
                dv.set_color(r, g, b, (a * alpha).clamp(0.0, 1.0));
                dv.cur_gradient_row_v = -1.0;
                true
            }
        }
        SvgPaint::CurrentColor => {
            dv.set_color(0.0, 0.0, 0.0, alpha);
            dv.cur_gradient_row_v = -1.0;
            true
        }
    }
}

/// Resolves an `SvgGradient` into both:
/// 1. Legacy preview `VectorPaint` (clamped for binary16 vertex safety + storybook UVs), and
/// 2. Exact `f32` [`GpuGradientMeta`] (`M_bbox * M_gradTransform`, elliptical OBB radial,
///    focal `(fx, fy, fr)`, `SpreadMethod`, and gradient `alpha`).
fn resolve_gradient(
    grad: &SvgGradient,
    xf: &Transform2d,
    bbox: [f32; 4],
    basis: (f32, f32),
    alpha: f32,
) -> Option<(VectorPaint, GpuGradientMeta)> {
    let bw = bbox[2] - bbox[0];
    let bh = bbox[3] - bbox[1];
    let (vw, vh) = basis;
    let diag = vw.hypot(vh) * std::f32::consts::FRAC_1_SQRT_2;

    // SVG 2 §14.2: for objectBoundingBox, M_grad_to_local = M_bbox * M_gradTransform.
    // Because `a.then(b)` computes `b * a`, `grad.transform.then(&m_bbox).then(xf)` applies
    // gradientTransform first, then OBB scaling/translation, then element/viewBox `xf`.
    let grad_to_content = match grad.units {
        GradientUnits::ObjectBoundingBox => {
            if !(bw > 1e-6 && bh > 1e-6 && bw.is_finite() && bh.is_finite()) {
                return None;
            }
            let m_bbox = Transform2d {
                a: bw,
                b: 0.0,
                c: 0.0,
                d: bh,
                e: bbox[0],
                f: bbox[1],
            };
            grad.transform.then(&m_bbox).then(xf)
        }
        GradientUnits::UserSpaceOnUse => grad.transform.then(xf),
    };

    match grad.kind {
        GradientKind::Linear => {
            let (x1, y1, x2, y2) = match grad.units {
                GradientUnits::ObjectBoundingBox => (
                    grad.x1_len.map_or(grad.x1, |l| l.resolve(1.0)),
                    grad.y1_len.map_or(grad.y1, |l| l.resolve(1.0)),
                    grad.x2_len.map_or(grad.x2, |l| l.resolve(1.0)),
                    grad.y2_len.map_or(grad.y2, |l| l.resolve(1.0)),
                ),
                GradientUnits::UserSpaceOnUse => (
                    grad.x1_len.map_or(grad.x1, |l| l.resolve(vw)),
                    grad.y1_len.map_or(grad.y1, |l| l.resolve(vh)),
                    grad.x2_len
                        .map_or_else(|| if (grad.x2 - 1.0).abs() < 1e-6 { vw } else { grad.x2 }, |l| l.resolve(vw)),
                    grad.y2_len.map_or(grad.y2, |l| l.resolve(vh)),
                ),
            };
            let meta = GpuGradientMeta::from_linear(
                x1,
                y1,
                x2,
                y2,
                &grad_to_content,
                grad.spread,
                alpha,
            );
            let (x0w, y0w) = grad_to_content.apply(x1, y1);
            let (x1w, y1w) = grad_to_content.apply(x2, y2);
            let vp = VectorPaint::LinearGradient {
                x0: clamp_gradient_preview_param(x0w),
                y0: clamp_gradient_preview_param(y0w),
                x1: clamp_gradient_preview_param(x1w),
                y1: clamp_gradient_preview_param(y1w),
                stops: grad.stops.clone(),
            };
            Some((vp, meta))
        }
        GradientKind::Radial => {
            let (cx, cy, r, fx, fy, fr) = match grad.units {
                GradientUnits::ObjectBoundingBox => {
                    let cx = grad.cx_len.map_or(grad.cx, |l| l.resolve(1.0));
                    let cy = grad.cy_len.map_or(grad.cy, |l| l.resolve(1.0));
                    let r = grad.r_len.map_or(grad.r, |l| l.resolve(1.0)).max(0.0);
                    let fx = grad.fx_len.map_or(grad.fx, |l| l.resolve(1.0));
                    let fy = grad.fy_len.map_or(grad.fy, |l| l.resolve(1.0));
                    let fr = grad.fr_len.map_or(grad.fr, |l| l.resolve(1.0)).max(0.0);
                    (cx, cy, r, fx, fy, fr)
                }
                GradientUnits::UserSpaceOnUse => {
                    let cx = grad.cx_len.map_or_else(
                        || if (grad.cx - 0.5).abs() < 1e-6 { 0.5 * vw } else { grad.cx },
                        |l| l.resolve(vw),
                    );
                    let cy = grad.cy_len.map_or_else(
                        || if (grad.cy - 0.5).abs() < 1e-6 { 0.5 * vh } else { grad.cy },
                        |l| l.resolve(vh),
                    );
                    let r = grad.r_len.map_or_else(
                        || if (grad.r - 0.5).abs() < 1e-6 { 0.5 * diag } else { grad.r },
                        |l| l.resolve(diag),
                    ).max(0.0);
                    let fx = grad.fx_len.map_or_else(
                        || if (grad.fx - grad.cx).abs() < 1e-6 { cx } else { grad.fx },
                        |l| l.resolve(vw),
                    );
                    let fy = grad.fy_len.map_or_else(
                        || if (grad.fy - grad.cy).abs() < 1e-6 { cy } else { grad.fy },
                        |l| l.resolve(vh),
                    );
                    let fr = grad.fr_len.map_or(grad.fr, |l| l.resolve(diag)).max(0.0);
                    (cx, cy, r, fx, fy, fr)
                }
            };
            let meta = GpuGradientMeta::from_radial(
                cx,
                cy,
                r,
                fx,
                fy,
                fr,
                &grad_to_content,
                grad.spread,
                alpha,
            );
            let (cxw, cyw) = grad_to_content.apply(cx, cy);
            let rx = r * grad_to_content.a.hypot(grad_to_content.b);
            let ry = r * grad_to_content.c.hypot(grad_to_content.d);
            let vp = VectorPaint::RadialGradient {
                cx: clamp_gradient_preview_param(cxw),
                cy: clamp_gradient_preview_param(cyw),
                rx: clamp_gradient_preview_param(rx),
                ry: clamp_gradient_preview_param(ry),
                stops: grad.stops.clone(),
            };
            Some((vp, meta))
        }
    }
}

fn transformed_bbox(bbox: [f32; 4], xf: &Transform2d) -> [f32; 4] {
    let corners = [
        xf.apply(bbox[0], bbox[1]),
        xf.apply(bbox[2], bbox[1]),
        xf.apply(bbox[0], bbox[3]),
        xf.apply(bbox[2], bbox[3]),
    ];
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    for (x, y) in corners {
        if x.is_finite() && y.is_finite() {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if min_x <= max_x && min_y <= max_y {
        [min_x, min_y, max_x, max_y]
    } else {
        [0.0; 4]
    }
}
