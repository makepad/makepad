#![forbid(unsafe_code)]
//! The `<container-condition>` grammar (CSS Conditional 5 §5): size features and
//! `style()` queries under one boolean expression, and its CSSOM serialization.

use crate::cssom::css_escape;
use crate::effects::custom_ident;
use crate::media::{parse_condition, parse_media_range, Condition, LeafSource, MediaCmp, MediaFeature, StyleRange};
use crate::parser::{trim_ws, Source};
use crate::scroll_state::ScrollFeature;
use crate::tokenizer::{block_end, find_top_level, serialize, Token};

/// One `<container-condition>`: a name, a query, or both.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerCondition {
    pub name: Option<String>,
    pub(crate) condition: Option<Condition<ContainerLeaf>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ContainerLeaf {
    Size(MediaFeature),
    Style(Condition<StyleFeature>),
    Scroll(Condition<ScrollFeature>),
    Anchored(Condition<crate::anchor_props::FallbackFeature>),
}

/// One `<style-feature>`, without its `!important`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StyleFeature {
    pub(crate) tokens: Vec<Token>,
}

/// `<container-condition>#`, or `None` when any entry is invalid.
pub(crate) fn parse_container_list(prelude: &[Token], source: Option<Source<'_>>) -> Option<Vec<ContainerCondition>> {
    crate::values::comma_items(prelude).map(|entry| {
        let (name, query) = split_name(trim_ws(entry))?;
        let condition = if query.is_empty() {
            name?;
            None
        } else {
            match parse_condition(query, &|src| match src {
                LeafSource::Parens(inner) => parse_media_range(inner, true).map(size_leaves),
                LeafSource::Function(f, args) if f.eq_ignore_ascii_case("style") => {
                    parse_style_query(args, source).map(|c| Condition::Leaf(ContainerLeaf::Style(c)))
                }
                LeafSource::Function(f, args) if f.eq_ignore_ascii_case("scroll-state") => {
                    parse_feature_query(args, ScrollFeature::parse).map(|c| Condition::Leaf(ContainerLeaf::Scroll(c)))
                }
                LeafSource::Function(f, args) if f.eq_ignore_ascii_case("anchored") => {
                    parse_feature_query(args, crate::anchor_props::FallbackFeature::parse)
                        .map(|c| Condition::Leaf(ContainerLeaf::Anchored(c)))
                }
                LeafSource::Function(..) => None,
            }) {
                Condition::Invalid => return None,
                c => Some(c),
            }
        };
        Some(ContainerCondition { name: name.map(str::to_owned), condition })
    }).collect()
}

/// Splits off the leading container name; `not` starts a query instead.
fn split_name(entry: &[Token]) -> Option<(Option<&str>, &[Token])> {
    match entry {
        [Token::Ident(word), rest @ ..] if !word.eq_ignore_ascii_case("not") => {
            let name = custom_ident(&entry[..1], &["none", "and", "or", "not"])?;
            Some((Some(name), trim_ws(rest)))
        }
        _ => Some((None, entry)),
    }
}

fn size_leaves(c: Condition<MediaFeature>) -> Condition<ContainerLeaf> {
    match c {
        // The shared media grammar also parses unknown feature names. They
        // cannot select a container, even in a disjunction with a size test.
        Condition::Leaf(f) if !SIZE_FEATURES.contains(&f.name.as_str()) => Condition::Unknown,
        Condition::Leaf(f) => Condition::Leaf(ContainerLeaf::Size(f)),
        Condition::Not(c) => Condition::Not(Box::new(size_leaves(*c))),
        Condition::And(cs) => Condition::And(cs.into_iter().map(size_leaves).collect()),
        Condition::Or(cs) => Condition::Or(cs.into_iter().map(size_leaves).collect()),
        Condition::Invalid => Condition::Invalid,
        Condition::Unknown => Condition::Unknown,
    }
}

/// The arguments of `style()`: one feature, or features joined by boolean operators.
fn parse_style_query(args: &[Token], source: Option<Source<'_>>) -> Option<Condition<StyleFeature>> {
    feature_condition(args, |t| {
        let tokens = style_feature(trim_ws(t))?.query(source);
        Some(StyleFeature { tokens })
    })
}

/// Scroll and anchor conditions reject unknown terms. Style conditions
/// preserve them for three-valued boolean evaluation.
fn parse_feature_query<F>(args: &[Token], parse: fn(&[Token]) -> Option<F>) -> Option<Condition<F>> {
    feature_condition(args, parse).filter(|c| !has_unknown(c))
}

