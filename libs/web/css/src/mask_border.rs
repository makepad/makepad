#![forbid(unsafe_code)]
//! CSS Masking 1 §7 mask borders: the six `mask-border-*` longhands, the
//! `mask-border` shorthand, and the per-side interpolation and addition of the
//! three quads (`slice`, `width`, `outset`).
//!
//! Every longhand is an extended longhand (`props_ext`): its computed string is
//! stored only while it differs from the initial value, so a box that never sets
//! one pays nothing. Interpolation reads the computed strings back into four
//! typed sides; cost is one pass over at most five components per value.

use crate::calc::{parse_length, parse_length_percentage, parse_number};
use crate::cssom_serialize::{lp_computed, num, sides};
use crate::cssom_specified::ser_lp;
use crate::prop_id::PropId;
use crate::props_ext::{format_pair, one_of, same, Comps, ParseFn, Val};
use crate::shorthand::{ident_in, keyword_in};
use crate::tokenizer::{tokenize, Token};
use crate::values::{split_components, ColorCtx, LengthCtx, LengthPercentage};
use crate::{BackgroundImage, BoxStyle, CalcNode, ComputedStyle, RepeatAxis};
use makepad_web_types::Color;
use std::sync::Arc;

/// The initial values the `mask` shorthand resets the mask border to, in
/// `[source, slice, width, outset, repeat, mode]` order.
pub(crate) const INITIAL: [&str; 6] = ["none", "0", "auto", "0", "stretch", "alpha"];

/// The longhands of `mask-border`, in the order of [`INITIAL`].
pub(crate) const LONGHANDS: [PropId; 6] = [
    PropId::MaskBorderSource, PropId::MaskBorderSlice, PropId::MaskBorderWidth,
    PropId::MaskBorderOutset, PropId::MaskBorderRepeat, PropId::MaskBorderMode,
];

/// `border-image`'s longhands and initial values, in the order of [`LONGHANDS`] without `mode`.
pub(crate) const BORDER_LONGHANDS: [PropId; 5] = [
    PropId::BorderImageSource, PropId::BorderImageSlice, PropId::BorderImageWidth,
    PropId::BorderImageOutset, PropId::BorderImageRepeat,
];
pub(crate) const BORDER_INITIAL: [&str; 5] = ["none", "100%", "1", "0", "stretch"];

/// Which quad a value is: the types each of its sides admits.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `[<number [0,∞]> | <percentage [0,∞]>]{1,4} && fill?`
    Slice,
    /// `[<length-percentage [0,∞]> | <number [0,∞]> | auto]{1,4}`
    Width,
    /// `[<length [0,∞]> | <number [0,∞]>]{1,4}`
    Outset,
}

fn kind(id: PropId) -> Option<Kind> {
    Some(match id {
        PropId::MaskBorderSlice | PropId::BorderImageSlice => Kind::Slice,
        PropId::MaskBorderWidth | PropId::BorderImageWidth => Kind::Width,
        PropId::MaskBorderOutset | PropId::BorderImageOutset => Kind::Outset,
        _ => return None,
    })
}

/// One computed side of a `border-image` or `mask-border` quad.
#[derive(Clone, Debug, PartialEq)]
pub enum Side {
    Num(f32),
    Lp(LengthPercentage),
    Auto,
}

impl Side {
    fn css(&self) -> String {
        match self {
            Side::Num(n) => num(*n),
            Side::Lp(l) => lp_computed(l),
            Side::Auto => "auto".to_owned(),
        }
    }
}

