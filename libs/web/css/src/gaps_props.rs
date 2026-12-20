#![forbid(unsafe_code)]
//! CSS Gaps 1 gap decorations: the `column-rule-*` and `row-rule-*`
//! width, style and color lists (with `repeat()`), rule breaks, visibility
//! and insets, `rule-overlap`, and their shorthands, including the
//! bidirectional `rule-*` ones that set the column and row longhands alike.

use crate::multicol_props::{column_rule_style, column_rule_width};
use crate::prop_id::PropId;
use crate::props_ext::{integer, one_of, same, Comps, Def, Val};
use crate::shorthand::trim;
use crate::tokenizer::{serialize, tokenize, Token};
use crate::values::{comp_function, comp_ident, comma_items, split_commas, split_components, LengthCtx};
use makepad_web_types::{BorderStyle, Color};
use PropId as P;
pub(crate) use crate::prop_id::gap_longhands as longhands;

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::ColumnRuleWidth, "3px", width_list),
    Def::new(P::ColumnRuleStyle, "none", style_list),
    Def::new(P::ColumnRuleColor, "currentcolor", color_list),
    Def::new(P::RowRuleWidth, "3px", width_list),
    Def::new(P::RowRuleStyle, "none", style_list),
    Def::new(P::RowRuleColor, "currentcolor", color_list),
    Def::new(P::ColumnRuleBreak, "normal", rule_break),
    Def::new(P::RowRuleBreak, "normal", rule_break),
    Def::new(P::ColumnRuleVisibilityItems, "normal", visibility_items),
    Def::new(P::RowRuleVisibilityItems, "normal", visibility_items),
    Def::new(P::RuleOverlap, "row-over-column", rule_overlap),
    Def::new(P::ColumnRuleInsetCapStart, "0px", inset),
    Def::new(P::ColumnRuleInsetCapEnd, "0px", inset),
    Def::new(P::ColumnRuleInsetJunctionStart, "0px", inset),
    Def::new(P::ColumnRuleInsetJunctionEnd, "0px", inset),
    Def::new(P::RowRuleInsetCapStart, "0px", inset),
    Def::new(P::RowRuleInsetCapEnd, "0px", inset),
    Def::new(P::RowRuleInsetJunctionStart, "0px", inset),
    Def::new(P::RowRuleInsetJunctionEnd, "0px", inset),
];

pub(crate) const COLUMN_RULE: [PropId; 3] = [P::ColumnRuleWidth, P::ColumnRuleStyle, P::ColumnRuleColor];
pub(crate) const ROW_RULE: [PropId; 3] = [P::RowRuleWidth, P::RowRuleStyle, P::RowRuleColor];
pub(crate) const RULE: [PropId; 6] =
    [P::ColumnRuleWidth, P::ColumnRuleStyle, P::ColumnRuleColor, P::RowRuleWidth, P::RowRuleStyle, P::RowRuleColor];
pub(crate) const COLUMN_INSET: [PropId; 4] =
    [P::ColumnRuleInsetCapStart, P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionStart, P::ColumnRuleInsetJunctionEnd];
pub(crate) const ROW_INSET: [PropId; 4] =
    [P::RowRuleInsetCapStart, P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionStart, P::RowRuleInsetJunctionEnd];
pub(crate) const RULE_INSET: [PropId; 8] = [
    P::ColumnRuleInsetCapStart, P::ColumnRuleInsetCapEnd, P::ColumnRuleInsetJunctionStart, P::ColumnRuleInsetJunctionEnd,
    P::RowRuleInsetCapStart, P::RowRuleInsetCapEnd, P::RowRuleInsetJunctionStart, P::RowRuleInsetJunctionEnd,
];

fn color_item(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    crate::props_ext::color_or_current_deferred(c, ctx)
}

/// `repeat()`'s count: `auto` or an `<integer [1,∞]>`.
fn repeat_count(c: &[Token], ctx: &LengthCtx) -> Option<(String, String)> {
    if comp_ident(c).is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
        return Some(("auto".into(), "auto".into()));
    }
    let (spec, n) = integer(c, ctx)?;
    (matches!(c, [Token::Function(_), ..]) || n >= 1).then(|| (spec, n.max(1).to_string()))
}

