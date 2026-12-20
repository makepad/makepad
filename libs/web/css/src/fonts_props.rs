#![forbid(unsafe_code)]
//! CSS Fonts 4 longhands beyond family, size, weight and style (`font-width`, the
//! `font-variant-*` family, `font-synthesis-*`, `font-size-adjust`, `font-kerning`,
//! `font-optical-sizing`, `font-variation-settings`, `font-palette` and
//! `font-language-override`), the `font-variant` and `font-synthesis` shorthands, and the
//! canonical `font` shorthand. Each longhand is inherited and stored like the other
//! extended longhands (`props_ext`): only while its computed value is not the initial one.

use crate::prop_id::PropId;
use crate::props_ext::{any_order, join_keywords, one_of, same, Comps, Def, Val};
use crate::shorthand::{ident_tok, is_css_wide, trim};
use crate::tokenizer::{quoted_string, serialize, Token};
use crate::values::{comp_function, comp_ident, comma_items, split_components, LengthCtx};
use PropId as P;

pub(crate) static DEFS: &[Def] = &[
    Def::new(P::FontWidth, "100%", font_width),
    Def::new(P::FontVariantLigatures, "normal", ligatures),
    Def::new(P::FontVariantCaps, "normal", caps),
    Def::new(P::FontVariantAlternates, "normal", alternates),
    Def::new(P::FontVariantNumeric, "normal", numeric),
    Def::new(P::FontVariantEastAsian, "normal", east_asian),
    Def::new(P::FontVariantPosition, "normal", crate::props_ext::keywords!("normal", "sub", "super")),
    Def::new(P::FontVariantEmoji, "normal", crate::props_ext::keywords!("normal", "text", "emoji", "unicode")),
    Def::new(P::FontKerning, "auto", crate::props_ext::keywords!("auto", "normal", "none")),
    Def::new(P::FontOpticalSizing, "auto", crate::props_ext::AUTO_NONE),
    Def::new(P::FontSizeAdjust, "none", size_adjust),
    Def::new(P::FontVariationSettings, "normal", variation_settings),
    Def::new(P::FontPalette, "normal", palette),
    Def::new(P::FontLanguageOverride, "normal", language_override),
    Def::new(P::FontSynthesisWeight, "auto", crate::props_ext::AUTO_NONE),
    Def::new(P::FontSynthesisStyle, "auto", crate::props_ext::keywords!("auto", "none", "oblique-only")),
    Def::new(P::FontSynthesisSmallCaps, "auto", crate::props_ext::AUTO_NONE),
    Def::new(P::FontSynthesisPosition, "auto", crate::props_ext::AUTO_NONE),
];

/// `font-variant`'s longhands, in serialization order.
pub(crate) const VARIANT: [PropId; 7] = [
    P::FontVariantLigatures, P::FontVariantCaps, P::FontVariantAlternates, P::FontVariantNumeric,
    P::FontVariantEastAsian, P::FontVariantPosition, P::FontVariantEmoji,
];
pub(crate) const SYNTHESIS: [PropId; 4] =
    [P::FontSynthesisWeight, P::FontSynthesisStyle, P::FontSynthesisSmallCaps, P::FontSynthesisPosition];
/// `font`'s longhands: the seven it sets, then the ones it only resets to their initial value.
pub(crate) const FONT: [PropId; 19] = [
    P::FontStyle, P::FontVariantCaps, P::FontWeight, P::FontWidth, P::FontSize, P::LineHeight, P::FontFamily,
    P::FontVariantLigatures, P::FontVariantAlternates, P::FontVariantNumeric, P::FontVariantEastAsian,
    P::FontVariantPosition, P::FontVariantEmoji, P::FontKerning, P::FontOpticalSizing, P::FontSizeAdjust,
    P::FontVariationSettings, P::FontFeatureSettings, P::FontLanguageOverride,
];
/// The initial keyword of each of `FONT`'s reset-only longhands (`FONT[7..]`).
const FONT_RESETS: [&str; 12] =
    ["normal", "normal", "normal", "normal", "normal", "normal", "auto", "auto", "none", "normal", "normal", "normal"];

/// The percentage a `<font-width-css3>` keyword computes to.
pub(crate) fn width_percentage(keyword: &str) -> Option<&'static str> {
    WIDTHS.iter().find(|(k, _)| *k == keyword).map(|(_, p)| *p)
}

