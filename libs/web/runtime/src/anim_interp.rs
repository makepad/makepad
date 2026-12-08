//! Continuous interpolation primitives for extended CSS animation properties
//! (`filter`, `backdrop-filter`, `background-position`/`size`, `clip`,
//! `clip-path`, `aspect-ratio`, `grid-template-*`, `box-shadow`, `transform`).
#![forbid(unsafe_code)]

use makepad_web_css::layout_props::{AspectRatio, TrackBreadth, TrackEntry, TrackRepeat, TrackSize};
use makepad_web_css::{
    BackgroundPosition, BackgroundSize, BoxShadow, CalcNode, ClipPath, Filter, LengthOrAuto,
    LengthPercentage, ShapeRadius, TransformOp,
};
use makepad_web_types::Color;
use std::sync::Arc;

pub(crate) fn lerp(a: f32, b: f32, p: f32) -> f32 {
    let p = f64::from(p);
    let v = if p == 0.0 { f64::from(a) }
        else if p == 1.0 { f64::from(b) }
        else { f64::from(a) * (1.0 - p) + f64::from(b) * p };
    if v.is_nan() { 0.0 } else { v.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32 }
}

// The transition sampler calls this entry point by its original name.
pub(crate) use sample_special_length as nonfinite_length;

/// Samples intrinsic sizing expressions and nonfinite numeric lengths.
/// Transitions operate on computed endpoints (already range checked); an
/// animation keyframe can retain infinity inside its interpolated calculation.
pub(crate) fn sample_special_length(
    prop: makepad_web_css::PropId, a: &makepad_web_css::ComputedStyle, b: &makepad_web_css::ComputedStyle,
    p: f32, transition: bool, out: &mut makepad_web_css::ComputedStyle,
) -> bool {
    use makepad_web_css::PropId as P;
    if crate::anim_extra::sample_size_basis(prop, a, b, p, transition, out) { return true; }
    let (a, b, out) = (&a.box_style, &b.box_style, &mut out.box_style);
    let (a, b, target, nonnegative) = match prop {
        P::Left => (&a.inset.left, &b.inset.left, &mut out.inset.left, false),
        P::Right => (&a.inset.right, &b.inset.right, &mut out.inset.right, false),
        P::Top => (&a.inset.top, &b.inset.top, &mut out.inset.top, false),
        P::Bottom => (&a.inset.bottom, &b.inset.bottom, &mut out.inset.bottom, false),
        P::Width => (&a.width, &b.width, &mut out.width, true),
        P::Height => (&a.height, &b.height, &mut out.height, true),
        P::MinWidth => (&a.min_width, &b.min_width, &mut out.min_width, true),
        P::MinHeight => (&a.min_height, &b.min_height, &mut out.min_height, true),
        P::MaxWidth => (&a.max_width, &b.max_width, &mut out.max_width, true),
        P::MaxHeight => (&a.max_height, &b.max_height, &mut out.max_height, true),
        P::FlexBasis => (&a.flex_basis, &b.flex_basis, &mut out.flex_basis, true),
        _ => return false,
    };
    let (LengthOrAuto::Length(LengthPercentage::Px(x)), LengthOrAuto::Length(LengthPercentage::Px(y))) = (a, b)
        else { return false };
    if x.is_finite() && y.is_finite() { return false; }
    let endpoint = |v: f32| if !transition { v } else if v.is_nan() { 0. } else { v.clamp(f32::MIN, f32::MAX) };
    let value = lerp(endpoint(*x), endpoint(*y), p);
    *target = LengthOrAuto::px(if nonnegative { value.max(0.) } else { value });
    true
}

pub(crate) fn positive(a: f32, b: f32, p: f32) -> f32 {
    lerp(a, b, p).max(0.0)
}

pub(crate) fn mix_color(a: Color, b: Color, p: f32) -> Color {
    let alpha = lerp(a.a as f32, b.a as f32, p).clamp(0.0, 255.0);
    if alpha <= 0.0 {
        return Color::TRANSPARENT;
    }
    let ch = |x: u8, y: u8| {
        (lerp(f32::from(x) * f32::from(a.a), f32::from(y) * f32::from(b.a), p) / alpha)
            .clamp(0.0, 255.0)
            .round() as u8
    };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), alpha.round() as u8)
}

pub(crate) fn to_calc(v: &LengthPercentage) -> CalcNode {
    match v {
        LengthPercentage::Px(px) => CalcNode::Value { px: *px, percent: 0.0 },
        LengthPercentage::Percent(percent) => CalcNode::Value { px: 0.0, percent: *percent },
        LengthPercentage::Calc(c) => (**c).clone(),
    }
}

pub(crate) fn mix_lp(a: &LengthPercentage, b: &LengthPercentage, p: f32, nonnegative: bool) -> LengthPercentage {
    use LengthPercentage::*;
    let clamp = |v: f32| if nonnegative { v.max(0.0) } else { v };
    match (a, b) {
        (Px(x), Px(y)) => Px(clamp(lerp(*x, *y, p))),
        (Percent(x), Percent(y)) => Percent(clamp(lerp(*x, *y, p))),
        _ => {
            let sum = match (to_calc(a), to_calc(b)) {
                (CalcNode::Value { px: x, percent: u }, CalcNode::Value { px: y, percent: v }) => {
                    let (px, percent) = (lerp(x, y, p), lerp(u, v, p));
                    if px == 0.0 {
                        return Percent(clamp(percent));
                    }
                    let value = CalcNode::Value { px, percent };
                    if !nonnegative || (px >= 0.0 && percent >= 0.0) {
                        return Calc(Arc::new(value));
                    }
                    value
                }
                (ca, cb) => CalcNode::Sum(vec![CalcNode::Scale(Box::new(ca), 1.0 - p), CalcNode::Scale(Box::new(cb), p)]),
            };
            Calc(Arc::new(if nonnegative {
                CalcNode::Max(vec![sum, CalcNode::Value { px: 0.0, percent: 0.0 }])
            } else {
                sum
            }))
        }
    }
}

