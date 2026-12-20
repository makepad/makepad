#![forbid(unsafe_code)]
//! CSS Text Decoration 4 longhands kept as their serialized values: emphasis
//! marks, underline position, ink and space skipping, and the decoration inset.

use crate::cssom_specified::ser_lp;
use crate::props_ext::{any_order, join_keywords, one_of, same, Comps, Def, Val};
use crate::prop_id::PropId as P;
use crate::shorthand::Longhand;
use crate::tokenizer::{serialize, Token};
use crate::values::LengthCtx;

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::TextEmphasisStyle, "none", emphasis_style),
    Def::new(P::TextEmphasisColor, "currentcolor", emphasis_color),
    Def::new(P::TextEmphasisPosition, "auto", emphasis_position),
    Def::new(P::TextUnderlinePosition, "auto", underline_position),
    Def::new(P::TextDecorationSkip, "objects", skip),
    Def::new(P::TextDecorationSkipInk, "auto", skip_ink),
    Def::new(P::TextDecorationSkipSpaces, "start end", skip_spaces),
    Def::new(P::TextDecorationInset, "0px", inset),
];

const SHAPES: [&str; 5] = ["dot", "circle", "double-circle", "triangle", "sesame"];

/// `none | [ [ filled | open ] || <shape> ] | <string>`. The computed form drops
/// the default `filled`; a missing shape is added by [`computed_emphasis_shape`].
fn emphasis_style(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let [[s @ Token::String(_)]] = c {
        return same(serialize(std::slice::from_ref(s)));
    }
    if let Some(none) = one_of(c, &["none"]) {
        return same(none);
    }
    let [fill, shape] = any_order(c, &[&["filled", "open"], &SHAPES])?;
    let spec = join_keywords([fill, shape]);
    let comp = match (fill, shape) {
        (Some("open"), Some(s)) => format!("open {s}"),
        (_, Some(s)) => s.to_owned(),
        _ => spec.clone(),
    };
    (!spec.is_empty()).then_some(Val { spec, comp })
}

/// A `filled` or `open` computed without a shape takes circles, or sesames in
/// vertical text.
pub(crate) fn computed_emphasis_shape(value: String, vertical: bool) -> String {
    let shape = if vertical { "sesame" } else { "circle" };
    match value.as_str() {
        "filled" => shape.to_owned(),
        "open" => format!("open {shape}"),
        _ => value,
    }
}

fn emphasis_color(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    // The one-color form of the column rule color.
    let d = crate::props_ext::def(P::ColumnRuleColor)?;
    crate::props_ext::parse(d, one, ctx)
}

/// `auto | [ over | under ] && [ right | left ]?`; `right` is the default side.
fn emphasis_position(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(auto) = one_of(c, &["auto"]) {
        return same(auto);
    }
    let [line, side] = any_order(c, &[&["over", "under"], &["right", "left"]])?;
    let line = line?;
    same(if side == Some("left") { format!("{line} left") } else { line.into() })
}

/// `auto | [ from-font | under ] || [ left | right ]`.
fn underline_position(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(auto) = one_of(c, &["auto"]) {
        return same(auto);
    }
    let parts = any_order(c, &[&["from-font", "under"], &["left", "right"]])?;
    if c.is_empty() { return None; }
    same(join_keywords(parts))
}

/// Legacy text-decoration-skip syntax. The spaces shorthand excludes
/// specifying either of its edges separately.
fn skip(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(none) = one_of(c, &["none"]) { return same(none); }
    let parts = any_order(c, &[
        &["objects"], &["spaces"], &["leading-spaces"], &["trailing-spaces"], &["edges"], &["box-decoration"],
    ])?;
    if parts[1].is_some() && (parts[2].is_some() || parts[3].is_some()) { return None; }
    same(join_keywords(parts))
}

fn skip_ink(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["auto", "none", "all"])?)
}

/// `none | all | [ start || end ]`.
fn skip_spaces(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none", "all"]) {
        return same(w);
    }
    if c.is_empty() { return None; }
    same(join_keywords(any_order(c, &[&["start"], &["end"]])?))
}

/// `auto | <length-percentage>{1,2}`: the start and end insets.
fn inset(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(auto) = one_of(c, &["auto"]) {
        return same(auto);
    }
    if !(1..=2).contains(&c.len()) {
        return None;
    }
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for one in c {
        let lp = crate::calc::parse_length_percentage(one, ctx)?;
        spec.push(ser_lp(one)?);
        comp.push(crate::cssom_serialize::lp_computed(&lp));
    }
    for list in [&mut spec, &mut comp] {
        if list.len() == 2 && list[0] == list[1] {
            list.pop();
        }
    }
    Some(Val { spec: spec.join(" "), comp: comp.join(" ") })
}