/// `<font-width-css3>` keywords and the percentages they compute to.
const WIDTHS: [(&str, &str); 9] = [
    ("ultra-condensed", "50%"), ("extra-condensed", "62.5%"), ("condensed", "75%"), ("semi-condensed", "87.5%"),
    ("normal", "100%"), ("semi-expanded", "112.5%"), ("expanded", "125%"), ("extra-expanded", "150%"),
    ("ultra-expanded", "200%"),
];
const CAPS: [&str; 6] = ["small-caps", "all-small-caps", "petite-caps", "all-petite-caps", "unicase", "titling-caps"];
const LIGATURES: [&[&str]; 4] = [
    &["common-ligatures", "no-common-ligatures"], &["discretionary-ligatures", "no-discretionary-ligatures"],
    &["historical-ligatures", "no-historical-ligatures"], &["contextual", "no-contextual"],
];
const NUMERIC: [&[&str]; 5] = [
    &["lining-nums", "oldstyle-nums"], &["proportional-nums", "tabular-nums"],
    &["diagonal-fractions", "stacked-fractions"], &["ordinal"], &["slashed-zero"],
];
const EAST_ASIAN: [&[&str]; 3] = [
    &["jis78", "jis83", "jis90", "jis04", "simplified", "traditional"], &["full-width", "proportional-width"], &["ruby"],
];
/// `font-variant-alternates` features in serialization order; `historical-forms` is the keyword.
const ALTERNATES: [&str; 7] =
    ["stylistic", "historical-forms", "styleset", "character-variant", "swash", "ornaments", "annotation"];

fn set_or<const N: usize>(c: &Comps<'_>, alone: &[&str], groups: &[&[&str]; N]) -> Option<Val> {
    if let Some(w) = one_of(c, alone) {
        return same(w);
    }
    c.first()?;
    same(join_keywords(any_order(c, groups)?))
}

fn ligatures(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    set_or(c, &["normal", "none"], &LIGATURES)
}

fn numeric(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    set_or(c, &["normal"], &NUMERIC)
}

fn east_asian(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    set_or(c, &["normal"], &EAST_ASIAN)
}

fn caps(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["normal"]).or_else(|| one_of(c, &CAPS))?)
}