pub(crate) fn mix_pos(a: &BackgroundPosition, b: &BackgroundPosition, p: f32) -> BackgroundPosition {
    BackgroundPosition { x: mix_lp(&a.x, &b.x, p, false), y: mix_lp(&a.y, &b.y, p, false) }
}

pub(crate) fn lcm_len(a: usize, b: usize) -> usize {
    let (a, b) = (a.max(1), b.max(1));
    let (mut x, mut y) = (a, b);
    while y != 0 {
        let t = x % y;
        x = y;
        y = t;
    }
    ((a / x).saturating_mul(b)).min(64)
}

pub(crate) fn filter_lacuna(f: &Filter) -> Filter {
    match *f {
        Filter::Blur(_) => Filter::Blur(0.0),
        Filter::Brightness(_) => Filter::Brightness(1.0),
        Filter::Contrast(_) => Filter::Contrast(1.0),
        Filter::Grayscale(_) => Filter::Grayscale(0.0),
        Filter::Invert(_) => Filter::Invert(0.0),
        Filter::Opacity(_) => Filter::Opacity(1.0),
        Filter::Saturate(_) => Filter::Saturate(1.0),
        Filter::Sepia(_) => Filter::Sepia(0.0),
        Filter::HueRotate(_) => Filter::HueRotate(0.0),
        Filter::DropShadow { .. } => Filter::DropShadow { x: 0.0, y: 0.0, blur: 0.0, color: Color::TRANSPARENT },
    }
}

pub(crate) fn filters_interpolable(a: &[Filter], a_css: Option<&str>, b: &[Filter], b_css: Option<&str>) -> bool {
    if a_css.is_some() || b_css.is_some() {
        return false;
    }
    if a.is_empty() && b.is_empty() {
        return true;
    }
    a.iter().zip(b.iter()).all(|(x, y)| std::mem::discriminant(x) == std::mem::discriminant(y))
}

pub(crate) fn mix_filter_list(
    a: &[Filter], a_css: Option<&str>, b: &[Filter], b_css: Option<&str>, p: f32,
) -> (Vec<Filter>, Option<String>) {
    if !filters_interpolable(a, a_css, b, b_css) {
        return if p < 0.5 {
            (a.to_vec(), a_css.map(str::to_owned))
        } else {
            (b.to_vec(), b_css.map(str::to_owned))
        };
    }
    let len = a.len().max(b.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or_else(|| filter_lacuna(&b[i]));
        let y = b.get(i).copied().unwrap_or_else(|| filter_lacuna(&a[i]));
        let f = match (x, y) {
            (Filter::Blur(u), Filter::Blur(v)) => Filter::Blur(positive(u, v, p)),
            (Filter::Brightness(u), Filter::Brightness(v)) => Filter::Brightness(positive(u, v, p)),
            (Filter::Contrast(u), Filter::Contrast(v)) => Filter::Contrast(positive(u, v, p)),
            (Filter::Grayscale(u), Filter::Grayscale(v)) => Filter::Grayscale(lerp(u, v, p).clamp(0.0, 1.0)),
            (Filter::Invert(u), Filter::Invert(v)) => Filter::Invert(lerp(u, v, p).clamp(0.0, 1.0)),
            (Filter::Opacity(u), Filter::Opacity(v)) => Filter::Opacity(lerp(u, v, p).clamp(0.0, 1.0)),
            (Filter::Saturate(u), Filter::Saturate(v)) => Filter::Saturate(positive(u, v, p)),
            (Filter::Sepia(u), Filter::Sepia(v)) => Filter::Sepia(lerp(u, v, p).clamp(0.0, 1.0)),
            (Filter::HueRotate(u), Filter::HueRotate(v)) => Filter::HueRotate(lerp(u, v, p)),
            (
                Filter::DropShadow { x: x1, y: y1, blur: b1, color: c1 },
                Filter::DropShadow { x: x2, y: y2, blur: b2, color: c2 },
            ) => Filter::DropShadow {
                x: lerp(x1, x2, p),
                y: lerp(y1, y2, p),
                blur: positive(b1, b2, p),
                color: mix_color(c1, c2, p),
            },
            _ => if p < 0.5 { x } else { y },
        };
        out.push(f);
    }
    (out, None)
}

fn expand_bg_size(s: &BackgroundSize) -> Option<(&LengthOrAuto, &LengthOrAuto)> {
    match s {
        BackgroundSize::Auto => Some((&LengthOrAuto::Auto, &LengthOrAuto::Auto)),
        BackgroundSize::Explicit(w, h) => Some((w, h)),
        BackgroundSize::Cover | BackgroundSize::Contain => None,
    }
}

pub(crate) fn bg_sizes_interpolable(a: &[BackgroundSize], b: &[BackgroundSize]) -> bool {
    let n = lcm_len(a.len(), b.len());
    let def = BackgroundSize::Auto;
    let dim_ok = |x: &LengthOrAuto, y: &LengthOrAuto| {
        matches!((x, y), (LengthOrAuto::Length(_), LengthOrAuto::Length(_)) | (LengthOrAuto::Auto, LengthOrAuto::Auto))
    };
    (0..n).all(|i| {
        let sa = a.get(i % a.len().max(1)).unwrap_or(&def);
        let sb = b.get(i % b.len().max(1)).unwrap_or(&def);
        if matches!((sa, sb), (BackgroundSize::Cover, BackgroundSize::Cover) | (BackgroundSize::Contain, BackgroundSize::Contain)) {
            return true;
        }
        let (Some((aw, ah)), Some((bw, bh))) = (expand_bg_size(sa), expand_bg_size(sb)) else { return false };
        dim_ok(aw, bw) && dim_ok(ah, bh)
    })
}