/// A side in its specified and computed forms. A literal below zero is invalid;
/// a math function is clamped into range.
fn side(c: &[Token], kind: Kind, ctx: &LengthCtx) -> Option<(String, Side)> {
    if crate::values::negative_literal(c) {
        return None;
    }
    if kind == Kind::Width && ident_in(c, &["auto"]) {
        return Some(("auto".to_owned(), Side::Auto));
    }
    if let Some(n) = parse_number(c, ctx) {
        let spec = if matches!(c, [Token::Function(_), ..]) { ser_lp(c)? } else { num(n) };
        return Some((spec, Side::Num(n.max(0.0))));
    }
    let lp = match kind {
        Kind::Slice => LengthPercentage::Percent(crate::calc::parse_percentage(c, ctx)?),
        Kind::Width => parse_length_percentage(c, ctx)?,
        Kind::Outset => LengthPercentage::Px(parse_length(c, ctx)?),
    };
    Some((ser_lp(c)?, Side::Lp(lp.clamp_resolved())))
}

/// A parsed quad: specified side strings, computed sides and `fill`.
struct Quad {
    spec: [String; 4],
    sides: [Side; 4],
    fill: bool,
}

fn quad(c: &Comps<'_>, kind: Kind, ctx: &LengthCtx) -> Option<Quad> {
    let (mut fill, mut items) = (false, Vec::with_capacity(4));
    for (i, comp) in c.iter().enumerate() {
        if kind == Kind::Slice && ident_in(comp, &["fill"]) {
            // `fill` comes before or after the numbers, once.
            if fill || (i != 0 && i + 1 != c.len()) {
                return None;
            }
            fill = true;
            continue;
        }
        items.push(side(comp, kind, ctx)?);
    }
    let [(a, top), (b, right), (c, bottom), (d, left)] = crate::shorthand::expand_quad(items)?;
    Some(Quad { spec: [a, b, c, d], sides: [top, right, bottom, left], fill })
}

impl Quad {
    fn computed(&self) -> String {
        with_fill(sides(self.sides.each_ref().map(Side::css)), self.fill)
    }

    /// The output keeps the target's fill flag. Interpolation also requires
    /// matching flags, while addition follows the keyframe.
    fn combine(&self, mut target: Self, side: impl Fn(&Side, &Side) -> Option<Side>) -> Option<String> {
        for (from, to) in self.sides.iter().zip(&mut target.sides) {
            *to = side(from, to)?;
        }
        Some(target.computed())
    }
}

fn with_fill(s: String, fill: bool) -> String {
    if fill { format!("{s} fill") } else { s }
}

fn quad_prop(c: &Comps<'_>, kind: Kind, ctx: &LengthCtx) -> Option<Val> {
    let q = quad(c, kind, ctx)?;
    Some(Val { spec: with_fill(sides(q.spec.each_ref()), q.fill), comp: q.computed() })
}

pub(crate) fn slice(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    quad_prop(c, Kind::Slice, ctx)
}

pub(crate) fn width(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    quad_prop(c, Kind::Width, ctx)
}

pub(crate) fn outset(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    quad_prop(c, Kind::Outset, ctx)
}

const REPEATS: [&str; 4] = ["stretch", "repeat", "round", "space"];

/// `[stretch | repeat | round | space]{1,2}`; a repeated second keyword is left out.
pub(crate) fn repeat(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    match c {
        [one] => same(keyword_in(one, &REPEATS)?.to_owned()),
        [a, b] => same(format_pair(keyword_in(a, &REPEATS)?, keyword_in(b, &REPEATS)?)),
        _ => None,
    }
}

/// `luminance | alpha`.
pub(crate) fn mode(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["luminance", "alpha"])?)
}

/// `none | <image>`.
pub(crate) fn source(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if ident_in(one, &["none"]) {
        return same("none".to_owned());
    }
    let cc = ColorCtx { current: Color::BLACK, dark_mode: false };
    let images = crate::bg_parse::parse_background_images(one, ctx, cc)?;
    let [image] = images.as_slice() else { return None };
    if *image == BackgroundImage::None {
        return None;
    }
    let spec = crate::cssom_specified_fx::ser_image_list(one)?;
    let comp = crate::extra_props::serialize_bg_images_computed(one, ctx, cc)
        .unwrap_or_else(|| crate::cssom_serialize_fx::image(image));
    Some(Val { spec, comp })
}