/// One `font-variant-alternates` feature: its index in `ALTERNATES` and its serialization.
fn alternate(c: &[Token]) -> Option<(usize, String)> {
    if let Some(w) = comp_ident(c) {
        return w.eq_ignore_ascii_case("historical-forms").then(|| (1, "historical-forms".to_owned()));
    }
    let (name, args) = comp_function(c)?;
    let name = name.to_ascii_lowercase();
    let i = ALTERNATES.iter().position(|a| *a == name && *a != "historical-forms")?;
    let names: Vec<String> = comma_items(args)
        .map(|a| match comp_ident(trim(a)) {
            Some(w) if !is_css_wide(w) && !w.eq_ignore_ascii_case("default") => Some(w.to_owned()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let list = matches!(name.as_str(), "styleset" | "character-variant");
    (names.len() == 1 || (list && !names.is_empty())).then(|| (i, format!("{name}({})", names.join(", "))))
}

fn alternates(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let mut picked: [Option<String>; 7] = Default::default();
    for one in c {
        let (i, s) = alternate(one)?;
        picked[i].is_none().then_some(())?;
        picked[i] = Some(s);
    }
    let out: Vec<String> = picked.into_iter().flatten().collect();
    (!out.is_empty()).then(|| out.join(" ")).and_then(same)
}

/// A non-negative `<percentage>` (`calc()` results clamp, literal negatives are invalid).
fn percentage(one: &[Token], ctx: &LengthCtx) -> Option<Val> {
    use crate::calc::{parse_calc, CalcUnit, CalcVal};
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
    Some(Val { spec: crate::cssom_specified::ser_lp(one)?, comp: format!("{value}%") })
}

/// `font-width`: `normal | <percentage [0,∞]> | <font-width-css3>`, computed as a percentage.
fn font_width(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &WIDTHS.map(|(k, _)| k)) {
        let pct = WIDTHS.iter().find(|(k, _)| *k == w)?.1;
        return Some(Val { spec: w, comp: pct.to_owned() });
    }
    let [one] = c else { return None };
    percentage(one, ctx)
}

/// A `<number>`: `calc()` keeps its function form when specified; a literal below `min` is invalid
/// and a computed result clamps to it.
fn number(one: &[Token], ctx: &LengthCtx, min: Option<f32>) -> Option<(String, String)> {
    let v = crate::calc::parse_number(one, ctx)?;
    let literal = !matches!(one, [Token::Function(_), ..]);
    if literal && min.is_some_and(|m| v < m) {
        return None;
    }
    let comp = crate::cssom_serialize::num(min.map_or(v, |m| v.max(m)));
    let spec = if literal {
        crate::cssom_serialize::num(v)
    } else {
        crate::calc_serialize::serialize_math_fn(one).unwrap_or_else(|| format!("calc({comp})"))
    };
    Some((spec, comp))
}

/// `font-size-adjust`: `none | <font-size-adjust-metric>? [ from-font | <number [0,∞]> ]`;
/// the default metric, `ex-height`, is left out.
fn size_adjust(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let (metric, value) = match c {
        [m, v] => (Some(one_of(&[m], &["ex-height", "cap-height", "ch-width", "ic-width", "ic-height"])?), *v),
        [v] => (None, *v),
        _ => return None,
    };
    let (spec, comp) = match one_of(&[value], &["from-font"]) {
        Some(w) => (w.clone(), w),
        None => number(value, ctx, Some(0.0))?,
    };
    let prefix = metric.filter(|m| m != "ex-height").map(|m| format!("{m} ")).unwrap_or_default();
    Some(Val { spec: format!("{prefix}{spec}"), comp: format!("{prefix}{comp}") })
}

/// An OpenType tag: four printable ASCII characters.
fn tag(c: &[Token]) -> Option<String> {
    let [Token::String(s)] = c else { return None };
    (s.len() == 4 && s.bytes().all(|b| (0x20..=0x7e).contains(&b))).then(|| serialize(c))
}

/// `font-variation-settings`: `normal | [ <opentype-tag> <number> ]#`; the computed list keeps
/// the last value per axis, sorted by tag.
fn variation_settings(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let (mut spec, mut comp): (Vec<String>, Vec<(String, String)>) = (Vec::new(), Vec::new());
    for item in c.split(|t| matches!(t, [Token::Comma])) {
        let [t, n] = item else { return None };
        let (tag, (s, v)) = (tag(t)?, number(n, ctx, None)?);
        spec.push(format!("{tag} {s}"));
        comp.retain(|(k, _)| *k != tag);
        comp.push((tag, v));
    }
    comp.sort_by(|a, b| a.0.cmp(&b.0));
    let comp: Vec<String> = comp.into_iter().map(|(k, v)| format!("{k} {v}")).collect();
    Some(Val { spec: spec.join(", "), comp: comp.join(", ") })
}

/// `font-language-override`: `normal | <string>` of one to four ASCII characters, trailing
/// spaces dropped.
fn language_override(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["normal"]) {
        return same(w);
    }
    let [[Token::String(s)]] = c else { return None };
    (!s.is_empty() && s.len() <= 4 && s.bytes().all(|b| (0x20..=0x7e).contains(&b))).then_some(())?;
    same(quoted_string(s.trim_end_matches(' ')))
}

/// `font-palette`: `normal | light | dark | <dashed-ident> | <palette-mix()>`.
fn palette(c: &Comps<'_>, ctx: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    Some(Val { spec: palette_item(one, None)?, comp: palette_item(one, Some(ctx))? })
}

fn palette_item(one: &[Token], ctx: Option<&LengthCtx>) -> Option<String> {
    if let Some((name, args)) = comp_function(one) {
        name.eq_ignore_ascii_case("palette-mix").then_some(())?;
        return crate::color_serialize::serialize_mix("palette-mix", args, ctx, &|t| palette_item(t, ctx));
    }
    let w = comp_ident(one)?;
    match w.to_ascii_lowercase().as_str() {
        k @ ("normal" | "light" | "dark") => Some(k.to_owned()),
        _ => w.starts_with("--").then(|| w.to_owned()),
    }
}

const GENERIC_FAMILIES: [&str; 13] = ["serif", "sans-serif", "cursive", "fantasy", "monospace", "system-ui",
    "math", "ui-serif", "ui-sans-serif", "ui-monospace", "ui-rounded", "emoji", "fangsong"];

pub fn is_generic(word: &str) -> bool {
    GENERIC_FAMILIES.iter().any(|g| word.eq_ignore_ascii_case(g))
}

/// A family name as CSS text (CSS Fonts 4 §3.1): bare when its words are identifiers that
/// read back as the same name, quoted otherwise. `quoted` names were written as strings, so
/// one that spells a keyword stays a string.
pub(crate) fn family_name(name: &str, quoted: bool) -> String {
    let identifier = |w: &str| {
        let mut chars = w.strip_prefix('-').unwrap_or(w).chars();
        chars.next().is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '-') || !c.is_ascii())
            && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '-') || !c.is_ascii())
    };
    let words: Vec<&str> = name.split(' ').collect();
    let keyword = words.len() == 1 && (is_css_wide(name) || name.eq_ignore_ascii_case("default") || quoted && is_generic(name));
    if !keyword && words.iter().all(|w| identifier(w)) {
        name.to_owned()
    } else {
        quoted_string(name)
    }
}

