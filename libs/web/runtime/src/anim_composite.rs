#![forbid(unsafe_code)]
//! Web Animations / CSS Animations `composite: add | accumulate` value composition.

use crate::anim_extra::CompositeOp;
use crate::anim_interp::{filter_lacuna, lcm_len, to_calc};
use makepad_web_css::layout_props::{AspectRatio, ObjectPosition, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_css::{
    BackgroundPosition, BackgroundSize, CalcNode, ComputedStyle, Filter,
    LengthOrAuto, LengthPercentage, LineHeight, PropId, TransformOp, TransformOrigin,
};
use makepad_web_types::Color;
use std::sync::Arc;
use PropId as P;

fn add_lp(a: &LengthPercentage, b: &LengthPercentage, nonnegative: bool) -> LengthPercentage {
    use LengthPercentage::*;
    let clamp = |v: f32| if nonnegative { v.max(0.0) } else { v };
    match (a, b) {
        (Px(x), Px(y)) => Px(clamp(x + y)),
        (Percent(x), Percent(y)) => Percent(clamp(x + y)),
        _ => {
            let sum = match (to_calc(a), to_calc(b)) {
                (CalcNode::Value { px: x, percent: u }, CalcNode::Value { px: y, percent: v }) => {
                    let (px, percent) = (x + y, u + v);
                    if percent == 0.0 {
                        return Px(clamp(px));
                    }
                    if px == 0.0 {
                        return Percent(clamp(percent));
                    }
                    let val = CalcNode::Value { px, percent };
                    if !nonnegative || (px >= 0.0 && percent >= 0.0) {
                        return Calc(Arc::new(val));
                    }
                    val
                }
                (ca, cb) => CalcNode::Sum(vec![ca, cb]),
            };
            Calc(Arc::new(if nonnegative {
                CalcNode::Max(vec![sum, CalcNode::Value { px: 0.0, percent: 0.0 }])
            } else {
                sum
            }))
        }
    }
}

fn add_size(a: &LengthOrAuto, b: &LengthOrAuto, nonnegative: bool) -> LengthOrAuto {
    match (a, b) {
        (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(add_lp(x, y, nonnegative)),
        _ => b.clone(),
    }
}

fn add_color(a: Color, b: Color) -> Color {
    let a1 = f32::from(a.a) / 255.0;
    let a2 = f32::from(b.a) / 255.0;
    let alpha = (a1 + a2).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        ((f32::from(x) * a1 + f32::from(y) * a2) / alpha).clamp(0.0, 255.0).round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), (alpha * 255.0).round() as u8)
}

fn unit_axis(axis: [f32; 3]) -> Option<[f32; 3]> {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    (len > 0.0 && len.is_finite()).then(|| [axis[0] / len, axis[1] / len, axis[2] / len])
}

fn compose_rotate(a: Option<([f32; 3], f32)>, b: Option<([f32; 3], f32)>) -> Option<([f32; 3], f32)> {
    match (a, b) {
        (None, None) => None,
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (Some((ax, ang_a)), Some((bx, ang_b))) => {
            let ua = unit_axis(ax).unwrap_or([0.0, 0.0, 1.0]);
            let ub = unit_axis(bx).unwrap_or([0.0, 0.0, 1.0]);
            if (ua[0] - ub[0]).abs() < 1e-5 && (ua[1] - ub[1]).abs() < 1e-5 && (ua[2] - ub[2]).abs() < 1e-5 {
                return Some((ua, ang_a + ang_b));
            }
            if (ua[0] + ub[0]).abs() < 1e-5 && (ua[1] + ub[1]).abs() < 1e-5 && (ua[2] + ub[2]).abs() < 1e-5 {
                return Some((ua, ang_a - ang_b));
            }
            let quat = |u: [f32; 3], ang: f32| {
                let (s, c) = (ang * 0.5).sin_cos();
                [u[0] * s, u[1] * s, u[2] * s, c]
            };
            let qa = quat(ua, ang_a);
            let qb = quat(ub, ang_b);
            let q = [
                qa[3] * qb[0] + qa[0] * qb[3] + qa[1] * qb[2] - qa[2] * qb[1],
                qa[3] * qb[1] - qa[0] * qb[2] + qa[1] * qb[3] + qa[2] * qb[0],
                qa[3] * qb[2] + qa[0] * qb[1] - qa[1] * qb[0] + qa[2] * qb[3],
                qa[3] * qb[3] - qa[0] * qb[0] - qa[1] * qb[1] - qa[2] * qb[2],
            ];
            let s = (1.0 - q[3] * q[3]).max(0.0).sqrt();
            if s < 1e-6 {
                Some(([0.0, 0.0, 1.0], 0.0))
            } else {
                Some(([q[0] / s, q[1] / s, q[2] / s], 2.0 * q[3].clamp(-1.0, 1.0).acos()))
            }
        }
    }
}

