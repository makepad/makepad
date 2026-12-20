#![forbid(unsafe_code)]
//! Interpolation of the cold longhands that live as computed text in the
//! `props_ext` table (CSS Values 4 §3 combination of values). A pair
//! interpolates when both sides have the same shape: matching keywords,
//! strings and functions, with numbers, dimensions of one unit, percentages
//! and (where allowed) length-percentages in the same places. Every other
//! pair animates discretely.
use crate::cssom_serialize::{lp_computed, num};
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{split_commas, split_components, LengthCtx};
use crate::PropId;
use PropId as P;

/// The range and type rules of one property's numeric parts.
#[derive(Clone, Copy)]
struct Num {
    min: Option<f32>,
    max: Option<f32>,
    /// `<integer>`: the result rounds to the nearest integer, halves toward +∞.
    integer: bool,
    /// Lengths and percentages may mix into a `calc()` sum.
    lp: bool,
}

const fn num_rule(min: Option<f32>, max: Option<f32>, integer: bool, lp: bool) -> Num {
    Num { min, max, integer, lp }
}

const ANY: Num = num_rule(None, None, false, false);
const NONNEG: Num = num_rule(Some(0.0), None, false, false);
const LP: Num = num_rule(None, None, false, true);
const LP_NONNEG: Num = num_rule(Some(0.0), None, false, true);
const POSITIVE_INT: Num = num_rule(Some(1.0), None, true, false);

/// The numeric rules of a property animated through its computed text, `None` for every
/// other property.
fn rule(id: P) -> Option<Num> {
    Some(match id {
        P::Zoom | P::FontSizeAdjust | P::FontWidth | P::ColumnWidth | P::ColumnHeight => NONNEG,
        P::FontVariationSettings => ANY,
        P::ColumnCount | P::Widows | P::Orphans => POSITIVE_INT,
        P::ShapeMargin => LP_NONNEG,
        P::ShapeOutside | P::BaselineShift | P::InitialLetterWrap => LP,
        P::ShapeImageThreshold => num_rule(Some(0.0), Some(1.0), false, false),
        P::ColumnRuleInsetCapStart | P::ColumnRuleInsetCapEnd | P::ColumnRuleInsetJunctionStart
            | P::ColumnRuleInsetJunctionEnd | P::RowRuleInsetCapStart | P::RowRuleInsetCapEnd
            | P::RowRuleInsetJunctionStart | P::RowRuleInsetJunctionEnd => LP,
        _ => return None,
    })
}

const CORNERS: [P; 4] = [P::CornerTopLeftShape, P::CornerTopRightShape, P::CornerBottomRightShape, P::CornerBottomLeftShape];

/// True when `id` animates through [`mix`].
pub(crate) fn animates(id: P) -> bool {
    const ANIMATES: [bool; P::COUNT] = {
        let mut table = [false; P::COUNT];
        let mut i = 0;
        while i < PROPS.len() {
            table[PROPS[i] as usize] = true;
            i += 1;
        }
        table
    };
    ANIMATES[id as usize]
}

/// A shorthand's discrete longhands must make their own keyframe tracks even
/// when both endpoints reset them. The runtime already enumerates these for transitions.
pub(crate) fn discrete_font(id: P) -> bool {
    crate::fonts_props::VARIANT.contains(&id) || crate::fonts_props::SYNTHESIS.contains(&id)
}