/// The specified `font-family` list: generic keywords in lowercase, names as `family_name`.
pub(crate) fn serialize_family_list(toks: &[Token]) -> Option<String> {
    let families = crate::shorthand::parse_font_family(toks)?;
    let out: Vec<String> = comma_items(toks).zip(families.iter()).map(|(part, name)| match trim(part) {
        [Token::String(_)] => family_name(crate::font_face::unscoped_font_family(name), true),
        [Token::Ident(word)] if is_generic(word) => word.to_ascii_lowercase(),
        _ => family_name(name, false),
    }).collect();
    Some(out.join(", "))
}

/// The computed `font-family` list.
pub(crate) fn computed_family(i: &crate::style::InheritedStyle) -> String {
    i.font_family.iter().map(|family| {
        let name = crate::font_face::unscoped_font_family(family);
        // A scoped name that spells a generic keyword was written as a string.
        family_name(name, name.len() != family.len() && is_generic(name))
    }).collect::<Vec<_>>().join(", ")
}

/// The specified `font-style`: a literal `oblique 0deg` is `normal`.
pub(crate) fn serialize_style(toks: &[Token]) -> Option<String> {
    match split_components(toks)[..] {
        [word, [Token::Dimension { value, .. }]] if *value == 0.0 => {
            comp_ident(word).is_some_and(|w| w.eq_ignore_ascii_case("oblique")).then(|| "normal".to_owned())
        }
        _ => None,
    }
}

/// The longhands of `font`, `font-variant` and `font-synthesis`.
pub(crate) fn longhands(name: &str) -> Option<&'static [PropId]> {
    Some(match name {
        "font" => &FONT,
        "font-variant" => &VARIANT,
        "font-synthesis" => &SYNTHESIS,
        _ => return None,
    })
}

/// `font-variant`: `normal | none | [ <ligatures> || <caps> || <alternates> || <numeric> ||
/// <east-asian> || <position> || <emoji> ]`, each part going to its longhand (`none` sets the
/// ligatures).
fn expand_variant(c: &Comps<'_>) -> Option<Vec<Vec<Token>>> {
    let mut parts: [Vec<&[Token]>; 7] = Default::default();
    match one_of(c, &["normal", "none"]).as_deref() {
        Some("none") => return Some(VARIANT.iter().enumerate().map(|(i, _)| ident_tok(if i == 0 { "none" } else { "normal" })).collect()),
        Some(_) => return Some(VARIANT.iter().map(|_| ident_tok("normal")).collect()),
        None => {}
    }
    let in_groups = |w: &str, groups: &[&[&str]]| groups.iter().any(|g| g.contains(&w));
    for one in c {
        let slot = match comp_ident(one).map(str::to_ascii_lowercase) {
            Some(w) if in_groups(&w, &LIGATURES) => 0,
            Some(w) if CAPS.contains(&w.as_str()) => 1,
            Some(w) if w == "historical-forms" => 2,
            Some(w) if in_groups(&w, &NUMERIC) => 3,
            Some(w) if in_groups(&w, &EAST_ASIAN) => 4,
            Some(w) if w == "sub" || w == "super" => 5,
            Some(w) if ["text", "emoji", "unicode"].contains(&w.as_str()) => 6,
            Some(_) => return None,
            None => 2,
        };
        parts[slot].push(one);
    }
    let ctx = LengthCtx::default();
    VARIANT
        .iter()
        .zip(parts)
        .map(|(id, part)| {
            if part.is_empty() {
                return Some(ident_tok("normal"));
            }
            let d = crate::props_ext::def(*id)?;
            let toks: Vec<Token> = part.join(&Token::Whitespace);
            crate::props_ext::parse(d, &toks, &ctx)?;
            Some(toks)
        })
        .collect()
}