pub(crate) fn mix_bg_sizes(a: &[BackgroundSize], b: &[BackgroundSize], p: f32) -> Vec<BackgroundSize> {
    if !bg_sizes_interpolable(a, b) {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    }
    let n = lcm_len(a.len(), b.len());
    let def = BackgroundSize::Auto;
    let mix_dim = |x: &LengthOrAuto, y: &LengthOrAuto| match (x, y) {
        (LengthOrAuto::Length(u), LengthOrAuto::Length(v)) => LengthOrAuto::Length(mix_lp(u, v, p, true)),
        _ => LengthOrAuto::Auto,
    };
    (0..n).map(|i| {
        let sa = a.get(i % a.len().max(1)).unwrap_or(&def);
        let sb = b.get(i % b.len().max(1)).unwrap_or(&def);
        if matches!((sa, sb), (BackgroundSize::Cover, BackgroundSize::Cover) | (BackgroundSize::Contain, BackgroundSize::Contain)) {
            return sa.clone();
        }
        let (aw, ah) = expand_bg_size(sa).unwrap();
        let (bw, bh) = expand_bg_size(sb).unwrap();
        let (w, h) = (mix_dim(aw, bw), mix_dim(ah, bh));
        if w == LengthOrAuto::Auto && h == LengthOrAuto::Auto {
            BackgroundSize::Auto
        } else {
            BackgroundSize::Explicit(w, h)
        }
    }).collect()
}

pub(crate) fn clip_interpolable(a: Option<[Option<f32>; 4]>, b: Option<[Option<f32>; 4]>) -> bool {
    let (Some(x), Some(y)) = (a, b) else { return false };
    (0..4).all(|i| x[i].is_some() == y[i].is_some())
}

pub(crate) fn mix_clip(a: Option<[Option<f32>; 4]>, b: Option<[Option<f32>; 4]>, p: f32) -> Option<[Option<f32>; 4]> {
    if !clip_interpolable(a, b) {
        return if p < 0.5 { a } else { b };
    }
    let (x, y) = (a.unwrap(), b.unwrap());
    Some(std::array::from_fn(|i| match (x[i], y[i]) {
        (Some(u), Some(v)) => Some(lerp(u, v, p)),
        _ => None,
    }))
}

pub(crate) fn clip_path_interpolable(a: &ClipPath, b: &ClipPath) -> bool {
    match (a, b) {
        (ClipPath::Inset { .. }, ClipPath::Inset { .. }) => true,
        (ClipPath::Circle { r: ShapeRadius::Length(_), .. }, ClipPath::Circle { r: ShapeRadius::Length(_), .. }) => true,
        (
            ClipPath::Ellipse { rx: ShapeRadius::Length(_), ry: ShapeRadius::Length(_), .. },
            ClipPath::Ellipse { rx: ShapeRadius::Length(_), ry: ShapeRadius::Length(_), .. },
        ) => true,
        (ClipPath::Polygon { even_odd: e1, points: p1 }, ClipPath::Polygon { even_odd: e2, points: p2 }) => {
            e1 == e2 && p1.len() == p2.len()
        }
        _ => false,
    }
}

pub(crate) fn mix_clip_path(a: &ClipPath, b: &ClipPath, p: f32) -> ClipPath {
    match (a, b) {
        (ClipPath::Inset { edges: e1, radii: r1 }, ClipPath::Inset { edges: e2, radii: r2 }) => ClipPath::Inset {
            edges: makepad_web_css::Edges {
                top: mix_lp(&e1.top, &e2.top, p, false),
                right: mix_lp(&e1.right, &e2.right, p, false),
                bottom: mix_lp(&e1.bottom, &e2.bottom, p, false),
                left: mix_lp(&e1.left, &e2.left, p, false),
            },
            radii: std::array::from_fn(|i| mix_lp(&r1[i], &r2[i], p, true)),
        },
        (
            ClipPath::Circle { r: ShapeRadius::Length(r1), at: a1 },
            ClipPath::Circle { r: ShapeRadius::Length(r2), at: a2 },
        ) => ClipPath::Circle { r: ShapeRadius::Length(mix_lp(r1, r2, p, true)), at: mix_pos(a1, a2, p) },
        (
            ClipPath::Ellipse { rx: ShapeRadius::Length(rx1), ry: ShapeRadius::Length(ry1), at: a1 },
            ClipPath::Ellipse { rx: ShapeRadius::Length(rx2), ry: ShapeRadius::Length(ry2), at: a2 },
        ) => ClipPath::Ellipse {
            rx: ShapeRadius::Length(mix_lp(rx1, rx2, p, true)),
            ry: ShapeRadius::Length(mix_lp(ry1, ry2, p, true)),
            at: mix_pos(a1, a2, p),
        },
        (ClipPath::Polygon { even_odd: e1, points: p1 }, ClipPath::Polygon { even_odd: e2, points: p2 })
            if e1 == e2 && p1.len() == p2.len() =>
        {
            ClipPath::Polygon {
                even_odd: *e1,
                points: p1.iter().zip(p2.iter()).map(|((x1, y1), (x2, y2))| (mix_lp(x1, x2, p, false), mix_lp(y1, y2, p, false))).collect(),
            }
        }
        _ => if p < 0.5 { a.clone() } else { b.clone() },
    }
}

