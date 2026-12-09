#![forbid(unsafe_code)]

//! CSS Multicol 1/2 and Fragmentation 3 longhands (`column-count`,
//! `column-width`, `column-span`, `column-fill`, `column-rule-*`,
//! `break-before` / `-after` / `-inside`, `orphans`, `widows`), the `columns`
//! and `column-rule` shorthands, and the typed [`MulticolStyle`] that layout
//! reads. The values live in the `props_ext` table, so an element that never
//! sets them pays nothing.

use crate::props_ext::{integer_or, length, one_of, same, Comps, Val};
use crate::prop_id::PropId;
use crate::shorthand::{ident_tok, Longhand};
use crate::style::{BoxStyle, InheritedStyle};
use crate::tokenizer::Token;
use crate::values::LengthCtx;
use makepad_web_types::{BorderStyle, Color};

/// `break-before` / `break-after` (Fragmentation 3 §3.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BreakValue {
    #[default]
    Auto,
    Avoid,
    Always,
    All,
    AvoidPage,
    Page,
    Left,
    Right,
    Recto,
    Verso,
    AvoidColumn,
    Column,
    AvoidRegion,
    Region,
}

/// `break-inside` (Fragmentation 3 §3.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BreakInside {
    #[default]
    Auto,
    Avoid,
    AvoidPage,
    AvoidColumn,
    AvoidRegion,
}

const BREAK_BETWEEN: [(&str, BreakValue); 14] = [
    ("auto", BreakValue::Auto), ("avoid", BreakValue::Avoid), ("always", BreakValue::Always), ("all", BreakValue::All),
    ("avoid-page", BreakValue::AvoidPage), ("page", BreakValue::Page), ("left", BreakValue::Left),
    ("right", BreakValue::Right), ("recto", BreakValue::Recto), ("verso", BreakValue::Verso),
    ("avoid-column", BreakValue::AvoidColumn), ("column", BreakValue::Column),
    ("avoid-region", BreakValue::AvoidRegion), ("region", BreakValue::Region),
];

const BREAK_INSIDE: [(&str, BreakInside); 5] = [
    ("auto", BreakInside::Auto), ("avoid", BreakInside::Avoid), ("avoid-page", BreakInside::AvoidPage),
    ("avoid-column", BreakInside::AvoidColumn), ("avoid-region", BreakInside::AvoidRegion),
];

const LINE_STYLES: [&str; 10] = ["none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset", "outset"];

/// The multi-column and fragmentation properties of one box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MulticolStyle {
    /// `column-count`; `None` is `auto`.
    pub column_count: Option<u32>,
    /// `column-width` in px; `None` is `auto`.
    pub column_width: Option<f32>,
    pub column_span_all: bool,
    /// `column-fill: balance` (or `balance-all`); `false` is `auto`.
    pub column_fill_balance: bool,
    /// The used `column-rule-width`: 0 when the rule style is `none` or `hidden`.
    pub rule_width: f32,
    pub rule_style: BorderStyle,
    /// `column-rule-color`; `None` is `currentcolor`.
    pub rule_color: Option<Color>,
    pub break_before: BreakValue,
    pub break_after: BreakValue,
    pub break_inside: BreakInside,
    pub orphans: u32,
    pub widows: u32,
}

pub(crate) fn column_count(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "auto", 1)
}

pub(crate) fn orphans_widows(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "", 1)
}

/// `auto | <length [0,∞]>`.
pub(crate) fn column_width(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["auto"]) {
        return same(w);
    }
    let (spec, v) = length(one, ctx, Some(0.0))?;
    Some(Val { spec, comp: crate::cssom_serialize::px(v) })
}

pub(crate) fn column_span(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["none", "all"])?)
}

pub(crate) fn column_fill(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["auto", "balance", "balance-all"])?)
}

/// `<line-width>`: the keywords compute to 1, 3 and 5 px.
pub(crate) fn column_rule_width(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["thin", "medium", "thick"]) {
        let px = match w.as_str() { "thin" => 1.0, "medium" => 3.0, _ => 5.0 };
        return Some(Val { spec: w, comp: crate::cssom_serialize::px(px) });
    }
    let (spec, v) = length(one, ctx, Some(0.0))?;
    Some(Val { spec, comp: crate::cssom_serialize::px(v) })
}

