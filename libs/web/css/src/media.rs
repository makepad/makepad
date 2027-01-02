#![forbid(unsafe_code)]
//! Media queries (Media Queries 4) and the condition grammar shared with
//! `@supports`.

use crate::parser::trim_ws;
use crate::style::ViewportCtx;
use crate::tokenizer::{block_end, Token};
use crate::tree_count::needs_element;
use crate::values::{unit_to_px, LengthCtx, RelativeUnit};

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
    /// `<general-enclosed>`: parses, and always evaluates to unknown (Media Queries 4 §3.2).
    Unknown,
}

impl<L> Condition<L> {
    /// Kleene three-valued evaluation (Media Queries 4 §3.2): `None` is unknown.
    pub fn eval(&self, leaf: &dyn Fn(&L) -> Option<bool>) -> Option<bool> {
        match self {
            Condition::Leaf(l) => leaf(l),
            Condition::Not(c) => c.eval(leaf).map(|v| !v),
            Condition::And(cs) => {
                let mut all = Some(true);
                for c in cs {
                    match c.eval(leaf) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all = None,
                    }
                }
                all
            }
            Condition::Or(cs) => {
                let mut any = Some(false);
                for c in cs {
                    match c.eval(leaf) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => any = None,
                    }
                }
                any
            }
            Condition::Invalid | Condition::Unknown => None,
        }
    }

    /// Two-valued evaluation: `None` when any part is unknown (container queries never match then).
    pub(crate) fn eval_strict(&self, leaf: &dyn Fn(&L) -> Option<bool>) -> Option<bool> {
        match self {
            Condition::Leaf(l) => leaf(l),
            Condition::Not(c) => c.eval_strict(leaf).map(|v| !v),
            Condition::And(cs) => cs.iter().try_fold(true, |all, c| Some(c.eval_strict(leaf)? && all)),
            Condition::Or(cs) => cs.iter().try_fold(false, |any, c| Some(c.eval_strict(leaf)? || any)),
            Condition::Invalid | Condition::Unknown => None,
        }
    }
}

/// What a condition leaf was written as.
pub(crate) enum LeafSource<'a> {
    Parens(&'a [Token]),
    /// A function's name and arguments.
    Function(&'a str, &'a [Token]),
}

pub(crate) fn parse_condition<L>(
    tokens: &[Token],
    leaf: &dyn Fn(LeafSource) -> Option<Condition<L>>,
) -> Condition<L> {
    condition(tokens, leaf, true)
}

/// A `<media-condition>`, or with `allow_or` false a `<media-condition-without-or>`.
fn condition<L>(
    tokens: &[Token],
    leaf: &dyn Fn(LeafSource) -> Option<Condition<L>>,
    allow_or: bool,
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
        } else if op.eq_ignore_ascii_case("or") && allow_or {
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
            // A condition may also start with a function (`style()`); a function can
            // equally start a feature (`calc() < width`), so that stays a leaf.
            let from_function = matches!(inner.first(), Some(Token::Function(_)))
                .then(|| parse_condition(inner, leaf))
                .filter(|c| !matches!(c, Condition::Invalid));
            // Anything else in parentheses is `<general-enclosed>`.
            let cond = match from_function.or_else(|| nested.then(|| parse_condition(inner, leaf))) {
                Some(Condition::Invalid) => Condition::Unknown,
                Some(c) => c,
                None => leaf(LeafSource::Parens(inner)).unwrap_or(Condition::Unknown),
            };
            Some((cond, rest))
        }
        Token::Function(name) => {
            let args = &t[1..end.min(t.len())];
            let cond = leaf(LeafSource::Function(name, args)).unwrap_or(Condition::Unknown);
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
    let t = trim_ws(tokens);
    if t.is_empty() {
        return MediaQueryList::default();
    }
    // An unclosed block ends with the list (CSS Syntax 3 §5.4.8).
    MediaQueryList { queries: crate::values::comma_items(t).map(parse_media_query).collect() }
}

