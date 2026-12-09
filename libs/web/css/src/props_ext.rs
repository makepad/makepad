#![forbid(unsafe_code)]
//! Extended longhands from CSS Writing Modes 4, Text 4, Overflow 4/5,
//! Box 4, Sizing 4, Images 3/4/5, Transforms 2, Values 5, Position 4,
//! Display 4 and Grid 3 (`grid-lanes`), declared in one table.
//!
//! Each entry parses a declared value into its canonical specified form
//! (what `el.style` reads back) and its computed form (what
//! `getComputedStyle` reads and what `inherit` copies). The computed string
//! lives in `StyleExt::extra_props` / `InheritedExt::extra_props` only while
//! it differs from the initial value, so elements that never set these
//! properties pay nothing. Typed accessors for layout and paint live beside
//! the types they return (`writing_mode.rs`, `sizing_ext.rs`).

use crate::calc::{parse_integer, parse_length, parse_length_percentage};
use crate::cssom_serialize::{lp_computed, px};
use crate::cssom_specified::ser_lp;
use crate::prop_id::PropId;
use crate::style::{BoxStyle, InheritedStyle};
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_ident, split_components, LengthCtx, LengthPercentage};

/// A declared value in its specified and computed serializations.
pub(crate) struct Val {
    pub(crate) spec: String,
    pub(crate) comp: String,
}

pub(crate) type Comps<'a> = [&'a [Token]];
type ParseFn = fn(&Comps<'_>, &LengthCtx) -> Option<Val>;

pub(crate) struct Def {
    pub(crate) id: PropId,
    pub(crate) initial: &'static str,
    parse: ParseFn,
}

pub(crate) fn same(s: String) -> Option<Val> {
    Some(Val { spec: s.clone(), comp: s })
}

pub(crate) fn words(c: &Comps<'_>) -> Option<Vec<String>> {
    c.iter().map(|t| comp_ident(t).map(str::to_ascii_lowercase)).collect()
}

pub(crate) fn one_of(c: &Comps<'_>, list: &[&str]) -> Option<String> {
    let [one] = c else { return None };
    let w = comp_ident(one)?.to_ascii_lowercase();
    list.contains(&w.as_str()).then_some(w)
}

/// `a || b || c` over groups of mutually exclusive keywords: the chosen keyword
/// of each group (`None` when absent), or `None` on an unknown or repeated group.
fn any_order<'g>(ws: &[String], groups: &[&[&'g str]]) -> Option<Vec<Option<&'g str>>> {
    let mut picked = vec![None; groups.len()];
    for w in ws {
        let g = groups.iter().position(|g| g.contains(&w.as_str()))?;
        if picked[g].is_some() {
            return None;
        }
        picked[g] = groups[g].iter().copied().find(|k| *k == w);
    }
    Some(picked)
}

fn join(parts: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    parts.into_iter().map(|p| p.as_ref().to_owned()).collect::<Vec<_>>().join(" ")
}

fn kw_prop(list: &'static [&'static str]) -> impl Fn(&Comps<'_>) -> Option<Val> {
    move |c| same(one_of(c, list)?)
}