pub(crate) fn column_rule_style(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &LINE_STYLES)?)
}

pub(crate) fn break_between(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &BREAK_BETWEEN.map(|(k, _)| k))?)
}

pub(crate) fn break_inside(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &BREAK_INSIDE.map(|(k, _)| k))?)
}

/// `columns: <'column-width'> || <'column-count'>`; an omitted longhand is `auto`.
pub(crate) fn expand_columns(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    if comps.is_empty() || comps.len() > 2 {
        return false;
    }
    let ctx = LengthCtx::default();
    let (mut width, mut count, mut autos) = (None, None, 0);
    for c in comps {
        if one_of(&[c], &["auto"]).is_some() {
            autos += 1;
        } else if count.is_none() && column_count(&[c], &ctx).is_some() {
            count = Some(c.to_vec());
        } else if width.is_none() && column_width(&[c], &ctx).is_some() {
            width = Some(c.to_vec());
        } else {
            return false;
        }
    }
    if autos + usize::from(width.is_some()) + usize::from(count.is_some()) != comps.len() {
        return false;
    }
    out.push((PropId::ColumnWidth, width.unwrap_or_else(|| ident_tok("auto"))));
    out.push((PropId::ColumnCount, count.unwrap_or_else(|| ident_tok("auto"))));
    true
}

/// `column-rule: <'column-rule-width'> || <'column-rule-style'> || <'column-rule-color'>`.
pub(crate) fn expand_column_rule(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    let ctx = LengthCtx::default();
    let (mut width, mut style, mut color) = (None, None, None);
    for c in comps {
        if style.is_none() && column_rule_style(&[c], &ctx).is_some() {
            style = Some(c.to_vec());
        } else if width.is_none() && column_rule_width(&[c], &ctx).is_some() {
            width = Some(c.to_vec());
        } else if color.is_none() && crate::color_serialize::serialize_specified_color(c).is_some() {
            color = Some(c.to_vec());
        } else {
            return false;
        }
    }
    if comps.is_empty() {
        return false;
    }
    out.push((PropId::ColumnRuleWidth, width.unwrap_or_else(|| ident_tok("medium"))));
    out.push((PropId::ColumnRuleStyle, style.unwrap_or_else(|| ident_tok("none"))));
    out.push((PropId::ColumnRuleColor, color.unwrap_or_else(|| ident_tok("currentcolor"))));
    true
}

/// `columns` from its longhands' serializations: the shortest form.
pub(crate) fn format_columns(width: &str, count: &str) -> String {
    match (width, count) {
        ("auto", "auto") => "auto".to_owned(),
        (w, "auto") => w.to_owned(),
        ("auto", n) => n.to_owned(),
        (w, n) => format!("{w} {n}"),
    }
}

/// `column-rule` from its longhands' serializations, defaults left out.
pub(crate) fn format_column_rule(width: &str, style: &str, color: &str) -> String {
    let parts: Vec<&str> = [(width, "medium"), (style, "none"), (color, "currentcolor")]
        .into_iter()
        .filter(|(v, initial)| v != initial)
        .map(|(v, _)| v)
        .collect();
    if parts.is_empty() { "medium".to_owned() } else { parts.join(" ") }
}

pub(crate) fn parse_color_with_current(s: &str, current: Color) -> Option<Color> {
    crate::parse_color(&crate::tokenizer::tokenize(s), current)
}

impl BoxStyle {
    /// The multi-column and fragmentation properties, `None` when every one
    /// is initial (no multi-column container, no break control). `orphans`
    /// and `widows` are inherited, so here they hold their initial 2;
    /// [`crate::ComputedStyle::multicol`] fills them in.
    pub fn multicol(&self) -> Option<MulticolStyle> {
        self.multicol_with_current(Color::BLACK)
    }

