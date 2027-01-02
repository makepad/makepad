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
use crate::style::{BoxStyle, InheritedStyle, Overflow};
use crate::tokenizer::{serialize, Token};
use crate::values::{comp_ident, split_components, LengthCtx, LengthPercentage};

/// A declared value in its specified and computed serializations.
pub(crate) struct Val {
    pub(crate) spec: String,
    pub(crate) comp: String,
}

pub(crate) type Comps<'a> = [&'a [Token]];
pub(crate) type ParseFn = fn(&Comps<'_>, &LengthCtx) -> Option<Val>;

pub(crate) struct Def {
    pub(crate) id: PropId,
    pub(crate) initial: &'static str,
    parse: ParseFn,
}

impl Def {
    pub(crate) const fn new(id: PropId, initial: &'static str, parse: ParseFn) -> Def {
        Def { id, initial, parse }
    }
}

pub(crate) fn same(s: String) -> Option<Val> {
    Some(Val { spec: s.clone(), comp: s })
}

pub(crate) fn words(c: &Comps<'_>) -> Option<Vec<String>> {
    c.iter().map(|t| comp_ident(t).map(str::to_ascii_lowercase)).collect()
}

pub(crate) fn one_of(c: &Comps<'_>, list: &[&str]) -> Option<String> {
    let [one] = c else { return None };
    crate::shorthand::keyword_in(one, list).map(str::to_owned)
}

/// `a || b || c` over groups of mutually exclusive keywords: the chosen keyword
/// of each group (`None` when absent), or `None` on an unknown or repeated group.
pub(crate) fn any_order<'g, const N: usize, T: AsRef<[Token]>>(
    c: impl IntoIterator<Item = T>,
    groups: &[&[&'g str]; N],
) -> Option<[Option<&'g str>; N]> {
    let mut picked = [None; N];
    for token in c {
        let (slot, word) = groups.iter().enumerate().find_map(|(slot, group)| {
            crate::shorthand::keyword_in(token.as_ref(), group).map(|word| (slot, word))
        })?;
        if picked[slot].replace(word).is_some() { return None; }
    }
    Some(picked)
}

pub(crate) fn join_keywords<const N: usize>(parts: [Option<&str>; N]) -> String {
    let mut text = String::new();
    for keyword in parts.into_iter().flatten() {
        if !text.is_empty() { text.push(' '); }
        text.push_str(keyword);
    }
    text
}

fn touch_action(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(keyword) = one_of(c, &["auto", "none", "manipulation"]) {
        return same(keyword);
    }
    let parts = any_order(c, &[
        &["pan-x", "pan-left", "pan-right"], &["pan-y", "pan-up", "pan-down"], &["pinch-zoom"],
    ])?;
    same(join_keywords(parts))
}

fn navigation(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(auto) = one_of(c, &["auto"]) {
        return same(auto);
    }
    let (id, rest) = c.split_first()?;
    let [Token::Hash { is_id: true, value }] = *id else { return None };
    let mut css = format!("#{}", crate::cssom::css_escape(value));
    if !rest.is_empty() {
        let target = one_of(rest, &["current", "root"]).or_else(|| {
            matches!(rest, [[Token::String(_)]]).then(|| serialize(rest[0]))
        })?;
        css.push(' ');
        css.push_str(&target);
    }
    same(css)
}

macro_rules! keywords {
    ($($word:literal),+ $(,)?) => {
        |c, _| $crate::props_ext::same($crate::props_ext::one_of(c, &[$($word),+])?)
    };
}
pub(crate) use keywords;

pub(crate) const AUTO_NONE: ParseFn = keywords!("auto", "none");
const OVERSCROLL: ParseFn = keywords!("auto", "contain", "none", "chain");

fn snap_align(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    if !(1..=2).contains(&ws.len()) || !ws.iter().all(|w| matches!(w.as_str(), "none" | "start" | "center" | "end")) {
        return None;
    }
    same(format_pair(&ws[0], ws.last()?))
}

/// `none | [x | y | block | inline | both | pair] [mandatory | proximity]?`; `proximity` is the default.
fn snap_type(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    let axes = ["x", "y", "block", "inline", "both", "pair"];
    match ws.as_slice() {
        [w] if w == "none" || axes.contains(&w.as_str()) => same(w.clone()),
        [a, s] if axes.contains(&a.as_str()) && s == "proximity" => same(a.clone()),
        [a, s] if axes.contains(&a.as_str()) && s == "mandatory" => same(format!("{a} {s}")),
        _ => None,
    }
}

/// `auto | <text-edge>` (CSS Inline 3 §4.2) in its shortest form: a pair collapses to the
/// one keyword that implies it (`cap` is `cap text`, `alphabetic` is `text alphabetic`).
fn text_edge(ws: &[String]) -> Option<String> {
    const OVER: [&str; 5] = ["text", "ideographic", "ideographic-ink", "cap", "ex"];
    const UNDER: [&str; 4] = ["text", "ideographic", "ideographic-ink", "alphabetic"];
    let implied = |over: &str| if matches!(over, "cap" | "ex") { "text" } else { over }.to_owned();
    match ws {
        [w] if w == "auto" || w == "alphabetic" || OVER.contains(&w.as_str()) => Some(w.clone()),
        [o, u] if OVER.contains(&o.as_str()) && UNDER.contains(&u.as_str()) => Some(if implied(o) == *u {
            o.clone()
        } else if o == "text" && u == "alphabetic" {
            u.clone()
        } else {
            format!("{o} {u}")
        }),
        _ => None,
    }
}

fn text_box_edge(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(text_edge(&words(c)?)?)
}

/// `normal | <'text-box-trim'> || <'text-box-edge'>`: a missing trim is `trim-both`, a
/// missing edge `auto`.
fn expand_text_box(comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    const TRIMS: [&str; 4] = ["none", "trim-start", "trim-end", "trim-both"];
    let Some(ws) = words(comps) else { return false };
    let (trim, edge) = match ws.iter().position(|w| TRIMS.contains(&w.as_str())) {
        _ if ws == ["normal"] => ("none", "auto".to_owned()),
        Some(i) if i == 0 || i + 1 == ws.len() => {
            let rest = if i == 0 { &ws[1..] } else { &ws[..i] };
            let edge = if rest.is_empty() { "auto".to_owned() } else { text_edge(rest).filter(|_| !rest.iter().any(|w| TRIMS.contains(&w.as_str()))).unwrap_or_default() };
            (TRIMS.into_iter().find(|t| *t == ws[i]).unwrap_or("none"), edge)
        }
        Some(_) => return false,
        None => ("trim-both", text_edge(&ws).unwrap_or_default()),
    };
    if edge.is_empty() {
        return false;
    }
    out.push((PropId::TextBoxTrim, crate::shorthand::ident_tok(trim)));
    out.push((PropId::TextBoxEdge, crate::tokenizer::tokenize(&edge)));
    true
}

/// `text-box` from its longhands.
pub(crate) fn format_text_box(trim: &str, edge: &str) -> String {
    match (trim, edge) {
        ("none", "auto") => "normal".to_owned(),
        ("trim-both", "auto") => trim.to_owned(),
        ("trim-both", e) => e.to_owned(),
        (t, "auto") => t.to_owned(),
        (t, e) => format!("{t} {e}"),
    }
}

/// `normal | <number [1,∞]> && [ <integer [1,∞]> | drop | raise ]?` (CSS Inline 3 §5).
fn initial_letter(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let (size, sink) = match c {
        [size] => (number(&[*size], ctx)?, None),
        [a, b] => {
            let (size, sink) = match one_of(&[*a], &["drop", "raise"]) {
                Some(_) => (*b, *a),
                None => (*a, *b),
            };
            let sink = match one_of(&[sink], &["drop", "raise"]) {
                Some(w) => Val { spec: w.clone(), comp: w },
                None => {
                    let (spec, n) = integer(sink, ctx)?;
                    (n >= 1 || !matches!(sink, [Token::Number { .. }])).then_some(())?;
                    Val { spec, comp: n.max(1).to_string() }
                }
            };
            (number(&[size], ctx)?, Some(sink))
        }
        _ => return None,
    };
    if size.comp.parse::<f32>().ok()? < 1.0 && !size.spec.contains('(') {
        return None;
    }
    Some(match sink {
        Some(sink) => Val { spec: format!("{} {}", size.spec, sink.spec), comp: format!("{} {}", size.comp, sink.comp) },
        None => size,
    })
}

fn initial_letter_align(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    const ALIGN: &[&str] = &["alphabetic", "ideographic", "hanging", "leading"];
    match c {
        [_, _] if comp_ident(c[0])?.eq_ignore_ascii_case("border-box") =>
            same(format!("border-box {}", one_of(&c[1..], ALIGN)?)),
        _ => same(one_of(c, ALIGN).or_else(|| one_of(c, &["border-box"]))?),
    }
}

fn initial_letter_wrap(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(kw) = one_of(c, &["none", "first", "all", "grid"]) { return same(kw) }
    let [one] = c else { return None };
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&parse_length_percentage(one, ctx)?) })
}