pub(crate) fn aspect_ratio_interpolable(a: AspectRatio, b: AspectRatio) -> bool {
    if a.auto != b.auto {
        return false;
    }
    match (a.ratio, b.ratio) {
        (Some((w1, h1)), Some((w2, h2))) => {
            let (r1, r2) = (w1 / h1, w2 / h2);
            r1.is_finite() && r1 > 0.0 && r2.is_finite() && r2 > 0.0
        }
        _ => false,
    }
}

pub(crate) fn mix_aspect_ratio(a: AspectRatio, b: AspectRatio, p: f32) -> AspectRatio {
    if !aspect_ratio_interpolable(a, b) {
        return if p < 0.5 { a } else { b };
    }
    let ((w1, h1), (w2, h2)) = (a.ratio.unwrap(), b.ratio.unwrap());
    let (r1, r2) = (f64::from(w1) / f64::from(h1), f64::from(w2) / f64::from(h2));
    let log_r = r1.ln() * (1.0 - f64::from(p)) + r2.ln() * f64::from(p);
    let r = (log_r.exp() as f32).max(1e-6);
    AspectRatio { auto: a.auto, ratio: Some((r, 1.0)) }
}

fn breadth_interpolable(a: &TrackBreadth, b: &TrackBreadth) -> bool {
    matches!((a, b), (TrackBreadth::Length(_), TrackBreadth::Length(_)) | (TrackBreadth::Fr(_), TrackBreadth::Fr(_)))
}

fn mix_breadth(a: &TrackBreadth, b: &TrackBreadth, p: f32) -> TrackBreadth {
    match (a, b) {
        (TrackBreadth::Length(x), TrackBreadth::Length(y)) => TrackBreadth::Length(mix_lp(x, y, p, true)),
        (TrackBreadth::Fr(x), TrackBreadth::Fr(y)) => TrackBreadth::Fr(positive(*x, *y, p)),
        _ => if p < 0.5 { a.clone() } else { b.clone() },
    }
}

fn mix_track_size(a: &TrackSize, b: &TrackSize, p: f32) -> TrackSize {
    match (a, b) {
        (TrackSize::Single(x), TrackSize::Single(y)) if breadth_interpolable(x, y) => {
            TrackSize::Single(mix_breadth(x, y, p))
        }
        (TrackSize::MinMax(a1, a2), TrackSize::MinMax(b1, b2)) => {
            TrackSize::MinMax(mix_breadth(a1, b1, p), mix_breadth(a2, b2, p))
        }
        (TrackSize::FitContent(x), TrackSize::FitContent(y)) => TrackSize::FitContent(mix_lp(x, y, p, true)),
        _ => if p < 0.5 { a.clone() } else { b.clone() },
    }
}

fn flatten_grid_tracks(entries: &[TrackEntry]) -> Option<Vec<TrackSize>> {
    let mut out = Vec::new();
    for e in entries {
        match e {
            TrackEntry::LineNames(_) => {}
            TrackEntry::Size(s) => out.push(s.clone()),
            TrackEntry::Repeat(TrackRepeat::Count(n), list) => {
                for _ in 0..*n { out.extend(list.iter().cloned()); }
            }
            TrackEntry::Repeat(TrackRepeat::AutoFill | TrackRepeat::AutoFit, _) => return None,
        }
    }
    Some(out)
}

pub(crate) fn grid_tracks_interpolable(a: &[TrackEntry], b: &[TrackEntry]) -> bool {
    let sig = |entries: &[TrackEntry]| -> Option<Vec<(u16, usize)>> {
        let mut out = Vec::new();
        for e in entries {
            match e {
                TrackEntry::LineNames(_) => {}
                TrackEntry::Size(_) => out.push((0, 1)),
                TrackEntry::Repeat(TrackRepeat::Count(n), list) => out.push((*n, list.len())),
                TrackEntry::Repeat(TrackRepeat::AutoFill | TrackRepeat::AutoFit, _) => return None,
            }
        }
        (!out.is_empty()).then_some(out)
    };
    let (Some(sa), Some(sb)) = (sig(a), sig(b)) else { return false };
    sa == sb
}

pub(crate) fn mix_grid_tracks(a: &[TrackEntry], b: &[TrackEntry], p: f32) -> Vec<TrackEntry> {
    if !grid_tracks_interpolable(a, b) {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    }
    let (Some(fa), Some(fb)) = (flatten_grid_tracks(a), flatten_grid_tracks(b)) else {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    };
    if fa.is_empty() || fa.len() != fb.len() {
        return if p < 0.5 { a.to_vec() } else { b.to_vec() };
    }
    let mixed: Vec<TrackSize> = fa.iter().zip(fb.iter()).map(|(x, y)| mix_track_size(x, y, p)).collect();
    let template = if p < 0.5 { a } else { b };
    let mut out = Vec::with_capacity(template.len());
    let mut idx = 0usize;
    for e in template {
        match e {
            TrackEntry::LineNames(names) => out.push(TrackEntry::LineNames(names.clone())),
            TrackEntry::Size(_) => {
                if let Some(t) = mixed.get(idx) { out.push(TrackEntry::Size(t.clone())); }
                idx += 1;
            }
            TrackEntry::Repeat(TrackRepeat::Count(n), list) => {
                let k = list.len();
                let count = (*n as usize) * k;
                if k > 0 && idx + count <= mixed.len() {
                    let first = &mixed[idx..idx + k];
                    if (1..*n as usize).all(|r| &mixed[idx + r * k..idx + (r + 1) * k] == first) {
                        out.push(TrackEntry::Repeat(TrackRepeat::Count(*n), first.to_vec()));
                    } else {
                        for t in &mixed[idx..idx + count] { out.push(TrackEntry::Size(t.clone())); }
                    }
                }
                idx += count;
            }
            other => out.push(other.clone()),
        }
    }
    out
}