fn is_delim_slash(c: &[Token]) -> bool {
    matches!(c, [Token::Delim('/')])
}

/// Expands `mask-border`: `<'mask-border-source'> || <'mask-border-slice'>
/// [ / <'mask-border-width'>? [ / <'mask-border-outset'> ]? ]? || <'mask-border-repeat'>
/// || <'mask-border-mode'>`, or `border-image` (the same without the mode) when `border`;
/// an omitted longhand takes its initial value.
pub(crate) fn expand(value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>, border: bool) -> bool {
    let comps = split_components(value);
    let ctx = LengthCtx::default();
    let mut parts: [Option<Vec<Token>>; 6] = Default::default();
    let mut i = 0;
    while i < comps.len() {
        let rest = &comps[i..];
        let run = |pred: &dyn Fn(&[Token]) -> bool| rest.iter().take_while(|c| pred(c)).count();
        let is_slice = |c: &[Token]| side(c, Kind::Slice, &ctx).is_some() || ident_in(c, &["fill"]);
        let is_repeat = |c: &[Token]| ident_in(c, &REPEATS);
        let (slot, n) = if !border && mode(&rest[..1], &ctx).is_some() {
            (5, 1)
        } else if is_repeat(rest[0]) {
            (4, run(&is_repeat).min(2))
        } else if is_slice(rest[0]) {
            (1, run(&is_slice))
        } else if source(&rest[..1], &ctx).is_some() {
            (0, 1)
        } else {
            return false;
        };
        if parts[slot].is_some() {
            return false;
        }
        parts[slot] = Some(rest[..n].join(&Token::Whitespace));
        i += n;
        // `slice / width`, `slice / / outset` or `slice / width / outset`.
        if slot == 1 && comps.get(i).is_some_and(|c| is_delim_slash(c)) {
            let count = |from: usize, k: Kind| comps[from..].iter().take_while(|c| side(c, k, &ctx).is_some()).count();
            let w = count(i + 1, Kind::Width);
            if w > 0 {
                parts[2] = Some(comps[i + 1..i + 1 + w].join(&Token::Whitespace));
            }
            i += 1 + w;
            if comps.get(i).is_some_and(|c| is_delim_slash(c)) {
                let o = count(i + 1, Kind::Outset);
                if o == 0 {
                    return false;
                }
                parts[3] = Some(comps[i + 1..i + 1 + o].join(&Token::Whitespace));
                i += 1 + o;
            } else if w == 0 {
                return false;
            }
        }
    }
    if parts.iter().all(Option::is_none) {
        return false;
    }
    let defs: [ParseFn; 6] = [source, slice, width, outset, repeat, mode];
    let (ids, initial): (&[PropId], &[&str]) = if border { (&BORDER_LONGHANDS, &BORDER_INITIAL) } else { (&LONGHANDS, &INITIAL) };
    for (k, part) in parts.into_iter().take(ids.len()).enumerate() {
        let toks = part.unwrap_or_else(|| tokenize(initial[k]));
        if defs[k](&split_components(&toks), &ctx).is_none() {
            return false;
        }
        out.push((ids[k], toks));
    }
    true
}

/// `mask-border` from its six longhands, in the order of [`LONGHANDS`], or `border-image`
/// from its five ([`BORDER_LONGHANDS`]).
pub(crate) fn rebuild(values: &[String]) -> String {
    let initial: &[&str] = match values.len() {
        6 => &INITIAL,
        5 => &BORDER_INITIAL,
        _ => return String::new(),
    };
    if values.iter().any(|v| crate::shorthand::is_css_wide(v)) {
        return String::new();
    }
    let width = values[2] != initial[2];
    let outset = values[3] != initial[3];
    let mut parts: Vec<&str> = Vec::new();
    if values[0] != initial[0] {
        parts.push(&values[0]);
    }
    if values[1] != initial[1] || width || outset {
        parts.push(&values[1]);
    }
    if width || outset {
        parts.push("/");
        if width { parts.push(&values[2]); }
    }
    if outset {
        parts.push("/");
        parts.push(&values[3]);
    }
    for k in 4..values.len() {
        if values[k] != initial[k] {
            parts.push(&values[k]);
        }
    }
    if parts.is_empty() { initial[0].to_owned() } else { parts.join(" ") }
}