fn feature_condition<F>(args: &[Token], parse: impl Fn(&[Token]) -> Option<F>) -> Option<Condition<F>> {
    let feature = |t: &[Token]| parse(t).map(Condition::Leaf);
    let t = trim_ws(args);
    feature(t).or_else(|| match parse_condition(t, &|src| match src {
        LeafSource::Parens(inner) => feature(inner),
        LeafSource::Function(..) => None,
    }) {
        Condition::Invalid => None,
        c => Some(c),
    })
}

pub(crate) fn has_unknown<L>(c: &Condition<L>) -> bool {
    match c {
        Condition::Leaf(_) => false,
        Condition::Not(c) => has_unknown(c),
        Condition::And(cs) | Condition::Or(cs) => cs.iter().any(has_unknown),
        Condition::Invalid | Condition::Unknown => true,
    }
}

/// The parts of a `<style-feature>`.
enum Feature<'a> {
    /// `--name`
    Boolean(&'a [Token]),
    /// `--name: value`; `query` is the value without `!important`.
    Declaration { name: &'a [Token], value: &'a [Token], query: &'a [Token] },
    /// `a < b`, `a = b`, `a <= b <= c`, ...
    Range { range: StyleRange<'a>, all: &'a [Token] },
}

impl Feature<'_> {
    fn query(&self, source: Option<Source<'_>>) -> Vec<Token> {
        match self {
            Feature::Boolean(name) => name.to_vec(),
            Feature::Declaration { name, query, .. } => {
                // Preserve repeated spaces like an unregistered declaration.
                let raw = source.and_then(|s| s.raw(query, false))
                    .map(|text| crate::tokenizer::tokenize_custom_value(&text));
                [*name, &[Token::Colon][..], raw.as_deref().unwrap_or(query)].concat()
            }
            Feature::Range { all, .. } => all.to_vec(),
        }
    }
}

fn style_feature(t: &[Token]) -> Option<Feature<'_>> {
    let dashed = |t: &Token| matches!(t, Token::Ident(n) if n.starts_with("--") && n.len() > 2);
    if let [name] = t {
        return dashed(name).then_some(Feature::Boolean(t));
    }
    let punctuation = |t: &Token| matches!(t, Token::Semicolon | Token::Delim('!'));
    let at = find_top_level(t, 0, |token| punctuation(token) || *token == Token::Colon);
    if at < t.len() {
        let name = trim_ws(&t[..at]);
        if t[at] != Token::Colon || !matches!(name, [n] if dashed(n)) {
            return None;
        }
        let value = trim_ws(&t[at + 1..]);
        let end = find_top_level(value, 0, punctuation);
        let query = match &value[end..] {
            [] => value,
            [Token::Delim('!'), rest @ ..] if matches!(trim_ws(rest), [Token::Ident(w)] if w.eq_ignore_ascii_case("important")) => {
                trim_ws(&value[..end])
            }
            _ => return None,
        };
        return Some(Feature::Declaration { name, value, query });
    }
    let range = StyleRange::parse(t)?;
    match range.rest.as_slice() {
        [_] => {}
        [(a, _), (b, _)] if a.same_direction(*b) => {}
        _ => return None,
    }
    Some(Feature::Range { range, all: t })
}

/// The canonical text of a valid `<container-condition>#` prelude (CSSOM §6.4).
pub(crate) fn serialize_container_list(prelude: &[Token], src: Option<Source>) -> String {
    let writer = Writer { src };
    crate::values::comma_items(prelude).map(|entry| {
        let entry = trim_ws(entry);
        let Some((name, query)) = split_name(entry) else { return writer.raw(entry) };
        let mut out = name.map(css_escape).unwrap_or_default();
        if !query.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&writer.condition(query, false));
        }
        out
    }).collect::<Vec<_>>().join(", ")
}

const SIZE_FEATURES: [&str; 6] = ["width", "height", "inline-size", "block-size", "aspect-ratio", "orientation"];

struct Writer<'a> {
    src: Option<Source<'a>>,
}