macro_rules! keywords {
    ($($name:ident = [$($k:literal),*];)*) => {
        $(fn $name(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> { kw_prop(&[$($k),*])(c) })*
    };
}

keywords! {
    line_break = ["auto", "loose", "normal", "strict", "anywhere"];
    text_align_last = ["auto", "start", "end", "left", "right", "center", "justify", "match-parent"];
    text_align_all = ["start", "end", "left", "right", "center", "justify", "match-parent"];
    text_spacing_trim = ["normal", "auto", "space-all", "trim-both", "trim-all", "trim-start", "space-first"];
    transform_style = ["flat", "preserve-3d"];
    content_visibility = ["visible", "auto", "hidden"];
    caption_side = ["top", "bottom"];
    interpolate_size = ["numeric-only", "allow-keywords"];
    image_orientation = ["from-image", "none"];
    scrollbar_none = ["auto", "none"];
    interactivity = ["auto", "inert"];
    target_group = ["none", "auto"];
    wrap_inside = ["auto", "avoid"];
    text_group_align = ["none", "start", "end", "left", "right", "center"];
    empty_cells = ["show", "hide"];
    scrollbar_width = ["auto", "thin", "none"];
    continue_prop = ["normal", "discard", "collapse", "-webkit-legacy"];
    frame_sizing = ["auto", "content-width", "content-height", "content-block-size", "content-inline-size"];
    grid_lanes_pack = ["normal", "dense"];
}

fn snap_align(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    if !(1..=2).contains(&ws.len()) || !ws.iter().all(|w| matches!(w.as_str(), "none" | "start" | "center" | "end")) {
        return None;
    }
    same(format_pair(&ws[0], ws.last()?))
}

fn contain(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(single) = one_of(c, &["none", "strict", "content"]) {
        return same(single);
    }
    let parts = any_order(&words(c)?, &[&["size", "inline-size"], &["layout"], &["style"], &["paint"]])?;
    same(join(parts.into_iter().flatten()))
}

fn writing_mode(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let w = one_of(c, &["horizontal-tb", "vertical-rl", "vertical-lr", "sideways-rl", "sideways-lr", "lr", "lr-tb", "rl", "rl-tb", "tb", "tb-rl"])?;
    let comp = crate::writing_mode::WritingMode::parse(&w)?.as_str().to_owned();
    Some(Val { spec: w, comp })
}

fn text_size_adjust(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    use crate::calc::{parse_calc, CalcUnit, CalcVal};
    if let Some(kw) = one_of(c, &["auto", "none"]) { return same(kw); }
    let [one] = c else { return None };
    let percent = match one {
        [Token::Percentage(p)] if *p >= 0.0 => *p,
        [Token::Function(_), ..] => match parse_calc(one, ctx)? {
            CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => pct,
            CalcVal::Node(node, CalcUnit::Percent, _) => node.resolve(100.0),
            _ => return None,
        },
        _ => return None,
    };
    let value = crate::cssom_serialize::num(percent.max(0.0).min(f32::MAX));
    Some(Val { spec: ser_lp(one)?, comp: format!("{value}%") })
}

/// CSS Writing Modes 4: none | all | digits <integer [2,4]>?.
fn text_combine_upright(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    match c {
        [word] if comp_ident(word)?.eq_ignore_ascii_case("digits") => {
            Some(Val { spec: "digits".into(), comp: "digits 2".into() })
        }
        [word, count] if comp_ident(word)?.eq_ignore_ascii_case("digits") => {
            let (spec, n) = integer(count, ctx)?;
            if matches!(count, [Token::Number { .. }]) && !(2..=4).contains(&n) {
                return None;
            }
            Some(Val { spec: format!("digits {spec}"), comp: format!("digits {}", n.clamp(2, 4)) })
        }
        _ => same(one_of(c, &["none", "all"])?),
    }
}

fn text_orientation(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let w = one_of(c, &["mixed", "upright", "sideways", "sideways-right"])?;
    let comp = if w == "sideways-right" { "sideways".to_owned() } else { w.clone() };
    Some(Val { spec: w, comp })
}

/// Keywords combined with `||`, kept in the order written.
fn ordered_combo(c: &Comps<'_>, none: Option<&str>, groups: &[&[&str]]) -> Option<Val> {
    let ws = words(c)?;
    if ws.len() == 1 && none == Some(ws[0].as_str()) {
        return same(ws[0].clone());
    }
    (!ws.is_empty()).then_some(())?;
    any_order(&ws, groups)?;
    same(join(&ws))
}

fn hanging_punctuation(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    ordered_combo(c, Some("none"), &[&["first"], &["force-end", "allow-end"], &["last"]])
}

fn word_space_transform(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let v = ordered_combo(c, Some("none"), &[&["space", "ideographic-space"], &["auto-phrase"]])?;
    (v.spec != "auto-phrase").then_some(v)
}

fn grid_lanes_direction(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    match ws.as_slice() {
        [n] if n == "normal" => same(n.clone()),
        [axis, rest @ ..] if matches!(axis.as_str(), "row" | "column") => {
            let [track, fill] = any_order(rest, &[&["track-reverse"], &["fill-reverse"]])?[..] else { return None };
            // The computed value lists the flags in grammar order: axis, fill, track.
            let comp = join(std::iter::once(axis.as_str()).chain(fill).chain(track));
            Some(Val { spec: join(&ws), comp })
        }
        _ => None,
    }
}

/// `none | <image>`, serialized as `background-image` serializes one layer.
fn image_or_none(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
    crate::bg_parse::parse_image(one, ctx, cc)?;
    same(crate::cssom_specified_fx::ser_image_list(one).unwrap_or_else(|| serialize(one)))
}

/// CSS Shapes 1 `shape-outside`: `none | [<basic-shape> || <shape-box>] | <image>`.
fn shape_outside(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(v) = image_or_none(c, ctx) {
        return Some(v);
    }
    let shape_only = c.iter().all(|p| match comp_ident(p) {
        Some(w) => ["margin-box", "border-box", "padding-box", "content-box"].iter().any(|b| w.eq_ignore_ascii_case(b)),
        None => matches!(p, [Token::Function(f), ..] if !f.eq_ignore_ascii_case("url")),
    });
    let toks = c.join(&Token::Whitespace);
    (shape_only && crate::cssom::longhand_valid(PropId::ClipPath, &toks)).then_some(())?;
    same(crate::clip_shape::ser_clip_path_specified(&toks)?)
}

fn string_tok(c: &[Token]) -> Option<String> {
    match c {
        [Token::String(s)] => Some(serialize(&[Token::String(s.clone())])),
        _ => None,
    }
}

fn hyphenate_character(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    match c {
        [one] => same(string_tok(one).or_else(|| one_of(c, &["auto"]))?),
        _ => None,
    }
}

/// `<integer>` in specified (`calc()` kept) and computed (rounded) form.
fn integer(c: &[Token], ctx: &LengthCtx) -> Option<(String, i32)> {
    let n = parse_integer(c, ctx)?;
    let spec = match c {
        [Token::Number { is_integer: true, .. }] => n.to_string(),
        [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(c)?,
        _ => return None,
    };
    Some((spec, n))
}

/// `normal | <feature-tag-value>#` (CSS Fonts 4 §6.12): a four-character ASCII `<string>`
/// with an optional `<integer [0,∞]>` or `on | off`. The computed value leaves out `1`.
fn font_feature_settings(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for item in c.split(|t| matches!(t, [Token::Comma])) {
        let (tag, rest) = item.split_first()?;
        let [Token::String(s)] = tag else { return None };
        if s.len() != 4 || !s.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return None;
        }
        let tag = string_tok(tag)?;
        let (s_val, n) = match rest {
            [] => (None, 1),
            [one] => match comp_ident(one).map(str::to_ascii_lowercase).as_deref() {
                Some("on") => (Some("on".to_owned()), 1),
                Some("off") => (Some("off".to_owned()), 0),
                Some(_) => return None,
                None => {
                    let (s_int, n) = integer(one, ctx)?;
                    if n < 0 && matches!(one, [Token::Number { .. }]) {
                        return None;
                    }
                    (Some(s_int), n.max(0))
                }
            },
            _ => return None,
        };
        spec.push(s_val.map_or_else(|| tag.clone(), |v| format!("{tag} {v}")));
        comp.push(if n == 1 { tag } else { format!("{tag} {n}") });
    }
    Some(Val { spec: spec.join(", "), comp: comp.join(", ") })
}

fn hyphenate_limit_chars(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if c.is_empty() || c.len() > 3 {
        return None;
    }
    let (mut spec, mut comp) = (Vec::new(), Vec::new());
    for t in c {
        if comp_ident(t).is_some_and(|w| w.eq_ignore_ascii_case("auto")) {
            spec.push("auto".to_owned());
            comp.push("auto".to_owned());
        } else {
            let (s, n) = integer(t, ctx)?;
            spec.push(s);
            comp.push(n.to_string());
        }
    }
    for list in [&mut spec, &mut comp] {
        while list.len() > 1 && list[list.len() - 1] == list[list.len() - 2] {
            list.pop();
        }
    }
    Some(Val { spec: join(spec), comp: join(comp) })
}

pub(crate) fn integer_or(c: &Comps<'_>, ctx: &LengthCtx, kw: &str, min: i32) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &[kw]) {
        return same(w);
    }
    let (spec, n) = integer(one, ctx)?;
    (n >= min || !matches!(one, [Token::Number { .. }])).then_some(())?;
    Some(Val { spec, comp: n.max(min).to_string() })
}

