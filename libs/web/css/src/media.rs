#![forbid(unsafe_code)]
//! Media queries (Media Queries 4) and the condition grammar shared with
//! `@supports`.

use crate::parser::trim_ws;
use crate::style::ViewportCtx;
use crate::tokenizer::{block_end, Token};
use crate::values::{unit_to_px, LengthCtx};

/// A boolean expression over leaves `L`: the shape shared by media
/// conditions and `@supports` conditions.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition<L> {
    Leaf(L),
    Not(Box<Condition<L>>),
    And(Vec<Condition<L>>),
    Or(Vec<Condition<L>>),
    /// Unparseable; makes the whole condition false.
    Invalid,
}

impl<L> Condition<L> {
    /// `None` when any part is invalid.
    pub fn eval(&self, leaf: &dyn Fn(&L) -> Option<bool>) -> Option<bool> {
        match self {
            Condition::Leaf(l) => leaf(l),
            Condition::Not(c) => c.eval(leaf).map(|v| !v),
            Condition::And(cs) => {
                let mut all = true;
                for c in cs {
                    all &= c.eval(leaf)?;
                }
                Some(all)
            }
            Condition::Or(cs) => {
                let mut any = false;
                for c in cs {
                    any |= c.eval(leaf)?;
                }
                Some(any)
            }
            Condition::Invalid => None,
        }
    }
}

/// What a condition leaf was written as.
enum LeafSource<'a> {
    Parens(&'a [Token]),
    Function,
}

fn parse_condition<L>(
    tokens: &[Token],
    leaf: &dyn Fn(LeafSource) -> Option<Condition<L>>,
) -> Condition<L> {
    let t = trim_ws(tokens);
    if let [Token::Ident(n), rest @ ..] = t {
        if n.eq_ignore_ascii_case("not") {
            return match parse_condition_term(rest, leaf) {
                Some((c, tail)) if trim_ws(tail).is_empty() => Condition::Not(Box::new(c)),
                _ => Condition::Invalid,
            };
        }
    }
    let Some((first, mut rest)) = parse_condition_term(t, leaf) else {
        return Condition::Invalid;
    };
    let mut terms = vec![first];
    let mut is_and: Option<bool> = None;
    loop {
        rest = trim_ws(rest);
        let [Token::Ident(op), tail @ ..] = rest else {
            break;
        };
        let and = if op.eq_ignore_ascii_case("and") {
            true
        } else if op.eq_ignore_ascii_case("or") {
            false
        } else {
            return Condition::Invalid;
        };
        if is_and.is_some_and(|prev| prev != and) {
            return Condition::Invalid;
        }
        is_and = Some(and);
        let Some((term, tail)) = parse_condition_term(tail, leaf) else {
            return Condition::Invalid;
        };
        terms.push(term);
        rest = tail;
    }
    if !rest.is_empty() {
        return Condition::Invalid;
    }
    match is_and {
        None => terms.pop().unwrap_or(Condition::Invalid),
        Some(true) => Condition::And(terms),
        Some(false) => Condition::Or(terms),
    }
}