/// `[ <item> | repeat(<integer [1,∞]> | auto, <item>#) ]#`, at most one `auto` repeat.
fn list(c: &Comps<'_>, ctx: &LengthCtx, item: impl Fn(&Comps<'_>, &LengthCtx) -> Option<Val>) -> Option<Val> {
    let (mut spec, mut comp, mut autos) = (Vec::new(), Vec::new(), 0);
    for group in c.split(|t| matches!(t, [Token::Comma])) {
        let [one] = group else { return None };
        match comp_function(one) {
            Some((name, args)) if name.eq_ignore_ascii_case("repeat") => {
                let parts = split_commas(args);
                let (count, items) = parts.split_first()?;
                let (count_spec, count_comp) = repeat_count(trim(count), ctx)?;
                autos += usize::from(count_comp == "auto");
                (!items.is_empty()).then_some(())?;
                let vals: Vec<Val> = items
                    .iter()
                    .map(|it| match split_components(trim(it)).as_slice() {
                        [one] => item(&[one], ctx),
                        _ => None,
                    })
                    .collect::<Option<_>>()?;
                let join = |f: fn(&Val) -> &str| vals.iter().map(f).collect::<Vec<_>>().join(", ");
                spec.push(format!("repeat({count_spec}, {})", join(|v| &v.spec)));
                comp.push(format!("repeat({count_comp}, {})", join(|v| &v.comp)));
            }
            _ => {
                let v = item(&[one], ctx)?;
                spec.push(v.spec);
                comp.push(v.comp);
            }
        }
    }
    (autos <= 1 && !spec.is_empty()).then(|| Val { spec: spec.join(", "), comp: comp.join(", ") })
}

fn width_list(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    list(c, ctx, column_rule_width)
}

/// Gap rules use the same device-pixel snapping as borders, including within repeat().
pub(crate) fn computed_widths(v: &[Token], b: &crate::shorthand::Builder<'_>) -> Option<Val> {
    list(&split_components(v), &b.ctx, |one, ctx| {
        let (spec, width) = crate::multicol_props::line_width(one, ctx)?;
        Some(Val { spec, comp: crate::cssom_serialize::px(b.snap_line_width(width)) })
    })
}

fn style_list(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    list(c, ctx, column_rule_style)
}

fn color_list(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    list(c, ctx, color_item)
}

fn rule_break(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["none", "normal", "intersection"])?)
}

fn visibility_items(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["all", "around", "between", "normal"])?)
}

fn rule_overlap(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["row-over-column", "column-over-row"])?)
}

/// `<length-percentage> | overlap-join`, lengths absolute when computed.
fn inset(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["overlap-join"]) {
        return same(w);
    }
    let [one] = c else { return None };
    let lp = crate::calc::parse_length_percentage(one, ctx)?;
    Some(Val { spec: crate::cssom_specified::ser_lp(one)?, comp: crate::cssom_serialize::lp_computed(&lp) })
}

/// A list's entries: each a repeat count (`None` for a single item) and its items.
type Entries = Vec<(Option<String>, Vec<String>)>;

fn entries(s: &str) -> Entries {
    let toks = tokenize(s);
    comma_items(&toks)
        .map(|part| match comp_function(trim(part)) {
            Some((name, args)) if name.eq_ignore_ascii_case("repeat") => {
                let parts = split_commas(args);
                let count = parts.first().map(|c| serialize(trim(c)));
                (count, parts[1..].iter().map(|p| serialize(trim(p))).collect())
            }
            _ => (None, vec![serialize(trim(part))]),
        })
        .collect()
}

/// One `<gap-rule>`: `<line-width> || <line-style> || <line-color>`.
fn gap_rule<'a>(comps: &[&'a [Token]]) -> Option<[Option<&'a [Token]>; 3]> {
    let ctx = LengthCtx::default();
    let mut out = [None; 3];
    for c in comps {
        let slot = if out[1].is_none() && column_rule_style(&[c], &ctx).is_some() {
            1
        } else if out[0].is_none() && column_rule_width(&[c], &ctx).is_some() {
            0
        } else if out[2].is_none() && color_item(&[c], &ctx).is_some() {
            2
        } else {
            return None;
        };
        out[slot] = Some(*c);
    }
    (!comps.is_empty()).then_some(out)
}