/// `font-synthesis`: `none | [ weight || [ style | oblique-only ] || small-caps || position ]`.
fn expand_synthesis(c: &Comps<'_>) -> Option<Vec<Vec<Token>>> {
    if one_of(c, &["none"]).is_some() {
        return Some(SYNTHESIS.iter().map(|_| ident_tok("none")).collect());
    }
    let groups: [&[&str]; 4] = [&["weight"], &["style", "oblique-only"], &["small-caps"], &["position"]];
    c.first()?;
    let picked = any_order(c, &groups)?;
    Some(picked.into_iter().map(|value| ident_tok(match value {
        Some("oblique-only") => "oblique-only",
        Some(_) => "auto",
        None => "none",
    })).collect())
}

/// `font`: `[ [ <'font-style'> || <font-variant-css2> || <'font-weight'> || <font-width-css3> ]?
/// <'font-size'> [ / <'line-height'> ]? <'font-family'># ] | <system-family-name>`; the
/// reset-only longhands go back to their initial values.
fn expand_font(c: &Comps<'_>) -> Option<Vec<Vec<Token>>> {
    let ctx = LengthCtx::default();
    // style, variant, weight, width: each at most once, `normal` filling any of them.
    let mut pre: [Option<&[Token]>; 4] = [None; 4];
    let mut angle = None;
    let (mut i, mut taken) = (0, 0);
    while i < c.len() && taken < 4 {
        let one = c[i];
        let slot = match comp_ident(one).map(str::to_ascii_lowercase).as_deref() {
            Some("normal") => None,
            Some("italic" | "oblique") => Some(0),
            Some("small-caps") => Some(1),
            Some("bold" | "bolder" | "lighter") => Some(2),
            Some(w) if WIDTHS.iter().any(|(k, _)| *k == w) => Some(3),
            // A number is a weight only in `1..=1000`: a unitless `0` begins the required size.
            None if matches!(one, [Token::Number { value, .. }] if (1.0..=1000.0).contains(value)) => Some(2),
            None if matches!(one, [Token::Function(_), ..]) && crate::calc::parse_number(one, &ctx).is_some() => Some(2),
            _ => break,
        };
        if let Some(s) = slot {
            pre[s].is_none().then_some(())?;
            pre[s] = Some(one);
        }
        i += 1;
        taken += 1;
        // `oblique <angle>?`: the angle belongs to the style just before it.
        if slot == Some(0) && comp_ident(one).is_some_and(|w| w.eq_ignore_ascii_case("oblique")) {
            if let Some(&next) = c.get(i) {
                if let Some(degrees) = crate::values::parse_angle(next) {
                    let literal = matches!(next, [Token::Dimension { .. }]);
                    (!literal || (-90.0..=90.0).contains(&degrees)).then_some(())?;
                    // A unitless zero is the required size, not an angle.
                    if !matches!(next, [Token::Number { .. }]) {
                        angle = Some(next);
                        i += 1;
                    }
                }
            }
        }
    }
    let size = *c.get(i)?;
    i += 1;
    let mut line_height = None;
    if let Some([Token::Delim('/')]) = c.get(i) {
        line_height = Some(*c.get(i + 1)?);
        i += 2;
    }
    let mut family: Vec<Token> = Vec::new();
    for part in &c[i..] {
        if !matches!(part, [Token::Comma]) && !matches!(family.last(), None | Some(Token::Comma)) {
            family.push(Token::Whitespace);
        }
        family.extend(part.iter().cloned());
    }
    // The family list must parse as one: a lone `initial` there is a reserved name, not the keyword.
    if crate::shorthand::parse_font_family(&family).is_none() || crate::props_ext::def(P::FontWidth).and_then(|d| pre[3].map(|w| crate::props_ext::parse(d, w, &ctx))).is_some_and(|v| v.is_none()) {
        return None;
    }
    let or_normal = |v: Option<&[Token]>| v.map_or_else(|| ident_tok("normal"), <[Token]>::to_vec);
    let mut style = or_normal(pre[0]);
    if let Some(angle) = angle {
        style.push(Token::Whitespace);
        style.extend_from_slice(angle);
    }
    let mut out = vec![style, or_normal(pre[1]), or_normal(pre[2]), or_normal(pre[3]), size.to_vec(),
        or_normal(line_height), family];
    out.extend(FONT_RESETS.iter().map(|k| ident_tok(k)));
    Some(out)
}

pub(crate) fn system_font(value: &[Token]) -> Option<&'static str> {
    let word = comp_ident(value)?;
    ["caption", "icon", "menu", "message-box", "small-caption", "status-bar"].into_iter()
        .find(|name| name.eq_ignore_ascii_case(word))
}