fn compose_transforms(a: &[TransformOp], b: &[TransformOp], op: CompositeOp) -> Vec<TransformOp> {
    crate::anim_transform3d::compose_transforms_3d(a, b, op, add_lp, compose_rotate)
}

fn accumulate_filter(a: Filter, b: Filter) -> Option<Filter> {
    Some(match (a, b) {
        (Filter::Blur(x), Filter::Blur(y)) => Filter::Blur(x + y),
        (Filter::Brightness(x), Filter::Brightness(y)) => Filter::Brightness(x + y - 1.0),
        (Filter::Contrast(x), Filter::Contrast(y)) => Filter::Contrast(x + y - 1.0),
        (Filter::Grayscale(x), Filter::Grayscale(y)) => Filter::Grayscale(x + y),
        (Filter::Invert(x), Filter::Invert(y)) => Filter::Invert(x + y),
        (Filter::Opacity(x), Filter::Opacity(y)) => Filter::Opacity(x + y - 1.0),
        (Filter::Saturate(x), Filter::Saturate(y)) => Filter::Saturate(x + y - 1.0),
        (Filter::Sepia(x), Filter::Sepia(y)) => Filter::Sepia(x + y),
        (Filter::HueRotate(x), Filter::HueRotate(y)) => Filter::HueRotate(x + y),
        (
            Filter::DropShadow { x: x1, y: y1, blur: b1, color: c1 },
            Filter::DropShadow { x: x2, y: y2, blur: b2, color: c2 },
        ) => Filter::DropShadow { x: x1 + x2, y: y1 + y2, blur: (b1 + b2).max(0.0), color: add_color(c1, c2) },
        _ => return None,
    })
}

fn compose_filters(a: &[Filter], b: &[Filter], op: CompositeOp) -> Vec<Filter> {
    if op == CompositeOp::Accumulate && !a.is_empty() && !b.is_empty() {
        let len = a.len().max(b.len());
        let mut acc = Vec::with_capacity(len);
        let ok = (0..len).all(|i| {
            let x = a.get(i).copied().unwrap_or_else(|| filter_lacuna(&b[i]));
            let y = b.get(i).copied().unwrap_or_else(|| filter_lacuna(&a[i]));
            if let Some(m) = accumulate_filter(x, y) {
                acc.push(m);
                true
            } else {
                false
            }
        });
        return if ok { acc } else { b.to_vec() };
    }
    let mut out = a.to_vec();
    out.extend_from_slice(b);
    out
}

/// One `background-position-x` / `-y` list added to another, layer by layer over their
/// least common multiple.
fn compose_bg_axis(a: &[LengthPercentage], b: &[LengthPercentage]) -> Vec<LengthPercentage> {
    let n = lcm_len(a.len(), b.len());
    let zero = LengthPercentage::Percent(0.0);
    (0..n).map(|i| {
        let pa = a.get(i % a.len().max(1)).unwrap_or(&zero);
        let pb = b.get(i % b.len().max(1)).unwrap_or(&zero);
        add_lp(pa, pb, false)
    }).collect()
}

fn compose_bg_sizes(a: &[BackgroundSize], b: &[BackgroundSize]) -> Vec<BackgroundSize> {
    if !crate::anim_interp::bg_sizes_interpolable(a, b) {
        return b.to_vec();
    }
    let n = lcm_len(a.len(), b.len());
    let def = BackgroundSize::Auto;
    (0..n).map(|i| {
        let sa = a.get(i % a.len().max(1)).unwrap_or(&def);
        let sb = b.get(i % b.len().max(1)).unwrap_or(&def);
        match (sa, sb) {
            (BackgroundSize::Explicit(aw, ah), BackgroundSize::Explicit(bw, bh)) => {
                BackgroundSize::Explicit(add_size(aw, bw, true), add_size(ah, bh, true))
            }
            _ => sb.clone(),
        }
    }).collect()
}