/// MathML Core `math-depth`: `auto-add | add(<integer>) | <integer>`. `add()` and `auto-add`
/// count from the parent's depth, which this table cannot see, so they keep their written form.
fn math_depth(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let [[Token::Function(f), args @ .., Token::RightParen]] = c {
        if f.eq_ignore_ascii_case("add") {
            let args: Vec<Token> = args.iter().filter(|t| **t != Token::Whitespace).cloned().collect();
            let (spec, _) = integer(&args, ctx)?;
            return same(format!("add({spec})"));
        }
    }
    integer_or(c, ctx, "auto-add", i32::MIN)
}

fn hyphenate_limit_lines(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "no-limit", 0)
}

fn reading_order(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "", i32::MIN)
}

fn text_autospace(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    if let [w] = ws.as_slice() {
        if matches!(w.as_str(), "normal" | "auto" | "no-autospace") {
            return same(w.clone());
        }
    }
    let picked = any_order(&ws, &[&["ideograph-alpha"], &["ideograph-numeric"], &["punctuation"], &["insert", "replace"]])?;
    picked[..3].iter().any(Option::is_some).then_some(())?;
    same(join(picked.into_iter().flatten()))
}

fn text_fit(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if one_of(c, &["none"]).is_some() {
        return same("none".to_owned());
    }
    let (first, rest) = c.split_first()?;
    let kind = comp_ident(first)?.to_ascii_lowercase();
    matches!(kind.as_str(), "grow" | "shrink").then_some(())?;
    let (mut spec, mut comp) = (vec![kind.clone()], vec![kind]);
    let mut rest = rest;
    if let Some(m) = rest.first().and_then(|t| comp_ident(t)).map(str::to_ascii_lowercase) {
        matches!(m.as_str(), "consistent" | "per-line" | "per-line-all").then_some(())?;
        if m != "consistent" {
            comp.push(m.clone());
        }
        spec.push(m);
        rest = &rest[1..];
    }
    match rest {
        [] => {}
        [[Token::Percentage(_)]] => {
            let p = ser_lp(rest[0])?;
            spec.push(p.clone());
            comp.push(p);
        }
        _ => return None,
    }
    Some(Val { spec: join(spec), comp: join(comp) })
}

fn image_resolution(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let (mut from, mut res, mut snap) = (false, None::<(String, f32)>, false);
    let is_snap = |t: &[Token]| comp_ident(t).is_some_and(|w| w.eq_ignore_ascii_case("snap"));
    // `[from-image || <resolution>] && snap?`: `snap` cannot split the bracketed group.
    let inner = c.iter().skip(1).take(c.len().saturating_sub(2));
    if inner.clone().any(|t| is_snap(t)) {
        return None;
    }
    for t in c {
        match comp_ident(t).map(str::to_ascii_lowercase).as_deref() {
            Some("from-image") if !from => from = true,
            Some("snap") if !snap => snap = true,
            None if res.is_none() => {
                let dppx = crate::calc::parse_resolution(t, ctx)?;
                res = Some((ser_lp(t).unwrap_or_else(|| serialize(t)), dppx));
            }
            _ => return None,
        }
    }
    (from || res.is_some()).then_some(())?;
    // The computed resolution is absolute, in `dppx` (CSS Values 4 §7.4).
    let parts = |res: Option<String>| {
        let mut out = Vec::new();
        if from { out.push("from-image".to_owned()); }
        out.extend(res);
        if snap { out.push("snap".to_owned()); }
        join(out)
    };
    let comp = parts(res.as_ref().map(|(_, dppx)| format!("{}dppx", crate::cssom_serialize::num(*dppx))));
    Some(Val { spec: parts(res.map(|(spec, _)| spec)), comp })
}