/// Expands `font`, `font-variant` or `font-synthesis`; `None` for any other name.
pub(crate) fn expand(name: &str, value: &[Token], out: &mut Vec<(PropId, Vec<Token>)>) -> Option<bool> {
    let ids = longhands(name)?;
    if name == "font" {
        if let Some(role) = system_font(trim(value)) {
            // Resolve system roles to the platform UI family. Reset all the
            // remaining descriptors so the surrounding text cannot leak in.
            out.extend(ids.iter().map(|&id| (id, ident_tok(match id {
                P::FontFamily => "system-ui",
                P::FontSize if role == "small-caption" => "small",
                _ => "initial",
            }))));
            return Some(true);
        }
    }
    let comps = split_components(value);
    let values = match name {
        "font" => expand_font(&comps),
        "font-variant" => expand_variant(&comps),
        _ => expand_synthesis(&comps),
    };
    let Some(values) = values.filter(|v| v.len() == ids.len()) else { return Some(false) };
    out.extend(ids.iter().copied().zip(values));
    Some(true)
}

/// `font-variant` from its longhands' serializations (`VARIANT` order).
fn format_variant(v: &[String]) -> String {
    if v.iter().any(|s| is_css_wide(s)) {
        return String::new();
    }
    let rest_normal = v[1..].iter().all(|s| s == "normal");
    match v[0].as_str() {
        "none" if rest_normal => "none".to_owned(),
        "none" => String::new(),
        _ if rest_normal && v[0] == "normal" => "normal".to_owned(),
        _ => v.iter().filter(|s| *s != "normal").cloned().collect::<Vec<_>>().join(" "),
    }
}

/// `font-synthesis` from its longhands' serializations (`SYNTHESIS` order).
fn format_synthesis(v: &[String]) -> String {
    let [w, s, sc, p] = v else { return String::new() };
    let mut out = Vec::new();
    for (value, auto) in [(w, "weight"), (s, "style"), (sc, "small-caps"), (p, "position")] {
        match value.as_str() {
            "auto" => out.push(auto),
            "oblique-only" if auto == "style" => out.push("oblique-only"),
            "none" => {}
            _ => return String::new(),
        }
    }
    if out.is_empty() { "none".to_owned() } else { out.join(" ") }
}

/// `font` from its longhands' serializations (`FONT` order), or empty when they cannot be
/// written as `font`: a reset-only longhand off its initial value, a `font-variant-caps` other
/// than `small-caps`, or a `font-width` that is not a keyword.
fn format_font(v: &[String], computed: bool) -> String {
    let [style, caps, weight, width, size, line_height, family, resets @ ..] = v else { return String::new() };
    if v.iter().any(|s| is_css_wide(s)) || resets != FONT_RESETS || !matches!(caps.as_str(), "normal" | "small-caps") {
        return String::new();
    }
    // A percentage, `calc()` or not, that a keyword names is written as that keyword.
    let named = |p: &str| width == p || width.strip_prefix("calc(").and_then(|w| w.strip_suffix(')')) == Some(p);
    let Some(&(width, _)) = WIDTHS.iter().find(|(k, p)| width == k || named(p)) else { return String::new() };
    let default_weight = if computed { "400" } else { "normal" };
    let mut out: Vec<&str> = [(style.as_str(), "normal"), (caps, "normal"), (weight, default_weight), (width, "normal")]
        .into_iter()
        .filter(|(v, default)| v != default)
        .map(|(v, _)| v)
        .collect();
    let size_lh = if line_height == "normal" { size.clone() } else { format!("{size} / {line_height}") };
    out.push(&size_lh);
    out.push(family);
    out.join(" ")
}

/// A font shorthand from its longhands' serializations, in `longhands` order.
pub(crate) fn format(name: &str, values: &[String], computed: bool) -> Option<String> {
    (values.len() == longhands(name)?.len()).then_some(())?;
    Some(match name {
        "font" => format_font(values, computed),
        "font-variant" => format_variant(values),
        _ => format_synthesis(values),
    })
}

/// The specified serialization of `font`, `font-variant` or `font-synthesis`.
pub(crate) fn serialize_specified(name: &str, toks: &[Token]) -> Option<String> {
    if name == "font" {
        if let Some(role) = system_font(trim(toks)) { return Some(role.into()); }
    }
    let mut out = Vec::new();
    expand(name, toks, &mut out)?.then_some(())?;
    let values: Vec<String> = out
        .iter()
        .map(|(id, v)| {
            crate::cssom_specified::serialize_specified_property(id.name(), v).unwrap_or_else(|| serialize(v).trim().to_owned())
        })
        .collect();
    format(name, &values, false)
}