/// Media Queries 5 §8: a dashed identifier and either a boolean or a query list.
pub(crate) fn custom_media(tokens: &[Token]) -> Option<(&str, &[Token])> {
    let [Token::Ident(name), tail @ ..] = trim_ws(tokens) else { return None };
    if !name.starts_with("--") { return None; }
    let query = trim_ws(tail);
    if !crate::shorthand::ident_in(query, &["true", "false"])
        && parse_media_query_list(query).queries.iter().any(|q| matches!(q.condition, Some(Condition::Invalid))) {
        return None;
    }
    Some((name, query))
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
            && matches!(trim_ws(rest).first(), Some(Token::LeftParen | Token::Function(_)));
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
            // Media Queries 4 §3: the grammar's keywords are no media types.
            if ["only", "not", "and", "or", "layer"].iter().any(|k| word.eq_ignore_ascii_case(k)) {
                return invalid;
            }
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
    let condition = condition(t, &|src| match src {
        LeafSource::Parens(inner) => parse_media_range(inner, false),
        LeafSource::Function(..) => None,
    }, !has_type);
    MediaQuery { negated, media_type, condition: Some(condition) }
}

pub(crate) fn parse_feature_condition(tokens: &[Token]) -> Condition<MediaFeature> {
    feature_condition(tokens, false)
}


fn feature_condition(tokens: &[Token], in_container: bool) -> Condition<MediaFeature> {
    parse_condition(tokens, &|src| match src {
        LeafSource::Parens(inner) => parse_media_range(inner, in_container),
        LeafSource::Function(..) => None,
    })
}

fn eval_media_value(tokens: &[Token], ctx: &LengthCtx) -> Option<MediaValue> {
    if needs_element(tokens) { return None; }
    // Media queries have no query container, even inside a style's if().
    let _units = crate::values::UnitExtrasGuard::push(Default::default());
    eval_value(tokens, ctx)
}

