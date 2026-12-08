//! Interpolation of `background-position`/`-size`, `mask-*` layers, filter
//! lists and `clip` (CSS Backgrounds 3 §3, Filter Effects 1 §16, CSS Masking
//! 1 §8), split from `anim_interp.rs`.
#![forbid(unsafe_code)]

use super::{lerp, mix_color, mix_lp, positive};
use makepad_web_css::{BackgroundPosition, BackgroundSize, Filter, LengthOrAuto};
use makepad_web_types::Color;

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

pub(crate) fn expand_bg_size(s: &BackgroundSize) -> Option<(&LengthOrAuto, &LengthOrAuto)> {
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
