//! Shared SVG-to-Slug glyph emission helper used by `DrawSvgGlyph`.

use crate::makepad_platform::{vec4, Vec4f};
use crate::shader::draw_glyph::DrawGlyph;
use crate::svg::helpers::{doc_base_transform, walk_svg_scene};
use makepad_svg::document::{SvgDefs, SvgDocument, SvgPaint, Transform2d};
use makepad_svg::geometry::{dash_subpaths, expand_stroke_outline, flatten_path};
use makepad_svg::path::{FillRule, PathCmd, VectorPath};
use makepad_svg::resolve::SvgBudget;
use makepad_svg::values::LenContext;

/// Emits a full SVG document into a Slug `DrawGlyph` shape builder using the shared SVG 2 walker
/// and `SvgBudget` (handles fills, strokes, dashes, distinct `rx`/`ry`, `<use>`, `currentColor`).
pub fn emit_svg_to_glyph(dg: &mut DrawGlyph, doc: &SvgDocument, budget: &mut SvgBudget) {
    let (lw, lh) = doc.logical_size();
    let base_xf = doc_base_transform(doc, 0.0, 0.0, lw, lh);
    let default_fill = if doc.default_fill_black {
        SvgPaint::Color(0.0, 0.0, 0.0, 1.0)
    } else {
        SvgPaint::Color(1.0, 1.0, 1.0, 1.0)
    };
    walk_svg_scene(doc, &base_xf, 0.0, budget, &mut |leaf| {
        let eff_opacity = (leaf.parent_opacity * leaf.style.opacity).clamp(0.0, 1.0);
        if eff_opacity <= 0.0 {
            return;
        }
        let fill_paint = leaf.style.fill.as_ref().unwrap_or(&default_fill);
        if path_has_fillable_contour(&leaf.path) {
            if let Some(color) = resolve_glyph_paint_color(
                Some(fill_paint),
                leaf.style.fill_fallback,
                leaf.current_color,
                &doc.defs,
                leaf.style.fill_opacity * eff_opacity,
            ) {
                dg.set_color_vec4(color);
                dg.set_even_odd_fill(matches!(leaf.style.fill_rule, FillRule::EvenOdd));
                emit_path_to_glyph(dg, &leaf.path, &leaf.transform);
                dg.fill_layer();
            }
        }
        if let Some(stroke_color) = resolve_glyph_paint_color(
            leaf.style.stroke.as_ref(),
            leaf.style.stroke_fallback,
            leaf.current_color,
            &doc.defs,
            leaf.style.stroke_opacity * eff_opacity,
        ) {
            let diag = leaf.basis.0.hypot(leaf.basis.1) * std::f32::consts::FRAC_1_SQRT_2;
            let ctx = LenContext {
                basis: diag,
                font_size: leaf.style.font_size,
                root_font_size: 16.0,
            };
            let width = leaf.style.stroke_width_len.resolve_ctx(ctx).max(0.0);
            if width > 0.0 {
                let subs = flatten_path(&leaf.path, 0.15, 65_536);
                let dashed = if !leaf.style.stroke_dasharray_lens.is_empty() {
                    let pat: Vec<f32> = leaf
                        .style
                        .stroke_dasharray_lens
                        .iter()
                        .map(|l| l.resolve_ctx(ctx).max(0.0))
                        .collect();
                    dash_subpaths(&subs, &pat, leaf.style.stroke_dashoffset_len.resolve_ctx(ctx))
                } else if let Some(ref pat) = leaf.style.stroke_dasharray {
                    dash_subpaths(&subs, pat, leaf.style.stroke_dashoffset)
                } else {
                    subs
                };
                let outline = expand_stroke_outline(
                    &dashed,
                    width * 0.5,
                    leaf.style.stroke_linecap,
                    leaf.style.stroke_linejoin,
                    leaf.style.stroke_miterlimit,
                );
                if !outline.is_empty() {
                    dg.set_color_vec4(stroke_color);
                    dg.set_even_odd_fill(false);
                    for poly in &outline {
                        if poly.pts.len() < 3 {
                            continue;
                        }
                        let (x0, y0) = leaf.transform.apply(poly.pts[0][0], poly.pts[0][1]);
                        dg.move_to(x0, y0);
                        for &p in &poly.pts[1..] {
                            let (tx, ty) = leaf.transform.apply(p[0], p[1]);
                            dg.line_to(tx, ty);
                        }
                        dg.close();
                    }
                    dg.fill_layer();
                }
            }
        }
    });
}

fn path_has_fillable_contour(path: &VectorPath) -> bool {
    let mut pts = 0usize;
    for cmd in &path.cmds {
        match cmd {
            PathCmd::MoveTo(_, _) => pts = 1,
            PathCmd::LineTo(_, _) => {
                pts += 1;
                if pts >= 3 {
                    return true;
                }
            }
            PathCmd::BezierTo(_, _, _, _, _, _) => return true,
            PathCmd::Close | PathCmd::Winding(_) => {}
        }
    }
    false
}

fn emit_path_to_glyph(dg: &mut DrawGlyph, path: &VectorPath, xf: &Transform2d) {
    for cmd in &path.cmds {
        match *cmd {
            PathCmd::MoveTo(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                dg.move_to(tx, ty);
            }
            PathCmd::LineTo(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                dg.line_to(tx, ty);
            }
            PathCmd::BezierTo(a, b, c, d, x, y) => {
                let (ta, tb) = xf.apply(a, b);
                let (tc, td) = xf.apply(c, d);
                let (tx, ty) = xf.apply(x, y);
                dg.bezier_to(ta, tb, tc, td, tx, ty);
            }
            PathCmd::Close => dg.close(),
            PathCmd::Winding(_) => {}
        }
    }
}

fn resolve_glyph_paint_color(
    paint: Option<&SvgPaint>,
    fallback: Option<(f32, f32, f32, f32)>,
    current_color: (f32, f32, f32, f32),
    defs: &SvgDefs,
    alpha: f32,
) -> Option<Vec4f> {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return None;
    }
    match paint? {
        SvgPaint::None => None,
        SvgPaint::Color(r, g, b, a) => Some(vec4(*r, *g, *b, (*a * alpha).clamp(0.0, 1.0))),
        SvgPaint::CurrentColor => Some(vec4(
            current_color.0,
            current_color.1,
            current_color.2,
            (current_color.3 * alpha).clamp(0.0, 1.0),
        )),
        SvgPaint::GradientRef(id) => {
            if let Some(grad) = defs.gradients.get(id) {
                let c = grad.stops.first()?.color;
                let sa = c[3];
                if sa > 1e-6 {
                    Some(vec4(c[0] / sa, c[1] / sa, c[2] / sa, (sa * alpha).clamp(0.0, 1.0)))
                } else {
                    Some(vec4(0.0, 0.0, 0.0, 0.0))
                }
            } else {
                fallback.map(|(r, g, b, a)| vec4(r, g, b, (a * alpha).clamp(0.0, 1.0)))
            }
        }
    }
}