/// The properties [`animates`] covers, for the animatable-property list.
pub(crate) const PROPS: [P; 52] = [
    P::LinkParameters, P::DynamicRangeLimit, P::Zoom, P::Fill, P::Stroke, P::FillColor, P::StrokeColor, P::TextEmphasisPosition, P::TextUnderlinePosition, P::TextDecorationSkipInk, P::TextEmphasisStyle,
    P::TextEmphasisColor, P::FontPalette, P::FontVariantCaps, P::ColorScheme, P::ForcedColorAdjust, P::PrintColorAdjust,
    P::FontSizeAdjust, P::FontWidth, P::FontVariationSettings, P::ColumnWidth, P::ColumnHeight, P::ColumnCount, P::ColumnWrap, P::Widows, P::Orphans,
    P::ShapeMargin, P::ShapeImageThreshold, P::ShapeOutside,
    P::BaselineShift, P::BaselineSource, P::AlignmentBaseline, P::DominantBaseline, P::InitialLetter,
    P::InitialLetterAlign, P::InitialLetterWrap,
    P::ColumnRuleInsetCapStart, P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionStart, P::ColumnRuleInsetJunctionEnd,
    P::RowRuleInsetCapStart, P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionStart, P::RowRuleInsetJunctionEnd,
    P::BorderImageSlice, P::BorderImageWidth, P::BorderImageOutset, P::BorderShape,
    CORNERS[0], CORNERS[1], CORNERS[2], CORNERS[3],
];

/// `a` → `b` at `p` for a property [`animates`] covers; `None` when the pair animates discretely.
pub(crate) fn mix(id: P, a: &crate::ComputedStyle, b: &crate::ComputedStyle, x: &str, y: &str, p: f32) -> Option<String> {
    if matches!(id, P::Fill | P::Stroke | P::FillColor | P::StrokeColor | P::TextEmphasisColor) {
        return mix_color((x, a.inherited.color), (y, b.inherited.color), p);
    }
    if id == P::DynamicRangeLimit {
        return crate::props_ext::mix_limit(x, y, p);
    }
    if id == P::Zoom {
        let n = crate::anim_lerp::lerp(x.parse().ok()?, y.parse().ok()?, p);
        return Some(num(if n > 0.0 { n } else { 1.0 }));
    }
    if id == P::FontPalette {
        // CSS Fonts 4 §9.2: mix the palettes as a whole in Oklab, even when
        // one of the endpoints is itself a palette-mix().
        return Some(if x == y || p <= 0.0 {
            x.to_owned()
        } else if p >= 1.0 {
            y.to_owned()
        } else if p == 0.5 {
            format!("palette-mix({x}, {y})")
        } else {
            let weight = p * 100.0;
            format!("palette-mix({x} {}%, {y} {}%)", num(100.0 - weight), num(weight))
        });
    }
    if matches!(id, P::BorderImageSlice | P::BorderImageWidth | P::BorderImageOutset) {
        return crate::mask_border::mask_border_mix(id, a, b, p);
    }
    if id == P::BorderShape {
        return crate::border_shape::mix(x, y, p);
    }
    if CORNERS.contains(&id) {
        return mix_superellipse(x, y, p);
    }
    mix_values(x, y, p, rule(id)?)
}

/// CSS Color 4 §12.3 resolves currentcolor on each endpoint before choosing
/// legacy sRGB or Oklab interpolation.
pub(crate) fn mix_color(a: (&str, makepad_web_types::Color), b: (&str, makepad_web_types::Color), p: f32) -> Option<String> {
    use crate::color_rcs::{parse_parsed_color, ParsedColor};
    let parse = |s: &str, current| parse_parsed_color(&tokenize(s), crate::ColorCtx { current, dark_mode: false });
    let (x, y) = (parse(a.0, a.1)?, parse(b.0, b.1)?);
    let mixed = if x.is_legacy && y.is_legacy {
        ParsedColor::from_legacy_rgba(crate::anim_lerp::color(x.rgba(), y.rgba(), p))
    } else {
        let m = crate::color_mix::InterpMethod::OKLAB.pair(x, y).sample(f64::from(p));
        let mut ch = m.serial_ch;
        ch[0] = ch[0].clamp(0.0, 1.0);
        ParsedColor::from_space(crate::color_rcs::SerialSpace::Oklab, ch, m.value.alpha.clamp(0.0, 1.0), false)
    };
    Some(mixed.serialize_computed())
}