fn overlay(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    // CSS Position 4 §4.2: authors cannot set `overlay`; only the UA's top-layer
    // rules do, so every author value computes to `none`.
    let w = one_of(c, &["none", "auto"])?;
    Some(Val { spec: w, comp: "none".to_owned() })
}

/// `<length>` with an optional lower bound applied to computed `calc()` results;
/// literal values below the bound are invalid.
pub(crate) fn length(c: &[Token], ctx: &LengthCtx, min: Option<f32>) -> Option<(String, f32)> {
    let v = parse_length(c, ctx)?;
    let literal = !matches!(c, [Token::Function(_), ..]);
    if literal && min.is_some_and(|m| v < m) {
        return None;
    }
    Some((ser_lp(c)?, min.map_or(v, |m| v.max(m))))
}

fn perspective(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let (spec, v) = length(one, ctx, Some(0.0))?;
    Some(Val { spec, comp: px(v) })
}

/// A `<number>` of either sign; `calc()` keeps its function form when specified.
fn number(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let comp = crate::cssom_serialize::num(crate::calc::parse_number(one, ctx)?);
    let spec = match one {
        [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(one).unwrap_or_else(|| format!("calc({comp})")),
        _ => comp.clone(),
    };
    Some(Val { spec, comp })
}

fn fit_tolerance(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["normal", "infinite"]) {
        return same(w);
    }
    let lp = parse_length_percentage(one, ctx)?;
    let literal_negative = matches!(one, [Token::Dimension { value, .. } | Token::Percentage(value)] if *value < 0.0);
    (!literal_negative).then_some(())?;
    let lp = match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        other => other,
    };
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&lp) })
}

fn custom_ident(c: &[Token], reserved: &[&str]) -> Option<String> {
    let w = comp_ident(c)?;
    let lower = w.to_ascii_lowercase();
    let wide = ["inherit", "initial", "unset", "revert", "revert-layer", "revert-rule", "default"];
    (!wide.contains(&lower.as_str()) && !reserved.contains(&lower.as_str())).then(|| crate::cssom::css_escape(w))
}

/// `none | auto | match-element | <custom-ident>` (CSS View Transitions 2 §3.1).
fn view_transition_name(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    match one_of(c, &["none", "auto", "match-element"]) {
        Some(w) => same(w),
        None => same(custom_ident(one, &[])?),
    }
}

/// `none | <custom-ident>+` (CSS View Transitions 2 §3.2).
fn view_transition_class(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let names: Option<Vec<String>> = c.iter().map(|t| custom_ident(t, &["none"])).collect();
    same(join(names?))
}

keywords! {
    unicode_bidi = ["normal", "embed", "isolate", "bidi-override", "isolate-override", "plaintext"];
    list_style_position = ["inside", "outside"];
}

/// `<blend-mode>#` (Compositing 1 §8.1).
fn background_blend_mode(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let mut out = Vec::new();
    for item in c.split(|t| matches!(t, [Token::Comma])) {
        let [one] = item else { return None };
        crate::effects::parse_blend_mode(one)?;
        out.push(comp_ident(one)?.to_ascii_lowercase());
    }
    same(out.join(", "))
}

/// `<color>` whose initial value is `currentcolor`: that keyword is kept
/// (it computes to itself and resolves against `color` when read).
fn color_or_current(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["currentcolor"]) {
        return same(w);
    }
    let spec = crate::color_serialize::serialize_specified_color(one)?;
    let parsed = crate::color_rcs::parse_parsed_color(one, crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false })?;
    Some(Val { spec, comp: parsed.serialize_computed() })
}

/// Keep a rule color that depends on the element's color until the style is used.
fn color_or_current_deferred(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let mut value = color_or_current(c, ctx)?;
    if value.spec != "currentcolor" && crate::color_rcs::contains_currentcolor(c[0]) {
        value.comp = value.spec.clone();
    }
    Some(value)
}

/// `none | <image>` (CSS Lists 3 §3.2).
fn list_style_image(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
    if !crate::bg_parse::is_image(one) || matches!(crate::bg_parse::parse_image(one, ctx, cc)?, crate::BackgroundImage::None) {
        return None;
    }
    let spec = crate::cssom_specified_fx::ser_image_list(one)?;
    let comp = crate::extra_props::serialize_images_computed(one, ctx, cc, false).unwrap_or_else(|| spec.clone());
    Some(Val { spec, comp })
}

