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
use crate::cssom_serialize::{lp_computed, num};
use crate::cssom_specified::ser_lp;
use crate::prop_id::PropId;
use crate::props_ext::Val;
use crate::tokenizer::{tokenize, Token};
use crate::values::{comp_ident, split_components, ColorCtx, LengthCtx, LengthPercentage};
use crate::{BackgroundImage, BoxStyle, CalcNode, ComputedStyle};
use makepad_web_types::Color;
use std::sync::Arc;

type Comps<'a> = [&'a [Token]];

/// The initial values the `mask` shorthand resets the mask border to, in
/// `[source, slice, width, outset, repeat, mode]` order.
pub(crate) const INITIAL: [&str; 6] = ["none", "0", "auto", "0", "stretch", "alpha"];

/// The longhands of `mask-border`, in the order of [`INITIAL`].
pub(crate) const LONGHANDS: [PropId; 6] = [
    PropId::MaskBorderSource, PropId::MaskBorderSlice, PropId::MaskBorderWidth,
    PropId::MaskBorderOutset, PropId::MaskBorderRepeat, PropId::MaskBorderMode,
];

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
        PropId::MaskBorderSlice => Kind::Slice,
        PropId::MaskBorderWidth => Kind::Width,
        PropId::MaskBorderOutset => Kind::Outset,
        _ => return None,
    })
}

/// One computed side of a quad.
#[derive(Clone, Debug, PartialEq)]
enum Side {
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
    let literal = !matches!(c, [Token::Function(_), ..]);
    let negative = match c {
        [Token::Number { value, .. } | Token::Dimension { value, .. }] => *value < 0.0,
        [Token::Percentage(v)] => *v < 0.0,
        _ => false,
    };
    if literal && negative {
        return None;
    }
    if kind == Kind::Width && comp_ident(c).is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
        return Some(("auto".to_owned(), Side::Auto));
    }
    if let Some(n) = parse_number(c, ctx) {
        let spec = if literal { num(n) } else { ser_lp(c)? };
        return Some((spec, Side::Num(n.max(0.0))));
    }
    let lp = match kind {
        Kind::Slice => match parse_length_percentage(c, ctx)? {
            l @ LengthPercentage::Percent(_) => l,
            _ => return None,
        },
        Kind::Width => parse_length_percentage(c, ctx)?,
        Kind::Outset => LengthPercentage::Px(parse_length(c, ctx)?),
    };
    let lp = match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        LengthPercentage::Percent(v) => LengthPercentage::Percent(v.max(0.0)),
        l => l,
    };
    Some((ser_lp(c)?, Side::Lp(lp)))
}

/// The shortest of the 1-4 value forms of four sides (top, right, bottom, left).
fn collapse(s: &[String; 4]) -> String {
    let n = if s[3] != s[1] { 4 } else if s[2] != s[0] { 3 } else if s[1] != s[0] { 2 } else { 1 };
    s[..n].join(" ")
}

fn four<T: Clone>(v: &[T]) -> Option<[T; 4]> {
    Some(match v {
        [a] => [a.clone(), a.clone(), a.clone(), a.clone()],
        [a, b] => [a.clone(), b.clone(), a.clone(), b.clone()],
        [a, b, c] => [a.clone(), b.clone(), c.clone(), b.clone()],
        [a, b, c, d] => [a.clone(), b.clone(), c.clone(), d.clone()],
        _ => return None,
    })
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
        if kind == Kind::Slice && comp_ident(comp).is_some_and(|w| w.eq_ignore_ascii_case("fill")) {
            // `fill` comes before or after the numbers, once.
            if fill || (i != 0 && i + 1 != c.len()) {
                return None;
            }
            fill = true;
            continue;
        }
        items.push(side(comp, kind, ctx)?);
    }
    let (spec, sides): (Vec<_>, Vec<_>) = items.into_iter().unzip();
    Some(Quad { spec: four(&spec)?, sides: four(&sides)?, fill })
}

impl Quad {
    fn computed(&self) -> String {
        let s = self.sides.clone().map(|s| s.css());
        with_fill(collapse(&s), self.fill)
    }
}