/// `superellipse(k)` mixes through the point where the curve crosses the corner's diagonal,
/// `0.5^(2^-k)` for a convex `k` and its mirror `1 - 0.5^(2^k)` for a concave one
/// (CSS Borders 4 §corner-shape interpolation).
fn mix_superellipse(x: &str, y: &str, p: f32) -> Option<String> {
    let param = |s: &str| -> Option<f64> {
        let k = s.trim().strip_prefix("superellipse(")?.strip_suffix(')')?.trim();
        Some(match k {
            "infinity" => f64::INFINITY,
            "-infinity" => f64::NEG_INFINITY,
            k => k.parse().ok()?,
        })
    };
    let half_corner = |k: f64| if k >= 0.0 { 0.5f64.powf(2f64.powf(-k)) } else { 1.0 - 0.5f64.powf(2f64.powf(k)) };
    let (u, v) = (half_corner(param(x)?), half_corner(param(y)?));
    let h = u + (v - u) * f64::from(p);
    let k = if h >= 1.0 {
        f64::INFINITY
    } else if h <= 0.0 {
        f64::NEG_INFINITY
    } else if h >= 0.5 {
        -(h.ln() / 0.5f64.ln()).log2()
    } else {
        ((1.0 - h).ln() / 0.5f64.ln()).log2()
    };
    Some(match k {
        f64::INFINITY => "superellipse(infinity)".into(),
        f64::NEG_INFINITY => "superellipse(-infinity)".into(),
        k => format!("superellipse({})", num(k as f32)),
    })
}

/// Functions that mix argument by argument (CSS Shapes 1 §4.1 basic shape interpolation).
const BASIC_SHAPES: [&str; 6] = ["circle", "ellipse", "inset", "polygon", "path", "shape"];

/// Two basic shapes of one kind (with equal reference boxes) mixed argument by argument.
pub(crate) fn mix_shape(x: &str, y: &str, p: f32) -> Option<String> {
    mix_values(x, y, p, LP)
}

pub(crate) fn mix_shape_component(x: &[Token], y: &[Token], p: f32) -> Option<String> {
    mix_component(x, y, p, LP)
}

fn mix_radial(name: &str, x: &[Token], y: &[Token], p: f32) -> Option<String> {
    let (a, b) = (split_components(x), split_components(y));
    let radii = |args: &[&[Token]]| args.iter().position(|v| crate::shorthand::ident_in(v, &["at"])).unwrap_or(args.len());
    let n = radii(&a);
    if n != radii(&b) { return None; }
    let mut parts = Vec::new();
    for (u, v) in a[..n].iter().zip(&b[..n]) {
        // Mixed-unit radii clamp at used-value time, once the box size is known.
        let rule = match (*u, *v) {
            ([Token::Dimension { .. }], [Token::Dimension { .. }]) | ([Token::Percentage(_)], [Token::Percentage(_)]) => LP_NONNEG,
            _ => LP,
        };
        parts.push(mix_component(u, v, p, rule)?);
    }
    if a.len() > n || b.len() > n {
        parts.push("at".into());
        let center = [Token::Percentage(50.)];
        for i in [n + 1, n + 2] {
            let x = a.get(i).copied().unwrap_or(&center);
            let y = b.get(i).copied().unwrap_or(&center);
            parts.push(mix_component(x, y, p, LP)?);
        }
    }
    Some(format!("{name}({})", parts.join(" ")))
}

fn mix_polygon(x: &[Token], y: &[Token], p: f32) -> Option<String> {
    // Computed polygons omit nonzero and a zero rounding radius.
    fn parts(args: &[Token]) -> Option<(bool, f32, &[Token])> {
        let Some(comma) = args.iter().position(|t| *t == Token::Comma) else { return Some((false, 0.0, args)) };
        let head = split_components(&args[..comma]);
        let even = head.first().is_some_and(|c| crate::shorthand::ident_in(c, &["evenodd"]));
        match &head[usize::from(even)..] {
            [kw, r] if crate::shorthand::ident_in(kw, &["round"]) =>
                Some((even, crate::calc::parse_length(r, &LengthCtx::default())?, &args[comma + 1..])),
            [] if even => Some((true, 0.0, &args[comma + 1..])),
            _ => Some((false, 0.0, args)),
        }
    }
    let ((a, r, u), (b, s, v)) = (parts(x)?, parts(y)?);
    if a != b { return None; }
    let mut prefix = if a { "evenodd".to_owned() } else { String::new() };
    let radius = crate::anim_lerp::positive(r, s, p);
    if radius > 0.0 {
        if a { prefix.push(' '); }
        prefix.push_str(&format!("round {}px", num(radius)));
    }
    if !prefix.is_empty() { prefix.push_str(", "); }
    Some(format!("polygon({prefix}{})", mix_list(u, v, p, LP)?))
}