fn add_breadth(a: &TrackBreadth, b: &TrackBreadth) -> Option<TrackBreadth> {
    match (a, b) {
        (TrackBreadth::Length(x), TrackBreadth::Length(y)) => Some(TrackBreadth::Length(add_lp(x, y, true))),
        (TrackBreadth::Fr(x), TrackBreadth::Fr(y)) => Some(TrackBreadth::Fr((x + y).max(0.0))),
        _ => None,
    }
}

fn add_track_size(a: &TrackSize, b: &TrackSize) -> Option<TrackSize> {
    match (a, b) {
        (TrackSize::Single(x), TrackSize::Single(y)) => add_breadth(x, y).map(TrackSize::Single),
        (TrackSize::MinMax(a1, a2), TrackSize::MinMax(b1, b2)) => {
            Some(TrackSize::MinMax(add_breadth(a1, b1).unwrap_or_else(|| b1.clone()), add_breadth(a2, b2).unwrap_or_else(|| b2.clone())))
        }
        (TrackSize::FitContent(x), TrackSize::FitContent(y)) => Some(TrackSize::FitContent(add_lp(x, y, true))),
        _ => None,
    }
}

fn compose_grid_tracks(a: &[TrackEntry], b: &[TrackEntry]) -> Vec<TrackEntry> {
    let flat = |list: &[TrackEntry]| -> Option<Vec<TrackSize>> {
        let mut v = Vec::new();
        for e in list {
            match e {
                TrackEntry::LineNames(_) => {}
                TrackEntry::Size(s) => v.push(s.clone()),
                TrackEntry::Repeat(TrackRepeat::Count(n), ts) => {
                    for _ in 0..*n { v.extend(ts.iter().cloned()); }
                }
                _ => return None,
            }
        }
        Some(v)
    };
    let (Some(fa), Some(fb)) = (flat(a), flat(b)) else { return b.to_vec() };
    if fa.is_empty() || fa.len() != fb.len() {
        return b.to_vec();
    }
    let added: Vec<TrackSize> = fa.iter().zip(fb.iter())
        .map(|(x, y)| add_track_size(x, y).unwrap_or_else(|| y.clone()))
        .collect();
    let mut out = Vec::new();
    let mut idx = 0usize;
    for e in b {
        match e {
            TrackEntry::LineNames(n) => out.push(TrackEntry::LineNames(n.clone())),
            TrackEntry::Size(_) => {
                if let Some(t) = added.get(idx) { out.push(TrackEntry::Size(t.clone())); }
                idx += 1;
            }
            TrackEntry::Repeat(TrackRepeat::Count(n), ts) => {
                let k = ts.len();
                let c = (*n as usize) * k;
                if k > 0 && idx + c <= added.len() {
                    let first = &added[idx..idx + k];
                    if (1..*n as usize).all(|r| &added[idx + r * k..idx + (r + 1) * k] == first) {
                        out.push(TrackEntry::Repeat(TrackRepeat::Count(*n), first.to_vec()));
                    } else {
                        for t in &added[idx..idx + c] { out.push(TrackEntry::Size(t.clone())); }
                    }
                }
                idx += c;
            }
            other => out.push(other.clone()),
        }
    }
    out
}