/// An extended longhand as `getComputedStyle` reads it: a `currentcolor` it
/// keeps, bare or inside a color or an image, resolved against the element's color.
pub(crate) fn computed_color(b: &BoxStyle, i: &InheritedStyle, id: PropId) -> String {
    let v = computed_str(b, i, id);
    if v == "currentcolor" {
        return i.ext.as_ref().and_then(|e| e.color_css.clone()).unwrap_or_else(|| crate::cssom_serialize::color(i.color));
    }
    let image = matches!(id, PropId::ListStyleImage | PropId::BorderImageSource);
    let deferred = (image || id == PropId::ColumnRuleColor)
        && v.as_bytes().windows(b"currentcolor".len()).any(|s| s.eq_ignore_ascii_case(b"currentcolor"));
    if !deferred {
        return v.to_owned();
    }
    // The stored value has its scheme picked and its lengths absolute (see `parse_computed`).
    let (tokens, cc) = (crate::tokenizer::tokenize(v), crate::color::ColorCtx { current: i.color, dark_mode: false });
    let resolved = if image {
        crate::extra_props::serialize_images_computed(&tokens, &LengthCtx::default(), cc, false)
    } else {
        crate::color_rcs::parse_parsed_color(&tokens, cc).map(|p| p.serialize_computed())
    };
    resolved.unwrap_or_else(|| v.to_owned())
}

macro_rules! defs {
    ($($id:ident: $initial:literal => $parse:expr,)*) => {
        pub(crate) static DEFS: &[Def] = &[$(Def { id: PropId::$id, initial: $initial, parse: $parse },)*];
    };
}

defs! {
    WritingMode: "horizontal-tb" => writing_mode,
    Interactivity: "auto" => interactivity,
    TextSizeAdjust: "auto" => text_size_adjust,
    TextOrientation: "mixed" => text_orientation,
    TextCombineUpright: "none" => text_combine_upright,
    HangingPunctuation: "none" => hanging_punctuation,
    WordSpaceTransform: "none" => word_space_transform,
    HyphenateCharacter: "auto" => hyphenate_character,
    HyphenateLimitChars: "auto" => hyphenate_limit_chars,
    HyphenateLimitLines: "no-limit" => hyphenate_limit_lines,
    LineBreak: "auto" => line_break,
    TextAlignLast: "auto" => text_align_last,
    TextAlignAll: "start" => text_align_all,
    TextSpacingTrim: "normal" => text_spacing_trim,
    TextAutospace: "normal" => text_autospace,
    TextAutospaceSize: "0.125" => number,
    MathDepth: "0" => math_depth,
    TextFit: "none" => text_fit,
    InterpolateSize: "numeric-only" => interpolate_size,
    ImageOrientation: "from-image" => image_orientation,
    ImageResolution: "1dppx" => image_resolution,
    MarginTrim: "none" => crate::sizing_ext::margin_trim,
    ContainIntrinsicWidth: "none" => crate::sizing_ext::contain_intrinsic_axis,
    ContainIntrinsicHeight: "none" => crate::sizing_ext::contain_intrinsic_axis,
    OverflowClipMargin: "0px" => crate::sizing_ext::overflow_clip_margin,
    ObjectViewBox: "none" => crate::sizing_ext::object_view_box,
    ScrollbarGutter: "auto" => crate::sizing_ext::scrollbar_gutter,
    TransformStyle: "flat" => transform_style,
    Contain: "none" => contain,
    ContentVisibility: "visible" => content_visibility,
    CaptionSide: "top" => caption_side,
    Perspective: "none" => perspective,
    ScrollAxisLock: "auto" => scrollbar_none,
    ScrollSnapAlign: "none" => snap_align,
    ScrollTargetGroup: "none" => target_group,
    ScrollMarkerGroup: "none" => crate::carousel_props::scroll_marker_group,
    Overlay: "none" => overlay,
    ReadingOrder: "0" => reading_order,
    WrapInside: "auto" => wrap_inside,
    TextGroupAlign: "none" => text_group_align,
    GridLanesDirection: "normal" => grid_lanes_direction,
    BorderImageSource: "none" => image_or_none,
    BorderImageOutset: "0" => crate::mask_border::outset,
    BorderImageRepeat: "stretch" => crate::mask_border::repeat,
    BorderImageSlice: "100%" => crate::mask_border::slice,
    BorderImageWidth: "1" => crate::mask_border::width,
    ShapeOutside: "none" => shape_outside,
    GridLanesPack: "normal" => grid_lanes_pack,
    FitTolerance: "normal" => fit_tolerance,
    EmptyCells: "show" => empty_cells,
    FontFeatureSettings: "normal" => font_feature_settings,
    MaskBorderSource: "none" => crate::mask_border::source,
    MaskBorderSlice: "0" => crate::mask_border::slice,
    MaskBorderWidth: "auto" => crate::mask_border::width,
    MaskBorderOutset: "0" => crate::mask_border::outset,
    MaskBorderRepeat: "stretch" => crate::mask_border::repeat,
    MaskBorderMode: "alpha" => crate::mask_border::mode,
    BlockEllipsis: "no-ellipsis" => |c, _| {
        let [one] = c else { return None };
        same(string_tok(one).or_else(|| one_of(c, &["no-ellipsis", "ellipsis"]))?)
    },
    ScrollbarWidth: "auto" => scrollbar_width,
    Continue: "normal" => continue_prop,
    MaxLines: "auto" => crate::overflow_props::max_lines,
    FlexLineCount: "1" => |c, ctx| integer_or(c, ctx, "", 1),
    FrameSizing: "auto" => frame_sizing,
    ViewTransitionName: "none" => view_transition_name,
    ViewTransitionClass: "none" => view_transition_class,
    ListStyleImage: "none" => list_style_image,
    ListStylePosition: "outside" => list_style_position,
    WebkitTextFillColor: "currentcolor" => color_or_current,
    Orphans: "2" => crate::multicol_props::orphans_widows,
    Widows: "2" => crate::multicol_props::orphans_widows,
    UnicodeBidi: "normal" => unicode_bidi,
    BackgroundBlendMode: "normal" => background_blend_mode,
    ColumnCount: "auto" => crate::multicol_props::column_count,
    ColumnWidth: "auto" => crate::multicol_props::column_width,
    ColumnSpan: "none" => crate::multicol_props::column_span,
    ColumnFill: "balance" => crate::multicol_props::column_fill,
    ColumnRuleWidth: "3px" => crate::multicol_props::column_rule_width,
    ColumnRuleStyle: "none" => crate::multicol_props::column_rule_style,
    ColumnRuleColor: "currentcolor" => color_or_current_deferred,
    BreakBefore: "auto" => crate::multicol_props::break_between,
    BreakAfter: "auto" => crate::multicol_props::break_between,
    BreakInside: "auto" => crate::multicol_props::break_inside,
}