pub(crate) fn eval_value(tokens: &[Token], ctx: &LengthCtx) -> Option<MediaValue> {
    let comps = crate::values::split_components(trim_ws(tokens));
    match comps.as_slice() {
        [a, [Token::Delim('/')], b] => {
            // A `<number [0,inf]>`: a negative literal is invalid, a negative calc() clamps.
            let part = |t: &[Token]| match t {
                [Token::Number { value, .. }] => (*value >= 0.0).then_some(*value),
                _ => crate::calc::parse_number(t, ctx).map(|v| v.max(0.0)),
            };
            let na = part(a)?;
            let nb = part(b)?;
            Some(MediaValue::Ratio(if nb != 0.0 { na / nb } else { f32::INFINITY }))
        }
        [one] => match *one {
            [Token::Number { value, .. }] => Some(MediaValue::Number(*value)),
            [Token::Dimension { value, unit, .. }] => match crate::values::lowercase(unit).as_ref() {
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
    if needs_element(tokens) || in_container && crate::values::contains_var(tokens) {
        let random = tokens.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("random") || n.eq_ignore_ascii_case("random-item")));
        return (in_container && !random).then(|| MediaValue::Dynamic(trim_ws(tokens).to_vec()));
    }
    let ctx = LengthCtx { viewport_width: 800.0, viewport_height: 600.0, ..LengthCtx::default() };
    let val = eval_media_value(tokens, &ctx)?;
    // Viewport and container lengths need the live viewport. Only a query
    // container also resolves lengths against its own font.
    if tokens.iter().filter_map(RelativeUnit::of_token).any(|unit| in_container || unit != RelativeUnit::Font) {
        Some(MediaValue::Dynamic(trim_ws(tokens).to_vec()))
    } else {
        Some(val)
    }
}

/// The value of the feature `name`, held to the feature's range.
fn feature_value(name: &str, tokens: &[Token], in_container: bool) -> Option<MediaValue> {
    if matches!(name, "color" | "monochrome" | "color-index" | "grid") {
        if needs_element(tokens) { return None; }
        let value = crate::calc::parse_integer(trim_ws(tokens), &LengthCtx::default())?;
        if name == "grid" && !matches!(value, 0 | 1) { return None; }
        return Some(MediaValue::Number(value as f32));
    }
    let value = media_value(tokens, in_container)?;
    let literal = matches!(trim_ws(tokens), [Token::Number { .. } | Token::Dimension { .. }]);
    match value {
        MediaValue::Number(v) if v < 0.0 && name.ends_with("aspect-ratio") => (!literal).then_some(MediaValue::Number(0.0)),
        MediaValue::Resolution(v) if v < 0.0 && literal => None,
        value => Some(value),
    }
}

/// The discrete features: name, the keywords it takes, the one that holds on this
/// screen, and whether the boolean context is true.
const DISCRETE: [(&str, &[&str], &str, bool); 24] = [
    ("prefers-reduced-motion", &["no-preference", "reduce"], "no-preference", false),
    ("prefers-reduced-transparency", &["no-preference", "reduce"], "no-preference", false),
    ("prefers-reduced-data", &["no-preference", "reduce"], "no-preference", false),
    ("prefers-contrast", &["no-preference", "more", "less", "custom"], "no-preference", false),
    ("prefers-bold-text", &["no-preference", "bold"], "no-preference", false),
    ("forced-colors", &["none", "active"], "none", false),
    ("inverted-colors", &["none", "inverted"], "none", false),
    ("navigation-controls", &["none", "back-button"], "none", false),
    ("hover", &["none", "hover"], "hover", true),
    ("any-hover", &["none", "hover"], "hover", true),
    ("pointer", &["none", "coarse", "fine"], "fine", true),
    ("any-pointer", &["none", "coarse", "fine"], "fine", true),
    ("color-gamut", &["srgb", "p3", "rec2020"], "srgb", true),
    ("dynamic-range", &["standard", "high"], "standard", true),
    ("video-dynamic-range", &["standard", "high"], "standard", true),
    ("update", &["none", "slow", "fast"], "fast", true),
    ("scripting", &["none", "initial-only", "enabled"], "enabled", true),
    ("overflow-inline", &["none", "scroll"], "scroll", true),
    ("overflow-block", &["none", "scroll", "paged"], "scroll", true),
    ("scan", &["interlace", "progressive"], "", false),
    ("display-mode", &["fullscreen", "standalone", "minimal-ui", "browser", "picture-in-picture",
        "window-controls-overlay", "unframed"], "browser", true),
    ("display-state", &["normal", "minimized", "maximized", "fullscreen"], "normal", true),
    ("resizable", &["true", "false"], "true", true),
    ("environment-blending", &["opaque", "additive", "subtractive"], "opaque", true),
];

/// A feature of keywords, which takes no range syntax.
fn is_discrete(name: &str) -> bool {
    matches!(name, "orientation" | "prefers-color-scheme" | "grid") || DISCRETE.iter().any(|d| d.0 == name)
}

impl MediaCmp {
    /// The two characters of <= and >= must touch.
    pub(crate) fn read(t: &[Token]) -> Option<(Self, usize)> {
        Some(match t {
            [Token::Delim('<'), Token::Delim('='), ..] => (Self::Le, 2),
            [Token::Delim('>'), Token::Delim('='), ..] => (Self::Ge, 2),
            [Token::Delim('<'), ..] => (Self::Lt, 1),
            [Token::Delim('>'), ..] => (Self::Gt, 1),
            [Token::Delim('='), ..] => (Self::Eq, 1),
            _ => return None,
        })
    }

    pub(crate) fn symbol(self) -> &'static str {
        match self {
            Self::Bool => "",
            Self::Eq => "=",
            Self::Le => "<=",
            Self::Ge => ">=",
            Self::Lt => "<",
            Self::Gt => ">",
        }
    }

    pub(crate) fn same_direction(self, other: Self) -> bool {
        matches!((self, other), (Self::Lt | Self::Le, Self::Lt | Self::Le) | (Self::Gt | Self::Ge, Self::Gt | Self::Ge))
    }

    fn flipped(self) -> Self {
        match self {
            Self::Le => Self::Ge,
            Self::Ge => Self::Le,
            Self::Lt => Self::Gt,
            Self::Gt => Self::Lt,
            other => other,
        }
    }
}

/// A style range keeps all operands as token slices until substitution.
/// Check for empty operands before evaluating any of their dependencies.
pub(crate) struct StyleRange<'a> {
    pub(crate) first: &'a [Token],
    pub(crate) rest: Vec<(MediaCmp, &'a [Token])>,
}