/// `none | <length [0,∞]>`.
fn block_step_size(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let (spec, v) = length(one, ctx, Some(0.0))?;
    Some(Val { spec, comp: px(v) })
}

/// The `block-step` longhands with their initial values, in shorthand order.
const BLOCK_STEP: [(PropId, &str); 4] =
    [(PropId::BlockStepSize, "none"), (PropId::BlockStepInsert, "margin-box"), (PropId::BlockStepAlign, "auto"), (PropId::BlockStepRound, "up")];

/// `<'block-step-size'> || <'block-step-insert'> || <'block-step-align'> || <'block-step-round'>`.
fn expand_block_step(comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    let mut parts: [Option<Vec<Token>>; 4] = Default::default();
    for c in comps {
        let fits = |k: usize| parts[k].is_none() && def(BLOCK_STEP[k].0).is_some_and(|d| (d.parse)(&[*c], &LengthCtx::default()).is_some());
        let Some(k) = (0..BLOCK_STEP.len()).find(|&k| fits(k)) else { return false };
        parts[k] = Some(c.to_vec());
    }
    !comps.is_empty() && {
        out.extend(BLOCK_STEP.iter().zip(parts).map(|((id, initial), v)| (*id, v.unwrap_or_else(|| crate::shorthand::ident_tok(initial)))));
        true
    }
}

/// `block-step` from its longhands: the non-initial ones, or `none`.
pub(crate) fn format_block_step(values: [&str; 4]) -> String {
    let parts: Vec<&str> = BLOCK_STEP.iter().zip(values).filter(|((_, initial), v)| v != initial).map(|(_, v)| v).collect();
    if parts.is_empty() { "none".to_owned() } else { parts.join(" ") }
}

/// `<length>` of either sign.
fn scroll_margin(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let (spec, v) = length(one, ctx, None)?;
    Some(Val { spec, comp: px(v) })
}

/// `auto | <length-percentage [0,∞]>`.
fn scroll_padding(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    one_of(c, &["auto"]).map_or_else(|| crate::shapes_props::non_negative_lp(c, ctx), same)
}

fn contain(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(single) = one_of(c, &["none", "strict", "content"]) {
        return same(single);
    }
    let parts = any_order(c, &[&["size", "inline-size"], &["layout"], &["style"], &["paint"]])?;
    let spec = join_keywords(parts);
    // CSS Containment 3 §2: the computed value takes the shorthand keyword that covers it.
    let comp = match spec.as_str() {
        "layout style paint" => "content".to_owned(),
        "size layout style paint" => "strict".to_owned(),
        _ => spec.clone(),
    };
    Some(Val { spec, comp })
}

fn writing_mode(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let w = one_of(c, &["horizontal-tb", "vertical-rl", "vertical-lr", "sideways-rl", "sideways-lr", "lr", "lr-tb", "rl", "rl-tb", "tb", "tb-rl"])?;
    let comp = crate::writing_mode::WritingMode::parse(&w)?.as_str().to_owned();
    Some(Val { spec: w, comp })
}