pub(crate) fn transforms_interpolable(a: &[TransformOp], b: &[TransformOp]) -> bool {
    crate::anim_transform3d::transforms_interpolable_3d(a, b)
}

pub(crate) fn mix_rotate_f64(a: Option<([f32; 3], f32)>, b: Option<([f32; 3], f32)>, p: f32) -> Option<([f32; 3], f32)> {
    if a.is_none() && b.is_none() {
        return None;
    }
    let unit = |ax: [f32; 3]| -> Option<[f64; 3]> {
        let (x, y, z) = (f64::from(ax[0]), f64::from(ax[1]), f64::from(ax[2]));
        let len = (x * x + y * y + z * z).sqrt();
        (len > 0.0 && len.is_finite()).then_some([x / len, y / len, z / len])
    };
    let (ax_a, ang_a) = a.map_or(([0.0, 0.0, 0.0], 0.0f64), |(ax, r)| (ax, f64::from(r)));
    let (ax_b, ang_b) = b.map_or(([0.0, 0.0, 0.0], 0.0f64), |(ax, r)| (ax, f64::from(r)));
    let (ua, ub) = (unit(ax_a), unit(ax_b));
    let same = |u: [f64; 3], v: [f64; 3]| (0..3).all(|i| (u[i] - v[i]).abs() < 1e-6);
    let axis = match (ua, ub) {
        (Some(u), Some(v)) if same(u, v) || ang_b == 0.0 => Some(u),
        (Some(_), Some(v)) if ang_a == 0.0 => Some(v),
        (Some(u), None) | (None, Some(u)) => Some(u),
        (None, None) => Some([0.0, 0.0, 1.0]),
        _ => None,
    };
    let pf = f64::from(p);
    if let Some(u) = axis {
        let ang = ang_a + (ang_b - ang_a) * pf;
        return Some(([u[0] as f32, u[1] as f32, u[2] as f32], ang as f32));
    }
    let quat = |u: [f64; 3], ang: f64| {
        let reduced = ang % f64::from(std::f32::consts::TAU);
        let (s, c) = (reduced * 0.5).sin_cos();
        [u[0] * s, u[1] * s, u[2] * s, c]
    };
    let (qa, mut qb) = (quat(ua.unwrap(), ang_a), quat(ub.unwrap(), ang_b));
    let mut dot = (qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3]).clamp(-1.0, 1.0);
    if dot < 0.0 {
        qb = qb.map(|v| -v);
        dot = -dot;
    }
    let q = if dot >= 1.0 - 1e-12 {
        qa
    } else {
        let theta = dot.acos();
        let sin_t = theta.sin();
        let k = ((1.0 - pf) * theta).sin() / sin_t;
        let w = (pf * theta).sin() / sin_t;
        std::array::from_fn(|i| qa[i] * k + qb[i] * w)
    };
    let s = (1.0 - q[3] * q[3]).max(0.0).sqrt();
    if s < 1e-6 {
        return Some(([0.0, 0.0, 1.0], 0.0));
    }
    let ang = 2.0 * q[3].clamp(-1.0, 1.0).acos();
    Some(([(q[0] / s) as f32, (q[1] / s) as f32, (q[2] / s) as f32], ang as f32))
}

pub(crate) fn shadows_interpolable(a: &[BoxShadow], b: &[BoxShadow]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| x.inset == y.inset)
}

pub(crate) fn identity_transform_op(op: &TransformOp) -> TransformOp {
    use TransformOp::*;
    match op {
        Translate(..) => Translate(LengthPercentage::ZERO, LengthPercentage::ZERO),
        Scale(..) => Scale(1.0, 1.0),
        Rotate(_) => Rotate(0.0),
        Skew(..) => Skew(0.0, 0.0),
        Matrix(_) => Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        RotateAxis { axis, .. } => RotateAxis { axis: *axis, angle: 0.0 },
        Scale3(..) => Scale3(1.0, 1.0, 1.0),
        TranslateZ(_) => TranslateZ(0.0),
        Matrix3d(_) => Matrix3d(std::array::from_fn(|i| if i % 5 == 0 { 1.0 } else { 0.0 })),
    }
}

pub(crate) fn mix_shadows_padded(a: &[BoxShadow], b: &[BoxShadow], p: f32) -> Vec<BoxShadow> {
    let empty = |inset| BoxShadow { offset_x: 0.0, offset_y: 0.0, blur: 0.0, spread: 0.0, color: Color::TRANSPARENT, inset };
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or_else(|| empty(b[i].inset));
        let y = b.get(i).copied().unwrap_or_else(|| empty(a[i].inset));
        if x.inset != y.inset {
            return if p < 0.5 { a.to_vec() } else { b.to_vec() };
        }
        out.push(BoxShadow {
            offset_x: lerp(x.offset_x, y.offset_x, p),
            offset_y: lerp(x.offset_y, y.offset_y, p),
            blur: positive(x.blur, y.blur, p),
            spread: lerp(x.spread, y.spread, p),
            color: mix_color(x.color, y.color, p),
            inset: x.inset,
        });
    }
    out
}

// Computed shape coordinates keep percentages relative to the reference box until paint.
#[derive(Clone, Copy, Default)]
struct Coord {
    px: f32,
    percent: f32,
    percentage: bool,
}

impl Coord {
    fn number(px: f32) -> Self { Self { px, ..Default::default() } }