impl<'a> StyleRange<'a> {
    pub(crate) fn parse(mut t: &'a [Token]) -> Option<Self> {
        let operator = |token: &Token| matches!(token, Token::Delim('<' | '>' | '='));
        let end = crate::tokenizer::find_top_level(t, 0, operator);
        let first = trim_ws(&t[..end]);
        if first.is_empty() || end == t.len() { return None; }
        t = &t[end..];
        let mut rest = Vec::new();
        while !t.is_empty() {
            let (cmp, n) = MediaCmp::read(t)?;
            let end = crate::tokenizer::find_top_level(t, n, operator);
            let operand = trim_ws(&t[n..end]);
            if operand.is_empty() { return None; }
            rest.push((cmp, operand));
            t = &t[end..];
        }
        Some(Self { first, rest })
    }
}

/// A range comparison followed by a nonempty media operand. Reject a
/// separated equals sign even when the operand awaits variable substitution.
fn media_operand(t: &[Token]) -> Option<(MediaCmp, &[Token])> {
    let (cmp, n) = MediaCmp::read(t)?;
    let operand = trim_ws(&t[n..]);
    if operand.is_empty() || matches!(cmp, MediaCmp::Lt | MediaCmp::Gt) && operand.first() == Some(&Token::Delim('=')) {
        return None;
    }
    Some((cmp, operand))
}

/// One media feature or a double-sided range. A feature between two
/// comparisons is equivalent to two single-sided features joined by and.
pub(crate) fn parse_media_range(inner: &[Token], in_container: bool) -> Option<Condition<MediaFeature>> {
    let t = trim_ws(inner);
    if let [Token::Ident(raw), tail @ ..] = t {
        if tail.is_empty() {
            let name = if raw.starts_with("--") { raw.to_string() } else { raw.to_ascii_lowercase() };
            return Some(Condition::Leaf(MediaFeature { name, cmp: MediaCmp::Bool, value: MediaValue::None }));
        }
        let lower = raw.to_ascii_lowercase();
        let tail = trim_ws(tail);
        let (name, cmp, operand) = if let [Token::Colon, value @ ..] = tail {
            let (name, cmp) = if let Some(name) = lower.strip_prefix("min-") {
                (name.to_owned(), MediaCmp::Ge)
            } else if let Some(name) = lower.strip_prefix("max-") {
                (name.to_owned(), MediaCmp::Le)
            } else {
                (lower, MediaCmp::Eq)
            };
            if value.is_empty() || cmp != MediaCmp::Eq && is_discrete(&name) { return None; }
            (name, cmp, trim_ws(value))
        } else {
            if lower.starts_with("min-") || lower.starts_with("max-") || is_discrete(&lower) { return None; }
            let (cmp, operand) = media_operand(tail)?;
            (lower, cmp, operand)
        };
        let value = feature_value(&name, operand, in_container)?;
        return Some(Condition::Leaf(MediaFeature { name, cmp, value }));
    }

    // Value first. A function or parenthesized expression is one operand.
    let mut i = 0;
    loop {
        match t.get(i)? {
            Token::Function(_) | Token::LeftParen => i = block_end(t, i) + 1,
            Token::Ident(_) => return None,
            Token::Delim('<' | '>' | '=') => break,
            _ => i += 1,
        }
    }
    let (left, rest) = media_operand(&t[i..])?;
    let [Token::Ident(raw), tail @ ..] = rest else { return None };
    let name = raw.to_ascii_lowercase();
    if is_discrete(&name) { return None; }
    let bound = if tail.is_empty() {
        None
    } else {
        let (right, high) = media_operand(trim_ws(tail))?;
        if !left.same_direction(right) { return None; }
        Some((right, high))
    };
    let value = feature_value(&name, &t[..i], in_container)?;
    let low = MediaFeature { name, cmp: left.flipped(), value };
    let Some((cmp, high)) = bound else { return Some(Condition::Leaf(low)) };
    let value = feature_value(&low.name, high, in_container)?;
    let high = MediaFeature { name: low.name.clone(), cmp, value };
    Some(Condition::And(vec![Condition::Leaf(low), Condition::Leaf(high)]))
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

impl ViewportCtx {
    /// Dimensions in CSS pixels of the virtual screen exposed by Window.screen.
    /// The screen contains the viewport, including when a window is enlarged.
    pub fn screen_size(&self) -> (f32, f32) {
        (self.width.max(1440.0), self.height.max(900.0))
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
        let ident = |allowed: &[&str], wanted: &str, default: bool| -> Option<bool> {
            match (&self.cmp, &resolved) {
                (MediaCmp::Bool, _) => Some(default),
                (MediaCmp::Eq, MediaValue::Ident(v)) if allowed.contains(&v.as_str()) => Some(v == wanted),
                _ => None,
            }
        };
        if let Some((_, allowed, current, boolean)) = DISCRETE.iter().find(|d| d.0 == self.name) {
            return ident(allowed, current, *boolean);
        }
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
            "width" => numeric(vp.width),
            "height" => numeric(vp.height),
            "device-width" => numeric(vp.screen_size().0),
            "device-height" => numeric(vp.screen_size().1),
            "aspect-ratio" | "device-aspect-ratio" => {
                let (w, h) = if self.name == "device-aspect-ratio" { vp.screen_size() } else { (vp.width, vp.height) };
                let actual = if h > 0.0 { w / h } else { 0.0 };
                // Ratios are exact: the tolerance of lengths would equate 59/81 with 0.72.
                match (&self.cmp, &resolved) {
                    (MediaCmp::Eq, MediaValue::Ratio(v) | MediaValue::Number(v)) => {
                        Some((actual - v).abs() <= actual.abs() * 1e-6)
                    }
                    _ => numeric(actual),
                }
            }
            "orientation" => ident(
                &["portrait", "landscape"],
                if vp.height >= vp.width { "portrait" } else { "landscape" },
                true,
            ),
            "prefers-color-scheme" => ident(&["light", "dark"], if vp.dark_mode { "dark" } else { "light" }, true),
            "resolution" | "-webkit-device-pixel-ratio" | "device-pixel-ratio" => {
                numeric(vp.dpi)
            }
            "color" => numeric(8.0),
            "color-index" | "monochrome" | "grid" => numeric(0.0),
            _ => None,
        }
    }
}

