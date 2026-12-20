//! Interpolation of `background-position`/`-size`, `mask-*` layers, filter
//! lists and `clip` (CSS Backgrounds 3 §3, Filter Effects 1 §16, CSS Masking
//! 1 §8), split from `anim_interp.rs`.
#![forbid(unsafe_code)]

use super::{add_color, lerp, mix_color, Blend};
use makepad_web_css::{BackgroundPosition, BackgroundSize, BoxStyle, Filter, LengthOrAuto, LengthPercentage, PropId};
use makepad_web_types::Color;

impl Blend {
    pub(crate) fn position(self, a: &BackgroundPosition, b: &BackgroundPosition) -> BackgroundPosition {
        BackgroundPosition { x: self.length(&a.x, &b.x, false), y: self.length(&a.y, &b.y, false) }
    }

    pub(crate) fn perspective_origin(self, a: &BoxStyle, b: &BoxStyle, out: &mut BoxStyle) {
        let center = BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) };
        let pa = a.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
        let pb = b.ext.as_ref().and_then(|e| e.perspective_origin.as_ref()).unwrap_or(&center);
        out.ext.get_or_insert_with(Default::default).perspective_origin = Some(self.position(pa, pb));
    }

    /// Each axis is a separate repeatable list (Backgrounds 4 §2.6).
    pub(crate) fn bg_axis(self, a: &BoxStyle, b: &BoxStyle, out: &mut BoxStyle, is_y: bool) {
        let a = a.bg_position_axis_iter(is_y);
        let b = b.bg_position_axis_iter(is_y);
        let zero = LengthPercentage::Percent(0.0);
        let pairs = layer_pairs(a, b, &zero);
        out.set_bg_position_axis(is_y, pairs.map(|(x, y)| self.length(x, y, false)).collect());
    }
}

/// Repeat both computed lists over their least common multiple.
pub(crate) fn layer_pairs<'a, T, I>(left: I, right: I, initial: &'a T) -> impl Iterator<Item = (&'a T, &'a T)>
where I: ExactSizeIterator<Item = &'a T> + Clone {
    let (a, b) = (left.len().max(1), right.len().max(1));
    let (mut x, mut y) = (a, b);
    while y != 0 {
        let t = x % y;
        x = y;
        y = t;
    }
    let count = ((a / x).saturating_mul(b)).min(64);
    let repeat = |values: I| values.cycle().chain(std::iter::repeat(initial));
    repeat(left).zip(repeat(right)).take(count)
}

fn filter_lacuna(f: &Filter) -> Filter {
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

/// The typed operations and any additional CSS for URL filters travel together.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct FilterList<'a> {
    pub list: &'a [Filter],
    pub css: Option<&'a str>,
}

impl<'a> FilterList<'a> {
    pub fn get(b: &'a BoxStyle, prop: PropId) -> Self {
        let (list, css) = if prop == PropId::Filter {
            (&b.fx.filter, b.ext.as_ref().and_then(|e| e.filter_css.as_deref()))
        } else {
            (&b.fx.backdrop_filter, b.ext.as_ref().and_then(|e| e.backdrop_filter_css.as_deref()))
        };
        Self { list, css }
    }

    pub fn store(out: &mut BoxStyle, prop: PropId, list: Vec<Filter>, css: Option<String>) {
        if prop == PropId::Filter { out.fx_mut().filter = list; }
        else { out.fx_mut().backdrop_filter = list; }
        if css.is_some() || out.ext.is_some() {
            let ext = out.ext.get_or_insert_with(Default::default);
            if prop == PropId::Filter { ext.filter_css = css; }
            else { ext.backdrop_filter_css = css; }
        }
    }

    pub fn interpolable(self, other: Self) -> bool {
        self.css.is_none() && other.css.is_none()
            && self.list.iter().zip(other.list).all(|(x, y)| std::mem::discriminant(x) == std::mem::discriminant(y))
    }
}

