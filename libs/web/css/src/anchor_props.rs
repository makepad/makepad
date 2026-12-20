#![forbid(unsafe_code)]
//! CSS Anchor Positioning 1 longhands (`anchor-name`, `anchor-scope`,
//! `position-anchor`, `position-area`, `position-try-order`,
//! `position-try-fallbacks`, `position-visibility`) and the `position-try`
//! shorthand. They are declared in a `props_ext` table, so an element that
//! never sets them pays nothing.

use crate::anchor_fn::dashed;
use crate::prop_id::PropId;
use crate::props_ext::{one_of, same, words, Comps, Def, Val};
use crate::tokenizer::Token;
use crate::values::{split_components, LengthCtx};

pub(crate) static DEFS: &[Def] = &[
    Def::new(PropId::AnchorName, "none", anchor_name),
    Def::new(PropId::AnchorScope, "none", anchor_scope),
    Def::new(PropId::PositionAnchor, "normal", position_anchor),
    Def::new(PropId::PositionArea, "none", position_area),
    Def::new(PropId::PositionTryOrder, "normal", position_try_order),
    Def::new(PropId::PositionTryFallbacks, "none", position_try_fallbacks),
    Def::new(PropId::PositionVisibility, "anchor-visible", position_visibility),
];

/// `<dashed-ident>#`, joined as `a, b`.
fn dashed_list(c: &Comps<'_>) -> Option<String> {
    let names: Vec<String> = c
        .split(|t| matches!(t, [Token::Comma]))
        .map(|group| match group {
            [one] => dashed(one),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some(names.join(", "))
}

fn anchor_name(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["none"]).or_else(|| dashed_list(c))?)
}

fn anchor_scope(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["none", "all"]).or_else(|| dashed_list(c))?)
}

fn position_anchor(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    let [one] = c else { return None };
    same(one_of(c, &["normal", "none", "auto", "match-parent"]).or_else(|| dashed(one))?)
}

fn position_try_order(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    same(one_of(c, &["normal", "most-width", "most-height", "most-block-size", "most-inline-size"])?)
}

fn position_visibility(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["always"]) {
        return same(w);
    }
    let order = ["anchor-valid", "anchor-visible", "no-overflow"];
    let mut seen = [false; 3];
    for w in words(c)? {
        let i = order.iter().position(|k| *k == w)?;
        if std::mem::replace(&mut seen[i], true) {
            return None;
        }
    }
    let picked: Vec<&str> = order.iter().zip(seen).filter(|(_, s)| *s).map(|(k, _)| *k).collect();
    (!picked.is_empty()).then(|| same(picked.join(" ")))?
}

/// The axis a `position-area` keyword names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Axis {
    X,
    Y,
    Block,
    Inline,
    SelfBlock,
    SelfInline,
    /// `start`/`end` family: block in the first slot, inline in the second.
    Either,
    SelfEither,
    /// `center` and `span-all` fit either axis.
    Any,
}

fn area_axis(w: &str) -> Option<Axis> {
    let core = w.strip_prefix("span-").unwrap_or(w);
    Some(match core {
        "all" if w == "span-all" => Axis::Any,
        "center" if w == "center" => Axis::Any,
        "left" | "right" | "x-start" | "x-end" | "self-x-start" | "self-x-end" => Axis::X,
        "top" | "bottom" | "y-start" | "y-end" | "self-y-start" | "self-y-end" => Axis::Y,
        "block-start" | "block-end" => Axis::Block,
        "inline-start" | "inline-end" => Axis::Inline,
        "self-block-start" | "self-block-end" => Axis::SelfBlock,
        "self-inline-start" | "self-inline-end" => Axis::SelfInline,
        "start" | "end" => Axis::Either,
        "self-start" | "self-end" => Axis::SelfEither,
        _ => return None,
    })
}

/// The slot (0: horizontal or block, 1: vertical or inline) an axis fixes.
fn slot(a: Axis) -> Option<usize> {
    match a {
        Axis::X | Axis::Block | Axis::SelfBlock => Some(0),
        Axis::Y | Axis::Inline | Axis::SelfInline => Some(1),
        _ => None,
    }
}