/// The computed serialization of `font-variant` or `font-synthesis` (`font` reads the core
/// longhands too, see `cssom_serialize`).
pub(crate) fn serialize_computed(b: &crate::style::BoxStyle, i: &crate::style::InheritedStyle, name: &str) -> Option<String> {
    (name != "font").then_some(())?;
    let values: Vec<String> = longhands(name)?.iter().map(|id| crate::props_ext::computed_str(b, i, *id).to_owned()).collect();
    format(name, &values, true)
}

/// The computed `font` from the core longhands' computed text and the extended ones' stored values.
pub(crate) fn computed_font(core: [String; 5], i: &crate::style::InheritedStyle, b: &crate::style::BoxStyle) -> String {
    let [style, weight, size, line_height, family] = core;
    let ext = |id| crate::props_ext::computed_str(b, i, id).to_owned();
    let mut values = vec![style, ext(P::FontVariantCaps), weight, ext(P::FontWidth), size, line_height, family];
    values.extend(FONT[7..].iter().map(|id| ext(*id)));
    format_font(&values, true)
}

/// Parses `v` as a font longhand's value and returns its specified serialization (for tests).
#[cfg(test)]
fn spec(name: &str, v: &str) -> String {
    crate::cssom::get_inline_property(&format!("{name}: {v}"), name)
}

#[cfg(test)]
mod tests {
    use super::spec;
    use crate::ua::tests::{read, El};

    #[test]
    fn font_longhands_parse_and_serialize_canonically() {
        for (name, v, want) in [
            ("font-variant-ligatures", "no-contextual common-ligatures", "common-ligatures no-contextual"),
            ("font-variant-numeric", "slashed-zero lining-nums", "lining-nums slashed-zero"),
            ("font-variant-east-asian", "full-width traditional", "traditional full-width"),
            ("font-variant-alternates", "annotation(a) styleset(x, y) historical-forms", "historical-forms styleset(x, y) annotation(a)"),
            ("font-width", "calc(100% + 100%)", "calc(200%)"),
            ("font-stretch", "condensed", "condensed"),
            ("font-size-adjust", "ex-height calc(0.5)", "calc(0.5)"),
            ("font-variation-settings", "'wght' 1e3, 'slnt' -450.0e-1", "\"wght\" 1000, \"slnt\" -45"),
            ("font-language-override", "\" en \"", "\" en\""),
            ("font-synthesis", "position weight small-caps style", "weight style small-caps position"),
            ("font-variant", "none", "none"),
            ("font-variant", "small-caps ordinal", "small-caps ordinal"),
            ("font-palette", "palette-mix(in oklab, 30% --foo, normal)", "palette-mix(--foo 30%, normal 70%)"),
            ("font-palette", "palette-mix(in hsl shorter hue, dark 50%, light, --foo)", "palette-mix(in hsl, dark 50%, light 25%, --foo 25%)"),
            ("font", "normal normal normal italic 10px/normal Menu", "italic 10px Menu"),
            ("font", "condensed bold small-caps xx-large/1.2 serif", "small-caps bold condensed xx-large / 1.2 serif"),
            ("font", "oblique -45deg 500 24px serif", "oblique -45deg 500 24px serif"),
            ("font", "calc(200 + 300) oblique 30deg 24px serif", "oblique 30deg calc(200 + 300) 24px serif"),
        ] {
            assert_eq!(spec(name, v), want, "{name}: {v}");
        }
        for (name, v) in [("font-variant-alternates", "swash(a, b)"), ("font-language-override", "\"ENG  \""),
            ("font-size-adjust", "-1"), ("font-variation-settings", "\"wgt\" 1"), ("font-palette", "A"), ("font-palette", "palette-mix(in oklab, dark 150%, light)"),
            ("font-palette", "palette-mix(in oklch shorter, dark, light)"),
            ("font", "italic italic 10px serif"), ("font", "oblique 100deg 10px serif"), ("font-variant", "normal small-caps")] {
            assert_eq!(spec(name, v), "", "{name}: {v}");
        }
        for (width, font) in [("50%", "ultra-condensed 16px serif"), ("calc(125%)", "expanded 16px serif"), ("101%", "")] {
            let css = format!("font: 16px serif; font-stretch: {width}");
            assert_eq!(crate::cssom::get_inline_property(&css, "font"), font, "{width}");
        }
        let both = "font: 16px serif; font-variant: all-small-caps";
        assert_eq!(crate::cssom::get_inline_property(both, "font"), "");
        let both = "font: 16px serif; font-family: sans-serif";
        assert_eq!(crate::cssom::get_inline_property(both, "font"), "16px sans-serif");
    }