fn text_size_adjust(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(kw) = one_of(c, &["auto", "none"]) {
        return if kw == "none" { Some(Val { spec: kw, comp: "100%".into() }) } else { same(kw) };
    }
    let [one] = c else { return None };
    let percent = crate::calc::parse_percentage(one, ctx)?;
    if matches!(one, [Token::Percentage(_)]) && !(percent >= 0.0) { return None; }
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
fn ordered_combo<const N: usize>(c: &Comps<'_>, groups: &[&[&str]; N]) -> Option<Val> {
    let ws = words(c)?;
    if ws.len() == 1 && ws[0] == "none" {
        return same(ws[0].clone());
    }
    (!ws.is_empty()).then_some(())?;
    any_order(c, groups)?;
    same(ws.join(" "))
}

fn hanging_punctuation(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    ordered_combo(c, &[&["first"], &["force-end", "allow-end"], &["last"]])
}

fn word_space_transform(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let v = ordered_combo(c, &[&["space", "ideographic-space"], &["auto-phrase"]])?;
    (v.spec != "auto-phrase").then_some(v)
}

fn grid_lanes_direction(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let ws = words(c)?;
    match ws.as_slice() {
        [n] if n == "normal" => same(n.clone()),
        [axis, ..] if matches!(axis.as_str(), "row" | "column") => {
            let [track, fill] = any_order(&c[1..], &[&["track-reverse"], &["fill-reverse"]])?;
            // The computed value lists the flags in grammar order: axis, fill, track.
            let comp = join_keywords([Some(axis.as_str()), fill, track]);
            Some(Val { spec: ws.join(" "), comp })
        }
        _ => None,
    }
}

fn scrollbar_color(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(auto) = one_of(c, &["auto"]) {
        return same(auto);
    }
    let [thumb, track] = c else { return None };
    let a = color_or_current_deferred(&[thumb], ctx)?;
    let b = color_or_current_deferred(&[track], ctx)?;
    Some(Val { spec: format!("{} {}", a.spec, b.spec), comp: format!("{} {}", a.comp, b.comp) })
}

impl BoxStyle {
    /// Persistent themed bars occupy a gutter. The native overlay occupies
    /// no layout space, including when a stable gutter is requested.
    pub fn scrollbar_thickness(&self, inherited: &InheritedStyle) -> f32 {
        match self.ext.as_ref().and_then(|e| e.extra(PropId::ScrollbarWidth)) {
            Some("none") => 0.,
            Some("thin") => 6.,
            _ if inherited.ext.as_ref().and_then(|e| e.extra(PropId::ScrollbarColor)).is_some() => 12.,
            _ => 0.,
        }
    }

    /// Horizontal and vertical tracks reserved independently of scrollable overflow.
    pub fn fixed_scrollbars(&self, inherited: &InheritedStyle, x: Overflow, y: Overflow) -> (bool, bool) {
        let stable = self.scrollbar_gutter().0;
        let vertical = inherited.writing_mode().is_vertical();
        (x == Overflow::Scroll || (stable && vertical && x != Overflow::Clip),
         y == Overflow::Scroll || (stable && !vertical && y != Overflow::Clip))
    }

    /// Physical gutter insets, including the mirrored inline edge.
    pub fn scrollbar_edges(&self, inherited: &InheritedStyle, x: bool, y: bool) -> makepad_web_types::EdgeSizes {
        let thickness = self.scrollbar_thickness(inherited);
        let vertical = inherited.writing_mode().is_vertical();
        let both = self.scrollbar_gutter().1;
        let left = !vertical && inherited.direction == crate::Direction::Rtl;
        makepad_web_types::EdgeSizes {
            left: if y && (left || (both && !vertical)) { thickness } else { 0. },
            right: if y && (!left || both) { thickness } else { 0. },
            top: if x && vertical && both { thickness } else { 0. },
            bottom: if x { thickness } else { 0. },
        }
    }
}

impl InheritedStyle {
    fn scrollbar_pair(&self) -> Option<[crate::color_rcs::ParsedColor; 2]> {
        let value = self.ext.as_ref()?.extra(PropId::ScrollbarColor)?;
        let tokens = crate::tokenizer::tokenize(value);
        let mut parts = crate::values::components(&tokens);
        let cc = crate::color::ColorCtx { current: self.color, dark_mode: false };
        let mut next = || crate::color_rcs::parse_parsed_color(parts.next()?, cc);
        Some([next()?, next()?])
    }

    /// The thumb and track in paint order of the property, resolving inherited
    /// `currentcolor` against this element. `None` selects native colors.
    pub fn scrollbar_colors(&self) -> Option<[makepad_web_types::Color; 2]> {
        self.scrollbar_pair().map(|colors| colors.map(|c| c.rgba()))
    }
}

/// `none | <image>`, serialized as `background-image` serializes one layer.
pub(crate) fn image_or_none(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    let cc = crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false };
    crate::bg_parse::parse_image(one, ctx, cc)?;
    same(crate::cssom_specified_fx::ser_image_list(one).unwrap_or_else(|| serialize(one)))
}

fn string_tok(c: &[Token]) -> Option<String> {
    match c {
        [Token::String(s)] => Some(crate::tokenizer::quoted_string(s)),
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
pub(crate) fn integer(c: &[Token], ctx: &LengthCtx) -> Option<(String, i32)> {
    let n = parse_integer(c, ctx)?;
    let spec = match c {
        [Token::Number { is_integer: true, .. }] => n.to_string(),
        [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(c)?,
        _ => return None,
    };
    Some((spec, n))
}

/// `normal | <feature-tag-value>#` (CSS Fonts 4 §6.12): a four-character ASCII `<string>`
/// with an optional `<integer [0,∞]>` or `on | off`. Both forms leave out `1`; the computed
/// list keeps the last value of each tag, sorted by tag.
fn font_feature_settings(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let (mut spec, mut comp) = (Vec::new(), std::collections::BTreeMap::new());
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
                Some("on") => (None, 1),
                Some("off") => (Some("0".to_owned()), 0),
                Some(_) => return None,
                None => {
                    let (s_int, n) = integer(one, ctx)?;
                    if n < 0 && matches!(one, [Token::Number { .. }]) {
                        return None;
                    }
                    ((s_int != "1").then_some(s_int), n.max(0))
                }
            },
            _ => return None,
        };
        spec.push(s_val.map_or_else(|| tag.clone(), |v| format!("{tag} {v}")));
        comp.insert(s.clone(), if n == 1 { tag } else { format!("{tag} {n}") });
    }
    Some(Val { spec: spec.join(", "), comp: comp.into_values().collect::<Vec<_>>().join(", ") })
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
    Some(Val { spec: spec.join(" "), comp: comp.join(" ") })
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
            let (spec, _) = integer(crate::shorthand::trim(args), ctx)?;
            return same(format!("add({spec})"));
        }
    }
    integer_or(c, ctx, "auto-add", i32::MIN)
}