fn with_fill(s: String, fill: bool) -> String {
    if fill { format!("{s} fill") } else { s }
}

fn quad_prop(c: &Comps<'_>, kind: Kind, ctx: &LengthCtx) -> Option<Val> {
    let q = quad(c, kind, ctx)?;
    Some(Val { spec: with_fill(collapse(&q.spec), q.fill), comp: q.computed() })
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
    let ws: Vec<String> = c.iter().map(|t| comp_ident(t).map(str::to_ascii_lowercase)).collect::<Option<_>>()?;
    let ok = matches!(ws.len(), 1 | 2) && ws.iter().all(|w| REPEATS.contains(&w.as_str()));
    let s = if ws.len() == 2 && ws[0] == ws[1] { ws[0].clone() } else { ws.join(" ") };
    ok.then(|| Val { spec: s.clone(), comp: s })
}

/// `luminance | alpha`.
pub(crate) fn mode(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let w = comp_ident(one)?.to_ascii_lowercase();
    matches!(w.as_str(), "luminance" | "alpha").then(|| Val { spec: w.clone(), comp: w })
}

/// `none | <image>`.
pub(crate) fn source(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if comp_ident(one).is_some_and(|w| w.eq_ignore_ascii_case("none")) {
        return Some(Val { spec: "none".to_owned(), comp: "none".to_owned() });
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
/// || <'mask-border-mode'>`; an omitted longhand takes its initial value.
pub(crate) fn expand(value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    let comps = split_components(value);
    let ctx = LengthCtx::default();
    let mut parts: [Option<Vec<Token>>; 6] = Default::default();
    let join = |cs: &[&[Token]]| {
        let mut v = Vec::new();
        for (i, c) in cs.iter().enumerate() {
            if i > 0 {
                v.push(Token::Whitespace);
            }
            v.extend_from_slice(c);
        }
        v
    };
    let mut i = 0;
    while i < comps.len() {
        let rest = &comps[i..];
        let run = |pred: &dyn Fn(&[Token]) -> bool| rest.iter().take_while(|c| pred(c)).count();
        let is_slice = |c: &[Token]| side(c, Kind::Slice, &ctx).is_some() || comp_ident(c).is_some_and(|w| w.eq_ignore_ascii_case("fill"));
        let is_repeat = |c: &[Token]| comp_ident(c).is_some_and(|w| REPEATS.iter().any(|r| w.eq_ignore_ascii_case(r)));
        let (slot, n) = if mode(&rest[..1], &ctx).is_some() {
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
        parts[slot] = Some(join(&rest[..n]));
        i += n;
        // `slice / width`, `slice / / outset` or `slice / width / outset`.
        if slot == 1 && comps.get(i).is_some_and(|c| is_delim_slash(c)) {
            let count = |from: usize, k: Kind| comps[from..].iter().take_while(|c| side(c, k, &ctx).is_some()).count();
            let w = count(i + 1, Kind::Width);
            if w > 0 {
                parts[2] = Some(join(&comps[i + 1..i + 1 + w]));
            }
            i += 1 + w;
            if comps.get(i).is_some_and(|c| is_delim_slash(c)) {
                let o = count(i + 1, Kind::Outset);
                if o == 0 {
                    return false;
                }
                parts[3] = Some(join(&comps[i + 1..i + 1 + o]));
                i += 1 + o;
            } else if w == 0 {
                return false;
            }
        }
    }
    if parts.iter().all(Option::is_none) {
        return false;
    }
    let defs = [source as fn(&Comps<'_>, &LengthCtx) -> Option<Val>, slice, width, outset, repeat, mode];
    for (k, part) in parts.into_iter().enumerate() {
        let toks = part.unwrap_or_else(|| tokenize(INITIAL[k]));
        if defs[k](&split_components(&toks), &ctx).is_none() {
            return false;
        }
        out.push((LONGHANDS[k], toks));
    }
    true
}

/// `mask-border` from its six longhands, in the order of [`LONGHANDS`].
pub(crate) fn rebuild(values: &[String]) -> String {
    let wide = ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule"];
    if values.len() != 6 || values.iter().any(|v| wide.iter().any(|k| v.eq_ignore_ascii_case(k))) {
        return String::new();
    }
    let (w, o) = (values[2] != INITIAL[2], values[3] != INITIAL[3]);
    let mut parts: Vec<String> = Vec::new();
    if values[0] != INITIAL[0] {
        parts.push(values[0].clone());
    }
    let mut slice = values[1].clone();
    if w || o {
        slice.push_str(" /");
        if w {
            slice.push(' ');
            slice.push_str(&values[2]);
        }
    }
    if o {
        slice.push_str(" / ");
        slice.push_str(&values[3]);
    }
    if values[1] != INITIAL[1] || w || o {
        parts.push(slice);
    }
    for k in 4..6 {
        if values[k] != INITIAL[k] {
            parts.push(values[k].clone());
        }
    }
    if parts.is_empty() { INITIAL[0].to_owned() } else { parts.join(" ") }
}

fn computed_quad(kind: Kind, s: &str) -> Option<Quad> {
    let toks = tokenize(s);
    quad(&split_components(&toks), kind, &LengthCtx::default())
}

fn style_quad(id: PropId, s: &ComputedStyle) -> Option<Quad> {
    let css = crate::props_ext::computed_str(&s.box_style, &s.inherited, id);
    computed_quad(kind(id)?, css)
}

fn same_fill(a: &Quad, b: &Quad) -> Option<bool> {
    (a.fill == b.fill).then_some(a.fill)
}

fn finish(sides: Option<Vec<Side>>, fill: bool) -> Option<String> {
    let sides: [Side; 4] = sides?.try_into().ok()?;
    Some(Quad { spec: Default::default(), sides, fill }.computed())
}

/// `a` → `b` at `p` for `mask-border-slice`, `-width` or `-outset`, by computed
/// value per side (CSS Masking 1 §7). `None` when a pair of sides or `fill`
/// differ in type: the property then animates discretely.
pub fn mask_border_mix(id: PropId, a: &ComputedStyle, b: &ComputedStyle, p: f32) -> Option<String> {
    let (qa, qb) = (style_quad(id, a)?, style_quad(id, b)?);
    let fill = same_fill(&qa, &qb)?;
    let sides = qa.sides.iter().zip(&qb.sides).map(|(x, y)| {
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
    }).collect();
    finish(sides, fill)
}

/// `underlying + value` for an additive `mask-border-slice`, `-width` or
/// `-outset` keyframe. `None` when a pair of sides differ in type: the keyframe
/// value then replaces the underlying one.
pub fn mask_border_add(id: PropId, underlying: &ComputedStyle, value: &ComputedStyle) -> Option<String> {
    let (qu, qv) = (style_quad(id, underlying)?, style_quad(id, value)?);
    let sides = qu.sides.iter().zip(&qv.sides).map(|(x, y)| {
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
    }).collect();
    finish(sides, qv.fill)
}

/// Stores a computed mask-border value, leaving the initial value unstored.
pub fn set_mask_border(bx: &mut BoxStyle, id: PropId, css: String) {
    let initial = LONGHANDS.iter().position(|l| *l == id).map(|k| INITIAL[k]);
    let keep = (initial != Some(css.as_str())).then_some(css);
    if keep.is_some() || bx.ext.is_some() {
        bx.ext.get_or_insert_with(Default::default).set_extra(id, keep);
    }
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
        assert_eq!(add(s, "100 200 300 400 fill", "100 fill").as_deref(), Some("200 300 400 500 fill"));
        assert_eq!(add(w, "10 20", "100px 150px"), None, "mismatched sides replace");

        let mut out = Vec::new();
        assert!(expand(&tokenize("url(a.png) 10% / 2px / 3 round luminance"), &mut out));
        let got: Vec<String> = out.iter().map(|(_, t)| crate::tokenizer::serialize(t)).collect();
        assert_eq!(got, ["url(a.png)", "10%", "2px", "3", "round", "luminance"]);
        assert_eq!(rebuild(&got.iter().map(|s| s.replace("url(a.png)", "url(\"a.png\")")).collect::<Vec<_>>()),
            "url(\"a.png\") 10% / 2px / 3 round luminance");
        assert!(!expand(&tokenize("10% / / round"), &mut Vec::new()));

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