fn computed_quad(kind: Kind, s: &str) -> Option<Quad> {
    let toks = tokenize(s);
    quad(&split_components(&toks), kind, &LengthCtx::default())
}

fn style_quad(id: PropId, s: &ComputedStyle) -> Option<Quad> {
    let css = crate::props_ext::computed_str(&s.box_style, &s.inherited, id);
    computed_quad(kind(id)?, css)
}

/// `a` → `b` at `p` for `mask-border-slice`, `-width` or `-outset`, by computed
/// value per side (CSS Masking 1 §7). `None` when a pair of sides or `fill`
/// differ in type: the property then animates discretely.
pub fn mask_border_mix(id: PropId, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    let (qa, qb) = (style_quad(id, a)?, style_quad(id, b)?);
    if qa.fill != qb.fill { return None; }
    qa.combine(qb, |x, y| {
        Some(match (x, y) {
            (Side::Num(x), Side::Num(y)) => Side::Num(crate::anim_lerp::lerp(*x, *y, p).max(0.0)),
            (Side::Lp(x), Side::Lp(y)) => Side::Lp(match (x, y) {
                (LengthPercentage::Px(_), LengthPercentage::Px(_)) | (LengthPercentage::Percent(_), LengthPercentage::Percent(_)) => {
                    crate::anim_lerp::length(x, y, p, true)
                }
                _ => crate::anim_lerp::length(x, y, p, false),
            }),
            (Side::Auto, Side::Auto) => Side::Auto,
            _ => return None,
        })
    })
}

/// `underlying + value` for an additive `mask-border-slice`, `-width` or
/// `-outset` keyframe. `None` when a pair of sides differ in type: the keyframe
/// value then replaces the underlying one.
pub fn mask_border_add(id: PropId, underlying: &ComputedStyle, value: &ComputedStyle) -> Option<String> {
    let (qu, qv) = (style_quad(id, underlying)?, style_quad(id, value)?);
    qu.combine(qv, |x, y| {
        Some(match (x, y) {
            (Side::Num(x), Side::Num(y)) => Side::Num((x + y).max(0.0)),
            (Side::Lp(LengthPercentage::Px(x)), Side::Lp(LengthPercentage::Px(y))) => Side::Lp(LengthPercentage::Px(x + y)),
            (Side::Lp(LengthPercentage::Percent(x)), Side::Lp(LengthPercentage::Percent(y))) => {
                Side::Lp(LengthPercentage::Percent(x + y))
            }
            (Side::Lp(x), Side::Lp(y)) => Side::Lp(match (crate::anim_lerp::calc(x), crate::anim_lerp::calc(y)) {
                (CalcNode::Value { px: a, percent: u }, CalcNode::Value { px: b, percent: v }) => {
                    LengthPercentage::Calc(Arc::new(CalcNode::Value { px: a + b, percent: u + v }))
                }
                (a, b) => LengthPercentage::Calc(Arc::new(CalcNode::Sum(vec![a, b]))),
            }),
            (Side::Auto, Side::Auto) => Side::Auto,
            _ => return None,
        })
    })
}

/// A box's computed `border-image-*` longhands, sides `[top, right, bottom, left]`.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderImage {
    pub source: BackgroundImage,
    /// Numbers (image pixels) or percentages of the image.
    pub slice: [Side; 4],
    /// The middle part is painted too.
    pub fill: bool,
    /// Numbers (multiples of the border width), lengths, percentages or `auto`.
    pub width: [Side; 4],
    /// Numbers (multiples of the border width) or lengths.
    pub outset: [Side; 4],
    /// Horizontal and vertical; `NoRepeat` is `stretch`.
    pub repeat: [RepeatAxis; 2],
}