fn math_style(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["normal", "compact"])?)
}

/// The computed `math-depth` for `declared` under a parent of depth `parent` and, for
/// `auto-add`, `compact` math style.
pub(crate) fn computed_math_depth(declared: &str, parent: i32, compact: bool) -> Option<i32> {
    if declared == "auto-add" { return Some(parent.saturating_add(i32::from(compact))) }
    let added = declared.strip_prefix("add(")?.strip_suffix(')')?;
    Some(parent.saturating_add(added.trim().parse().ok()?))
}

fn hyphenate_limit_lines(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "no-limit", 0)
}

fn reading_order(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    integer_or(c, ctx, "", i32::MIN)
}

fn ruby_position(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(value) = one_of(c, &["alternate", "over", "under", "inter-character"]) {
        return same(value);
    }
    let [_, _] = c else { return None };
    let pair = any_order(c, &[&["alternate"], &["over", "under"]])?;
    same(join_keywords(pair))
}

fn ruby_overhang(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let value = one_of(c, &["auto", "spaces", "none"])?;
    same(if value == "none" { "spaces".into() } else { value })
}

fn text_autospace(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal", "auto", "no-autospace"]) {
        return same(w);
    }
    let picked = any_order(c, &[&["ideograph-alpha"], &["ideograph-numeric"], &["punctuation"], &["insert", "replace"]])?;
    picked[..3].iter().any(Option::is_some).then_some(())?;
    same(join_keywords(picked))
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
    Some(Val { spec: spec.join(" "), comp: comp.join(" ") })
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
        out.join(" ")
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
const LIMITS: [&str; 3] = ["standard", "constrained", "no-limit"];

/// CSS Color HDR: normalize each mix locally before distributing its share
/// among the three limits. Use a work list so nesting does not grow the stack.
fn limit_weights(value: &[Token], ctx: &LengthCtx) -> Option<[f64; 3]> {
    let mut weights = [0.0; 3];
    let mut pending = vec![(value, 1.0)];
    while let Some((part, weight)) = pending.pop() {
        if let Some(word) = comp_ident(part) {
            weights[LIMITS.iter().position(|k| word.eq_ignore_ascii_case(k))?] += weight;
            continue;
        }
        let (name, args) = crate::values::comp_function(part)?;
        if !name.eq_ignore_ascii_case("dynamic-range-limit-mix") { return None; }
        let first = pending.len();
        let mut sum = 0.0;
        for group in crate::values::comma_items(args) {
            let [limit, pct] = split_components(group)[..] else { return None };
            let n = crate::calc::parse_percentage(pct, ctx)?;
            if matches!(pct, [Token::Percentage(_)]) && !(0.0..=100.0).contains(&n) { return None; }
            let n = f64::from(n.clamp(0.0, 100.0));
            pending.push((limit, n));
            sum += n;
        }
        if pending.len() - first < 2 || !sum.is_finite() || sum == 0.0 { return None; }
        for (_, n) in &mut pending[first..] { *n *= weight / sum; }
    }
    Some(weights)
}

fn limit_css(weights: [f64; 3]) -> String {
    let mut parts = LIMITS.into_iter().zip(weights).filter(|(_, w)| *w > 0.0);
    if parts.clone().count() == 1 { return parts.next().unwrap().0.to_owned(); }
    let entries = parts.map(|(k, w)| format!("{k} {}%", crate::cssom_serialize::num((100.0 * w) as f32)));
    format!("dynamic-range-limit-mix({})", entries.collect::<Vec<_>>().join(", "))
}

fn dynamic_range_limit(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(kw) = one_of(c, &LIMITS) { return same(kw); }
    let [one] = c else { return None };
    let comp = limit_css(limit_weights(one, ctx)?);
    let mut spec = one.to_vec();
    for token in &mut spec {
        match token {
            Token::Function(s) | Token::Ident(s) => *s = crate::values::lowercase(s).into(),
            _ => {}
        }
    }
    Some(Val { spec: serialize(&spec), comp })
}

pub(crate) fn mix_limit(x: &str, y: &str, p: f32) -> Option<String> {
    let weights = |s: &str| limit_weights(&crate::tokenize(s), &LengthCtx::default());
    let (a, b) = (weights(x)?, weights(y)?);
    let t = f64::from(p.clamp(0.0, 1.0));
    Some(limit_css(std::array::from_fn(|i| a[i] * (1.0 - t) + b[i] * t)))
}

/// CSS Viewport 1 preserves specified percentages and treats a computed zero as normal.
fn zoom(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(spec) = one_of(c, &["normal"]) {
        return Some(Val { spec, comp: "1".into() });
    }
    let [one] = c else { return None };
    let n = crate::calc::parse_number_or_percentage(one, ctx)?;
    let spec = match one {
        [Token::Function(_), ..] => crate::calc_serialize::serialize_math_fn(one)?,
        _ if n < 0.0 => return None,
        [Token::Percentage(p)] => format!("{}%", crate::cssom_serialize::num(*p)),
        _ => crate::cssom_serialize::num(n),
    };
    Some(Val { spec, comp: crate::cssom_serialize::num(if n > 0.0 { n } else { 1.0 }) })
}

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
    if crate::values::negative_literal(one) { return None; }
    let lp = match lp {
        LengthPercentage::Px(v) => LengthPercentage::Px(v.max(0.0)),
        other => other,
    };
    Some(Val { spec: ser_lp(one)?, comp: lp_computed(&lp) })
}