impl Blend {
    pub(crate) fn filter_list(self, a: FilterList, b: FilterList, out: &mut BoxStyle, prop: PropId) {
        if !a.interpolable(b) {
            let pick = self.pick(a, b);
            FilterList::store(out, prop, pick.list.to_vec(), pick.css.map(str::to_owned));
            return;
        }
        // Interpolation clamps each amount to its range. Accumulation adds
        // relative to the function's identity, without clamping the sum.
        let amount = |x, y, identity, max| match self {
            Self::Mix(p) => lerp(x, y, p).clamp(0.0, max),
            Self::Add => x + y - identity,
        };
        let (a, b) = (a.list, b.list);
        let len = a.len().max(b.len());
        let mut list = Vec::with_capacity(len);
        for i in 0..len {
            let x = a.get(i).copied().unwrap_or_else(|| filter_lacuna(&b[i]));
            let y = b.get(i).copied().unwrap_or_else(|| filter_lacuna(&a[i]));
            use Filter::*;
            list.push(match (x, y) {
                (Blur(u), Blur(v)) => Blur(amount(u, v, 0.0, f32::MAX)),
                (Brightness(u), Brightness(v)) => Brightness(amount(u, v, 1.0, f32::MAX)),
                (Contrast(u), Contrast(v)) => Contrast(amount(u, v, 1.0, f32::MAX)),
                (Grayscale(u), Grayscale(v)) => Grayscale(amount(u, v, 0.0, 1.0)),
                (Invert(u), Invert(v)) => Invert(amount(u, v, 0.0, 1.0)),
                (Opacity(u), Opacity(v)) => Opacity(amount(u, v, 1.0, 1.0)),
                (Saturate(u), Saturate(v)) => Saturate(amount(u, v, 1.0, f32::MAX)),
                (Sepia(u), Sepia(v)) => Sepia(amount(u, v, 0.0, 1.0)),
                (HueRotate(u), HueRotate(v)) => HueRotate(self.number(u, v)),
                (DropShadow { x, y, blur, color }, DropShadow { x: u, y: v, blur: r, color: c }) => DropShadow {
                    x: self.number(x, u),
                    y: self.number(y, v),
                    blur: self.number(blur, r).max(0.0),
                    color: match self { Self::Mix(p) => mix_color(color, c, p), Self::Add => add_color(color, c) },
                },
                _ => unreachable!("filter kinds match"),
            });
        }
        FilterList::store(out, prop, list, None);
    }
}

fn size_layers<'a>(a: &'a [BackgroundSize], b: &'a [BackgroundSize]) -> impl Iterator<Item = (&'a BackgroundSize, &'a BackgroundSize)> {
    const AUTO: &BackgroundSize = &BackgroundSize::Auto;
    layer_pairs(a.iter(), b.iter(), AUTO)
}

fn expand_bg_size(s: &BackgroundSize) -> Option<(&LengthOrAuto, &LengthOrAuto)> {
    match s {
        BackgroundSize::Auto => Some((&LengthOrAuto::Auto, &LengthOrAuto::Auto)),
        BackgroundSize::Explicit(w, h) => Some((w, h)),
        BackgroundSize::Cover | BackgroundSize::Contain => None,
    }
}

pub(crate) fn bg_sizes_interpolable(a: &[BackgroundSize], b: &[BackgroundSize]) -> bool {
    let dim_ok = |x: &LengthOrAuto, y: &LengthOrAuto| {
        matches!((x, y), (LengthOrAuto::Length(_), LengthOrAuto::Length(_)) | (LengthOrAuto::Auto, LengthOrAuto::Auto))
    };
    size_layers(a, b).all(|(sa, sb)| {
        if matches!((sa, sb), (BackgroundSize::Cover, BackgroundSize::Cover) | (BackgroundSize::Contain, BackgroundSize::Contain)) {
            return true;
        }
        let (Some((aw, ah)), Some((bw, bh))) = (expand_bg_size(sa), expand_bg_size(sb)) else { return false };
        dim_ok(aw, bw) && dim_ok(ah, bh)
    })
}

/// Whether two size lists compute differently: `auto` and `auto auto` are one size.
pub(crate) fn bg_sizes_differ(a: &[BackgroundSize], b: &[BackgroundSize]) -> bool {
    a.len() != b.len() || a.iter().zip(b).any(|(a, b)| a != b && expand_bg_size(a).is_none_or(|a| Some(a) != expand_bg_size(b)))
}

impl Blend {
    pub(crate) fn bg_sizes(self, a: &[BackgroundSize], b: &[BackgroundSize]) -> Vec<BackgroundSize> {
        if !bg_sizes_interpolable(a, b) { return self.pick(a, b).to_vec(); }
        size_layers(a, b).map(|(x, y)| match (x, y) {
            (BackgroundSize::Explicit(aw, ah), BackgroundSize::Explicit(bw, bh)) => {
                let width = self.size(aw, bw, true);
                let height = self.size(ah, bh, true);
                if matches!(self, Self::Mix(_)) && width == LengthOrAuto::Auto && height == LengthOrAuto::Auto {
                    BackgroundSize::Auto
                } else {
                    BackgroundSize::Explicit(width, height)
                }
            }
            (BackgroundSize::Auto, _) | (_, BackgroundSize::Auto) if matches!(self, Self::Mix(_)) => BackgroundSize::Auto,
            _ => y.clone(),
        }).collect()
    }

    pub(crate) fn size(self, a: &LengthOrAuto, b: &LengthOrAuto, nonnegative: bool) -> LengthOrAuto {
        match (a, b) {
            (LengthOrAuto::Length(x), LengthOrAuto::Length(y)) => LengthOrAuto::Length(self.length(x, y, nonnegative)),
            _ => self.pick(a, b).clone(),
        }
    }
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