    #[test]
    fn system_font_sets_every_longhand_without_exposing_specified_components() {
        use crate::cssom::{declared_longhands, get_inline_property};
        let css = "font: Menu";
        assert_eq!(declared_longhands(css), declared_longhands("font: initial"));
        assert_eq!(get_inline_property(css, "font"), "menu");
        assert_eq!(get_inline_property(css, "font-family"), "");
        let reset = "font-variant-numeric: tabular-nums; font-variant: tabular-nums; font: menu";
        assert_eq!(crate::parse_inline_style(reset).len(), 1);
        assert_eq!(get_inline_property(reset, "font-variant"), "normal");
        assert_eq!(get_inline_property("font-weight: bold !important; font: menu", "font-weight"), "bold");
        assert_eq!(get_inline_property("font: menu; font-variant-numeric: tabular-nums", "font-variant"), "tabular-nums");
        assert_eq!(get_inline_property("font: menu; font-weight: bold", "font"), "");
        let engine = crate::StyleEngine::new();
        let decls = crate::parse_inline_style("font: italic 700 40px serif; font: menu");
        let style = engine.compute_style(El("div"), None, &decls, Default::default());
        assert_eq!(read(&style, "font-family"), "system-ui");
        assert_eq!(read(&style, "font-weight"), "400");
        assert_eq!(read(&style, "font-style"), "normal");
        let from = engine.compute_style(El("div"), None, &crate::parse_inline_style("font: italic 100 small-caps ultra-expanded 100px / 100px serif"), Default::default());
        let mut out = style.clone();
        for (t, want) in [(0.3, "small-caps"), (0.5, "normal")] {
            crate::anim::interpolate_property(crate::PropId::FontVariantCaps, &from, &style, t, &mut out);
            assert_eq!(read(&out, "font-variant"), want);
        }
    }

    #[test]
    fn palette_weights_resolve_and_whole_palettes_interpolate() {
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let start = style("font-palette: light");
        let end = style("font-palette: palette-mix(--a calc(sign(1rem - 1px) * 10%), dark)");
        assert_eq!(read(&end, "font-palette"), "palette-mix(--a 10%, dark 90%)");
        let mut out = start.clone();
        for (t, want) in [(-0.2, "light"), (0.3, "palette-mix(light 70%, palette-mix(--a 10%, dark 90%) 30%)"),
            (0.5, "palette-mix(light, palette-mix(--a 10%, dark 90%))"), (1.2, "palette-mix(--a 10%, dark 90%)")] {
            crate::anim::interpolate_property(crate::PropId::FontPalette, &start, &end, t, &mut out);
            assert_eq!(read(&out, "font-palette"), want);
        }
    }

    #[test]
    fn font_longhands_compute_inherit_and_shape_the_font_shorthand() {
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("div"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("font: italic small-caps bold expanded 20px/30px serif");
        assert_eq!(read(&s, "font-width"), "125%");
        assert_eq!(read(&s, "font-stretch"), "125%");
        assert_eq!(read(&s, "font"), "italic small-caps 700 expanded 20px / 30px serif");
        let s = style("font: 16px serif; font-variation-settings: 'wght' 100, 'wdth' 200, 'wght' 300; font-kerning: none");
        assert_eq!(read(&s, "font-variation-settings"), "\"wdth\" 200, \"wght\" 300");
        assert_eq!(read(&s, "font"), "");
        let child = engine.compute_style(El("span"), Some(&s), &[], Default::default());
        assert_eq!(read(&child, "font-kerning"), "none");
        assert_eq!(read(&style("font-synthesis: style"), "font-synthesis"), "style");
        assert_eq!(read(&style("font-palette: palette-mix(in srgb, dark calc(50%), light)"), "font-palette"), "palette-mix(in srgb, dark, light)");
        assert_eq!(read(&style("font-size-adjust: cap-height calc(-0.5)"), "font-size-adjust"), "cap-height 0");
        for (v, valid) in [("16px initial", false), ("16px inherit, serif", false), ("16px simple initial", true), ("16px serif, default bongo", true)] {
            assert_eq!(crate::cssom::validate_declaration("font", v).is_some(), valid, "font: {v}");
        }
    }
}