    fn parse(value: &str) -> Option<Self> {
        if let Some(value) = value.strip_suffix('%') {
            return Some(Self { percent: value.parse().ok()?, percentage: true, px: 0.0 });
        }
        if let Some(sum) = value.strip_prefix("calc(").and_then(|v| v.strip_suffix(')')) {
            let mut terms = sum.split_whitespace();
            let mut result = Self::parse(terms.next()?)?;
            while let Some(op) = terms.next() {
                let v = Self::parse(terms.next()?)?;
                let sign = match op { "+" => 1.0, "-" => -1.0, _ => return None };
                result.px += sign * v.px;
                result.percent += sign * v.percent;
                result.percentage |= v.percentage;
            }
            return Some(result);
        }
        Some(Self::number(value.strip_suffix("px")?.parse().ok()?))
    }

    fn mix(self, other: Self, p: f32) -> Self {
        Self { px: lerp(self.px, other.px, p), percent: lerp(self.percent, other.percent, p),
            percentage: self.percentage || other.percentage }
    }

    fn radius(self) -> String {
        if self.px == 0.0 || self.percent == 0.0 {
            Self { px: self.px.max(0.0), percent: self.percent.max(0.0), ..self }.css()
        } else { self.css() }
    }

    fn css(self) -> String {
        if self.percentage && self.px == 0.0 { return format!("{}%", self.percent); }
        if !self.percentage { return format!("{}px", self.px); }
        let sign = if self.px < 0.0 { '-' } else { '+' };
        format!("calc({}% {sign} {}px)", self.percent, self.px.abs())
    }
}

fn components(value: &str, sep: char) -> Vec<&str> {
    let mut depth = 0;
    value.split(|c| match c {
        '(' => { depth += 1; false }
        ')' => { depth -= 1; false }
        _ => c == sep && depth == 0,
    }).map(str::trim).filter(|s| !s.is_empty()).collect()
}