impl MediaQuery {
    pub fn matches(&self, vp: &ViewportCtx) -> bool {
        self.matches_with(&|f| f.matches(vp))
    }

    pub(crate) fn matches_with(&self, feature: &dyn Fn(&MediaFeature) -> Option<bool>) -> bool {
        let type_ok = matches!(self.media_type, MediaType::All | MediaType::Screen);
        let cond = match &self.condition {
            None => Some(true),
            Some(c) => c.eval(feature),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    fn query(q: &str) -> Option<bool> {
        let list = parse_media_query_list(&tokenize(q));
        let [one] = &list.queries[..] else { return None };
        let vp = ViewportCtx { width: 117.0, height: 76.0, ..ViewportCtx::default() };
        (!matches!(one.condition, Some(Condition::Invalid))).then(|| one.matches(&vp))
    }

    #[test]
    fn ranges_respect_operand_order_adjacency_and_nested_blocks() {
        for valid in ["width <= 117px", "117px >= width", "200px > width >= 117px", "calc(58px + 59px) <= width < 118px"] {
            assert_eq!(query(&format!("({valid})")), Some(true), "{valid}");
        }
        for invalid in ["width < = 118px", "1px < width > 0", "300px > width =", "0 < min-width <= 40px < 80px"] {
            assert!(parse_media_range(&tokenize(invalid), false).is_none(), "{invalid}");
        }
        let tokens = tokenize("0 <= var(--width, if(style(--x = 2): 5px)) < 10px");
        let range = StyleRange::parse(&tokens).unwrap();
        assert_eq!(range.rest.len(), 2);
        assert_eq!(range.rest[0].0, MediaCmp::Le);
        assert_eq!(range.rest[1].0, MediaCmp::Lt);
        assert!(StyleRange::parse(&tokenize("--a < = 1px")).is_none());
    }

    #[test]
    fn custom_media_follows_sheet_order_case_and_live_viewports() {
        use crate::ua::tests::{El, read};
        let mut engine = crate::StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet("
            @custom-media --wide (--Width) and (color);
            @custom-media --width false;
            @media (--wide) { p { width: 10px } }
            @media (--width) { p { width: 20px } }
            @custom-media --a (--b), (color);
            @custom-media --b (--a);
            @media (--a) { p { width: 30px } }"));
        let width = |engine: &crate::StyleEngine, width| {
            read(&engine.compute_style(El("p"), None, &[], ViewportCtx { width, ..Default::default() }), "width")
        };
        assert_eq!(width(&engine, 500.), "auto");
        engine.add_author_stylesheet(crate::parse_stylesheet("@custom-media --Width (width > 400px), print;"));
        assert_eq!(width(&engine, 500.), "10px");
        assert_eq!(width(&engine, 400.), "auto");
        engine.add_author_stylesheet(crate::parse_stylesheet("@custom-media --Width true;"));
        assert_eq!(width(&engine, 400.), "10px");
    }

    #[test]
    fn custom_media_cssom_validates_preludes() {
        use crate::parser::{cssom_rules, RuleContext};
        let rules = cssom_rules("@custom-media --A/**/(color), print; @custom-media -- false;
            @custom-media no true; @custom-media --bad(color); @custom-media --bad false true;
            @custom-media --bad true!; @custom-media --bad {} @custom-media --empty", RuleContext::Sheet, true);
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].text, "@custom-media --A (color), print;");
        assert_eq!(rules[1].text, "@custom-media -- false;");
        assert_eq!(rules[2].text, "@custom-media --empty;");
    }

    #[test]
    fn media_container_units_use_the_live_viewport_without_element_axes() {
        let _units = crate::values::UnitExtrasGuard::push(crate::values::UnitExtras {
            cq_width: Some(20.), cq_height: Some(30.), vertical: true, ..Default::default()
        });
        for (axis, unit) in [("width", "cqw"), ("width", "cqi"), ("width", "cqmax"),
            ("height", "cqh"), ("height", "cqb"), ("height", "cqmin")] {
            assert_eq!(query(&format!("({axis}: 100{unit})")), Some(true));
            assert_eq!(query(&format!("({axis}: 90{unit})")), Some(false));
        }
    }

    #[test]
    fn screen_features_are_distinct_from_viewport_and_integer_features_reject_ratios() {
        assert_eq!(query("(width:117px) and (device-width > 117px)"), Some(true));
        assert_eq!(query("(height:76px) and (device-height > 76px)"), Some(true));
        assert_eq!(query("(device-aspect-ratio:8/5) and (aspect-ratio:117/76)"), Some(true));
        for q in ["not (color: 1.0)", "not (min-color-index: 1/1)", "not (monochrome: 1px)",
            "not (min-grid: 1)", "not (grid:2)", "not (grid = 1)"] {
            assert_eq!(query(q), Some(false), "{q}");
        }
        assert_eq!(query("(grid:0) and (color >= 8) and (monochrome:0)"), Some(true));
    }

    #[test]
    fn general_enclosed_parses_as_unknown_and_logic_is_three_valued() {
        // `None`: does not parse; `Some(matches)` otherwise.
        for q in ["(0px : width : 0px)", "(min-width > -0)", "(width > = 0px)", "not unknown(width)", "(min-orientation)"] {
            assert_eq!(query(q), Some(false), "{q}");
        }
        for q in ["all and (orientation) or (orientation)", "screen and (width) or (height)", "(orientation) and not (orientation)", "not not (orientation)"] {
            assert_eq!(query(q), None, "{q}");
        }
        assert_eq!(query("(unknown) or (width)"), Some(true));
        assert_eq!(query("not ((unknown) and (height: 1px))"), Some(true));
        assert_eq!(query("not ((unknown) or (width))"), Some(false));
        assert_eq!(query("not (unknown)"), Some(false));
        assert_eq!(query("(min-width: -1px)"), Some(true));
        assert_eq!(query("(0px < width <= 117px)"), Some(true));
        assert_eq!(query("(min-width: 1px"), Some(true));

        // A discrete feature takes its own keywords only; others are unknown under `not` too.
        for q in ["(color-gamut: dci-p3)", "not (color-gamut: dci-p3)", "not (prefers-color-scheme: none)",
            "not (hover >= hover)", "not (aspect-ratio > -1)", "not (min-resolution: -3dpi)"] {
            assert_eq!(query(q), Some(false), "{q}");
        }
        for q in ["(forced-colors: none)", "(overflow-block: scroll)", "not (scan: progressive)", "(grid: 0)",
            "(max-aspect-ratio: 2/calc(-1))", "(aspect-ratio: 117/76)", "not (aspect-ratio: 59/38)"] {
            assert_eq!(query(q), Some(true), "{q}");
        }
        for q in ["not and", "only layer", "and"] {
            assert_eq!(query(q), None, "{q}");
        }
    }
}