/// The partner a slotted axis takes in the other slot.
fn partner(a: Axis) -> Axis {
    match a {
        Axis::X => Axis::Y,
        Axis::Y => Axis::X,
        Axis::Block => Axis::Inline,
        Axis::Inline => Axis::Block,
        Axis::SelfBlock => Axis::SelfInline,
        Axis::SelfInline => Axis::SelfBlock,
        other => other,
    }
}

/// `position-area` keywords in canonical slot order, without the implied `span-all`.
fn area_specified(ws: &[String]) -> Option<Vec<String>> {
    match ws {
        [one] => {
            area_axis(one)?;
            Some(vec![one.clone()])
        }
        [a, b] => {
            let (xa, xb) = (area_axis(a)?, area_axis(b)?);
            if a == b {
                return matches!(xa, Axis::Any | Axis::Either | Axis::SelfEither).then(|| vec![a.clone()]);
            }
            let ordered = match (slot(xa), slot(xb)) {
                (Some(sa), Some(sb)) if sa != sb && partner(xa) == xb => {
                    if sa == 0 { [a, b] } else { [b, a] }
                }
                (Some(sa), None) if xb == Axis::Any => if sa == 0 { [a, b] } else { [b, a] },
                (None, Some(sb)) if xa == Axis::Any => if sb == 0 { [b, a] } else { [a, b] },
                (None, None) if xa == xb || xa == Axis::Any || xb == Axis::Any => [a, b],
                _ => return None,
            };
            let sloted = |w: &String| area_axis(w).and_then(slot).is_some();
            let out: Vec<String> = match ordered {
                [k, s] if s == "span-all" && sloted(k) => vec![k.clone()],
                [s, k] if s == "span-all" && sloted(k) => vec![k.clone()],
                [k, s] => vec![k.clone(), s.clone()],
            };
            Some(out)
        }
        _ => None,
    }
}

/// The short (`start`) form of a long logical keyword (`block-start`).
fn short_logical(w: &str) -> String {
    for axis in ["block-", "inline-"] {
        if let Some(i) = w.find(axis) {
            return format!("{}{}", &w[..i], &w[i + axis.len()..]);
        }
    }
    w.to_owned()
}

/// The long form of an ambiguous keyword in `axis` (`span-self-start` → `span-self-block-start`).
fn long_logical(w: &str, axis: &str) -> String {
    let edge = if w.ends_with("start") { "start" } else { "end" };
    format!("{}{axis}-{edge}", &w[..w.len() - edge.len()])
}

/// CSS Anchor Positioning 1 §3.1.1: the computed `position-area` keeps
/// logical keywords in their short form when both axes are given, and an
/// ambiguous keyword paired with `span-all` names its axis.
fn area_computed(spec: &[String]) -> String {
    match spec {
        [a, b] => {
            let (xa, xb) = (area_axis(a), area_axis(b));
            let logical = |x: Option<Axis>| matches!(x, Some(Axis::Block | Axis::Inline | Axis::SelfBlock | Axis::SelfInline));
            let either = |x: Option<Axis>| matches!(x, Some(Axis::Either | Axis::SelfEither));
            if either(xa) && b == "span-all" {
                return long_logical(a, "block");
            }
            if either(xb) && a == "span-all" {
                return long_logical(b, "inline");
            }
            if logical(xa) || logical(xb) {
                let (sa, sb) = (short_logical(a), short_logical(b));
                return if sa == sb { sa } else { format!("{sa} {sb}") };
            }
            format!("{a} {b}")
        }
        _ => spec.join(" "),
    }
}

fn position_area(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let spec = area_specified(&words(c)?)?;
    Some(Val { spec: spec.join(" "), comp: area_computed(&spec) })
}