/// Parses one parenthesised term (or function) and returns what follows it.
fn parse_condition_term<'a, L>(
    tokens: &'a [Token],
    leaf: &dyn Fn(LeafSource) -> Option<Condition<L>>,
) -> Option<(Condition<L>, &'a [Token])> {
    let t = trim_ws(tokens);
    let end = block_end(t, 0);
    let rest = &t[(end + 1).min(t.len())..];
    match t.first()? {
        Token::LeftParen => {
            let inner = trim_ws(&t[1..end]);
            let nested = match inner.first() {
                Some(Token::LeftParen) => true,
                Some(Token::Ident(n)) if n.eq_ignore_ascii_case("not") => {
                    !matches!(trim_ws(&inner[1..]).first(), Some(Token::Colon) | None)
                }
                _ => false,
            };
            let cond = if nested {
                parse_condition(inner, leaf)
            } else {
                leaf(LeafSource::Parens(inner)).unwrap_or(Condition::Invalid)
            };
            Some((cond, rest))
        }
        Token::Function(_) => {
            let cond = leaf(LeafSource::Function).unwrap_or(Condition::Invalid);
            Some((cond, rest))
        }
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaQueryList {
    /// Empty matches everything.
    pub queries: Vec<MediaQuery>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaQuery {
    pub negated: bool,
    pub media_type: MediaType,
    pub condition: Option<Condition<MediaFeature>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaType {
    All,
    Screen,
    Print,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCmp {
    /// `(name)`
    Bool,
    Eq,
    /// The feature is at least the value (`min-`, `>=`).
    Ge,
    /// The feature is at most the value (`max-`, `<=`).
    Le,
    Gt,
    Lt,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MediaValue {
    None,
    /// A length in CSS pixels.
    Length(f32),
    /// A length/number/ratio/resolution expression that depends on live viewport dimensions.
    Dynamic(Vec<Token>),
    Number(f32),
    Ratio(f32),
    /// A resolution in `dppx`.
    Resolution(f32),
    Ident(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaFeature {
    /// Lowercase, without a `min-` or `max-` prefix.
    pub name: String,
    pub cmp: MediaCmp,
    pub value: MediaValue,
}

pub fn parse_media_query_list(tokens: &[Token]) -> MediaQueryList {
    let mut queries = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let t = trim_ws(tokens);
    if t.is_empty() {
        return MediaQueryList::default();
    }
    while i <= t.len() {
        if i == t.len() || t[i] == Token::Comma {
            queries.push(parse_media_query(&t[start..i]));
            start = i + 1;
            i += 1;
        } else if t[i].is_open() {
            i = block_end(t, i) + 1;
        } else {
            i += 1;
        }
    }
    MediaQueryList { queries }
}

fn parse_media_query(tokens: &[Token]) -> MediaQuery {
    let invalid = MediaQuery {
        negated: false,
        media_type: MediaType::Unknown,
        condition: Some(Condition::Invalid),
    };
    let mut t = trim_ws(tokens);
    let mut negated = false;
    let mut media_type = MediaType::All;
    let mut has_type = false;
    if let [Token::Ident(first), rest @ ..] = t {
        let mut word = first;
        let mut tail = rest;
        let starts_condition = first.eq_ignore_ascii_case("not")
            && matches!(trim_ws(rest).first(), Some(Token::LeftParen));
        if !starts_condition {
            if first.eq_ignore_ascii_case("not") || first.eq_ignore_ascii_case("only") {
                negated = first.eq_ignore_ascii_case("not");
                match trim_ws(rest) {
                    [Token::Ident(w), r @ ..] => {
                        word = w;
                        tail = r;
                    }
                    _ => return invalid,
                }
            }
            media_type = match word.to_ascii_lowercase().as_str() {
                "all" => MediaType::All,
                "screen" => MediaType::Screen,
                "print" => MediaType::Print,
                _ => MediaType::Unknown,
            };
            has_type = true;
            t = trim_ws(tail);
        }
    }
    if has_type {
        match t {
            [] => return MediaQuery { negated, media_type, condition: None },
            [Token::Ident(and), rest @ ..] if and.eq_ignore_ascii_case("and") => t = rest,
            _ => return invalid,
        }
    }
    MediaQuery { negated, media_type, condition: Some(parse_feature_condition(t)) }
}

pub(crate) fn parse_feature_condition(tokens: &[Token]) -> Condition<MediaFeature> {
    feature_condition(tokens, false)
}

pub(crate) fn parse_container_condition(tokens: &[Token]) -> Condition<MediaFeature> {
    feature_condition(tokens, true)
}

fn feature_condition(tokens: &[Token], in_container: bool) -> Condition<MediaFeature> {
    parse_condition(tokens, &|src| match src {
        LeafSource::Parens(inner) => parse_media_range(inner, in_container),
        LeafSource::Function => None,
    })
}

pub(crate) fn has_viewport_unit(tokens: &[Token]) -> bool {
    const VP: [&str; 24] = [
        "vw", "vh", "vi", "vb", "vmin", "vmax",
        "svw", "svh", "svi", "svb", "svmin", "svmax",
        "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax",
        "dvw", "dvh", "dvi", "dvb", "dvmin", "dvmax",
    ];
    tokens.iter().any(|t| matches!(t, Token::Dimension { unit, .. } if VP.iter().any(|u| unit.eq_ignore_ascii_case(u))))
}

/// CSS Values 5 §8.1, §10: tree-counting and random functions need an element,
/// so a media feature value holding one is invalid (the query is unknown).
fn needs_element(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(n)
        if ["sibling-index", "sibling-count", "random", "random-item"].iter().any(|f| n.eq_ignore_ascii_case(f))))
}

fn eval_media_value(tokens: &[Token], ctx: &LengthCtx) -> Option<MediaValue> {
    if needs_element(tokens) { return None; }
    eval_value(tokens, ctx)
}

pub(crate) fn eval_value(tokens: &[Token], ctx: &LengthCtx) -> Option<MediaValue> {
    let comps = crate::values::split_components(trim_ws(tokens));
    match comps.as_slice() {
        [a, [Token::Delim('/')], b] => {
            let na = crate::calc::parse_number(a, ctx)?;
            let nb = crate::calc::parse_number(b, ctx)?;
            Some(MediaValue::Ratio(if nb != 0.0 { na / nb } else { f32::INFINITY }))
        }
        [one] => match *one {
            [Token::Number { value, .. }] => Some(MediaValue::Number(*value)),
            [Token::Dimension { value, unit, .. }] => match unit.to_ascii_lowercase().as_str() {
                "dppx" | "x" => Some(MediaValue::Resolution(*value)),
                "dpi" => Some(MediaValue::Resolution(*value / 96.0)),
                "dpcm" => Some(MediaValue::Resolution(*value * 2.54 / 96.0)),
                _ => unit_to_px(*value, unit, ctx).map(MediaValue::Length),
            },
            [Token::Ident(v)] => Some(MediaValue::Ident(v.to_ascii_lowercase())),
            [Token::Function(_), ..] => match crate::calc::parse_calc(one, ctx)? {
                crate::calc::CalcVal::Lin { val, unit: crate::calc::CalcUnit::Length, pct_used: false, .. } => Some(MediaValue::Length(val)),
                crate::calc::CalcVal::Lin { val, unit: crate::calc::CalcUnit::Number, pct_used: false, .. } => Some(MediaValue::Number(val)),
                crate::calc::CalcVal::Lin { val, unit: crate::calc::CalcUnit::Resolution, pct_used: false, .. } => Some(MediaValue::Resolution(val)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn media_value(tokens: &[Token], in_container: bool) -> Option<MediaValue> {
    if needs_element(tokens) {
        let random = tokens.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("random") || n.eq_ignore_ascii_case("random-item")));
        return (in_container && !random).then(|| MediaValue::Dynamic(trim_ws(tokens).to_vec()));
    }
    let ctx = LengthCtx { viewport_width: 800.0, viewport_height: 600.0, ..LengthCtx::default() };
    let val = eval_media_value(tokens, &ctx)?;
    if has_viewport_unit(tokens) {
        Some(MediaValue::Dynamic(trim_ws(tokens).to_vec()))
    } else {
        Some(val)
    }
}

/// Reads a comparison operator at the start of `t`; returns it as "the left
/// side is <cmp> the right side" and the number of tokens it took.
fn media_op(t: &[&Token]) -> Option<(MediaCmp, usize)> {
    match t {
        [Token::Delim('<'), Token::Delim('='), ..] => Some((MediaCmp::Le, 2)),
        [Token::Delim('>'), Token::Delim('='), ..] => Some((MediaCmp::Ge, 2)),
        [Token::Delim('<'), ..] => Some((MediaCmp::Lt, 1)),
        [Token::Delim('>'), ..] => Some((MediaCmp::Gt, 1)),
        [Token::Delim('='), ..] => Some((MediaCmp::Eq, 1)),
        _ => None,
    }
}

fn flip(cmp: MediaCmp) -> MediaCmp {
    match cmp {
        MediaCmp::Le => MediaCmp::Ge,
        MediaCmp::Ge => MediaCmp::Le,
        MediaCmp::Lt => MediaCmp::Gt,
        MediaCmp::Gt => MediaCmp::Lt,
        other => other,
    }
}

/// Top-level non-whitespace token indices (skipping inside function/paren blocks).
fn top_tokens(inner: &[Token]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < inner.len() {
        match inner[i] {
            Token::Whitespace => i += 1,
            Token::Function(_) | Token::LeftParen => {
                out.push(i);
                i = (block_end(inner, i) + 1).min(inner.len());
            }
            _ => {
                out.push(i);
                i += 1;
            }
        }
    }
    out
}

/// One parenthesised media feature, or a Media Queries 4 double-sided
/// range `(400px <= width < 800px)`: both operators point the same way and
/// it desugars to two single-sided features joined by `and`.
fn parse_media_range(inner: &[Token], in_container: bool) -> Option<Condition<MediaFeature>> {
    if let Some(f) = parse_media_feature(inner, in_container) {
        return Some(Condition::Leaf(f));
    }
    let idx = top_tokens(inner);
    let t: Vec<&Token> = idx.iter().map(|&i| &inner[i]).collect();
    let name_at = t.iter().position(|t| matches!(t, Token::Ident(_)))?;
    let Token::Ident(raw) = t[name_at] else { return None };
    let op_at = t[..name_at].iter().position(|t| matches!(t, Token::Delim('<' | '>' | '=')))?;
    let (left, n1) = media_op(&t[op_at..name_at])?;
    let (right, n2) = media_op(&t[name_at + 1..])?;
    if op_at + n1 != name_at {
        return None;
    }
    let less = |c: MediaCmp| matches!(c, MediaCmp::Lt | MediaCmp::Le);
    let more = |c: MediaCmp| matches!(c, MediaCmp::Gt | MediaCmp::Ge);
    if !(less(left) && less(right) || more(left) && more(right)) {
        return None;
    }
    let name = raw.to_ascii_lowercase();
    let low = MediaFeature { name: name.clone(), cmp: flip(left), value: media_value(&inner[..idx[op_at]], in_container)? };
    let hi_start = *idx.get(name_at + 1 + n2)?;
    let high = MediaFeature { name, cmp: right, value: media_value(&inner[hi_start..], in_container)? };
    Some(Condition::And(vec![Condition::Leaf(low), Condition::Leaf(high)]))
}

fn parse_media_feature(inner: &[Token], in_container: bool) -> Option<MediaFeature> {
    let idx = top_tokens(inner);
    let t: Vec<&Token> = idx.iter().map(|&i| &inner[i]).collect();
    // `name`, `name: value` or `name <op> value`.
    if let Some(Token::Ident(raw)) = t.first().copied() {
        let lower = raw.to_ascii_lowercase();
        if t.len() == 1 {
            return Some(MediaFeature { name: lower, cmp: MediaCmp::Bool, value: MediaValue::None });
        }
        if *t[1] == Token::Colon {
            let (name, cmp) = if let Some(n) = lower.strip_prefix("min-") {
                (n.to_string(), MediaCmp::Ge)
            } else if let Some(n) = lower.strip_prefix("max-") {
                (n.to_string(), MediaCmp::Le)
            } else {
                (lower, MediaCmp::Eq)
            };
            let val_start = *idx.get(2)?;
            return Some(MediaFeature { name, cmp, value: media_value(&inner[val_start..], in_container)? });
        }
        if let Some((cmp, n)) = media_op(&t[1..]) {
            let val_start = *idx.get(1 + n)?;
            return Some(MediaFeature {
                name: lower,
                cmp,
                value: media_value(&inner[val_start..], in_container)?,
            });
        }
        return None;
    }
    // `value <op> name`; the double-sided form is `parse_media_range`'s.
    let name_at = t.iter().position(|t| matches!(t, Token::Ident(_)))?;
    let Token::Ident(raw) = t[name_at] else {
        return None;
    };
    let op_at = t[..name_at]
        .iter()
        .position(|t| matches!(t, Token::Delim('<') | Token::Delim('>') | Token::Delim('=')))?;
    let (cmp, n) = media_op(&t[op_at..name_at])?;
    if op_at + n != name_at || name_at + 1 != t.len() {
        return None;
    }
    Some(MediaFeature {
        name: raw.to_ascii_lowercase(),
        cmp: flip(cmp),
        value: media_value(&inner[..idx[op_at]], in_container)?,
    })
}

pub(crate) fn compare(actual: f32, cmp: MediaCmp, wanted: f32) -> bool {
    match cmp {
        MediaCmp::Bool => actual != 0.0,
        MediaCmp::Eq => (actual - wanted).abs() < 0.01,
        MediaCmp::Ge => actual >= wanted,
        MediaCmp::Le => actual <= wanted,
        MediaCmp::Gt => actual > wanted,
        MediaCmp::Lt => actual < wanted,
    }
}

impl MediaFeature {
    /// `None` for a feature this engine does not know (the query is then false).
    pub fn matches(&self, vp: &ViewportCtx) -> Option<bool> {
        let resolved = match &self.value {
            MediaValue::Dynamic(toks) => {
                let ctx = LengthCtx { viewport_width: vp.width, viewport_height: vp.height, ..LengthCtx::default() };
                eval_media_value(toks, &ctx)?
            }
            other => other.clone(),
        };
        let ident = |wanted: &str, default: bool| -> Option<bool> {
            match (&self.cmp, &resolved) {
                (MediaCmp::Bool, _) => Some(default),
                (MediaCmp::Eq, MediaValue::Ident(v)) => Some(v == wanted),
                _ => None,
            }
        };
        let numeric = |actual: f32| -> Option<bool> {
            match (&self.cmp, &resolved) {
                (MediaCmp::Bool, _) => Some(actual != 0.0),
                (cmp, MediaValue::Length(v))
                | (cmp, MediaValue::Number(v))
                | (cmp, MediaValue::Ratio(v))
                | (cmp, MediaValue::Resolution(v)) => Some(compare(actual, *cmp, *v)),
                _ => None,
            }
        };
        match self.name.as_str() {
            "width" | "device-width" => numeric(vp.width),
            "height" | "device-height" => numeric(vp.height),
            "aspect-ratio" | "device-aspect-ratio" => {
                numeric(if vp.height > 0.0 { vp.width / vp.height } else { 0.0 })
            }
            "orientation" => ident(
                if vp.height >= vp.width { "portrait" } else { "landscape" },
                true,
            ),
            "prefers-color-scheme" => ident(if vp.dark_mode { "dark" } else { "light" }, true),
            "prefers-reduced-motion" | "prefers-contrast" | "prefers-reduced-transparency" => {
                ident("no-preference", false)
            }
            "resolution" | "-webkit-device-pixel-ratio" | "device-pixel-ratio" => {
                numeric(vp.dpi)
            }
            "hover" | "any-hover" => ident("hover", true),
            "pointer" | "any-pointer" => ident("fine", true),
            "color" => numeric(8.0),
            "monochrome" => numeric(0.0),
            "color-gamut" => ident("srgb", true),
            "update" => ident("fast", true),
            "scripting" => ident("enabled", true),
            "display-mode" => ident("browser", true),
            _ => None,
        }
    }
}

impl MediaQuery {
    pub fn matches(&self, vp: &ViewportCtx) -> bool {
        let type_ok = matches!(self.media_type, MediaType::All | MediaType::Screen);
        let cond = match &self.condition {
            None => Some(true),
            Some(c) => c.eval(&|f| f.matches(vp)),
        };
        match cond {
            // An unknown or malformed query is `not all`, negated or not.
            None => false,
            Some(c) => (type_ok && c) != self.negated,
        }
    }
}

impl MediaQueryList {
    pub fn matches(&self, vp: &ViewportCtx) -> bool {
        self.queries.is_empty() || self.queries.iter().any(|q| q.matches(vp))
    }
}