/// `<gap-rule-list>` into the width, style and color lists, defaults filled in.
fn expand_rule(value: &[Token]) -> Option<[String; 3]> {
    const DEFAULTS: [&str; 3] = ["medium", "none", "currentcolor"];
    let mut lists: [Vec<String>; 3] = Default::default();
    let mut autos = 0;
    let text = |rule: [Option<&[Token]>; 3], i: usize| rule[i].map_or_else(|| DEFAULTS[i].to_owned(), |t| serialize(t));
    for part in comma_items(value) {
        let comps = split_components(trim(part));
        match comps.as_slice() {
            [one] if comp_function(one).is_some_and(|(n, _)| n.eq_ignore_ascii_case("repeat")) => {
                let (_, args) = comp_function(one)?;
                let parts = split_commas(args);
                let (count, items) = parts.split_first()?;
                let (count, _) = repeat_count(trim(count), &LengthCtx::default())?;
                autos += usize::from(count == "auto");
                (!items.is_empty()).then_some(())?;
                let rules: Vec<_> = items.iter().map(|it| gap_rule(&split_components(trim(it)))).collect::<Option<_>>()?;
                for (i, list) in lists.iter_mut().enumerate() {
                    let items: Vec<String> = rules.iter().map(|r| text(*r, i)).collect();
                    list.push(format!("repeat({count}, {})", items.join(", ")));
                }
            }
            _ => {
                let rule = gap_rule(&comps)?;
                for (i, list) in lists.iter_mut().enumerate() {
                    list.push(text(rule, i));
                }
            }
        }
    }
    (autos <= 1 && !lists[0].is_empty()).then(|| lists.map(|l| l.join(", ")))
}

/// `<gap-rule-list>` from its width, style and color lists: empty when their
/// entries do not line up. The specified form leaves defaults out; the
/// computed one only a `none` style.
fn format_rule(w: &str, s: &str, c: &str, computed: bool) -> String {
    let (we, se, ce) = (entries(w), entries(s), entries(c));
    let aligned = we.len() == se.len() && we.len() == ce.len()
        && we.iter().zip(&se).zip(&ce).all(|((a, b), c)| a.0 == b.0 && a.0 == c.0 && a.1.len() == b.1.len() && a.1.len() == c.1.len());
    if !aligned {
        return String::new();
    }
    let rule = |w: &str, s: &str, c: &str| {
        let keep = |v: &str, default: &str, always: bool| (always || !v.eq_ignore_ascii_case(default)).then(|| v.to_owned());
        let parts: Vec<String> = [keep(w, "medium", computed), keep(s, "none", false), keep(c, "currentcolor", computed)]
            .into_iter()
            .flatten()
            .collect();
        if parts.is_empty() { "medium".to_owned() } else { parts.join(" ") }
    };
    let out: Vec<String> = we
        .iter()
        .zip(&se)
        .zip(&ce)
        .map(|((w, s), c)| {
            let items: Vec<String> = (0..w.1.len()).map(|i| rule(&w.1[i], &s.1[i], &c.1[i])).collect();
            match &w.0 {
                Some(count) => format!("repeat({count}, {})", items.join(", ")),
                None => items.join(", "),
            }
        })
        .collect();
    out.join(", ")
}

/// `<cap-start> <cap-end>? [ / <junction-start> <junction-end>? ]?`: the
/// junction insets default to the cap ones, each end to its start.
fn expand_inset(comps: &[&[Token]]) -> Option<[Vec<Token>; 4]> {
    let ctx = LengthCtx::default();
    let mut halves = comps.split(|c| matches!(c, [Token::Delim('/')]));
    let cap = halves.next()?;
    let junction = halves.next();
    if halves.next().is_some() {
        return None;
    }
    let pair = |h: &[&[Token]]| -> Option<[Vec<Token>; 2]> {
        match h {
            [a] if inset(&[a], &ctx).is_some() => Some([a.to_vec(), a.to_vec()]),
            [a, b] if inset(&[a], &ctx).is_some() && inset(&[b], &ctx).is_some() => Some([a.to_vec(), b.to_vec()]),
            _ => None,
        }
    };
    let [cs, ce] = pair(cap)?;
    let [js, je] = match junction {
        Some(j) => pair(j)?,
        None => [cs.clone(), ce.clone()],
    };
    Some([cs, ce, js, je])
}

fn format_inset(v: &[String]) -> String {
    if v.iter().all(|x| *x == v[0]) { v[0].clone() } else { format!("{} {} / {} {}", v[0], v[1], v[2], v[3]) }
}

/// The column shorthand or longhand a bidirectional `rule-*` shorthand mirrors.
fn column_half(name: &str) -> Option<String> {
    let rest = name.strip_prefix("rule")?;
    (rest.is_empty() || rest.starts_with('-')).then(|| format!("column-rule{rest}"))
}