fn custom_ident(c: &[Token], reserved: &[&str]) -> Option<String> {
    crate::effects::custom_ident(c, reserved).map(crate::cssom::css_escape)
}

/// Named pages use a case-sensitive custom identifier, except for `auto`.
fn page(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    same(one_of(c, &["auto"]).or_else(|| custom_ident(one, &[]))?)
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
    same(names?.join(" "))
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
pub(crate) fn color_or_current(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    if let Some(w) = one_of(c, &["currentcolor"]) {
        return same(w);
    }
    let spec = crate::color_serialize::serialize_specified_color(one)?;
    let parsed = crate::color_rcs::parse_parsed_color(one, crate::color::ColorCtx { current: makepad_web_types::Color::BLACK, dark_mode: false })?;
    Some(Val { spec, comp: parsed.serialize_computed() })
}

/// Keep a rule color that depends on the element's color until the style is used.
pub(crate) fn color_or_current_deferred(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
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
    if id == PropId::ScrollbarColor && v.contains("currentcolor") {
        if let Some([a, b]) = i.scrollbar_pair() {
            return format!("{} {}", a.serialize_computed(), b.serialize_computed());
        }
    }
    let image = matches!(id, PropId::ListStyleImage | PropId::BorderImageSource);
    let rule = matches!(id, PropId::ColumnRuleColor | PropId::RowRuleColor | PropId::TextEmphasisColor);
    let deferred = (image || rule)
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
            .or_else(|| crate::gaps_props::resolve_color_list(v, cc))
    };
    resolved.unwrap_or_else(|| v.to_owned())
}

// Expand the grammar entries from the longhand table here so that the
// individual property parsers can remain private.
static DEFS: &[Def] = crate::prop_id::extended_longhands!();

/// Index the spec families at compile time. Core longhands have no entry.
static FAMILIES: &[&[Def]] = &[
    DEFS, crate::anchor_props::DEFS, crate::shapes_props::DEFS, crate::gaps_props::DEFS,
    crate::fonts_props::DEFS, crate::corner_props::DEFS, crate::border_shape::DEFS,
    crate::motion_props::DEFS, crate::svg_props::DEFS, crate::decor_props::DEFS, crate::shadow_props::DEFS,
];

static BY_ID: [Option<&Def>; PropId::COUNT] = {
    let mut index = [None; PropId::COUNT];
    let mut family = 0;
    while family < FAMILIES.len() {
        let defs = FAMILIES[family];
        let mut i = 0;
        while i < defs.len() {
            let slot = defs[i].id as usize;
            assert!(index[slot].is_none(), "duplicate extended longhand");
            index[slot] = Some(&defs[i]);
            i += 1;
        }
        family += 1;
    }
    index
};

pub(crate) fn def(id: PropId) -> Option<&'static Def> {
    BY_ID[id as usize]
}

fn def_named(name: &str) -> Option<&'static Def> {
    def(PropId::from_name(name)?)
}

/// Parses `v` for longhand `d`: `None` when invalid.
pub(crate) fn parse(d: &Def, v: &[Token], ctx: &LengthCtx) -> Option<Val> {
    parse_value(d, v, ctx, None)
}

/// Parses `v` for longhand `d` as an element computes it: images and colors
/// that depend on the color scheme follow the element's context `cc`. The
/// specified form keeps the authored `light-dark()` or system color.
pub(crate) fn parse_computed(d: &Def, v: &[Token], ctx: &LengthCtx, cc: crate::color::ColorCtx) -> Option<Val> {
    parse_value(d, v, ctx, Some(cc))
}