fn mix_values(x: &str, y: &str, p: f32, rule: Num) -> Option<String> {
    mix_list(&tokenize(x), &tokenize(y), p, rule)
}

fn mix_list(tx: &[Token], ty: &[Token], p: f32, rule: Num) -> Option<String> {
    let (lx, ly) = (split_commas(tx), split_commas(ty));
    (lx.len() == ly.len()).then_some(())?;
    let items = lx.iter().zip(&ly).map(|(u, v)| mix_item(u, v, p, rule)).collect::<Option<Vec<_>>>()?;
    Some(items.join(", "))
}

fn mix_item(x: &[Token], y: &[Token], p: f32, rule: Num) -> Option<String> {
    let (cx, cy) = (split_components(x), split_components(y));
    if matches!(cx.first(), Some(c) if crate::shorthand::ident_in(c, &["arc"])) {
        return mix_arc(&cx, &cy, p);
    }
    (cx.len() == cy.len()).then_some(())?;
    let parts = cx.iter().zip(&cy).map(|(u, v)| mix_component(u, v, p, rule)).collect::<Option<Vec<_>>>()?;
    Some(parts.join(" "))
}

/// Computed arc commands have an endpoint pair, one or two radii and
/// optional sweep, size and rotation in canonical order (CSS Shapes §3.1.1.2).
fn mix_arc(x: &[&[Token]], y: &[&[Token]], p: f32) -> Option<String> {
    use crate::values::comp_ident;
    struct Arc<'a> {
        direction: &'a str,
        x: &'a [Token],
        y: &'a [Token],
        rx: &'a [Token],
        ry: Option<&'a [Token]>,
        cw: bool,
        large: bool,
        angle: f32,
    }
    fn arc<'a>(c: &[&'a [Token]]) -> Option<Arc<'a>> {
        let [cmd, dir, x, y, of, rx, tail @ ..] = c else { return None };
        if comp_ident(cmd)? != "arc" || comp_ident(of)? != "of" { return None; }
        let ry = tail.first().copied().filter(|v| comp_ident(v).is_none());
        let mut a = Arc { direction: comp_ident(dir)?, x, y, rx, ry, cw: false, large: false, angle: 0. };
        let mut args = tail[usize::from(ry.is_some())..].iter();
        while let Some(t) = args.next() {
            match comp_ident(t)? {
                "cw" => a.cw = true,
                "large" => a.large = true,
                "rotate" => a.angle = crate::calc::parse_angle_ctx(args.next()?, &LengthCtx::default())?,
                _ => return None,
            }
        }
        Some(a)
    }
    let (a, b) = (arc(x)?, arc(y)?);
    if a.direction != b.direction { return None; }
    let coord = |x, y| mix_component(x, y, p, LP);
    let mut css = format!("arc {} {} {} of {}", a.direction, coord(a.x, b.x)?, coord(a.y, b.y)?, coord(a.rx, b.rx)?);
    if a.ry.is_some() || b.ry.is_some() {
        css.push(' ');
        css.push_str(&coord(a.ry.unwrap_or(a.rx), b.ry.unwrap_or(b.rx))?);
    }
    if crate::clip_shape::arc_flag(a.cw, b.cw, p) { css.push_str(" cw"); }
    if crate::clip_shape::arc_flag(a.large, b.large, p) { css.push_str(" large"); }
    let angle = crate::anim_lerp::lerp(a.angle, b.angle, p);
    if angle != 0. { css.push_str(&format!(" rotate {}deg", num(angle))); }
    Some(css)
}