/// The tokens of each longhand that the per-axis shorthand `name` sets.
fn expand_axis(name: &str, value: &[Token]) -> Option<Vec<Vec<Token>>> {
    let comps = split_components(value);
    let one = |id: PropId| crate::props_ext::def(id).and_then(|d| crate::props_ext::parse(d, value, &LengthCtx::default()));
    if let Some(id) = PropId::from_name(name) {
        one(id)?;
        return Some(vec![value.to_vec()]);
    }
    let kind = name.strip_prefix("column-").or_else(|| name.strip_prefix("row-"))?;
    match kind {
        "rule" => Some(expand_rule(value)?.iter().map(|s| tokenize(s)).collect()),
        "rule-inset" => Some(expand_inset(&comps)?.to_vec()),
        "rule-inset-cap" | "rule-inset-junction" => {
            let [cs, ce, _, _] = expand_inset(&comps)?;
            // A pair takes no `/`.
            (!comps.iter().any(|c| matches!(c, [Token::Delim('/')]))).then(|| vec![cs, ce])
        }
        "rule-inset-start" | "rule-inset-end" => {
            one(P::ColumnRuleInsetCapStart)?;
            Some(vec![value.to_vec(), value.to_vec()])
        }
        _ => None,
    }
}

/// Expands a gap-decoration shorthand: `None` when `name` is not one.
pub(crate) fn expand(name: &str, value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    let ids = longhands(name)?;
    let values = match column_half(name) {
        Some(col) => expand_axis(&col, value).map(|v| [v.clone(), v].concat()),
        None => expand_axis(name, value),
    };
    let Some(values) = values.filter(|v| v.len() == ids.len()) else { return Some(false) };
    out.extend(ids.iter().copied().zip(values));
    Some(true)
}

/// A per-axis shorthand from its longhands' serializations (`values` in `longhands` order).
fn format_axis(kind: &str, values: &[String], computed: bool) -> String {
    match (kind, values) {
        ("rule", [w, s, c]) => format_rule(w, s, c, computed),
        ("rule-inset", v @ [_, _, _, _]) => format_inset(v),
        ("rule-inset-cap" | "rule-inset-junction", [a, b]) => if a == b { a.clone() } else { format!("{a} {b}") },
        ("rule-inset-start" | "rule-inset-end", [a, b]) => if a == b { a.clone() } else { String::new() },
        (_, [one]) => one.clone(),
        _ => String::new(),
    }
}

/// A gap-decoration shorthand from its longhands' serializations, specified
/// or computed: a bidirectional one is empty when its axes differ.
pub(crate) fn format(name: &str, values: &[String], computed: bool) -> Option<String> {
    let ids = longhands(name)?;
    (values.len() == ids.len()).then_some(())?;
    let axis = |name: &str, v: &[String]| {
        let kind = name.strip_prefix("column-").or_else(|| name.strip_prefix("row-")).unwrap_or(name);
        format_axis(kind, v, computed)
    };
    Some(match column_half(name) {
        Some(col) => {
            let (a, b) = values.split_at(values.len() / 2);
            let (fa, fb) = (axis(&col, a), axis(&col, b));
            if fa == fb { fa } else { String::new() }
        }
        None => axis(name, values),
    })
}

/// Canonical specified serialization of a gap-decoration shorthand.
pub(crate) fn serialize_specified(name: &str, toks: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    expand(name, toks, &mut out)?.then_some(())?;
    let values: Vec<String> = out
        .iter()
        .map(|(id, v)| crate::props_ext::def(*id).and_then(|d| crate::props_ext::parse(d, v, &LengthCtx::default())).map(|v| v.spec))
        .collect::<Option<_>>()?;
    format(name, &values, false)
}

/// The computed serialization of a gap-decoration shorthand.
pub(crate) fn serialize_computed(b: &crate::style::BoxStyle, i: &crate::style::InheritedStyle, name: &str) -> Option<String> {
    let ids = longhands(name)?;
    let values: Vec<String> = ids
        .iter()
        .map(|id| match id {
            P::ColumnRuleColor | P::RowRuleColor => crate::props_ext::computed_color(b, i, *id),
            _ => crate::props_ext::computed_str(b, i, *id).to_owned(),
        })
        .collect();
    format(name, &values, true)
}