    fn multicol_with_current(&self, current: Color) -> Option<MulticolStyle> {
        const IDS: [PropId; 10] = [
            PropId::ColumnCount, PropId::ColumnWidth, PropId::ColumnSpan, PropId::ColumnFill, PropId::ColumnRuleWidth,
            PropId::ColumnRuleStyle, PropId::ColumnRuleColor, PropId::BreakBefore, PropId::BreakAfter,
            PropId::BreakInside,
        ];
        let ext = self.ext.as_ref()?;
        let get = |id: PropId| ext.extra(id);
        if !IDS.iter().any(|id| get(*id).is_some()) {
            return None;
        }
        let px = |s: &str| s.strip_suffix("px").and_then(|v| v.parse::<f32>().ok());
        let rule_style = match get(PropId::ColumnRuleStyle).unwrap_or("none") {
            "none" => BorderStyle::None,
            "hidden" => BorderStyle::Hidden,
            "dotted" => BorderStyle::Dotted,
            "dashed" => BorderStyle::Dashed,
            "double" => BorderStyle::Double,
            _ => BorderStyle::Solid,
        };
        let drawn = !matches!(rule_style, BorderStyle::None | BorderStyle::Hidden);
        let between = |id: PropId| {
            let w = get(id).unwrap_or("auto");
            BREAK_BETWEEN.iter().find(|(k, _)| *k == w).map_or(BreakValue::Auto, |(_, v)| *v)
        };
        let inside = get(PropId::BreakInside).unwrap_or("auto");
        Some(MulticolStyle {
            column_count: get(PropId::ColumnCount).and_then(|v| v.parse().ok()),
            column_width: get(PropId::ColumnWidth).and_then(px),
            column_span_all: get(PropId::ColumnSpan) == Some("all"),
            column_fill_balance: get(PropId::ColumnFill).is_some_and(|v| v.starts_with("balance")),
            rule_width: if drawn { get(PropId::ColumnRuleWidth).and_then(px).unwrap_or(3.0) } else { 0.0 },
            rule_style,
            rule_color: get(PropId::ColumnRuleColor)
                .filter(|v| *v != "currentcolor")
                .and_then(|v| parse_color_with_current(v, current)),
            break_before: between(PropId::BreakBefore),
            break_after: between(PropId::BreakAfter),
            break_inside: BREAK_INSIDE.iter().find(|(k, _)| *k == inside).map_or(BreakInside::Auto, |(_, v)| *v),
            orphans: 2,
            widows: 2,
        })
    }
}

impl crate::ComputedStyle {
    /// [`BoxStyle::multicol`] with the inherited `orphans` and `widows`.
    pub fn multicol(&self) -> Option<MulticolStyle> {
        let mut m = self.box_style.multicol_with_current(self.inherited.color)?;
        m.orphans = self.inherited.orphans_widows(false);
        m.widows = self.inherited.orphans_widows(true);
        Some(m)
    }
}

impl InheritedStyle {
    /// `orphans` (`widows` when `widows` is true): the fewest lines a
    /// fragment of a block container keeps at its end (start).
    pub fn orphans_widows(&self, widows: bool) -> u32 {
        let id = if widows { PropId::Widows } else { PropId::Orphans };
        self.ext.as_ref().and_then(|e| e.extra(id)).and_then(|v| v.parse().ok()).unwrap_or(2)
    }
}