/// Composes `kf` onto `underlying` for `prop` using `op` (`Add` or `Accumulate`).
/// Additive (and accumulative) `clip-path`: two basic shapes of one kind in one reference
/// box add their lengths, positions and corner radii (CSS Shapes 1 §4.1, "Interpolating
/// basic shapes", whose addition follows the interpolation's pairing); any other pair
/// leaves the keyframe's shape, as `replace` would.
fn compose_clip_path(u: &ComputedStyle, k: &ComputedStyle, out: &mut ComputedStyle) {
    use crate::anim_interp::{add_shape_rounding, shape_box};
    use makepad_web_css::{BackgroundPosition, ClipPath as C, Edges, ShapeRadius as R};
    let ext = |s: &ComputedStyle| s.box_style.ext.as_ref().and_then(|e| e.extra(P::ClipPath)).map(str::to_owned);
    let (text_u, text_k) = (ext(u), ext(k));
    let ((su, box_u), (sk, box_k)) = (shape_box(text_u.as_deref()), shape_box(text_k.as_deref()));
    if box_u != box_k { return; }
    let pos = |x: &BackgroundPosition, y: &BackgroundPosition| BackgroundPosition { x: add_lp(&x.x, &y.x, false), y: add_lp(&x.y, &y.y, false) };
    out.box_style.clip_path = match (&u.box_style.clip_path, &k.box_style.clip_path) {
        (C::Inset { edges: e1, radii: r1 }, C::Inset { edges: e2, radii: r2 }) => C::Inset {
            edges: Edges { top: add_lp(&e1.top, &e2.top, false), right: add_lp(&e1.right, &e2.right, false),
                bottom: add_lp(&e1.bottom, &e2.bottom, false), left: add_lp(&e1.left, &e2.left, false) },
            radii: std::array::from_fn(|i| add_lp(&r1[i], &r2[i], true)),
        },
        (C::Circle { r: R::Length(r1), at: a1 }, C::Circle { r: R::Length(r2), at: a2 }) =>
            C::Circle { r: R::Length(add_lp(r1, r2, true)), at: pos(a1, a2) },
        (C::Ellipse { rx: R::Length(x1), ry: R::Length(y1), at: a1 }, C::Ellipse { rx: R::Length(x2), ry: R::Length(y2), at: a2 }) =>
            C::Ellipse { rx: R::Length(add_lp(x1, x2, true)), ry: R::Length(add_lp(y1, y2, true)), at: pos(a1, a2) },
        (C::Polygon { even_odd: e1, points: p1 }, C::Polygon { even_odd: e2, points: p2 }) if e1 == e2 && p1.len() == p2.len() =>
            C::Polygon { even_odd: *e1, points: p1.iter().zip(p2).map(|((x1, y1), (x2, y2))| (add_lp(x1, x2, false), add_lp(y1, y2, false))).collect() },
        _ => return,
    };
    // The keyframe's stored text no longer describes the shape: serialize the sum, then add
    // the radii only the text carries (elliptical inset corners, a polygon's `round`).
    if let Some(e) = &mut out.box_style.ext { e.set_extra(P::ClipPath, None); }
    let rounded = [su, sk].into_iter().flatten().any(|s| s.contains(" / ") || s.contains("round ") && s.starts_with("polygon("));
    if box_k == "border-box" && !rounded { return; }
    let serialize = |s: &ComputedStyle| makepad_web_css::serialize_computed_property(s, None, None, Default::default(), "clip-path");
    let mut css = serialize(out);
    if rounded {
        let (a, b) = (su.map_or_else(|| serialize(u), str::to_owned), sk.map_or_else(|| serialize(k), str::to_owned));
        if let Some(sum) = add_shape_rounding(&a, &b, &css) { css = sum; }
    }
    let text = if box_k == "border-box" { css } else { format!("{css} {box_k}") };
    out.box_style.ext.get_or_insert_with(Default::default).set_extra(P::ClipPath, Some(text));
}