/// A color list whose items keep `currentcolor`, each resolved against `cc`.
pub(crate) fn resolve_color_list(v: &str, cc: crate::color::ColorCtx) -> Option<String> {
    let resolve = |s: &str| crate::color_rcs::parse_parsed_color(&tokenize(s), cc).map(|p| p.serialize_computed());
    let out: Vec<String> = entries(v)
        .into_iter()
        .map(|(count, items)| {
            let items: Vec<String> = items.iter().map(|s| resolve(s)).collect::<Option<_>>()?;
            Some(match count {
                Some(n) => format!("repeat({n}, {})", items.join(", ")),
                None => items.join(", "),
            })
        })
        .collect::<Option<_>>()?;
    Some(out.join(", "))
}

/// A computed list split around its `auto` repeater, integer repeaters expanded.
struct Shape {
    lead: Vec<String>,
    auto: Option<Vec<String>>,
    trail: Vec<String>,
}

fn shape(v: &str) -> Option<Shape> {
    let mut s = Shape { lead: Vec::new(), auto: None, trail: Vec::new() };
    for (count, items) in entries(v) {
        if count.as_deref() == Some("auto") {
            s.auto = Some(items);
            continue;
        }
        let n: usize = count.map_or(Some(1), |c| c.parse().ok())?;
        let side = if s.auto.is_some() { &mut s.trail } else { &mut s.lead };
        side.reserve(items.len().checked_mul(n)?);
        for _ in 0..n {
            side.extend(items.iter().cloned());
        }
    }
    Some(s)
}

/// Two lists as repeatable lists: each repeated to their least common multiple, mixed item by item.
fn mix_repeatable(a: &[String], b: &[String], item: &dyn Fn(&str, &str) -> Option<String>) -> Option<Vec<String>> {
    let gcd = |mut x: usize, mut y: usize| {
        while y != 0 {
            (x, y) = (y, x % y);
        }
        x
    };
    let n = match (a.len(), b.len()) {
        (0, 0) => 0,
        (0, _) | (_, 0) => return None,
        (x, y) => (x / gcd(x, y)).checked_mul(y)?,
    };
    (0..n).map(|i| item(&a[i % a.len()], &b[i % b.len()])).collect()
}

/// Interpolates two computed gap-rule lists (CSS Gaps 1 §interpolation): integer repeaters
/// expand and the lists mix as repeatable lists; with an `auto` repeater on both sides the
/// items before and after it must pair up, and the repeaters' items mix as repeatable lists.
/// `None` when the lists do not interpolate.
fn mix_list(a: &str, b: &str, item: &dyn Fn(&str, &str) -> Option<String>) -> Option<String> {
    let (x, y) = (shape(a)?, shape(b)?);
    let mut out = match (&x.auto, &y.auto) {
        (None, None) => return Some(mix_repeatable(&x.lead, &y.lead, item)?.join(", ")),
        (Some(ax), Some(ay)) if x.lead.len() == y.lead.len() && x.trail.len() == y.trail.len() => {
            let mut out = mix_repeatable(&x.lead, &y.lead, item)?;
            out.push(format!("repeat(auto, {})", mix_repeatable(ax, ay, item)?.join(", ")));
            out
        }
        _ => return None,
    };
    out.extend(mix_repeatable(&x.trail, &y.trail, item)?);
    Some(out.join(", "))
}

/// Mixes two computed `*-rule-width` lists; `None` when they do not interpolate.
pub(crate) fn mix_widths(a: &str, b: &str, p: f32) -> Option<String> {
    let len = |s: &str| s.strip_suffix("px")?.parse::<f32>().ok();
    mix_list(a, b, &|x, y| Some(crate::cssom_serialize::px(crate::anim_lerp::line_width(len(x)?, len(y)?, p))))
}

/// Mixes two computed `*-rule-color` lists, `currentcolor` items taking each side's `current`
/// color. Two legacy colors mix in sRGB, any other pair in Oklab (CSS Color 4 §12.3).
pub(crate) fn mix_colors(a: (&str, makepad_web_types::Color), b: (&str, makepad_web_types::Color), p: f32) -> Option<String> {
    mix_list(a.0, b.0, &|x, y| crate::anim_text::mix_color((x, a.1), (y, b.1), p))
}

/// The first item of a computed list (what a single painted rule uses).
pub(crate) fn first_item(v: &str) -> String {
    entries(v).into_iter().next().and_then(|(_, items)| items.into_iter().next()).unwrap_or_default()
}