fn inset_pair(s: &str, font_size: f32) -> Option<[crate::LengthPercentage; 2]> {
    if s == "auto" {
        let auto = crate::LengthPercentage::Px((font_size / 20.).max(1.));
        return Some([auto.clone(), auto]);
    }
    let tokens = crate::tokenize(s);
    let c = crate::values::split_components(&tokens);
    let parse = |v| crate::calc::parse_length_percentage(v, &LengthCtx::default());
    let a = parse(c.first()?)?;
    let b = if let Some(second) = c.get(1) { parse(second)? } else { a.clone() };
    Some([a, b])
}

impl crate::ComputedStyle {
    /// Inline start and end at the decorating box, before fragment sizing.
    pub fn text_decoration_inset(&self) -> Option<[crate::LengthPercentage; 2]> {
        let css = self.box_style.ext.as_ref()?.extra(P::TextDecorationInset)?;
        inset_pair(css, self.inherited.font_size)
    }
}

/// Against a length, `auto` follows the sampled font's decoration thickness.
pub(crate) fn mix_inset(x: &str, y: &str, p: f32, font_size: f32) -> Option<String> {
    if x == y { return Some(x.to_owned()); }
    let (a, b) = (inset_pair(x, font_size)?, inset_pair(y, font_size)?);
    let [start, end] = [0, 1].map(|i| crate::cssom_serialize::lp_computed(&crate::anim_lerp::length(&a[i], &b[i], p, false)));
    Some(crate::props_ext::format_pair(&start, &end))
}

/// `<'text-emphasis-style'> || <'text-emphasis-color'>`.
pub(crate) fn expand_text_emphasis(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let ctx = LengthCtx::default();
    let color = comps.iter().position(|c| emphasis_color(&[*c], &ctx).is_some());
    let style: Vec<&[Token]> = comps.iter().enumerate().filter(|(i, _)| Some(*i) != color).map(|(_, c)| *c).collect();
    if comps.is_empty() || !style.is_empty() && emphasis_style(&style, &ctx).is_none() {
        return false;
    }
    let style = if style.is_empty() {
        crate::shorthand::ident_tok("none")
    } else {
        style.join(&Token::Whitespace)
    };
    out.push((P::TextEmphasisStyle, style));
    out.push((P::TextEmphasisColor, color.map_or_else(|| crate::shorthand::ident_tok("currentcolor"), |i| comps[i].to_vec())));
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn decoration_inset_interpolates_both_edges_and_tracks_the_font() {
        let mix = super::mix_inset;
        assert_eq!(mix("auto", "auto", 0.5, 10.).as_deref(), Some("auto"));
        assert_eq!(mix("auto", "10px -20px", 0.5, 10.).as_deref(), Some("5.5px -9.5px"));
        assert_eq!(mix("auto", "10px", 0.5, 40.).as_deref(), Some("6px"));
        assert_eq!(mix("10%", "auto", 0.5, 40.).as_deref(), Some("calc(5% + 1px)"));
    }

    use crate::ua::tests::{read, El};

    #[test]
    fn decoration_insets_keep_relative_terms_until_paint() {
        let style = crate::StyleEngine::new().compute_style(El("div"), None,
            &crate::parse_inline_style("text-decoration-inset: calc(10% + 2px) -5%"), Default::default());
        let pair = style.text_decoration_inset().unwrap();
        assert_eq!(pair.map(|l| l.resolve(100.)), [12., -5.]);
        assert!(crate::ComputedStyle::default().text_decoration_inset().is_none());
    }

    #[test]
    fn emphasis_and_decoration_longhands_compute() {
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("color: rgb(1, 2, 3); text-emphasis: open; text-underline-position: right under");
        assert_eq!(read(&s, "text-emphasis-style"), "open circle");
        assert_eq!(read(&s, "text-emphasis-color"), "rgb(1, 2, 3)");
        assert_eq!(read(&s, "text-underline-position"), "under right");
        let vertical = style("writing-mode: vertical-rl; text-emphasis-style: filled");
        assert_eq!(read(&vertical, "text-emphasis-style"), "sesame");
        assert_eq!(crate::cssom::get_inline_property("text-emphasis-position: left", "text-emphasis-position"), "");
        let order = style("text-emphasis-position: right under; text-emphasis-style: sesame filled;
            text-decoration-skip-spaces: end start; text-underline-position: left from-font");
        assert_eq!(read(&order, "text-emphasis-position"), "under");
        assert_eq!(read(&order, "text-emphasis-style"), "sesame");
        assert_eq!(read(&order, "text-decoration-skip-spaces"), "start end");
        assert_eq!(read(&order, "text-underline-position"), "from-font left");
    }
}