/// One `position-try-fallbacks` entry: `[<dashed-ident> || <try-tactic>] | <position-area>`.
fn try_fallback(group: &Comps<'_>) -> Option<String> {
    let tactics = ["flip-block", "flip-inline", "flip-start", "flip-x", "flip-y"];
    let mut name = None;
    let mut picked: Vec<&str> = Vec::new();
    for (i, c) in group.iter().enumerate() {
        if let Some(d) = dashed(c) {
            // The name comes before or after the whole tactic list, once.
            if name.is_some() || (i != 0 && i + 1 != group.len()) {
                return None;
            }
            name = Some(d);
            continue;
        }
        let w = crate::values::comp_ident(c)?.to_ascii_lowercase();
        let Some(t) = tactics.iter().find(|t| **t == w) else {
            return (name.is_none() && picked.is_empty()).then(|| area_specified(&words(group)?).map(|s| s.join(" ")))?;
        };
        if picked.contains(t) {
            return None;
        }
        picked.push(t);
    }
    let mut out: Vec<String> = name.into_iter().collect();
    out.extend(picked.iter().map(|t| (*t).to_owned()));
    (!out.is_empty()).then(|| out.join(" "))
}

/// CSS Anchor Positioning 2, the `anchored()` fallback feature.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FallbackFeature {
    Applied,
    None,
    Option(String),
    Area([String; 2]),
}

impl FallbackFeature {
    pub(crate) fn parse(t: &[Token]) -> Option<Self> {
        let [Token::Ident(name), rest @ ..] = crate::parser::trim_ws(t) else { return None };
        if !name.eq_ignore_ascii_case("fallback") { return None; }
        let rest = crate::parser::trim_ws(rest);
        if rest.is_empty() { return Some(Self::Applied); }
        let [Token::Colon, value @ ..] = rest else { return None };
        let group = split_components(value);
        if one_of(&group, &["none"]).is_some() { return Some(Self::None); }
        if let Some(area) = Self::area(&words(&group)?, "any") { return Some(Self::Area(area)); }
        try_fallback(&group).map(Self::Option)
    }

    fn area(ws: &[String], implicit: &str) -> Option<[String; 2]> {
        let axis = |s: &str| if s == "any" { Some(Axis::Any) } else { area_axis(s) };
        match ws {
            [one] => Some(match slot(axis(one)?) {
                Some(0) => [one.clone(), implicit.into()],
                Some(_) => [implicit.into(), one.clone()],
                None => [one.clone(), one.clone()],
            }),
            [a, b] => {
                let (x, y) = (axis(a)?, axis(b)?);
                if x != Axis::Any && y != Axis::Any { area_specified(ws)?; }
                Some(if slot(x) == Some(1) || slot(y) == Some(0) { [b.clone(), a.clone()] } else { [a.clone(), b.clone()] })
            }
            _ => None,
        }
    }

    pub(crate) fn matches(&self, selected: Option<&str>) -> bool {
        match self {
            Self::Applied => selected.is_some(),
            Self::None => selected.is_none(),
            Self::Option(wanted) => selected == Some(wanted),
            Self::Area(wanted) => selected.is_some_and(|s| {
                let words = s.split_ascii_whitespace().map(str::to_owned).collect::<Vec<_>>();
                Self::area(&words, "span-all").is_some_and(|actual| {
                    wanted.iter().zip(actual).all(|(w, a)| w == "any" || *w == a)
                })
            }),
        }
    }
}

fn position_try_fallbacks(c: &Comps<'_>, _: &LengthCtx) -> Option<Val> {
    if let Some(w) = one_of(c, &["none"]) {
        return same(w);
    }
    let entries: Vec<String> = c.split(|t| matches!(t, [Token::Comma])).map(try_fallback).collect::<Option<_>>()?;
    same(entries.join(", "))
}

/// Expands `position-try: <'position-try-order'>? <'position-try-fallbacks'>`.
pub(crate) fn expand_position_try(comps: &[&[Token]], out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    let orders = ["normal", "most-width", "most-height", "most-block-size", "most-inline-size"];
    let (order, rest) = match comps.split_first() {
        Some((first, rest)) if !rest.is_empty() && crate::props_ext::one_of(&[first], &orders).is_some() => {
            (first.to_vec(), rest)
        }
        _ => (crate::shorthand::ident_tok("normal"), comps),
    };
    if rest.is_empty() || position_try_fallbacks(rest, &LengthCtx::default()).is_none() {
        return false;
    }
    out.push((PropId::PositionTryOrder, order));
    out.push((PropId::PositionTryFallbacks, rest.join(&Token::Whitespace)));
    true
}