/// A computed line used at one gutter.
#[derive(Clone, Copy, Debug)]
pub struct GapRule {
    pub width: f32,
    pub style: BorderStyle,
    pub color: Color,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleBreak { Normal, None, Intersection }

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleVisibility { All, Around, Between }

/// A list is cyclic. An auto repeater fills only the positions left over by
/// the fixed items on both sides. Keep integer repeats compact even when
/// their count is much larger than the number of gutters in the container.
struct Pattern<T> {
    runs: Vec<(usize, Vec<T>)>,
    fixed: usize,
}

impl<T: Copy> Pattern<T> {
    fn new(value: &str, parse: impl Fn(&str) -> T) -> Self {
        // A single computed value needs no tokenization or serialization.
        if !value.contains(',') {
            return Self { runs: vec![(1, vec![parse(value)])], fixed: 1 };
        }
        let mut fixed = 0usize;
        let mut runs = Vec::new();
        for (repeat, items) in entries(value) {
            let count = match repeat.as_deref() {
                Some("auto") => 0,
                Some(n) => n.parse::<usize>().unwrap_or(usize::MAX).saturating_mul(items.len()),
                None => 1,
            };
            fixed = fixed.saturating_add(count);
            runs.push((count, items.iter().map(|s| parse(s)).collect()));
        }
        Self { runs, fixed }
    }

    fn values(&self, len: usize) -> impl Iterator<Item = T> + '_ {
        self.runs.iter().flat_map(move |(n, items)| {
            let count = if *n == 0 { len.saturating_sub(self.fixed) } else { *n };
            items.iter().copied().cycle().take(count)
        }).cycle().take(len)
    }
}

pub struct GapAxis {
    pub breaks: RuleBreak,
    pub visibility: RuleVisibility,
    /// Cap start, cap end, junction start and junction end. None is overlap-join.
    pub insets: [Option<crate::LengthPercentage>; 4],
    widths: Pattern<f32>,
    colors: Pattern<Color>,
    styles: Pattern<BorderStyle>,
}

impl GapAxis {
    pub fn rules(&self, count: usize) -> Vec<GapRule> {
        self.widths.values(count).zip(self.styles.values(count)).zip(self.colors.values(count))
            .map(|((width, style), color)| {
                let hidden = matches!(style, BorderStyle::None | BorderStyle::Hidden);
                GapRule { width: if hidden { 0.0 } else { width }, style, color }
            }).collect()
    }
}

pub struct GapDecorations {
    /// Columns, then rows, in logical order.
    pub axes: [GapAxis; 2],
    pub column_over_row: bool,
}

pub(crate) fn rule_style(value: &str) -> BorderStyle {
    match value {
        "none" => BorderStyle::None,
        "hidden" => BorderStyle::Hidden,
        "dotted" => BorderStyle::Dotted,
        "dashed" => BorderStyle::Dashed,
        "double" => BorderStyle::Double,
        _ => BorderStyle::Solid,
    }
}