/// `getComputedStyle` for the multi-column longhands whose computed value
/// depends on another property, and for the shorthands.
pub(crate) fn serialize_computed(b: &BoxStyle, i: &InheritedStyle, key: &str) -> Option<String> {
    let get = |id| crate::props_ext::computed_str(b, i, id);
    let rule_width = || {
        let none = matches!(get(PropId::ColumnRuleStyle), "none" | "hidden");
        if none { "0px".to_owned() } else { get(PropId::ColumnRuleWidth).to_owned() }
    };
    Some(match key {
        "column-rule-width" => rule_width(),
        "columns" => format_columns(get(PropId::ColumnWidth), get(PropId::ColumnCount)),
        "column-rule" => {
            let color = crate::props_ext::computed_color(b, i, PropId::ColumnRuleColor);
            format_column_rule(&rule_width(), get(PropId::ColumnRuleStyle), &color)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;
    use crate::values::split_components;

    #[test]
    fn column_rule_color_mix_tracks_currentcolor() {
        let css = "color:rgb(0,128,0);column-rule-color:color-mix(in hsl,currentcolor 50%,white);text-decoration-color:blue";
        let mut style = crate::StyleEngine::new().compute_style(crate::ua::tests::El("div"), None,
            &crate::parse_inline_style(css), Default::default());
        for (color, concrete) in [(Color::rgb(0,128,0), "green"), (Color::rgb(255,0,0), "red")] {
            std::sync::Arc::make_mut(&mut style.inherited).color = color;
            let mix = format!("color-mix(in hsl,{concrete} 50%,white)");
            let expected = crate::parse_color_str(&mix).unwrap();
            assert_eq!(style.multicol().unwrap().rule_color, Some(expected));
            // The computed color keeps the mix's color space and precision, as `color-mix()` computes anywhere.
            let cc = crate::color::ColorCtx { current: Color::BLACK, dark_mode: false };
            let computed = crate::color_rcs::parse_parsed_color(&tokenize(&mix), cc).unwrap().serialize_computed();
            assert_eq!(crate::props_ext::computed_color(&style.box_style, &style.inherited, PropId::ColumnRuleColor), computed);
            assert_eq!(crate::ua::tests::read(&style, "text-decoration-color"), "rgb(0, 0, 255)");
        }
    }

    #[test]
    fn multicol_columns_column_rule_and_break_props_roundtrip() {
        let ctx = LengthCtx { font_size: 16.0, ..LengthCtx::default() };
        let val = |f: fn(&Comps<'_>, &LengthCtx) -> Option<Val>, s: &str| {
            let t = tokenize(s);
            f(&split_components(&t), &ctx).map(|v| (v.spec, v.comp))
        };
        let pair = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(val(column_count, "3"), pair("3", "3"));
        assert_eq!(val(column_count, "calc(2 + 1)"), pair("calc(3)", "3"));
        assert_eq!(val(column_count, "0"), None, "column-count is at least 1");
        assert_eq!(val(column_width, "2em"), pair("2em", "32px"));
        assert_eq!(val(column_width, "-1px"), None);
        assert_eq!(val(column_rule_width, "thick"), pair("thick", "5px"));
        assert_eq!(val(column_rule_style, "groove"), pair("groove", "groove"));
        assert_eq!(val(break_between, "avoid-column"), pair("avoid-column", "avoid-column"));
        assert_eq!(val(break_inside, "column"), None, "break-inside has no forced breaks");
        assert_eq!(val(orphans_widows, "0"), None);
        let expand = |f: fn(&[&[Token]], &mut Vec<Longhand>) -> bool, s: &str| {
            let t = tokenize(s);
            let mut out = Vec::new();
            f(&split_components(&t), &mut out).then(|| out.iter().map(|(id, v)| (*id, crate::tokenizer::serialize(v))).collect::<Vec<_>>())
        };
        assert_eq!(expand(expand_columns, "3 10em"),
            Some(vec![(PropId::ColumnWidth, "10em".to_owned()), (PropId::ColumnCount, "3".to_owned())]));
        assert_eq!(expand(expand_columns, "auto 12px").map(|v| v.len()), Some(2));
        assert!(expand(expand_columns, "3 4").is_none() && expand(expand_columns, "1px 2px").is_none());
        assert_eq!(expand(expand_column_rule, "dotted red 2px"), Some(vec![
            (PropId::ColumnRuleWidth, "2px".to_owned()), (PropId::ColumnRuleStyle, "dotted".to_owned()),
            (PropId::ColumnRuleColor, "red".to_owned())]));
        assert!(expand(expand_column_rule, "solid solid").is_none());
        assert_eq!(format_columns("auto", "auto"), "auto");
        assert_eq!(format_columns("10em", "3"), "10em 3");
        assert_eq!(format_column_rule("medium", "none", "currentcolor"), "medium");
        assert_eq!(format_column_rule("2px", "dotted", "red"), "2px dotted red");
        let mut bx = BoxStyle::default();
        assert_eq!(bx.multicol(), None, "no multicol properties, no multicol style");
        let ext = bx.ext.get_or_insert_with(Default::default);
        ext.set_extra(PropId::ColumnCount, Some("3".to_owned()));
        ext.set_extra(PropId::ColumnRuleWidth, Some("5px".to_owned()));
        ext.set_extra(PropId::BreakBefore, Some("column".to_owned()));
        let m = bx.multicol().expect("multicol style");
        assert_eq!((m.column_count, m.column_width, m.rule_width, m.break_before), (Some(3), None, 0.0, BreakValue::Column),
            "a rule with style none has zero used width");
        bx.ext.as_mut().unwrap().set_extra(PropId::ColumnRuleStyle, Some("solid".to_owned()));
        assert_eq!(bx.multicol().map(|m| (m.rule_width, m.rule_style)), Some((5.0, BorderStyle::Solid)));
    }
}