fn parse_value(d: &Def, v: &[Token], ctx: &LengthCtx, cc: Option<crate::color::ColorCtx>) -> Option<Val> {
    let many;
    let comps = if v.len() == 1 && v[0] != Token::Whitespace {
        std::slice::from_ref(&v)
    } else {
        many = split_components(v);
        if many.is_empty() { return None; }
        many.as_slice()
    };
    let mut val = (d.parse)(comps, ctx)?;
    let Some(cc) = cc else { return Some(val) };
    if let (PropId::ScrollbarColor, [a, b]) = (d.id, comps) {
        let color = |one: &[Token]| picked_current_color(one, cc.dark_mode)
            .or_else(|| Some(crate::color_rcs::parse_parsed_color(one, cc)?.serialize_computed()));
        val.comp = format!("{} {}", color(a)?, color(b)?);
    }
    let [one] = comps else { return Some(val) };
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
        PropId::ColumnRuleColor | PropId::RowRuleColor if cc.dark_mode || current => {
            val.comp = match picked_current_color(one, cc.dark_mode) {
                Some(picked) => picked,
                None => crate::color_rcs::parse_parsed_color(one, cc)?.serialize_computed(),
            };
        }
        // Text and SVG painting read the stored color as it is, so only a bare
        // `currentcolor` stays for the reader; any other picked color resolves
        // here against the element's color, keeping its color space.
        PropId::WebkitTextFillColor | PropId::WebkitTextStrokeColor | PropId::Fill | PropId::Stroke | PropId::FillColor | PropId::StrokeColor
        | PropId::TextDecorationFill | PropId::TextDecorationStroke
            if (cc.dark_mode || current) && !matches!(val.comp.as_str(), "none" | "match-text" | "context-fill" | "context-stroke") && !val.comp.starts_with("url(") => {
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

/// Expands the `contain-intrinsic-size`, `text-spacing`, `text-box`, `columns` and `position-try` shorthands.
pub(crate) fn expand_shorthand(name: &str, comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    match name {
        "columns" => return Some(crate::multicol_props::expand_columns(comps, out)),
        "animation-range" => return Some(crate::anim::range::expand(comps, out)),
        "position-try" => return Some(crate::anchor_props::expand_position_try(comps, out)),
        "text-box" => return Some(expand_text_box(comps, out)),
        "block-step" => return Some(expand_block_step(comps, out)),
        "-webkit-text-stroke" => {
            let (mut width, mut color) = (None, None);
            for &part in comps {
                if width.is_none() && crate::multicol_props::column_rule_width(&[part], &LengthCtx::default()).is_some() {
                    width = Some(part.to_vec());
                } else if color.is_none() && color_or_current(&[part], &LengthCtx::default()).is_some() {
                    color = Some(part.to_vec());
                } else {
                    return Some(false);
                }
            }
            if comps.is_empty() { return Some(false); }
            out.push((PropId::WebkitTextStrokeWidth, width.unwrap_or_else(|| crate::tokenize("0px"))));
            out.push((PropId::WebkitTextStrokeColor, color.unwrap_or_else(|| crate::tokenize("currentcolor"))));
            return Some(true);
        }
        "marker" => return Some(crate::svg_props::expand_marker(comps, out)),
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
    if canon == "position-try" {
        return crate::anchor_props::serialize_position_try(toks);
    }
    if crate::gaps_props::longhands(canon).is_some() {
        return crate::gaps_props::serialize_specified(canon, toks);
    }
    if crate::fonts_props::longhands(canon).is_some() {
        return crate::fonts_props::serialize_specified(canon, toks);
    }
    if crate::corner_props::longhands(canon).is_some() {
        return crate::corner_props::serialize_specified(canon, toks);
    }
    if canon == "offset" {
        return crate::motion_props::serialize_specified(canon, toks);
    }
    if canon == "border-image" {
        let mut out = Vec::new();
        crate::mask_border::expand(toks, &mut out, true).then_some(())?;
        let ser = |(id, v): &(PropId, Vec<Token>)| def(*id).and_then(|d| parse(d, v, &LengthCtx::default())).map(|v| v.spec);
        return Some(crate::mask_border::rebuild(&out.iter().map(ser).collect::<Option<Vec<_>>>()?));
    }
    let comps = split_components(toks);
    if let Some(d) = def_named(canon) {
        return (d.parse)(&comps, &LengthCtx::default()).map(|v| v.spec);
    }
    let mut out = Vec::new();
    expand_shorthand(canon, &comps, &mut out)?.then_some(())?;
    let ser = |id: PropId, v: &[Token]| def(id).and_then(|d| parse(d, v, &LengthCtx::default())).map(|v| v.spec);
    match (canon, out.as_slice()) {
        ("columns", [(a, va), (b, vb), (c, vc), _]) => {
            return Some(crate::multicol_props::format_columns(&ser(*a, va)?, &ser(*b, vb)?, &ser(*c, vc)?));
        }
        ("marker", [(a, va), (b, vb), (c, vc)]) => {
            return crate::svg_props::format_marker([&ser(*a, va)?, &ser(*b, vb)?, &ser(*c, vc)?]);
        }
        ("block-step", [(a, va), (b, vb), (c, vc), (d, vd)]) => {
            let v = [ser(*a, va)?, ser(*b, vb)?, ser(*c, vc)?, ser(*d, vd)?];
            return Some(format_block_step([&v[0], &v[1], &v[2], &v[3]]));
        }
        _ => {}
    }
    let [(a, va), (_, vb)] = out.as_slice() else { return None };
    let (sa, sb) = (ser(*a, va)?, ser(out[1].0, vb)?);
    Some(match canon {
        "text-spacing" => format_text_spacing(&sa, &sb),
        "animation-range" => crate::anim::range::format_range(&sa, &sb),
        "text-box" => format_text_box(&sa, &sb),
        _ => format_pair(&sa, &sb),
    })
}

/// Computed serialization (`getComputedStyle`) of an extended longhand or shorthand.
pub(crate) fn serialize_computed(b: &BoxStyle, i: &InheritedStyle, key: &str) -> Option<String> {
    if let Some(s) = crate::gaps_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(s) = crate::fonts_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(s) = crate::corner_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(s) = crate::motion_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(s) = crate::multicol_props::serialize_computed(b, i, key) {
        return Some(s);
    }
    if let Some(d) = def_named(key) {
        if d.id == PropId::ShapeOutside {
            let css = computed_str(b, i, d.id);
            if css.starts_with("path(") { return crate::shapes_props::computed_path(css); }
        }
        if crate::shadow_props::COMPONENTS.contains(&d.id) {
            if let Some(s) = crate::shadow_props::component(b, d.id) {
                if d.id == PropId::BoxShadowColor && s.contains("currentcolor") {
                    let cc = crate::color::ColorCtx { current: i.color, dark_mode: false };
                    return crate::gaps_props::resolve_color_list(&s, cc);
                }
                return Some(s);
            }
        }
        return Some(computed_color(b, i, d.id));
    }
    let get = |id| computed_str(b, i, id);
    Some(match key {
        "contain-intrinsic-size" => format_pair(get(PropId::ContainIntrinsicWidth), get(PropId::ContainIntrinsicHeight)),
        "text-spacing" => format_text_spacing(get(PropId::TextSpacingTrim), get(PropId::TextAutospace)),
        "animation-range" => crate::anim::range::format_range(get(PropId::AnimationRangeStart), get(PropId::AnimationRangeEnd)),
        "text-box" => format_text_box(get(PropId::TextBoxTrim), get(PropId::TextBoxEdge)),
        "overscroll-behavior" => format_pair(get(PropId::OverscrollBehaviorX), get(PropId::OverscrollBehaviorY)),
        "block-step" => format_block_step(BLOCK_STEP.map(|(id, _)| get(id))),
        "-webkit-text-stroke" => format!("{} {}", get(PropId::WebkitTextStrokeWidth), computed_color(b, i, PropId::WebkitTextStrokeColor)),
        "marker" => crate::svg_props::format_marker(crate::svg_props::MARKERS.map(get))?,
        "position-try" => crate::anchor_props::format_position_try(get(PropId::PositionTryOrder), get(PropId::PositionTryFallbacks)),
        "border-image" => crate::mask_border::rebuild(&crate::mask_border::BORDER_LONGHANDS.map(|id| computed_color(b, i, id))),
        "scroll-margin" | "scroll-padding" => {
            let ids = crate::prop_id::shorthand_longhands(key)?;
            crate::cssom_serialize::sides([0, 1, 2, 3].map(|k| get(ids[k])))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    #[test]
    fn exclusive_keyword_groups_reject_duplicates_and_serialize_in_grammar_order() {
        let read = crate::cssom::get_inline_property;
        assert_eq!(read("touch-action: PINCH-ZOOM pan-up pan-left", "touch-action"), "pan-left pan-up pinch-zoom");
        assert_eq!(read("touch-action: pan-x pan-right", "touch-action"), "");
        assert_eq!(read("font-variant-numeric: slashed-zero LINING-NUMS", "font-variant-numeric"), "lining-nums slashed-zero");
        assert_eq!(read("font-variant-numeric: lining-nums oldstyle-nums", "font-variant-numeric"), "");
        assert_eq!(read("font-synthesis: position oblique-only", "font-synthesis-style"), "oblique-only");
        assert_eq!(read("font-synthesis: style oblique-only", "font-synthesis"), "");
    }

    #[test]
    fn extended_longhand_index_matches_every_family() {
        for &family in FAMILIES {
            for d in family {
                assert!(std::ptr::eq(def(d.id).unwrap(), d));
                assert!(std::ptr::eq(def_named(d.id.name()).unwrap(), d));
            }
        }
        assert!(def(PropId::Color).is_none());
        assert!(def_named("unknown-property").is_none());
    }

    fn val(name: &str, v: &str) -> Option<(String, String)> {
        let d = def_named(name).expect("known property");
        let ctx = LengthCtx { font_size: 16.0, ..LengthCtx::default() };
        parse(d, &tokenize(v), &ctx).map(|v| (v.spec, v.comp))
    }

    #[test]
    fn nested_dynamic_range_limits_normalize_before_interpolation() {
        let parse = |s: &str| val("dynamic-range-limit", s);
        let nested = "dynamic-range-limit-mix(dynamic-range-limit-mix(no-limit 10%, standard 30%) 50%, constrained 50%)";
        assert_eq!(parse(nested).unwrap().1, "dynamic-range-limit-mix(standard 37.5%, constrained 50%, no-limit 12.5%)");
        assert_eq!(mix_limit("standard", "no-limit", 0.25).unwrap(), "dynamic-range-limit-mix(standard 75%, no-limit 25%)");
        for bad in ["standard 0%, no-limit 0%", "standard 110%, constrained 20%", "no-limit 1%", "standard 50%, bogus 50%"] {
            assert!(parse(&format!("dynamic-range-limit-mix({bad})")).is_none());
        }
    }

    #[test]
    fn touch_actions_group_axes_and_decoration_skips_inherit() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("div"), parent, &crate::parse_inline_style(css), Default::default());
        let a = style("touch-action:pinch-zoom pan-down pan-left;text-decoration-skip:edges objects;fill-color:currentcolor", None);
        assert_eq!(read(&a, "touch-action"), "pan-left pan-down pinch-zoom");
        let b = style("color:red", Some(&a));
        assert_eq!(read(&b, "touch-action"), "auto");
        assert_eq!(read(&b, "text-decoration-skip"), "objects edges");
        assert_eq!(read(&b, "fill-color"), "rgb(255, 0, 0)");
        for invalid in ["pan-x pan-right", "auto pinch-zoom", "pan-down pan-up"] {
            assert!(crate::validate_declaration("touch-action", invalid).is_none());
        }
        assert!(crate::validate_declaration("text-decoration-skip", "spaces leading-spaces").is_none());
    }

    #[test]
    fn viewport_lengths_exclude_only_unconditional_persistent_bars() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let vp = crate::ViewportCtx { width: 200., height: 100., ..Default::default() };
        let dims = "width:100vw; height:100vh";
        for (css, w, h) in [
            ("overflow:scroll; scrollbar-gutter:stable", "200px", "100px"),
            ("overflow:auto; scrollbar-width:thin", "200px", "100px"),
            ("overflow:scroll; scrollbar-width:thin", "194px", "94px"),
            ("scrollbar-gutter:stable both-edges; scrollbar-width:thin", "188px", "100px"),
            ("scrollbar-gutter:stable; writing-mode:vertical-rl; scrollbar-color:red blue", "200px", "88px"),
            ("overflow:scroll; scrollbar-color:red blue; scrollbar-width:none", "200px", "100px"),
        ] {
            let root = engine.compute_style(El("html"), None, &crate::parse_inline_style(&format!("{dims}; {css}")), vp);
            let child = engine.compute_style(El("div"), Some(&root), &crate::parse_inline_style(dims), vp);
            for s in [&root, &child] {
                assert_eq!(read(s, "width"), w, "{css}");
                assert_eq!(read(s, "height"), h, "{css}");
            }
        }
    }

    #[test]
    fn scrollbar_colors_inherit_and_resolve_on_the_scroller() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let parent = engine.compute_style(El("div"), None, &crate::parse_inline_style(
            "color-scheme: dark; scrollbar-color: currentcolor light-dark(black, white); wrap-flow: both; wrap-through: none; image-animation: paused"
        ), Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &crate::parse_inline_style("color: blue"), Default::default());
        assert_eq!(read(&child, "scrollbar-color"), "rgb(0, 0, 255) rgb(255, 255, 255)");
        assert_eq!(read(&child, "wrap-flow"), "auto");
        assert_eq!(read(&child, "wrap-through"), "wrap");
        for (name, value) in [("wrap-flow", "both"), ("wrap-through", "none"), ("image-animation", "paused")] {
            assert_eq!(read(&parent, name), value);
            assert!(val(name, "invalid").is_none());
        }
        for bad in ["red", "red auto", "auto auto", "red green blue"] {
            assert!(val("scrollbar-color", bad).is_none());
        }
    }

    #[test]
    fn text_size_adjust_percentage_keywords_and_inheritance() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let name = "text-size-adjust";
        assert_eq!(crate::css_property_for_idl("textSizeAdjust"), Some(name));
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        assert_eq!(read(&root, name), "auto");
        assert_eq!(val(name, "none"), Some(("none".to_owned(), "100%".to_owned())));
        for (v, expected) in [("none", "100%"), ("0%", "0%"), ("150%", "150%"),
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
    fn scroll_margin_and_padding_shorthands_compute_per_side() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("scroll-padding: calc(50px + 10%) 20px; scroll-margin-block: 1px 2px");
        assert_eq!(read(&s, "scroll-padding"), "calc(10% + 50px) 20px");
        assert_eq!(read(&s, "scroll-padding-right"), "20px");
        assert_eq!(read(&s, "scroll-margin"), "1px 0px 2px");
        assert_eq!(read(&s, "scroll-margin-block-end"), "2px");
        assert_eq!(read(&style("scroll-padding: auto auto auto auto"), "scroll-padding"), "auto");
        assert_eq!(read(&style("scroll-margin: 0 0 0 0"), "scroll-margin"), "0px");
    }

    #[test]
    fn ruby_properties_inherit_and_serialize() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        for (name, initial, valid, expected, invalid) in [
            ("ruby-position", "alternate", "under alternate", "alternate under", "over under"),
            ("ruby-align", "space-around", "space-between", "space-between", "left"),
            ("ruby-merge", "separate", "merge", "merge", "auto merge"),
            ("ruby-overhang", "auto", "none", "spaces", "auto spaces"),
        ] {
            assert_eq!(read(&root, name), initial);
            assert_eq!(val(name, valid), Some((expected.into(), expected.into())));
            assert!(val(name, invalid).is_none());
            let parent = engine.compute_style(El("ruby"), Some(&root),
                &crate::parse_inline_style(&format!("{name}:{valid}")), Default::default());
            let child = engine.compute_style(El("rb"), Some(&parent), &[], Default::default());
            assert_eq!(read(&child, name), expected);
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
        ok("font-feature-settings", "\"vert\" calc(2), \"liga\" on, \"kern\" off", "\"vert\" calc(2), \"liga\", \"kern\" 0", "\"kern\" 0, \"liga\", \"vert\" 2");
        ok("view-transition-name", "\\33 a", "\\33 a", "\\33 a");
        ok("page", "AUTO", "auto", "auto");
        ok("page", "Chapter", "Chapter", "Chapter");
        assert!(val("page", "default").is_none() && val("page", "a,b").is_none());
        ok("view-transition-group", "MyGroup", "MyGroup", "MyGroup");
        ok("view-transition-group", "NEAREST", "nearest", "nearest");
        assert!(val("view-transition-group", "default").is_none());
        ok("overflow-anchor", "NONE", "none", "none");
        ok("scroll-initial-target", "nearest", "nearest", "nearest");
        ok("view-transition-class", "a  b", "a b", "a b");
        ok("scroll-snap-type", "inline proximity", "inline", "inline");
        ok("text-box-edge", "text alphabetic", "alphabetic", "alphabetic");
        ok("text-box-edge", "cap text", "cap", "cap");
        ok("text-box-edge", "ideographic alphabetic", "ideographic alphabetic", "ideographic alphabetic");
        let text_box = |v: &str| serialize_specified("text-box", &crate::tokenizer::tokenize(v));
        for (v, want) in [("none", "normal"), ("auto", "trim-both"), ("auto none", "normal"), ("text text none", "none text"),
            ("cap alphabetic trim-start", "trim-start cap alphabetic"), ("ex text trim-both", "ex"), ("trim-end", "trim-end")] {
            assert_eq!(text_box(v).as_deref(), Some(want), "text-box: {v}");
        }
        for bad in ["none none", "auto auto", "normal none", "text none text", "cap trim-both alphabetic", "alphabetic cap", "leading"] {
            assert_eq!(text_box(bad), None, "text-box: {bad}");
        }
        let block_step = |v: &str| serialize_specified("block-step", &crate::tokenizer::tokenize(v));
        for (v, want) in [("100px center down padding-box", "100px padding-box center down"), ("auto up margin-box", "none"),
            ("none padding-box up", "padding-box"), ("end nearest 100px", "100px end nearest")] {
            assert_eq!(block_step(v).as_deref(), Some(want), "block-step: {v}");
        }
        for bad in ["300px none", "none none", "start end", "300px start border-box padding-box"] {
            assert_eq!(block_step(bad), None, "block-step: {bad}");
        }
        ok("block-step-size", "calc(10px - 1em)", "calc(-1em + 10px)", "0px");
        assert!(val("block-step-size", "10%").is_none() && val("overscroll-behavior-x", "normal").is_none());
        ok("scroll-snap-type", "both mandatory", "both mandatory", "both mandatory");
        ok("scroll-margin-top", "calc(10px - 1em)", "calc(-1em + 10px)", "-6px");
        ok("scroll-padding-left", "calc(10px - 1em)", "calc(-1em + 10px)", "0px");
        ok("scroll-padding-left", "calc(50% + 60px)", "calc(50% + 60px)", "calc(50% + 60px)");
        assert!(val("view-transition-name", "initial").is_none() && val("view-transition-class", "a none").is_none());
        for (n, v) in [("hanging-punctuation", "force-end allow-end"), ("hanging-punctuation", "none first"),
            ("word-space-transform", "auto-phrase"), ("image-resolution", "3dpi snap from-image"),
            ("scroll-marker-group", "links after"), ("scroll-marker-group", "after link"),
            ("perspective", "-1px"), ("text-autospace", "insert"), ("writing-mode", "vertical"),
            ("scroll-snap-type", "block inline"), ("scroll-snap-type", "none both"), ("scroll-padding-top", "-1px"),
            ("scroll-margin-top", "10%"), ("text-box-edge", "alphabetic text"), ("text-box-edge", "auto auto"),
            ("text-box-edge", "leading"), ("text-box-trim", "trim-start trim-end"),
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