// The CSS parser has already validated and tokenized each SVG number and verb.
// Expand implicit repetitions (including moveto's implicit lineto) before matching.
struct Command {
    verb: char,
    origins: [&'static str; 2],
    args: Vec<Coord>,
    // With one radius, percentages use the normalized diagonal of the reference box.
    single_radius: bool,
}

fn svg_commands(data: &str) -> Option<Vec<Command>> {
    let mut tokens = data.split_whitespace().peekable();
    let mut out = Vec::new();
    let mut verb = ' ';
    while let Some(&next) = tokens.peek() {
        if next.len() == 1 && next.as_bytes()[0].is_ascii_alphabetic() {
            verb = tokens.next()?.chars().next()?;
        }
        let count = match verb.to_ascii_uppercase() {
            'M' | 'L' | 'T' => 2, 'H' | 'V' => 1, 'Q' | 'S' => 4,
            'C' => 6, 'A' => 7, 'Z' => 0, _ => return None,
        };
        let args = (0..count).map(|_| Some(Coord::number(tokens.next()?.parse().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        let initial = out.is_empty();
        if initial && !verb.eq_ignore_ascii_case(&'M') { return None; }
        let command = if initial { 'M' } else if verb == 'z' { 'Z' } else { verb };
        out.push(Command { verb: command, origins: ["", ""], args, single_radius: false });
        verb = match verb { 'M' => 'L', 'm' => 'l', 'Z' | 'z' => ' ', other => other };
    }
    (!out.is_empty()).then_some(out)
}

fn shape_command(s: &str) -> Option<Command> {
    let mut parts = components(s, ' ');
    let mut origins = ["", ""];
    if let Some(with) = parts.iter().position(|p| *p == "with") {
        let mut i = with + 1;
        let mut point = 0;
        while i < parts.len() {
            match parts[i] {
                "/" => point = 1,
                "from" => {
                    origins[point] = match *parts.get(i + 1)? {
                        "start" => " from start", "end" => " from end", "origin" => " from origin", _ => return None,
                    };
                    parts.drain(i..i + 2);
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
    }
    let (verb, raw) = match parts.as_slice() {
        ["close"] => return Some(Command { verb: 'Z', origins: ["", ""], args: Vec::new(), single_radius: false }),
        ["from", x, y] => ('M', vec![*x, *y]),
        ["move" | "line" | "smooth", _, x, y] => (
            match parts[0] { "move" => 'M', "line" => 'L', _ => 'T' }, vec![*x, *y]),
        ["hline" | "vline", _, v] => (if parts[0] == "hline" { 'H' } else { 'V' }, vec![*v]),
        ["curve" | "smooth", _, x, y, "with", u, v] =>
            (if parts[0] == "curve" { 'Q' } else { 'S' }, vec![*u, *v, *x, *y]),
        ["curve", _, x, y, "with", u, v, "/", i, j] => ('C', vec![*u, *v, *i, *j, *x, *y]),
        ["arc", dir, x, y, "of", rx, rest @ ..] => {
            let mut args = vec![Coord::parse(rx)?, Coord::parse(rx)?, Coord::default(),
                Coord::default(), Coord::default(), Coord::parse(x)?, Coord::parse(y)?];
            let mut tail = rest.iter().copied().peekable();
            let ry = tail.peek().and_then(|v| Coord::parse(v));
            if let Some(ry) = ry { args[1] = ry; tail.next(); }
            while let Some(word) = tail.next() {
                match word {
                    "cw" => args[4].px = 1.0, "large" => args[3].px = 1.0,
                    "rotate" => args[2].px = tail.next()?.strip_suffix("deg")?.parse().ok()?,
                    _ => return None,
                }
            }
            return Some(Command { origins, verb: if *dir == "by" { 'a' } else { 'A' }, args, single_radius: ry.is_none() });
        }
        _ => return None,
    };
    let verb = if parts[1] == "by" { verb.to_ascii_lowercase() } else { verb };
    Some(Command { verb, origins, args: raw.into_iter().map(Coord::parse).collect::<Option<_>>()?, single_radius: false })
}

impl Command {
    fn compatible(&self, other: &Self) -> bool {
        if self.verb != other.verb || self.origins != other.origins || self.args.len() != other.args.len() { return false; }
        if self.single_radius == other.single_radius { return true; }
        // A single absolute length can expand to both axes without changing its basis.
        let circular = if self.single_radius { self } else { other };
        !circular.args[0].percentage
    }

    fn css(&self, path: bool, first: bool) -> Option<String> {
        let v = self.verb;
        if path {
            let args = self.args.iter().map(|a| a.px.to_string()).collect::<Vec<_>>();
            return Some(if args.is_empty() { v.to_string() } else { format!("{v} {}", args.join(" ")) });
        }
        let dir = if v.is_ascii_lowercase() { "by" } else { "to" };
        let args: Vec<_> = self.args.iter().map(|a| a.css()).collect();
        let [first_base, second_base] = self.origins;
        Some(match (v.to_ascii_uppercase(), args.as_slice()) {
            ('M', [x, y]) if first => format!("from {x} {y}"),
            ('M', [x, y]) => format!("move {dir} {x} {y}"),
            ('L', [x, y]) => format!("line {dir} {x} {y}"),
            ('H', [x]) => format!("hline {dir} {x}"),
            ('V', [y]) => format!("vline {dir} {y}"),
            ('T', [x, y]) => format!("smooth {dir} {x} {y}"),
            ('S', [u,v,x,y]) => format!("smooth {dir} {x} {y} with {u} {v}{first_base}"),
            ('Q', [u,v,x,y]) => format!("curve {dir} {x} {y} with {u} {v}{first_base}"),
            ('C', [u,v,i,j,x,y]) => format!("curve {dir} {x} {y} with {u} {v}{first_base} / {i} {j}{second_base}"),
            ('A', [rx,ry,_,_,_,x,y]) => {
                let mut s = format!("arc {dir} {x} {y} of {rx}");
                if !self.single_radius { s.push_str(&format!(" {ry}")); }
                if self.args[4].px != 0.0 { s.push_str(" cw"); }
                if self.args[3].px != 0.0 { s.push_str(" large"); }
                if self.args[2].px != 0.0 { s.push_str(&format!(" rotate {}deg", self.args[2].px)); }
                s
            }
            ('Z', []) => "close".into(),
            _ => return None,
        })
    }
}

struct ShapeCommands { path: bool, evenodd: bool, commands: Vec<Command> }

impl ShapeCommands {
    fn parse(value: &str) -> Option<Self> {
        let (name, args) = value.strip_suffix(')')?.split_once('(')?;
        match name {
            "path" => {
                let (rule, data) = args.split_once(',').unwrap_or(("", args));
                let data = data.trim().strip_prefix('"')?.strip_suffix('"')?;
                Some(Self { path: true, evenodd: rule == "evenodd", commands: svg_commands(data)? })
            }
            "shape" => {
                let rest = args.strip_prefix("evenodd ");
                let commands = components(rest.unwrap_or(args), ',').into_iter()
                    .map(shape_command).collect::<Option<_>>()?;
                Some(Self { path: false, evenodd: rest.is_some(), commands })
            }
            _ => None,
        }
    }
}

fn compatible_commands(a: &str, b: &str) -> Option<(ShapeCommands, ShapeCommands)> {
    let (a, b) = (ShapeCommands::parse(a)?, ShapeCommands::parse(b)?);
    if a.evenodd != b.evenodd || a.commands.len() != b.commands.len() { return None; }
    a.commands.iter().zip(&b.commands).all(|(x, y)| x.compatible(y)).then_some((a, b))
}

pub(crate) fn commands_interpolable(a: &str, b: &str) -> bool {
    compatible_commands(a, b).is_some()
}

pub(crate) fn mix_commands(a: &str, b: &str, p: f32) -> Option<String> {
    let (a, b) = compatible_commands(a, b)?;
    let path = a.path && b.path;
    let mut commands = Vec::with_capacity(a.commands.len());
    for (i, (mut x, y)) in a.commands.into_iter().zip(b.commands).enumerate() {
        x.single_radius &= y.single_radius;
        for (j, (u, v)) in x.args.iter_mut().zip(y.args).enumerate() {
            *u = u.mix(v, p);
            if x.verb.eq_ignore_ascii_case(&'A') && matches!(j, 3 | 4) {
                u.px = f32::from(if path { u.px != 0.0 } else { u.px > 0.0 });
            }
        }
        commands.push(x.css(path, i == 0)?);
    }
    Some(if path {
        let rule = if a.evenodd { "evenodd, " } else { "" };
        format!("path({rule}\"{}\")", commands.join(" "))
    } else {
        let rule = if a.evenodd { "evenodd " } else { "" };
        format!("shape({rule}{})", commands.join(", "))
    })
}

// A reference box is serialized after a computed basic shape. The default is border-box.
pub(crate) fn shape_box(css: Option<&str>) -> (Option<&str>, &str) {
    if let Some((shape, reference)) = css.and_then(|s| s.rsplit_once(") ")).filter(|(_, suffix)| suffix.ends_with("-box")) {
        (css.map(|s| &s[..shape.len() + 1]), reference)
    } else {
        (css, "border-box")
    }
}

pub(crate) fn mix_view_box(a: &str, b: &str, p: f32) -> Option<String> {
    fn offsets(value: &str) -> Option<(&str, Vec<Coord>)> {
        let (name, args) = value.strip_suffix(')')?.split_once('(')?;
        let mut v = Vec::new();
        for (i, part) in components(args, ' ').into_iter().enumerate() {
            let coord = if name == "rect" && part == "auto" {
                Coord { percent: if matches!(i, 1 | 2) { 100. } else { 0. }, percentage: true, px: 0. }
            } else { Coord::parse(part)? };
            v.push(coord);
        }
        let v = match (name, v.as_slice()) {
            ("inset", [a]) => vec![*a; 4],
            ("inset", [a,b]) => vec![*a,*b,*a,*b],
            ("inset", [a,b,c]) => vec![*a,*b,*c,*b],
            ("inset" | "xywh" | "rect", [_,_,_,_]) => v,
            _ => return None,
        };
        Some((name, v))
    }
    fn as_inset(name: &str, v: &[Coord]) -> Vec<Coord> {
        let remaining = |a: Coord, b: Coord| Coord { px: -a.px-b.px, percent: 100.-a.percent-b.percent, percentage: true };
        match name {
            "rect" => vec![v[0], remaining(v[1], Coord::default()), remaining(v[2], Coord::default()), v[3]],
            "xywh" => vec![v[1], remaining(v[0],v[2]), remaining(v[1],v[3]), v[0]],
            _ => v.to_vec(),
        }
    }
    let ((name, mut a), (other, mut b)) = (offsets(a)?, offsets(b)?);
    let name = if name == other { name } else {
        a = as_inset(name, &a); b = as_inset(other, &b); "inset"
    };
    let values: Vec<_> = a.into_iter().zip(b).map(|(x, y)| x.mix(y, p).css()).collect();
    let values = if name == "inset" { compress_sides(values) } else { values.join(" ") };
    Some(format!("{name}({values})"))
}

/// CSS Text 4 hyphenation limits interpolate as integers. A keyword must
/// match at both endpoints. Missing before/after fields default independently
/// of the word minimum, with the after minimum defaulting to the before minimum.
pub(crate) fn mix_hyphen_limits(lines: bool, a: &str, b: &str, p: f32) -> Option<String> {
    fn integer(a: &str, b: &str, p: f32) -> Option<i32> {
        let (a, b) = (a.parse::<i32>().ok()?, b.parse::<i32>().ok()?);
        Some((f64::from(a) + f64::from(p) * (f64::from(b) - f64::from(a)) + 0.5).floor() as i32)
    }
    if lines { return Some(integer(a, b, p)?.max(0).to_string()); }
    fn triple(css: &str) -> Option<[&str; 3]> {
        let mut words = css.split_ascii_whitespace();
        let first = words.next()?;
        let before = words.next().unwrap_or("auto");
        Some([first, before, words.next().unwrap_or(before)])
    }
    let mut out = Vec::new();
    for (a, b) in triple(a)?.into_iter().zip(triple(b)?) {
        out.push(if a == "auto" && b == "auto" { "auto".into() } else { integer(a, b, p)?.to_string() });
    }
    if out[2] == out[1] { out.pop(); }
    if out.len() == 2 && out[0] == out[1] { out.pop(); }
    Some(out.join(" "))
}

fn compress_sides(mut values: Vec<String>) -> String {
    if values[3] == values[1] {
        values.pop();
        if values[2] == values[0] {
            values.pop();
            if values[0] == values[1] { values.pop(); }
        }
    }
    values.join(" ")
}

/// The typed clip stores horizontal corner radii and polygon vertices. Carry
/// the second set of radii and polygon rounding through the computed CSS too.
pub(crate) fn mix_shape_rounding(a: &str, b: &str, mixed: &str, p: f32) -> Option<String> {
    fn radii(css: &str) -> Option<[Coord; 4]> {
        let Some((_, round)) = css.strip_suffix(')')?.split_once(" round ") else {
            return Some([Coord::default(); 4]);
        };
        let vertical = round.split_once(" / ").map_or(round, |(_, v)| v);
        let v = components(vertical, ' ').into_iter().map(Coord::parse).collect::<Option<Vec<_>>>()?;
        match v.as_slice() {
            [a] => Some([*a; 4]),
            [a, b] => Some([*a, *b, *a, *b]),
            [a, b, c] => Some([*a, *b, *c, *b]),
            [a, b, c, d] => Some([*a, *b, *c, *d]),
            _ => None,
        }
    }
    if mixed.starts_with("inset(") {
        let a = radii(a)?;
        let b = radii(b)?;
        let v = compress_sides(a.into_iter().zip(b).map(|(x, y)| x.mix(y, p).radius()).collect());
        let css = mixed.strip_suffix(')')?;
        let (body, h) = css.split_once(" round ").unwrap_or((css, "0px"));
        return Some(if h == v { mixed.to_owned() } else { format!("{body} round {h} / {v})") });
    }
    fn polygon_radius(css: &str) -> Option<f32> {
        let args = css.strip_prefix("polygon(")?;
        let head = args.strip_prefix("evenodd ").unwrap_or(args);
        let Some(value) = head.strip_prefix("round ") else { return Some(0.0) };
        value.split_once(',')?.0.strip_suffix("px")?.parse().ok()
    }
    let r = positive(polygon_radius(a)?, polygon_radius(b)?, p);
    let args = mixed.strip_prefix("polygon(")?;
    let rule = if args.starts_with("evenodd, ") { "evenodd " } else { "" };
    Some(if r == 0.0 { mixed.to_owned() } else {
        format!("polygon({rule}round {r}px, {}", args.trim_start_matches("evenodd, "))
    })
}