impl ComputedStyle {
    /// The border image of this box, when `border-image-source` names one. The longhands are
    /// stored as computed text, so this reads them back: linear in their length.
    pub fn border_image(&self) -> Option<BorderImage> {
        let text = |id| crate::props_ext::computed_str(&self.box_style, &self.inherited, id);
        let source = text(PropId::BorderImageSource);
        if source == "none" {
            return None;
        }
        let colors = ColorCtx { current: self.inherited.color, dark_mode: false };
        let source = crate::bg_parse::parse_background_images(&tokenize(source), &LengthCtx::default(), colors)?.into_iter().next()?;
        let slice = computed_quad(Kind::Slice, text(PropId::BorderImageSlice))?;
        let mut repeat = text(PropId::BorderImageRepeat).split_whitespace().map(|w| match w {
            "repeat" => RepeatAxis::Repeat,
            "round" => RepeatAxis::Round,
            "space" => RepeatAxis::Space,
            _ => RepeatAxis::NoRepeat,
        });
        let x = repeat.next().unwrap_or(RepeatAxis::NoRepeat);
        Some(BorderImage {
            source,
            slice: slice.sides,
            fill: slice.fill,
            width: computed_quad(Kind::Width, text(PropId::BorderImageWidth))?.sides,
            outset: computed_quad(Kind::Outset, text(PropId::BorderImageOutset))?.sides,
            repeat: [x, repeat.next().unwrap_or(x)],
        })
    }
}