pub(crate) fn compose_property(
    prop: P,
    underlying: &ComputedStyle,
    kf: &ComputedStyle,
    op: CompositeOp,
) -> ComputedStyle {
    if op == CompositeOp::Replace {
        return kf.clone();
    }
    let mut out = kf.clone();
    if crate::anim_extra::composite_size_value(prop, underlying, kf, &mut out) {
        return out;
    }
    let (ub, kb) = (&underlying.box_style, &kf.box_style);
    let (ui, ki) = (&underlying.inherited, &kf.inherited);
    match prop {
        P::Color => {
            let inh = Arc::make_mut(&mut out.inherited);
            inh.color = add_color(ui.color, ki.color);
            if let Some(ext) = inh.ext.as_mut() { Arc::make_mut(ext).color_css = None; }
        }
        P::FontSize => Arc::make_mut(&mut out.inherited).font_size = (ui.font_size + ki.font_size).max(0.0),
        P::FontWeight => Arc::make_mut(&mut out.inherited).set_computed_font_weight((ui.computed_font_weight() + ki.computed_font_weight()).clamp(1., 1000.)),
        P::LineHeight => {
            Arc::make_mut(&mut out.inherited).line_height = match (ui.line_height, ki.line_height) {
                (LineHeight::Px(x), LineHeight::Px(y)) => LineHeight::Px((x + y).max(0.0)),
                (LineHeight::Number(x), LineHeight::Number(y)) => LineHeight::Number((x + y).max(0.0)),
                _ => ki.line_height,
            };
        }
        P::LetterSpacing => Arc::make_mut(&mut out.inherited).letter_spacing = ui.letter_spacing + ki.letter_spacing,
        P::WordSpacing => Arc::make_mut(&mut out.inherited).word_spacing = ui.word_spacing + ki.word_spacing,
        P::TextIndent => {
            let fu = ui.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            let fk = ki.ext.as_ref().map_or(0, |e| e.text_indent_flags);
            if fu == fk {
                Arc::make_mut(&mut out.inherited).text_indent = add_lp(&ui.text_indent, &ki.text_indent, false);
            }
        }
        P::BorderSpacingH => Arc::make_mut(&mut out.inherited).border_spacing_h = (ui.border_spacing_h + ki.border_spacing_h).max(0.0),
        P::BorderSpacingV => Arc::make_mut(&mut out.inherited).border_spacing_v = (ui.border_spacing_v + ki.border_spacing_v).max(0.0),
        P::Width => out.box_style.width = add_size(&ub.width, &kb.width, true),
        P::Height => out.box_style.height = add_size(&ub.height, &kb.height, true),
        P::MinWidth => out.box_style.min_width = add_size(&ub.min_width, &kb.min_width, true),
        P::MinHeight => out.box_style.min_height = add_size(&ub.min_height, &kb.min_height, true),
        P::MaxWidth => out.box_style.max_width = add_size(&ub.max_width, &kb.max_width, true),
        P::MaxHeight => out.box_style.max_height = add_size(&ub.max_height, &kb.max_height, true),
        P::FlexBasis => out.box_style.flex_basis = add_size(&ub.flex_basis, &kb.flex_basis, true),
        P::MarginTop => out.box_style.margin.top = add_size(&ub.margin.top, &kb.margin.top, false),
        P::MarginRight => out.box_style.margin.right = add_size(&ub.margin.right, &kb.margin.right, false),
        P::MarginBottom => out.box_style.margin.bottom = add_size(&ub.margin.bottom, &kb.margin.bottom, false),
        P::MarginLeft => out.box_style.margin.left = add_size(&ub.margin.left, &kb.margin.left, false),
        P::Top => out.box_style.inset.top = add_size(&ub.inset.top, &kb.inset.top, false),
        P::Right => out.box_style.inset.right = add_size(&ub.inset.right, &kb.inset.right, false),
        P::Bottom => out.box_style.inset.bottom = add_size(&ub.inset.bottom, &kb.inset.bottom, false),
        P::Left => out.box_style.inset.left = add_size(&ub.inset.left, &kb.inset.left, false),
        P::PaddingTop => out.box_style.padding.top = add_lp(&ub.padding.top, &kb.padding.top, true),
        P::PaddingRight => out.box_style.padding.right = add_lp(&ub.padding.right, &kb.padding.right, true),
        P::PaddingBottom => out.box_style.padding.bottom = add_lp(&ub.padding.bottom, &kb.padding.bottom, true),
        P::PaddingLeft => out.box_style.padding.left = add_lp(&ub.padding.left, &kb.padding.left, true),
        P::BorderTopWidth => out.box_style.border_width.top = (ub.border_width.top + kb.border_width.top).max(0.0),
        P::BorderRightWidth => out.box_style.border_width.right = (ub.border_width.right + kb.border_width.right).max(0.0),
        P::BorderBottomWidth => out.box_style.border_width.bottom = (ub.border_width.bottom + kb.border_width.bottom).max(0.0),
        P::BorderLeftWidth => out.box_style.border_width.left = (ub.border_width.left + kb.border_width.left).max(0.0),
        P::BorderTopColor => out.box_style.border_color[0] = add_color(ub.border_color[0], kb.border_color[0]),
        P::BorderRightColor => out.box_style.border_color[1] = add_color(ub.border_color[1], kb.border_color[1]),
        P::BorderBottomColor => out.box_style.border_color[2] = add_color(ub.border_color[2], kb.border_color[2]),
        P::BorderLeftColor => out.box_style.border_color[3] = add_color(ub.border_color[3], kb.border_color[3]),
        P::BorderTopLeftRadius => out.box_style.border_radius[0] = add_lp(&ub.border_radius[0], &kb.border_radius[0], true),
        P::BorderTopRightRadius => out.box_style.border_radius[1] = add_lp(&ub.border_radius[1], &kb.border_radius[1], true),
        P::BorderBottomRightRadius => out.box_style.border_radius[2] = add_lp(&ub.border_radius[2], &kb.border_radius[2], true),
        P::BorderBottomLeftRadius => out.box_style.border_radius[3] = add_lp(&ub.border_radius[3], &kb.border_radius[3], true),
        P::BackgroundColor => out.box_style.background_color = add_color(ub.background_color, kb.background_color),
        P::TextDecorationColor => {
            let uc = ub.text_decoration_color.unwrap_or(ui.color);
            let kc = kb.text_decoration_color.unwrap_or(ki.color);
            out.box_style.text_decoration_color = Some(add_color(uc, kc));
        }
        P::Opacity => out.box_style.opacity = (ub.opacity + kb.opacity).clamp(0.0, 1.0),
        P::FlexGrow => out.box_style.flex_grow = (ub.flex_grow + kb.flex_grow).max(0.0),
        P::FlexShrink => out.box_style.flex_shrink = (ub.flex_shrink + kb.flex_shrink).max(0.0),
        P::ColumnGap => out.box_style.column_gap = add_lp(&ub.column_gap, &kb.column_gap, true),
        P::RowGap => out.box_style.row_gap = add_lp(&ub.row_gap, &kb.row_gap, true),
        P::Order => out.box_style.order = ub.order.saturating_add(kb.order),
        P::ZIndex => {
            out.box_style.z_index = match (ub.z_index, kb.z_index) {
                (Some(x), Some(y)) => Some(x.saturating_add(y)),
                _ => kb.z_index,
            };
        }
        P::ClipPath => compose_clip_path(underlying, kf, &mut out),
        P::Transform => {
            out.box_style.transform = compose_transforms(&ub.transform, &kb.transform, op);
            if op != CompositeOp::Accumulate {
                let text = crate::anim_transform3d::concat_slot_text(ub, kb);
                if text.is_some() || out.box_style.ext.is_some() {
                    out.box_style.ext.get_or_insert_with(Default::default).set_extra(P::Transform, text);
                }
            }
        }
        P::Translate => {
            let zero = (LengthPercentage::ZERO, LengthPercentage::ZERO, 0.0);
            out.box_style.translate = if ub.translate.is_none() && kb.translate.is_none() {
                None
            } else {
                let (ux, uy, uz) = ub.translate.as_ref().unwrap_or(&zero);
                let (kx, ky, kz) = kb.translate.as_ref().unwrap_or(&zero);
                Some((add_lp(ux, kx, false), add_lp(uy, ky, false), uz + kz))
            };
        }
        P::Scale => {
            out.box_style.scale = if ub.scale.is_none() && kb.scale.is_none() {
                None
            } else {
                let u = ub.scale.unwrap_or([1.0, 1.0, 1.0]);
                let k = kb.scale.unwrap_or([1.0, 1.0, 1.0]);
                Some(if op == CompositeOp::Accumulate {
                    [u[0] + k[0] - 1.0, u[1] + k[1] - 1.0, u[2] + k[2] - 1.0]
                } else {
                    [u[0] * k[0], u[1] * k[1], u[2] * k[2]]
                })
            };
        }
        P::Rotate => out.box_style.rotate = compose_rotate(ub.rotate, kb.rotate),
        P::TransformOrigin => {
            out.box_style.transform_origin = TransformOrigin {
                x: add_lp(&ub.transform_origin.x, &kb.transform_origin.x, false),
                y: add_lp(&ub.transform_origin.y, &kb.transform_origin.y, false),
            };
            let zu = ub.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let zk = kb.ext.as_ref().map_or(0.0, |e| e.transform_origin_z);
            let z = zu + zk;
            if z != 0.0 || out.box_style.ext.is_some() {
                out.box_style.ext.get_or_insert_with(Default::default).transform_origin_z = z;
            }
        }
        P::PerspectiveOrigin => {
            let center = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
            let pu = ub.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
            let pk = kb.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
            out.box_style.ext.get_or_insert_with(Default::default).perspective_origin = Some(BackgroundPosition {
                x: add_lp(&pu.x, &pk.x, false),
                y: add_lp(&pu.y, &pk.y, false),
            });
        }
        P::ObjectPosition => {
            out.box_style.object_position = ObjectPosition {
                x: add_lp(&ub.object_position.x, &kb.object_position.x, false),
                y: add_lp(&ub.object_position.y, &kb.object_position.y, false),
            };
        }
        P::BackgroundPositionX | P::BackgroundPositionY => {
            let is_y = prop == P::BackgroundPositionY;
            out.box_style.set_bg_position_axis(is_y, compose_bg_axis(&ub.bg_position_axis(is_y), &kb.bg_position_axis(is_y)));
        }
        P::BackgroundSize => {
            out.box_style.background_sizes = compose_bg_sizes(&ub.background_sizes, &kb.background_sizes);
        }
        P::BoxShadow => {
            let mut list = ub.box_shadow.clone();
            list.extend_from_slice(&kb.box_shadow);
            out.box_style.box_shadow = list;
        }
        P::Filter | P::BackdropFilter => {
            let (under, over, has_url) = if prop == P::Filter {
                (&ub.filter, &kb.filter, [ub, kb].iter().any(|b| b.ext.as_ref().is_some_and(|e| e.filter_css.is_some())))
            } else {
                (&ub.backdrop_filter, &kb.backdrop_filter, [ub, kb].iter().any(|b| b.ext.as_ref().is_some_and(|e| e.backdrop_filter_css.is_some())))
            };
            // URLs prevent accumulation. Addition concatenates both the CSS
            // representation and the paintable operations on either side.
            if has_url && op == CompositeOp::Accumulate { return out; }
            let list = compose_filters(under, over, op);
            if prop == P::Filter { out.box_style.filter = list; }
            else { out.box_style.backdrop_filter = list; }
            if has_url {
                let css = |style| makepad_web_css::serialize_computed_property(style, None, None, Default::default(), prop.name());
                let value = [css(underlying), css(kf)].into_iter().filter(|s| s != "none").collect::<Vec<_>>().join(" ");
                let ext = out.box_style.ext.get_or_insert_with(Default::default);
                if prop == P::Filter { ext.filter_css = Some(value); } else { ext.backdrop_filter_css = Some(value); }
            }
        }
        P::AspectRatio => {
            if ub.aspect_ratio.auto == kb.aspect_ratio.auto {
                if let (Some((w1, h1)), Some((w2, h2))) = (ub.aspect_ratio.ratio, kb.aspect_ratio.ratio) {
                    let (r1, r2) = (w1 / h1, w2 / h2);
                    if r1.is_finite() && r1 > 0.0 && r2.is_finite() && r2 > 0.0 {
                        out.box_style.aspect_ratio = AspectRatio { auto: ub.aspect_ratio.auto, ratio: Some((r1 * r2, 1.0)) };
                    }
                }
            }
        }
        P::GridTemplateColumns => out.box_style.grid_template_columns = compose_grid_tracks(&ub.grid_template_columns, &kb.grid_template_columns),
        P::GridTemplateRows => out.box_style.grid_template_rows = compose_grid_tracks(&ub.grid_template_rows, &kb.grid_template_rows),
        P::Clip => {
            if let (Some(u), Some(k)) = (ub.clip, kb.clip) {
                if (0..4).all(|i| u[i].is_some() == k[i].is_some()) {
                    out.box_style.clip = Some(std::array::from_fn(|i| match (u[i], k[i]) {
                        (Some(x), Some(y)) => Some(x + y),
                        _ => None,
                    }));
                }
            }
        }
        P::OutlineWidth => out.box_style.outline_width = (ub.outline_width + kb.outline_width).max(0.0),
        P::OutlineColor => out.box_style.outline_color = add_color(ub.outline_color, kb.outline_color),
        P::OutlineOffset => out.box_style.outline_offset = ub.outline_offset + kb.outline_offset,
        // `none` does not add: the keyframe value replaces it.
        P::Perspective => {
            if let (Some(u), Some(k)) = (ub.perspective(), kb.perspective()) {
                out.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(format!("{}px", u + k)));
            }
        }
        P::MaskBorderSlice | P::MaskBorderWidth | P::MaskBorderOutset => {
            if let Some(css) = makepad_web_css::mask_border_add(prop, underlying, kf) {
                makepad_web_css::set_mask_border(&mut out.box_style, prop, css);
            }
        }
        _ => {}
    }
    out
}