/// `position-try` from its longhands: the order is left out when `normal`.
pub(crate) fn format_position_try(order: &str, fallbacks: &str) -> String {
    if order == "normal" { fallbacks.to_owned() } else { format!("{order} {fallbacks}") }
}

/// Canonical specified `position-try`.
pub(crate) fn serialize_position_try(toks: &[Token]) -> Option<String> {
    let comps = split_components(toks);
    let mut out = Vec::new();
    expand_position_try(&comps, &mut out).then_some(())?;
    let ctx = LengthCtx::default();
    let order = position_try_order(&split_components(&out[0].1), &ctx)?.spec;
    let fallbacks = position_try_fallbacks(&split_components(&out[1].1), &ctx)?.spec;
    Some(format_position_try(&order, &fallbacks))
}

#[cfg(test)]
mod tests {
    use crate::tokenizer::tokenize;

    fn val(name: &str, v: &str) -> Option<(String, String)> {
        let id = crate::prop_id::PropId::from_name(name).expect("known property");
        let d = crate::props_ext::def(id).expect("extended property");
        crate::props_ext::parse(d, &tokenize(v), &Default::default()).map(|v| (v.spec, v.comp))
    }

    #[test]
    fn position_area_orders_axes_and_computes_short_logical_forms() {
        let ok = |v: &str, spec: &str, comp: &str| {
            assert_eq!(val("position-area", v), Some((spec.to_owned(), comp.to_owned())), "{v}");
        };
        ok("top left", "left top", "left top");
        ok("center span-y-end", "center span-y-end", "center span-y-end");
        ok("span-y-end center", "center span-y-end", "center span-y-end");
        ok("left span-all", "left", "left");
        ok("inline-end block-start", "block-start inline-end", "start end");
        ok("span-block-end span-inline-end", "span-block-end span-inline-end", "span-end");
        ok("center inline-start", "center inline-start", "center start");
        ok("start span-all", "start span-all", "block-start");
        ok("span-all span-self-end", "span-all span-self-end", "span-self-inline-end");
        ok("start start", "start", "start");
        ok("center center", "center", "center");
        for bad in ["left left", "left inline-start", "start self-end", "none none", "top left top", "block-start top"] {
            assert!(val("position-area", bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn anchor_names_visibility_and_try_lists() {
        assert_eq!(val("anchor-name", "--a, --b").map(|v| v.0).as_deref(), Some("--a, --b"));
        assert!(val("anchor-name", "--a --b").is_none() && val("anchor-scope", "a, b").is_none());
        assert_eq!(val("position-anchor", "--foo").map(|v| v.0).as_deref(), Some("--foo"));
        assert_eq!(val("position-visibility", "no-overflow anchor-valid").map(|v| v.0).as_deref(), Some("anchor-valid no-overflow"));
        assert!(val("position-visibility", "always no-overflow").is_none());
        let fb = |v: &str| val("position-try-fallbacks", v).map(|v| v.0);
        assert_eq!(fb("flip-inline flip-start --foo").as_deref(), Some("--foo flip-inline flip-start"));
        assert_eq!(fb("--foo, top left").as_deref(), Some("--foo, left top"));
        for bad in ["--bar flip-block --foo", "flip-inline --bar flip-block", "--foo left", "none, flip-x", "flip-y flip-y"] {
            assert!(fb(bad).is_none(), "{bad}");
        }
        let ser = |v: &str| super::serialize_position_try(&tokenize(v));
        assert_eq!(ser("normal --foo").as_deref(), Some("--foo"));
        assert_eq!(ser("most-width flip-y flip-x, --foo").as_deref(), Some("most-width flip-y flip-x, --foo"));
        assert!(ser("none normal").is_none() && ser("most-height, flip-start").is_none());
    }
}