/// Stores a computed mask-border value, leaving the initial value unstored.
pub fn set_mask_border(bx: &mut BoxStyle, id: PropId, css: String) {
    let initial = LONGHANDS.iter().position(|l| *l == id).map(|k| INITIAL[k]);
    bx.set_extra(id, (initial != Some(css.as_str())).then_some(css));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn val(f: fn(&Comps<'_>, &LengthCtx) -> Option<Val>, s: &str) -> Option<(String, String)> {
        let toks = tokenize(s);
        f(&split_components(&toks), &LengthCtx::default()).map(|v| (v.spec, v.comp))
    }

    fn style(id: PropId, css: &str) -> ComputedStyle {
        let mut s = ComputedStyle::default();
        set_mask_border(&mut s.box_style, id, css.to_owned());
        s
    }

    #[test]
    fn mask_border_quads_parse_mix_and_add_per_side() {
        let ok = |f, s: &str, spec: &str, comp: &str| {
            assert_eq!(val(f, s), Some((spec.to_owned(), comp.to_owned())), "{s}");
        };
        ok(slice, "1 2 3 4 fill", "1 2 3 4 fill", "1 2 3 4 fill");
        ok(slice, "fill 10% 10%", "10% fill", "10% fill");
        ok(width, "10px auto auto 20", "10px auto auto 20", "10px auto auto 20");
        ok(width, "calc(-5px)", "calc(-5px)", "0px");
        ok(outset, "1px 2 1px 2", "1px 2", "1px 2");
        ok(repeat, "round round", "round", "round");
        for (f, bad) in [(slice as fn(&Comps<'_>, &LengthCtx) -> Option<Val>, "10px"), (slice, "1 fill 2"), (slice, "-1"),
            (width, "1 2 3 4 5"), (outset, "10%"), (outset, "auto"), (repeat, "round space stretch"), (mode, "none")] {
            assert!(val(f, bad).is_none(), "{bad} should be invalid");
        }

        let w = PropId::MaskBorderWidth;
        let mix = |a: &str, b: &str, p| mask_border_mix(w, &style(w, a), &style(w, b), p);
        assert_eq!(mix("10px 20% 30 40px", "80px 70% 60 50px", 0.3).as_deref(), Some("31px 35% 39 43px"));
        assert_eq!(mix("0px", "20px", -0.3).as_deref(), Some("0px"), "a length side stays non-negative");
        assert_eq!(mix("10%", "20px", 0.0).as_deref(), Some("10%"));
        assert_eq!(mix("10px auto auto 20", "110px auto auto 120", 0.3).as_deref(), Some("40px auto auto 50"));
        assert_eq!(mix("10px", "20", 0.5), None, "a length and a number do not interpolate");
        assert_eq!(mix("auto", "20px", 0.5), None);

        let s = PropId::MaskBorderSlice;
        let smix = |a: &str, b: &str| mask_border_mix(s, &style(s, a), &style(s, b), 0.3);
        assert_eq!(smix("0 10 20 30 fill", "40 50 60 70 fill").as_deref(), Some("12 22 32 42 fill"));
        assert_eq!(smix("0% fill", "50%"), None, "fill must match");

        let add = |id, u: &str, v: &str| mask_border_add(id, &style(id, u), &style(id, v));
        assert_eq!(add(w, "100 200 300 400", "100").as_deref(), Some("200 300 400 500"));
        assert_eq!(add(s, "10% fill", "30%").as_deref(), Some("40%"));
        assert_eq!(add(s, "10%", "30% fill").as_deref(), Some("40% fill"));
        assert_eq!(add(s, "100 200 300 400 fill", "100 fill").as_deref(), Some("200 300 400 500 fill"));
        assert_eq!(add(w, "10 20", "100px 150px"), None, "mismatched sides replace");

        let mut out = Vec::new();
        assert!(expand(&tokenize("url(a.png) 10% / 2px / 3 round luminance"), &mut out, false));
        let got: Vec<String> = out.iter().map(|(_, t)| crate::tokenizer::serialize(t)).collect();
        assert_eq!(got, ["url(a.png)", "10%", "2px", "3", "round", "luminance"]);
        assert_eq!(rebuild(&got.iter().map(|s| s.replace("url(a.png)", "url(\"a.png\")")).collect::<Vec<_>>()),
            "url(\"a.png\") 10% / 2px / 3 round luminance");
        assert!(!expand(&tokenize("10% / / round"), &mut Vec::new(), false));
        // `border-image`: the same grammar without the mode, other initial values.
        let mut out = Vec::new();
        assert!(expand(&tokenize("1 2% 3 4% / / 2"), &mut out, true));
        let got: Vec<String> = out.iter().map(|(_, t)| crate::tokenizer::serialize(t)).collect();
        assert_eq!(got, ["none", "1 2% 3 4%", "1", "2", "stretch"]);
        assert_eq!(rebuild(&got), "1 2% 3 4% / / 2");
        assert!(!expand(&tokenize("10% luminance"), &mut Vec::new(), true));

        // Cascade: `mask` resets the mask border; an `ext`-only `mask-composite` inherits.
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let decl = crate::parse_inline_style;
        let root = engine.compute_style(El("html"), None, &decl("mask-composite: exclude; mask-border-width: 3px"), Default::default());
        let child = |css: &str| engine.compute_style(El("div"), Some(&root), &decl(css), Default::default());
        assert_eq!(read(&child("mask-composite: inherit"), "mask-composite"), "exclude");
        assert_eq!(read(&child("mask-border-width: inherit"), "mask-border-width"), "3px");
        assert_eq!(read(&child("mask-border-slice: 1 2 3 4 fill; mask: url(#m)"), "mask-border-slice"), "0");
        let get = crate::cssom::get_inline_property;
        assert_eq!(get("mask: none", "mask-border-mode"), "alpha");
        assert_eq!(get("mask: none; mask-border-width: 2px", "mask"), "", "a set mask border keeps `mask` from serializing");
        assert_eq!(get("mask-border: 10% / / 2px round", "mask-border"), "10% / / 2px round");
    }
}