pub(crate) fn def(id: PropId) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.id == id)
}

fn def_named(name: &str) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.id.name() == name)
}

/// Parses `v` for longhand `d`: `None` when invalid.
pub(crate) fn parse(d: &Def, v: &[Token], ctx: &LengthCtx) -> Option<Val> {
    let comps = split_components(v);
    if comps.is_empty() {
        return None;
    }
    (d.parse)(&comps, ctx)
}

/// Parses `v` for longhand `d` as an element computes it: images and colors
/// that depend on the color scheme follow the element's context `cc`. The
/// specified form keeps the authored `light-dark()` or system color.
pub(crate) fn parse_computed(d: &Def, v: &[Token], ctx: &LengthCtx, cc: crate::color::ColorCtx) -> Option<Val> {
    let comps = split_components(v);
    if comps.is_empty() {
        return None;
    }
    let mut val = (d.parse)(&comps, ctx)?;
    let [one] = comps[..] else { return Some(val) };
    let current = crate::color_rcs::contains_currentcolor(one);
    match d.id {
        // The image computes here, scheme branches picked and lengths absolute,
        // except for each color whose picked branch keeps a `currentcolor`: the
        // element reading it, an inheriting one too, resolves that against its own color.
        PropId::ListStyleImage | PropId::BorderImageSource if val.comp != "none" => {
            if let Some(comp) = crate::extra_props::serialize_images_computed(one, ctx, cc, current) {
                val.comp = comp;
            }
        }
        // `light-dark()` picks its branch and system colors resolve in the
        // element's scheme now; a `currentcolor` that the picked branch keeps
        // stays deferred until the style is used.
        PropId::ColumnRuleColor if cc.dark_mode || current => {
            val.comp = match picked_current_color(one, cc.dark_mode) {
                Some(picked) => picked,
                None => crate::color_rcs::parse_parsed_color(one, cc)?.serialize_computed(),
            };
        }
        // Text painting reads the stored color as it is, so only a bare
        // `currentcolor` stays for the reader; any other picked color resolves
        // here against the element's color, keeping its color space.
        PropId::WebkitTextFillColor if cc.dark_mode || current => {
            let mut picked = Vec::with_capacity(one.len());
            pick_scheme(one, cc.dark_mode, &mut picked);
            val.comp = if comp_ident(crate::shorthand::trim(&picked)).is_some_and(|s| s.eq_ignore_ascii_case("currentcolor")) {
                "currentcolor".to_owned()
            } else {
                crate::color_rcs::parse_parsed_color(&picked, cc)?.serialize_computed()
            };
        }
        _ => {}
    }
    Some(val)
}

/// The color `tokens` specify with the `dark` scheme's `light-dark()` branches
/// and system colors picked, when that keeps a `currentcolor`: what an element
/// that uses the color later resolves against its own color.
pub(crate) fn picked_current_color(tokens: &[Token], dark: bool) -> Option<String> {
    if !crate::color_rcs::contains_currentcolor(tokens) {
        return None;
    }
    let mut picked = Vec::with_capacity(tokens.len());
    pick_scheme(tokens, dark, &mut picked);
    crate::color_rcs::contains_currentcolor(&picked).then(|| {
        crate::color_serialize::serialize_specified_color(&picked).unwrap_or_else(|| serialize(&picked).trim().to_owned())
    })
}