fn clamp(v: f32, rule: Num) -> f32 {
    let v = if rule.integer { (v + 0.5).floor() } else { v };
    let v = rule.min.map_or(v, |m| v.max(m));
    rule.max.map_or(v, |m| v.min(m))
}

fn mix_component(x: &[Token], y: &[Token], p: f32, rule: Num) -> Option<String> {
    let lerp = |u: f32, v: f32| clamp(crate::anim_lerp::lerp(u, v, p), rule);
    match (x, y) {
        ([Token::Number { value: u, .. }], [Token::Number { value: v, .. }]) => Some(num(lerp(*u, *v))),
        ([Token::Percentage(u)], [Token::Percentage(v)]) => Some(format!("{}%", num(lerp(*u, *v)))),
        ([Token::Dimension { value: u, unit: a, .. }], [Token::Dimension { value: v, unit: b, .. }]) if a.eq_ignore_ascii_case(b) => {
            Some(format!("{}{}", num(lerp(*u, *v)), a.to_ascii_lowercase()))
        }
        ([Token::Function(f), u @ .., Token::RightParen], [Token::Function(g), v @ .., Token::RightParen])
            if matches!(f.as_str(), "shape" | "path") && matches!(g.as_str(), "shape" | "path") =>
        {
            if f == "path" && g == "path" { return crate::clip_shape::mix_path(u, v, p); }
            let (left, right);
            let u = if f == "path" { left = crate::clip_shape::path_as_shape(u)?; &left[..] } else { u };
            let v = if g == "path" { right = crate::clip_shape::path_as_shape(v)?; &right[..] } else { v };
            Some(format!("shape({})", mix_list(u, v, p, LP)?))
        }
        _ if serialize(x).eq_ignore_ascii_case(&serialize(y)) => Some(serialize(x)),
        ([Token::Function(f), u @ .., Token::RightParen], [Token::Function(g), v @ .., Token::RightParen])
            if f.eq_ignore_ascii_case(g) && BASIC_SHAPES.iter().any(|n| f.eq_ignore_ascii_case(n)) =>
        {
            match f.as_str() {
                "inset" => crate::effects::mix_inset(u, v, p),
                "polygon" => mix_polygon(u, v, p),
                "circle" | "ellipse" => mix_radial(f, u, v, p),
                _ => Some(format!("{}({})", f.to_ascii_lowercase(), mix_list(u, v, p, rule)?)),
            }
        }
        _ if rule.lp => {
            let ctx = LengthCtx::default();
            let (u, v) = (crate::calc::parse_length_percentage(x, &ctx)?, crate::calc::parse_length_percentage(y, &ctx)?);
            Some(lp_computed(&crate::anim_lerp::length(&u, &v, p, rule.min == Some(0.0))))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discrete_samples_copy_both_alignment_keywords_and_layout_values() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let a = style("align-self: safe center; align-content: flex-start");
        let b = style("align-self: unsafe center; align-content: baseline; justify-content: stretch;
            place-items: last baseline; justify-self: end; link-parameters: param(--x: red)");
        let mut sample = a.clone();
        for id in [P::AlignContent, P::AlignItems, P::AlignSelf, P::JustifyContent, P::JustifyItems,
            P::JustifySelf, P::LinkParameters] {
            assert!(crate::prop_differs(id, &a, &b), "{id:?}");
            assert!(!crate::is_interpolable_pair(id, &a, &b));
            for (p, expected) in [(0.5, &b), (0.25, &a)] {
                crate::interpolate_property(id, &a, &b, p, &mut sample);
                assert_eq!(read(&sample, id.name()), read(expected, id.name()), "{id:?}");
                assert!(!crate::prop_differs(id, &sample, expected));
            }
        }
    }

    #[test]
    fn inline_animations_mix_shifts_and_flip_keywords_at_the_midpoint() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let a = style("baseline-shift: 10px");
        let b = style("baseline-shift: 20%; baseline-source: first; alignment-baseline: central; dominant-baseline: middle;
            initial-letter: 3; initial-letter-align: hanging; initial-letter-wrap: grid");
        let mut sample = a.clone();
        for id in [P::BaselineSource, P::AlignmentBaseline, P::DominantBaseline, P::InitialLetter,
            P::InitialLetterAlign, P::InitialLetterWrap] {
            assert!(crate::animatable_props().contains(&id));
            assert!(crate::prop_differs(id, &a, &b));
            assert!(!crate::is_interpolable_pair(id, &a, &b));
            for (p, expected) in [(0.5, &b), (0.25, &a)] {
                crate::interpolate_property(id, &a, &b, p, &mut sample);
                assert_eq!(read(&sample, id.name()), read(expected, id.name()));
            }
        }
        assert!(crate::is_interpolable_pair(P::BaselineShift, &a, &b));
        crate::interpolate_property(P::BaselineShift, &a, &b, 0.5, &mut sample);
        assert_eq!(read(&sample, "baseline-shift"), "calc(10% + 5px)");
        assert!(!crate::is_interpolable_pair(P::BaselineShift, &a, &style("baseline-shift: sub")));
        let a = style("initial-letter-wrap: -20%");
        let b = style("initial-letter-wrap: 8px");
        crate::interpolate_property(P::InitialLetterWrap, &a, &b, 0.5, &mut sample);
        assert_eq!(read(&sample, "initial-letter-wrap"), "calc(-10% + 4px)");
    }

    #[test]
    fn paint_zoom_and_decoration_samples() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("div"), parent, &crate::parse_inline_style(css), Default::default());
        let a = style("fill: red; color: blue; stroke-color: currentcolor; zoom: 50%; text-underline-offset: 20%", None);
        let b = style("fill: blue; stroke-color: red; zoom: 150%; text-underline-offset: 10px; text-emphasis-position: under", None);
        let mut sample = style("font-size: 30px", Some(&a));
        assert_eq!(read(&sample, "zoom"), "1");
        assert_eq!(read(&sample, "text-underline-offset"), "20%");
        assert_eq!(sample.box_style.paint.text_underline_offset, Some(6.0));
        for id in [P::Fill, P::StrokeColor, P::Zoom, P::TextUnderlineOffset, P::TextEmphasisPosition] {
            assert!(crate::prop_differs(id, &a, &b));
            crate::interpolate_property(id, &a, &b, 0.5, &mut sample);
        }
        assert_eq!(read(&sample, "fill"), "rgb(128, 0, 128)");
        assert_eq!(read(&sample, "stroke-color"), "rgb(128, 0, 128)");
        assert_eq!(read(&sample, "text-underline-offset"), "calc(10% + 5px)");
        assert_eq!(sample.box_style.paint.text_underline_offset, Some(8.0));
        assert_eq!(read(&sample, "text-emphasis-position"), "under");
        assert_eq!(read(&sample, "zoom"), "1");
        crate::interpolate_property(P::Zoom, &a, &b, -1.0, &mut sample);
        assert_eq!(read(&sample, "zoom"), "1");
        assert_eq!(read(&style("zoom: calc(25% * 3)", None), "zoom"), "0.75");
        assert_eq!(crate::get_inline_property("zoom: 150%; zoom: -1", "zoom"), "150%");
        assert!(!crate::is_interpolable_pair(P::Fill, &a, &style("fill: none", None)));
        assert!(!crate::is_interpolable_pair(P::TextUnderlineOffset, &a, &style("", None)));
    }

    #[test]
    fn computed_text_pairs_mix_by_shape() {
        let m = |x, y, p, r| mix_values(x, y, p, r);
        assert_eq!(m("cap-height 0.2", "cap-height 1.2", 0.3, NONNEG).as_deref(), Some("cap-height 0.5"));
        assert_eq!(m("0.2", "1.2", -2.0, NONNEG).as_deref(), Some("0"));
        assert_eq!(m("ex-height 0.2", "cap-height 1.2", 0.5, NONNEG), None);
        assert_eq!(m("none", "1.2", 0.5, NONNEG), None);
        assert_eq!(m("2", "20", 0.3, POSITIVE_INT).as_deref(), Some("7"));
        assert_eq!(m("2", "20", -3.0, POSITIVE_INT).as_deref(), Some("1"));
        assert_eq!(m("auto", "20px", 0.5, NONNEG), None);
        assert_eq!(m("10px", "20%", 0.5, LP).as_deref(), Some("calc(10% + 5px)"));
        assert_eq!(m("\"wght\" 10, \"wdth\" 50", "\"wght\" 20, \"wdth\" 100", 0.5, ANY).as_deref(), Some("\"wght\" 15, \"wdth\" 75"));
        assert_eq!(m("\"wght\" 10", "\"wdth\" 20", 0.5, ANY), None);
        assert_eq!(m("0", "0.8", 1.5, num_rule(Some(0.0), Some(1.0), false, false)).as_deref(), Some("1"));
        let corner = |p| mix_superellipse("superellipse(1)", "superellipse(0)", p);
        assert_eq!(corner(0.0).as_deref(), Some("superellipse(1)"));
        for (p, want) in [(-0.3, 1.4), (0.6, 0.36), (1.5, -0.46)] {
            let k: f32 = corner(p).unwrap().trim_start_matches("superellipse(").trim_end_matches(')').parse().unwrap();
            assert!((k - want).abs() < 0.01, "{p}: {k}");
        }
        assert_eq!(mix_superellipse("superellipse(infinity)", "superellipse(1)", 0.0).as_deref(), Some("superellipse(infinity)"));
        assert_eq!(mix_shape("circle(100% at 0% 0%)", "circle(50% at 25% 25%)", 0.5).as_deref(), Some("circle(75% at 12.5% 12.5%)"));
        assert_eq!(mix_shape("ellipse(2px 3% at 0% 0%)", "ellipse(5px 7% at 10% 20%)", -1.).as_deref(),
            Some("ellipse(0px 0% at -10% -20%)"));
        assert_eq!(mix_shape("circle(1px)", "circle(3px)", -1.).as_deref(), Some("circle(0px)"));
        assert_eq!(mix_shape("circle(10px)", "circle(20% at 20% 30%)", -1.).as_deref(), Some("circle(calc(-20% + 20px) at 80% 70%)"));
        assert_eq!(mix_shape("polygon(round 10px, 0px 0px, 100px 0px)", "polygon(round 30px, 50px 50px, 150px 50px)", 0.5).as_deref(),
            Some("polygon(round 20px, 25px 25px, 125px 25px)"));
        assert_eq!(mix_shape("inset(10px) border-box", "inset(20%) border-box", 0.5).as_deref(), Some("inset(calc(10% + 5px)) border-box"));
        assert_eq!(mix_shape("polygon(evenodd, 0px 0px)", "polygon(nonzero, 0px 0px)", 0.5), None);
        assert_eq!(mix_shape("circle(10px)", "inset(20px)", 0.5), None);
        assert_eq!(mix_shape("inset(0px)", "inset(10px 20px round 4px / 8px)", 0.5).as_deref(),
            Some("inset(5px 10px round 2px / 4px)"));
        assert_eq!(mix_shape("inset(40px)", "inset(20%)", 0.0).as_deref(), Some("inset(calc(0% + 40px))"));
        assert_eq!(mix_shape("polygon(0px 0px)", "polygon(round 8px, 0px 0px)", 0.5).as_deref(), Some("polygon(round 4px, 0px 0px)"));
        assert_eq!(mix_shape(r#"path("M 0 0 H 20")"#, r#"path("M 0 0 H 40")"#, 0.5).as_deref(), Some(r#"path("M 0 0 H 30")"#));
    }
}