impl Writer<'_> {
    /// The tokens as written.
    fn raw(&self, t: &[Token]) -> String {
        self.src.and_then(|s| s.raw(t, true)).map_or_else(|| serialize(t), |text| text.to_string())
    }

    /// A boolean expression; `style` says it is inside `style()`.
    fn condition(&self, t: &[Token], style: bool) -> String {
        let mut parts = Vec::new();
        for item in crate::values::components(t) {
            let inner = item.get(1..item.len().saturating_sub(1)).unwrap_or_default();
            parts.push(match &item[0] {
                Token::Ident(w) if ["not", "and", "or"].iter().any(|k| w.eq_ignore_ascii_case(k)) => {
                    w.to_ascii_lowercase()
                }
                Token::LeftParen => self.parens(trim_ws(inner), style).unwrap_or_else(|| self.raw(item)),
                Token::Function(f) if !style && f.eq_ignore_ascii_case("style") => {
                    format!("style({})", self.style(trim_ws(inner)))
                }
                Token::Function(f) if !style && f.eq_ignore_ascii_case("scroll-state")
                    && parse_feature_query(inner, ScrollFeature::parse).is_some() => {
                    format!("scroll-state({})", self.features(trim_ws(inner)))
                }
                Token::Function(f) if !style && f.eq_ignore_ascii_case("anchored")
                    && parse_feature_query(inner, crate::anchor_props::FallbackFeature::parse).is_some() => {
                    format!("anchored({})", self.features(trim_ws(inner)))
                }
                _ => self.raw(item),
            });
        }
        parts.join(" ")
    }

    /// The canonical form of a parenthesized term; `None` for `<general-enclosed>`.
    fn parens(&self, inner: &[Token], style: bool) -> Option<String> {
        let nested = match inner.first()? {
            Token::LeftParen => true,
            Token::Function(f) => !style && f.eq_ignore_ascii_case("style"),
            Token::Ident(w) => w.eq_ignore_ascii_case("not"),
            _ => false,
        };
        let body = if nested {
            self.condition(inner, style)
        } else if style {
            self.feature(&style_feature(inner)?)
        } else {
            self.size_feature(inner)?
        };
        Some(format!("({body})"))
    }

    fn style(&self, args: &[Token]) -> String {
        if let Some(feature) = style_feature(args) {
            return self.feature(&feature);
        }
        match args.first() {
            Some(Token::LeftParen) => self.condition(args, true),
            Some(Token::Ident(w)) if w.eq_ignore_ascii_case("not") => self.condition(args, true),
            _ => self.raw(args),
        }
    }

    /// Lowercase keywords and normalize spaces, preserving custom identifiers.
    fn features(&self, t: &[Token]) -> String {
        let mut out = String::new();
        let mut space = false;
        for token in t {
            match token {
                Token::Whitespace => space = !out.is_empty() && !out.ends_with('('),
                Token::RightParen => {
                    out.push(')');
                    space = false;
                }
                Token::Colon => {
                    out.push_str(": ");
                    space = false;
                }
                _ => {
                    if std::mem::take(&mut space) && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    let mut text = serialize(std::slice::from_ref(token));
                    if !text.starts_with("--") { text.make_ascii_lowercase(); }
                    out.push_str(&text);
                }
            }
        }
        out
    }

    fn feature(&self, feature: &Feature) -> String {
        match feature {
            Feature::Boolean(name) => self.raw(name),
            Feature::Declaration { name, value, .. } => {
                let value = if value.is_empty() { String::new() } else { self.raw(value) };
                format!("{}: {value}", self.raw(name))
            }
            Feature::Range { range, .. } => {
                let mut out = self.raw(range.first);
                for (op, operand) in &range.rest {
                    out.push(' ');
                    out.push_str(op.symbol());
                    out.push(' ');
                    out.push_str(&self.raw(operand));
                }
                out
            }
        }
    }

    /// A size feature this engine knows: lowercase names and single spaces.
    fn size_feature(&self, inner: &[Token]) -> Option<String> {
        parse_media_range(inner, true)?;
        let mut known = false;
        let mut part = |tokens: &[Token]| match trim_ws(tokens) {
            [Token::Ident(word)] => {
                let word = word.to_ascii_lowercase();
                let bare = word.strip_prefix("min-").or_else(|| word.strip_prefix("max-")).unwrap_or(&word);
                known |= SIZE_FEATURES.contains(&bare);
                word
            }
            other => self.raw(other),
        };
        let mut out = String::new();
        let (mut start, mut i) = (0, 0);
        while i < inner.len() {
            if matches!(inner[i], Token::LeftParen | Token::Function(_)) {
                i = block_end(inner, i) + 1;
                continue;
            }
            if inner[i] == Token::Colon {
                out.push_str(&part(&inner[start..i]));
                out.push_str(": ");
                i += 1;
            } else if let Some((op, len)) = MediaCmp::read(&inner[i..]) {
                out.push_str(&part(&inner[start..i]));
                out.push(' ');
                out.push_str(op.symbol());
                out.push(' ');
                i += len;
            } else {
                i += 1;
                continue;
            }
            start = i;
        }
        out.push_str(&part(&inner[start..]));
        known.then_some(out)
    }
}