/// `tokens` with each `light-dark(<light>, <dark>)` replaced by the branch of
/// the `dark` scheme, nested ones included, and each system color by its
/// `rgb()` in that scheme. Linear in the tokens.
fn pick_scheme(tokens: &[Token], dark: bool, out: &mut Vec<Token>) {
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Function(f) if f.eq_ignore_ascii_case("light-dark") => {
                let end = crate::tokenizer::block_end(tokens, i);
                let parts = crate::values::split_commas(&tokens[i + 1..end.min(tokens.len())]);
                if let [light, dark_branch] = parts.as_slice() {
                    pick_scheme(crate::shorthand::trim(if dark { dark_branch } else { light }), dark, out);
                    i = end + 1;
                    continue;
                }
            }
            Token::Ident(name) if crate::color::is_system_color_name(name) => {
                if let Some(c) = crate::color::named_color_ctx(name, dark) {
                    out.extend(crate::tokenizer::tokenize(&crate::cssom_serialize::color(c)));
                    i += 1;
                    continue;
                }
            }
            _ => {}
        }
        out.push(tokens[i].clone());
        i += 1;
    }
}

/// The value an element's computed style holds for an extended longhand.
pub(crate) fn computed_str<'a>(b: &'a BoxStyle, i: &'a InheritedStyle, id: PropId) -> &'a str {
    let stored = if id.is_inherited() {
        i.ext.as_ref().and_then(|e| e.extra(id))
    } else {
        b.ext.as_ref().and_then(|e| e.extra(id))
    };
    stored.or_else(|| def(id).map(|d| d.initial)).unwrap_or("")
}

/// Expands the `contain-intrinsic-size`, `text-spacing`, `columns` and `column-rule` shorthands.
pub(crate) fn expand_shorthand(name: &str, comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    match name {
        "columns" => return Some(crate::multicol_props::expand_columns(comps, out)),
        "column-rule" => return Some(crate::multicol_props::expand_column_rule(comps, out)),
        _ => {}
    }
    let ids: [PropId; 2] = match name {
        "contain-intrinsic-size" => [PropId::ContainIntrinsicWidth, PropId::ContainIntrinsicHeight],
        "text-spacing" => [PropId::TextSpacingTrim, PropId::TextAutospace],
        _ => return None,
    };
    if name == "text-spacing" {
        return Some(expand_text_spacing(comps, out));
    }
    let groups = crate::sizing_ext::split_intrinsic_values(comps);
    let ok = matches!(groups.len(), 1 | 2);
    if ok {
        out.push((ids[0], groups[0].clone()));
        out.push((ids[1], groups[groups.len() - 1].clone()));
    }
    Some(ok)
}

fn expand_text_spacing(comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    let Some(ws) = words(comps) else { return false };
    let (mut trim, mut space, mut normals) = (None, None, 0);
    match ws.as_slice() {
        [w] if w == "none" => (trim, space) = (Some("space-all"), Some("no-autospace")),
        [w] if w == "auto" => (trim, space) = (Some("auto"), Some("auto")),
        _ => {
            // `normal` belongs to either longhand: place the others first, then fill.
            for w in &ws {
                match w.as_str() {
                    "normal" => normals += 1,
                    "no-autospace" if space.is_none() => space = Some("no-autospace"),
                    k @ ("space-all" | "trim-both" | "trim-all" | "trim-start" | "space-first") if trim.is_none() => {
                        trim = ["space-all", "trim-both", "trim-all", "trim-start", "space-first"].into_iter().find(|t| *t == k);
                    }
                    _ => return false,
                }
            }
            if normals > usize::from(trim.is_none()) + usize::from(space.is_none()) || ws.is_empty() {
                return false;
            }
        }
    }
    out.push((PropId::TextSpacingTrim, crate::shorthand::ident_tok(trim.unwrap_or("normal"))));
    out.push((PropId::TextAutospace, crate::shorthand::ident_tok(space.unwrap_or("normal"))));
    true
}

/// `text-spacing` from its longhands (CSS Text 4 §7.1).
pub(crate) fn format_text_spacing(trim: &str, space: &str) -> String {
    match (trim, space) {
        ("normal", "normal") => "normal".to_owned(),
        ("space-all", "no-autospace") => "none".to_owned(),
        ("auto", "auto") => "auto".to_owned(),
        (t, "normal") => t.to_owned(),
        ("normal", s) => s.to_owned(),
        (t, s) => format!("{t} {s}"),
    }
}

/// `contain-intrinsic-size` from its longhands.
pub(crate) fn format_pair(a: &str, b: &str) -> String {
    if a == b { a.to_owned() } else { format!("{a} {b}") }
}

/// Canonical specified serialization of an extended longhand or shorthand.
pub(crate) fn serialize_specified(canon: &str, toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    if let Some(d) = def_named(canon) {
        return (d.parse)(&comps, &LengthCtx::default()).map(|v| v.spec);
    }
    let mut out = Vec::new();
    expand_shorthand(canon, &comps, &mut out)?.then_some(())?;
    let ser = |id: PropId, v: &[Token]| def(id).and_then(|d| parse(d, v, &LengthCtx::default())).map(|v| v.spec);
    match (canon, out.as_slice()) {
        ("columns", [(a, va), (b, vb)]) => return Some(crate::multicol_props::format_columns(&ser(*a, va)?, &ser(*b, vb)?)),
        ("column-rule", [(a, va), (b, vb), (c, vc)]) => {
            return Some(crate::multicol_props::format_column_rule(&ser(*a, va)?, &ser(*b, vb)?, &ser(*c, vc)?));
        }
        _ => {}
    }
    let [(a, va), (_, vb)] = out.as_slice() else { return None };
    let (sa, sb) = (ser(*a, va)?, ser(out[1].0, vb)?);
    Some(if canon == "text-spacing" { format_text_spacing(&sa, &sb) } else { format_pair(&sa, &sb) })
}