impl crate::ComputedStyle {
    pub fn gap_decorations(&self) -> Option<GapDecorations> {
        let ext = self.box_style.ext.as_ref()?;
        let get = |id| ext.extra(id);
        if [P::ColumnRuleStyle, P::RowRuleStyle].iter().all(|&id| matches!(get(id), None | Some("none" | "hidden"))) {
            return None;
        }
        let current = self.inherited.color;
        let axis = |[w, s, c]: [PropId; 3], breaks, visibility, insets: [PropId; 4]| GapAxis {
            breaks: match get(breaks) {
                Some("none") => RuleBreak::None,
                Some("intersection") => RuleBreak::Intersection,
                _ => RuleBreak::Normal,
            },
            visibility: match get(visibility) {
                Some("between") => RuleVisibility::Between,
                Some("around") => RuleVisibility::Around,
                _ => RuleVisibility::All,
            },
            insets: insets.map(|id| match get(id) {
                Some("overlap-join") => None,
                Some(v) => crate::calc::parse_length_percentage(&tokenize(v), &LengthCtx::default()),
                None => Some(Default::default()),
            }),
            widths: Pattern::new(get(w).unwrap_or("3px"), |v| v.strip_suffix("px").and_then(|v| v.parse().ok()).unwrap_or(3.0)),
            styles: Pattern::new(get(s).unwrap_or("none"), rule_style),
            colors: Pattern::new(get(c).unwrap_or("currentcolor"), |v| {
                let ordinary = crate::multicol_props::parse_color_with_current(v, current).unwrap_or(current);
                match ext.visited_rule_colors[usize::from(c == P::RowRuleColor)] {
                    Some(rgb) if rgb.a != 0 => Color { a: ordinary.a, ..rgb },
                    _ => ordinary,
                }
            }),
        };
        Some(GapDecorations {
            axes: [
                axis(COLUMN_RULE, P::ColumnRuleBreak, P::ColumnRuleVisibilityItems, COLUMN_INSET),
                axis(ROW_RULE, P::RowRuleBreak, P::RowRuleVisibilityItems, ROW_INSET),
            ],
            column_over_row: get(P::RuleOverlap) == Some("column-over-row"),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::ua::tests::{read, El};

    fn spec(p: &str, v: &str) -> String {
        crate::cssom::get_inline_property(&format!("{p}: {v}"), p)
    }

    #[test]
    fn gap_rule_lists_and_shorthands_parse_and_serialize() {
        assert_eq!(spec("row-rule-width", "10px, repeat(auto, 20px, 30px), repeat(4, thin, 50px)"),
            "10px, repeat(auto, 20px, 30px), repeat(4, thin, 50px)");
        for bad in ["repeat(auto, 10px), thin, repeat(auto, thick)", "repeat(0, 10px)", "30%", "thin medium", "repeat(2, -20px)"] {
            assert_eq!(spec("rule-width", bad), "", "{bad}");
        }
        assert_eq!(spec("column-rule", "repeat(auto, blue 6px, 5px solid red)"), "repeat(auto, 6px blue, 5px solid red)");
        assert_eq!(spec("column-rule-color", "repeat(auto, blue 6px, 5px solid red)"), "");
        let longhands = "column-rule: repeat(auto, blue 6px, 5px solid red)";
        assert_eq!(crate::cssom::get_inline_property(longhands, "column-rule-style"), "repeat(auto, none, solid)");
        assert_eq!(spec("rule", "currentcolor none medium"), "medium");
        assert_eq!(crate::cssom::get_inline_property("column-rule-width: 1px, 2px; column-rule-style: solid; column-rule-color: red", "column-rule"), "");
        assert_eq!(spec("rule-inset", "10px / 20px"), "10px 10px / 20px 20px");
        assert_eq!(spec("column-rule-inset", "overlap-join overlap-join / overlap-join overlap-join"), "overlap-join");
        assert_eq!(spec("row-rule-inset-cap", "5% 10%"), "5% 10%");
        assert_eq!(spec("rule-inset-start", "0"), "0px");
        for bad in ["10px 10px 20px", "overlap-join 10px 20px", "/ 10px"] {
            assert_eq!(spec("rule-inset", bad), "", "{bad}");
        }
        assert_eq!(crate::cssom::get_inline_property("column-rule-inset-cap: 1px; row-rule-inset-cap: 2px", "rule-inset-cap"), "");
    }

    #[test]
    fn computed_rule_widths_snap_each_length_at_device_scale() {
        let engine = crate::StyleEngine::new();
        let css = "rule-width: 8.1px, repeat(2, 0.1px, 2.75px)";
        let decls = crate::parse_inline_style(css);
        assert_eq!(crate::get_inline_property(css, "column-rule-width"), "8.1px, repeat(2, 0.1px, 2.75px)");
        for (dpi, expected) in [(1.0, "8px, repeat(2, 1px, 2px)"), (2.0, "8px, repeat(2, 0.5px, 2.5px)")] {
            let s = engine.compute_style(El("div"), None, &decls, crate::ViewportCtx { dpi, ..Default::default() });
            assert_eq!(read(&s, "column-rule-width"), expected);
            assert_eq!(read(&s, "row-rule-width"), expected);
        }
    }

    #[test]
    fn gap_rules_compute_lists_and_bidirectional_shorthands() {
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("color: rgb(0, 255, 0); font-size: 40px; rule: repeat(auto, 5px solid currentcolor), dotted; \
            column-rule-width: repeat(calc(5 + 3), calc(10px + 0.5em)); rule-inset: 0.5em / 1px 2px; rule-break: intersection");
        assert_eq!(read(&s, "column-rule-width"), "repeat(8, 30px)");
        assert_eq!(read(&s, "row-rule"), "repeat(auto, 5px solid rgb(0, 255, 0)), 3px dotted rgb(0, 255, 0)");
        assert_eq!(read(&s, "rule-style"), "repeat(auto, solid), dotted");
        assert_eq!(read(&s, "rule"), "");
        assert_eq!(read(&s, "rule-inset"), "20px 20px / 1px 2px");
        assert_eq!(read(&s, "rule-break"), "intersection");
        assert_eq!(read(&style("column-rule: 10px"), "column-rule"), "10px rgb(0, 0, 0)");
        assert_eq!(read(&style("column-rule-width: 5px, 10px"), "column-rule-width"), "5px, 10px");
        assert_eq!(read(&style(""), "rule-overlap"), "row-over-column");
        let m = style("column-rule: 4px solid red, 9px dotted blue").multicol().expect("multicol style");
        assert_eq!((m.rule_width, m.rule_style), (4.0, makepad_web_types::BorderStyle::Solid));
    }

    #[test]
    fn used_rule_lists_fill_then_cycle_without_expanding_large_counts() {
        let style = crate::StyleEngine::new().compute_style(El("div"), None, &crate::parse_inline_style(
            "column-rule-style: solid, dotted; column-rule-width: 1px, repeat(auto, 2px, 3px), 4px; \
             row-rule-style: repeat(10000000, solid, none)"), Default::default());
        let d = style.gap_decorations().unwrap();
        let widths = |axis: usize, n| d.axes[axis].rules(n).into_iter().map(|r| r.width).collect::<Vec<_>>();
        assert_eq!(widths(0, 5), [1., 2., 3., 2., 4.]);
        assert_eq!(widths(0, 1), [1.]);
        assert_eq!(widths(1, 3), [3., 0., 3.]);
    }

    #[test]
    fn visited_rules_keep_unvisited_alpha_and_cssom() {
        #[derive(Clone, Copy)]
        struct Link;
        impl crate::SelectorElement for Link {
            fn local_name(&self) -> &str { "a" }
            fn id(&self) -> Option<&str> { None }
            fn has_class(self, _: &str) -> bool { false }
            fn attr(&self, _: &str) -> Option<&str> { None }
            fn parent_element(self) -> Option<Self> { None }
            fn prev_element_sibling(self) -> Option<Self> { None }
            fn next_element_sibling(self) -> Option<Self> { None }
            fn first_element_child(self) -> Option<Self> { None }
            fn is_empty(self) -> bool { true }
            fn is_root(self) -> bool { true }
            fn pseudo_state(self) -> crate::PseudoState { crate::PseudoState { visited: true, ..Default::default() } }
        }
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "a { rule: 4px solid rgba(255, 0, 0, 0.5); } a:visited { column-rule-color: blue; row-rule-color: red, lime }"));
        let style = engine.compute_style(Link, None, &[], Default::default());
        let d = style.gap_decorations().unwrap();
        assert_eq!(read(&style, "column-rule-color"), "rgba(255, 0, 0, 0.5)");
        assert_eq!(d.axes[0].rules(1)[0].color, super::Color::rgba(0, 0, 255, 128));
        assert_eq!(d.axes[1].rules(1)[0].color, super::Color { a: 128, ..style.inherited.color });
    }

    #[test]
    fn gap_rule_lists_interpolate_as_repeatable_lists() {
        assert_eq!(super::mix_widths("1px", "8px", 0.5).as_deref(), Some("4px"));
        use super::{mix_colors, mix_widths};
        assert_eq!(mix_widths("10px, 15px, 20px", "40px, 40px, 40px", 0.6).as_deref(), Some("28px, 30px, 32px"));
        assert_eq!(mix_widths("3px", "20px", -0.3).as_deref(), Some("0px"));
        assert_eq!(mix_widths("repeat(1, 20px)", "repeat(2, 30px, 30px)", 0.3).as_deref(), Some("23px, 23px, 23px, 23px"));
        assert_eq!(mix_widths("repeat(auto, 20px)", "repeat(auto, 30px, 30px)", 0.3).as_deref(),
            Some("repeat(auto, 23px, 23px)"));
        assert_eq!(mix_widths("repeat(2, 20px), repeat(auto, 20px), 20px", "30px, 30px, repeat(auto, 30px), 30px", 1.5)
            .as_deref(), Some("35px, 35px, repeat(auto, 35px), 35px"));
        for (a, b) in [("20px, repeat(auto, 20px)", "30px, 30px, repeat(auto, 30px)"), ("repeat(auto, 1px)", "2px")] {
            assert_eq!(mix_widths(a, b, 0.5), None, "{a} / {b}");
        }
        let black = makepad_web_types::Color::BLACK;
        assert_eq!(mix_colors(("rgb(0, 0, 0), currentcolor", black), ("rgb(100, 200, 0)", black), 0.5).as_deref(),
            Some("rgb(50, 100, 0), rgb(50, 100, 0)"));
    }
}