/// Computed serialization (`getComputedStyle`) of an extended longhand or shorthand.
pub(crate) fn serialize_computed(b: &BoxStyle, i: &InheritedStyle, key: &str) -> Option<String> {
    if let Some(s) = crate::multicol_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(d) = def_named(key) {
        return Some(computed_color(b, i, d.id));
    }
    let get = |id| computed_str(b, i, id);
    Some(match key {
        "contain-intrinsic-size" => format_pair(get(PropId::ContainIntrinsicWidth), get(PropId::ContainIntrinsicHeight)),
        "text-spacing" => format_text_spacing(get(PropId::TextSpacingTrim), get(PropId::TextAutospace)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    fn val(name: &str, v: &str) -> Option<(String, String)> {
        let d = def_named(name).expect("known property");
        let ctx = LengthCtx { font_size: 16.0, ..LengthCtx::default() };
        parse(d, &tokenize(v), &ctx).map(|v| (v.spec, v.comp))
    }

    #[test]
    fn text_size_adjust_percentage_keywords_and_inheritance() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let name = "text-size-adjust";
        assert_eq!(crate::css_property_for_idl("textSizeAdjust"), Some(name));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        assert_eq!(read(&root, name), "auto");
        for (v, expected) in [("none", "none"), ("0%", "0%"), ("150%", "150%"),
            ("calc(3 * 50%)", "150%"), ("calc(10% - 30%)", "0%"), ("max(20%, 50%)", "50%")] {
            let parent = engine.compute_style(El("p"), Some(&root),
                &crate::parse_inline_style(&format!("{name}:{v}")), Default::default());
            assert_eq!(read(&parent, name), expected, "{v}");
            let child = engine.compute_style(El("span"), Some(&parent), &[], Default::default());
            assert_eq!(read(&child, name), expected, "inherited {v}");
        }
        for invalid in ["-10%", "0", "1px", "calc(10% + 0px)", "calc(3)", "auto none"] {
            assert!(val(name, invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn extended_longhands_parse_and_serialize() {
        let ok = |n: &str, v: &str, spec: &str, comp: &str| {
            assert_eq!(val(n, v), Some((spec.to_owned(), comp.to_owned())), "{n}: {v}");
        };
        ok("hanging-punctuation", "allow-end first", "allow-end first", "allow-end first");
        ok("hyphenate-limit-chars", "5 2 2", "5 2", "5 2");
        ok("hyphenate-limit-chars", "auto auto auto", "auto", "auto");
        ok("hyphenate-limit-lines", "calc(4.1)", "calc(4.1)", "4");
        ok("text-autospace", "insert punctuation ideograph-alpha", "ideograph-alpha punctuation insert", "ideograph-alpha punctuation insert");
        ok("text-fit", "grow consistent 300%", "grow consistent 300%", "grow 300%");
        ok("perspective", "calc(-10em)", "calc(-10em)", "0px");
        ok("perspective", "10em", "10em", "160px");
        ok("writing-mode", "tb-rl", "tb-rl", "vertical-rl");
        ok("image-resolution", "snap from-image 0dppx", "from-image 0dppx snap", "from-image 0dppx snap");
        ok("fit-tolerance", "0", "0px", "0px");
        ok("overlay", "auto", "auto", "none");
        ok("font-feature-settings", "\"vert\" calc(2), \"liga\" on, \"kern\" off", "\"vert\" calc(2), \"liga\" on, \"kern\" off", "\"vert\" 2, \"liga\", \"kern\" 0");
        ok("view-transition-name", "\\33 a", "\\33 a", "\\33 a");
        ok("view-transition-class", "a  b", "a b", "a b");
        assert!(val("view-transition-name", "initial").is_none() && val("view-transition-class", "a none").is_none());
        for (n, v) in [("hanging-punctuation", "force-end allow-end"), ("hanging-punctuation", "none first"),
            ("word-space-transform", "auto-phrase"), ("image-resolution", "3dpi snap from-image"),
            ("scroll-marker-group", "links after"), ("scroll-marker-group", "after link"),
            ("perspective", "-1px"), ("text-autospace", "insert"), ("writing-mode", "vertical"),
            ("font-feature-settings", "\"liga\" -1"), ("font-feature-settings", "\"lig\""), ("font-feature-settings", "liga")] {
            assert!(val(n, v).is_none(), "{n}: {v} must be invalid");
        }
        let mut out = Vec::new();
        let toks = tokenize("no-autospace trim-start");
        assert_eq!(expand_shorthand("text-spacing", &split_components(&toks), &mut out), Some(true));
        assert_eq!(serialize_specified("text-spacing", &tokenize("space-all no-autospace")).as_deref(), Some("none"));
        assert_eq!(serialize_specified("text-spacing", &toks).as_deref(), Some("trim-start no-autospace"));
        assert_eq!(serialize_specified("contain-intrinsic-size", &tokenize("auto 1px auto 1px")).as_deref(), Some("auto 1px"));
    }
}
